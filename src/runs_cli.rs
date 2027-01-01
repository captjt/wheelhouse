//! `wh run`, `wh workers` and `wh worker`: the
//! owner API from a shell, and `wh start`'s request ID and uncertain
//! outcome.
//!
//! Exit codes for `wh run` and `wh workers`: 0 done (accepted; for
//! `follow` and `--wait`, bound, or ended `exited` or `completed`); 1 an
//! error not listed here; 2 refused (a 4xx other than a stale revision);
//! 3 uncertain: a transport failure after sending, or `outcome_unknown`,
//! with the request ID and the command that shows the run; 4 ended
//! otherwise (`failed`, `lost`, `canceled`, `not_started`), from `follow`
//! and `--wait`. `--json` prints the response body, or `{"error":
//! ApiError}`, on stdout in every case.

use anyhow::Result;
use clap::Subcommand;
use serde_json::{Value, json};
use std::time::Duration;

use crate::client;
use crate::complete;
use crate::control::api::REQUEST_ID_HEADER;

#[derive(Subcommand)]
pub enum RunCmd {
    /// Start an agent as a run: on a new docket in a folder (-C), or on
    /// --docket D-12. Prints `D-57/r1 queued (request d799ea38)`; --wait
    /// follows it until its agent runs.
    Start {
        #[arg(long)]
        codex: bool,
        #[arg(long, conflicts_with = "codex")]
        agy: bool,
        #[arg(long, conflicts_with_all = ["codex", "agy"])]
        pi: bool,
        #[arg(long, add = complete::dockets())]
        docket: Option<String>,
        #[arg(short = 'C', long, value_hint = clap::ValueHint::DirPath)]
        dir: Option<String>,
        #[arg(long)]
        title: Option<String>,
        /// The worker to run it on, by label or ID (wh workers ls).
        #[arg(long, add = complete::workers(), conflicts_with_all = ["auto", "pool"])]
        on: Option<String>,
        /// Let the control plane place it. Without --on, --auto or --pool, a
        /// folder runs on this Mac, where it is, and a Git workspace (--repo)
        /// goes wherever it fits.
        #[arg(long, conflicts_with = "pool")]
        auto: bool,
        /// A pool to place it in (wh pools ls): a Git workspace only.
        #[arg(long, add = complete::all_pools())]
        pool: Option<String>,
        /// A label the worker must have, or a feature it must offer (repeat it).
        #[arg(long)]
        requires: Vec<String>,
        /// How soon it goes, against other work waiting: interactive (the
        /// default), normal or background.
        #[arg(long, value_parser = ["interactive", "normal", "background"])]
        priority: Option<String>,
        /// An isolated Git workspace in place of a folder: the repo
        /// (owner/name), checked out at --head on the worker that takes it.
        #[arg(long, requires = "head", conflicts_with = "dir")]
        repo: Option<String>,
        /// The commit to check out (a full SHA).
        #[arg(long, requires = "repo")]
        head: Option<String>,
        /// The commit the work is measured from (a full SHA).
        #[arg(long, requires = "repo")]
        base: Option<String>,
        /// Say where it would start, or why it would wait, and start nothing.
        #[arg(long, conflicts_with_all = ["wait", "request_id"])]
        preview: bool,
        /// The request's ID (32 hex): the same ID again answers the same
        /// run, never a second one. A new one by default.
        #[arg(long)]
        request_id: Option<String>,
        #[arg(long)]
        wait: bool,
        #[arg(long)]
        json: bool,
        /// The task, or - to read it from stdin.
        prompt: Option<String>,
    },
    /// Runs: the live ones (--all: every one), newest first. A queued run
    /// says why it waits.
    Ls {
        #[arg(long, add = complete::dockets())]
        docket: Option<String>,
        /// A project: owner/name for a repo's runs, or a folder.
        #[arg(long)]
        project: Option<String>,
        /// The runs whose current attempt is on this worker.
        #[arg(long, add = complete::workers())]
        worker: Option<String>,
        /// Only the runs waiting to be placed.
        #[arg(long, value_parser = ["queued"], conflicts_with = "all")]
        status: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// One run and its attempts. RUN is its alias (D-57/r1), its ID, or an
    /// 8-character prefix of it.
    Show {
        #[arg(add = complete::runs())]
        run: String,
        #[arg(long)]
        json: bool,
    },
    /// Why a run waits, or where it went: each worker and pool it could go
    /// to, eligible or why not, with its slots and score; the accounts'
    /// permits; its place in the queue.
    Why {
        #[arg(add = complete::runs())]
        run: String,
        #[arg(long)]
        json: bool,
    },
    /// Print each change of a run until it ends.
    Follow {
        #[arg(add = complete::runs())]
        run: String,
        #[arg(long)]
        json: bool,
    },
    /// Cancel a run: its pane closes, unless --keep-pane.
    Cancel {
        #[arg(add = complete::runs())]
        run: String,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        keep_pane: bool,
        #[arg(long)]
        json: bool,
    },
    /// Queue a run again for a new attempt: one that failed, was lost,
    /// never started or was superseded. --supersede ends an uncertain or
    /// quarantined attempt as superseded first.
    Retry {
        #[arg(add = complete::runs())]
        run: String,
        #[arg(long)]
        supersede: bool,
        #[arg(long)]
        json: bool,
    },
    /// End a quarantined run as lost or canceled, once its pane is closed.
    Resolve {
        #[arg(add = complete::runs())]
        run: String,
        #[arg(long = "as", value_parser = ["lost", "canceled"])]
        as_: String,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        json: bool,
    },
    /// Say an uncertain or quarantined run's agent is gone: it ends lost,
    /// with no new attempt. Its slot stays held until its pane is shown
    /// closed.
    MarkLost {
        #[arg(add = complete::runs())]
        run: String,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        json: bool,
    },
    /// Wake a suspended sandbox run (idempotent if already waking or active).
    Wake {
        #[arg(add = complete::runs())]
        run: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum WorkersCmd {
    /// The workers runs go to: on one Mac, its own.
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// One worker, by label or ID, with its live attempts.
    Show {
        #[arg(add = complete::workers())]
        worker: String,
        #[arg(long)]
        json: bool,
    },
    /// Invite a Mac to enroll as a worker here, or with --provider a sandbox
    /// provider: prints a one-use code, once (it lasts 15 minutes; only its
    /// hash is kept).
    Invite {
        /// The worker's name (`mbp`).
        name: String,
        /// Repos it may take runs for (`captjt/*`), comma-separated; none: folders only.
        #[arg(long, value_delimiter = ',')]
        projects: Vec<String>,
        /// The roles it takes (`agent,reviewer`); none: agent.
        #[arg(long, value_delimiter = ',')]
        roles: Vec<String>,
        /// How many runs it takes at once (4 unless set).
        #[arg(long)]
        slots: Option<u32>,
        /// A host pool it joins (wh pools ls), or for a provider a pool it
        /// offers (`<name>:<template>`); repeat it for more.
        #[arg(long = "pool", add = complete::pools())]
        pools: Vec<String>,
        /// A label it carries, which --requires matches; repeat it for more.
        #[arg(long = "label")]
        labels: Vec<String>,
        /// A new key for a worker enrolled here already, proven by its old
        /// one: on it, wh worker rotate takes the code.
        #[arg(long, conflicts_with = "provider")]
        rotate: bool,
        /// Invite a provider instead of a host.
        #[arg(long)]
        provider: bool,
        /// How long the code lasts: `15m`, `90s`, `1h`.
        #[arg(long, default_value = "15m")]
        ttl: String,
        #[arg(long)]
        json: bool,
    },
    /// Change what a worker takes: each option given replaces the
    /// worker's own, and the rest is kept. A list option with nothing after
    /// it clears that list.
    Grant {
        #[arg(add = complete::workers())]
        worker: String,
        /// Its host pools, comma-separated.
        #[arg(long, value_delimiter = ',', num_args = 0.., add = complete::pools())]
        pools: Option<Vec<String>>,
        /// Its labels, which --requires matches, comma-separated.
        #[arg(long, value_delimiter = ',', num_args = 0..)]
        labels: Option<Vec<String>>,
        /// Repos it takes runs for (`acme/*`), comma-separated; none: folders only.
        #[arg(long, value_delimiter = ',', num_args = 0..)]
        projects: Option<Vec<String>>,
        /// The roles it takes (`agent,reviewer`), comma-separated.
        #[arg(long, value_delimiter = ',')]
        roles: Option<Vec<String>>,
        /// How many runs it takes at once.
        #[arg(long)]
        slots: Option<u32>,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show or live-update a worker's managed configuration (slots, disk floor,
    /// register deadline, Rex backend, power, local repo checkouts, allowed
    /// folders, extra PATH dirs). With no edit flags, prints desired, local,
    /// locked, and effective settings.
    Config {
        #[arg(add = complete::workers())]
        worker: String,
        /// Maximum concurrent runs on this worker (0 = unlimited).
        #[arg(long)]
        slots: Option<u32>,
        /// Minimum free disk space in MB required for new runs.
        #[arg(long)]
        min_disk: Option<u64>,
        /// Seconds a spawned agent has to register (10..=600).
        #[arg(long)]
        register_deadline: Option<u64>,
        /// Rex backend mode: auto, api, or cli.
        #[arg(long, value_parser = ["auto", "api", "cli"])]
        rex: Option<String>,
        /// Keep this worker Mac awake while Wheelhouse runs.
        #[arg(long)]
        keep_awake: Option<bool>,
        /// Allow keeping awake on battery power.
        #[arg(long)]
        on_battery: Option<bool>,
        /// Report hand-opened local Rex agent panes to the control plane for remote prompts & adoption.
        #[arg(long)]
        report_unmanaged: Option<bool>,
        /// Add or update a local git checkout on this worker (`owner/name=/path`; repeatable).
        #[arg(long = "checkout")]
        checkouts: Vec<String>,
        /// Remove a managed local git checkout (`owner/name`; repeatable).
        #[arg(long = "unset-checkout")]
        unset_checkouts: Vec<String>,
        /// Restrict folder runs to these roots (repeatable; replaces list).
        #[arg(long = "allowed-folder")]
        allowed_folders: Vec<String>,
        /// Extra directories prepended to PATH on this worker (repeatable; replaces list).
        #[arg(long = "path-dir")]
        path_dirs: Vec<String>,
        /// Clear a control-plane override back to worker local/default (repeatable).
        #[arg(long = "clear")]
        clear: Vec<String>,
        #[arg(long)]
        json: bool,
    },
    /// Send a worker no new runs; what it runs goes on.
    Drain {
        #[arg(add = complete::workers())]
        worker: String,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Send a drained worker runs again.
    Undrain {
        #[arg(add = complete::workers())]
        worker: String,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Revoke a worker: it takes nothing more, its key and session stop
    /// working, and its live runs go uncertain until they're settled.
    Revoke {
        #[arg(add = complete::workers())]
        worker: String,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        json: bool,
    },
}

/// `wh pools`: host pools, the groups of workers a run can name.
#[derive(Subcommand)]
pub enum PoolsCmd {
    /// The pools, with their members.
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// One pool: what it allows and who's in it.
    Show {
        #[arg(add = complete::all_pools())]
        name: String,
        #[arg(long)]
        json: bool,
    },
    /// Make a host pool, or change one: what's given replaces its own, the
    /// rest is kept. Workers join it by a grant (wh workers grant --pools).
    Set {
        #[arg(add = complete::pools())]
        name: String,
        #[arg(long)]
        description: Option<String>,
        /// Repos its runs may be for (`acme/*`), comma-separated; none: any.
        #[arg(long, value_delimiter = ',', num_args = 0..)]
        projects: Option<Vec<String>>,
        /// The roles it takes (`agent,reviewer`), comma-separated; none: any.
        #[arg(long, value_delimiter = ',', num_args = 0..)]
        roles: Option<Vec<String>>,
        #[arg(long)]
        json: bool,
    },
    /// Remove a host pool: refused while a worker, an unused invite or a
    /// live run names it.
    Rm {
        #[arg(add = complete::pools())]
        name: String,
        #[arg(long)]
        json: bool,
    },
}

/// `wh providers`: enrolled sandbox providers.
#[derive(Subcommand)]
pub enum ProvidersCmd {
    /// Enrolled providers, with their state and pools.
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// One provider, by label or ID, with its pools, grant and link.
    Show {
        provider: String,
        #[arg(long)]
        json: bool,
    },
    /// Change what a provider takes: each option given replaces the
    /// provider's own, and the rest is kept.
    Grant {
        provider: String,
        /// Its allowed pools (`<provider>:<template>`), comma-separated.
        #[arg(long, value_delimiter = ',', num_args = 0..)]
        pools: Option<Vec<String>>,
        /// Its labels, which --requires matches, comma-separated.
        #[arg(long, value_delimiter = ',', num_args = 0..)]
        labels: Option<Vec<String>>,
        /// Repos it takes runs for (`acme/*`), comma-separated.
        #[arg(long, value_delimiter = ',', num_args = 0..)]
        projects: Option<Vec<String>>,
        /// The roles it takes (`agent,reviewer`), comma-separated.
        #[arg(long, value_delimiter = ',')]
        roles: Option<Vec<String>>,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Send a provider no new runs; what it runs goes on.
    Drain {
        provider: String,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Send a drained provider runs again.
    Undrain {
        provider: String,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Revoke a provider: its credentials and its sandboxes' run tokens stop
    /// at once, and its sandboxes are released.
    Revoke {
        provider: String,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        json: bool,
    },
}

/// `wh worker`: this Mac's worker, as another control plane's.
#[derive(Subcommand)]
pub enum WorkerCmd {
    /// Run a thin worker-only daemon (no local wheelhouse.db, no Web UI,
    /// no local control plane). Connects to enrolled remote control planes
    /// and serves local Rex wrappers & `/agent/v1/*` on the Unix socket.
    /// With `--sandbox`, runs in Kubernetes / Yard sandbox mode using a
    /// connector-provisioned bootstrap file and short-lived `whsbx1.` credentials.
    Serve {
        /// Run in Kubernetes / Yard sandbox mode (reads `--bootstrap` or `WH_SANDBOX_BOOTSTRAP`).
        #[arg(long)]
        sandbox: bool,
        /// Path to the sandbox bootstrap JSON file (default `/run/yard/files/bootstrap`).
        #[arg(long)]
        bootstrap: Option<std::path::PathBuf>,
    },
    /// Enroll this Mac's worker with a control plane, with a code from
    /// `wh workers invite` there: it asks for the code, which never goes
    /// on the command line; `--code -` reads it from stdin.
    Enroll {
        /// The control plane's address: https://studio.<tailnet>.ts.net:7500.
        #[arg(long)]
        server: String,
        /// Only `-`: read the code from stdin. Without it, it's asked for.
        #[arg(long)]
        code: Option<String>,
        /// What it's called there (the invite's name is the one kept).
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// This Mac's worker, from its own journal: each link, its Rex backend
    /// and why, what it holds and runs, its isolated worktrees.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Give this worker a new key, proven by its old one, with a code from
    /// `wh workers invite NAME --rotate` there. It asks for the
    /// code; `--code -` reads it from stdin.
    Rotate {
        /// Which control plane, by its ID (when there's more than one).
        #[arg(long)]
        control: Option<String>,
        /// Only `-`: read the code from stdin. Without it, it's asked for.
        #[arg(long)]
        code: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Forget a control plane: this worker takes nothing more from it.
    /// Refused while runs from it haven't ended here.
    Leave {
        /// Which control plane, by its ID (when there's more than one).
        #[arg(long)]
        control: Option<String>,
        /// Make this worker a new key too, so it enrolls as a machine of its
        /// own (after a clone). Refused while another control plane is
        /// still pinned, or this hub's runs are live here.
        #[arg(long)]
        new_key: bool,
        #[arg(long)]
        json: bool,
    },
}

/// `wh auth`: cryptographic owner client tokens for remote CLI / API access.
#[derive(Subcommand)]
pub enum AuthCmd {
    /// Manage `whown1_` owner tokens (`create`, `ls`, `revoke`).
    Token {
        #[command(subcommand)]
        cmd: AuthTokenCmd,
    },
}

#[derive(Subcommand)]
pub enum AuthTokenCmd {
    /// Mint a new `whown1_` owner token (shown once; stored only as a SHA-256 hash).
    Create {
        /// Human label for this client (e.g. `mbp-cli`).
        #[arg(long, default_value = "cli")]
        label: String,
        /// Write the token to `~/.config/wheelhouse/owner.token` (mode 0600).
        #[arg(long)]
        save: bool,
        #[arg(long)]
        json: bool,
    },
    /// List active and revoked owner tokens (metadata only).
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Revoke an owner token immediately by ID or unique hex prefix.
    Revoke {
        id: String,
        #[arg(long)]
        json: bool,
    },
}

/// `wh effect`: outward GitHub effects.
#[derive(Subcommand)]
pub enum EffectCmd {
    /// Outward effects, newest first.
    Ls {
        #[arg(long, add = complete::dockets())]
        docket: Option<String>,
        #[arg(long, value_parser = ["proposed", "authorized", "sending", "confirmed", "unknown", "denied", "invalidated", "failed"])]
        state: Option<String>,
        #[arg(long)]
        limit: Option<u32>,
        #[arg(long)]
        after: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// One effect and its last 10 lookups. EFFECT is its ID or a unique hex prefix.
    Show {
        #[arg(add = complete::effects())]
        effect: String,
        #[arg(long)]
        json: bool,
    },
    /// Authorize a proposed effect (and any waiting children in its chain).
    Authorize {
        #[arg(add = complete::effects())]
        effect: String,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Deny a proposed effect (or an authorized one that hasn't been sent yet).
    Deny {
        #[arg(add = complete::effects())]
        effect: String,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Retry a failed or invalidated effect, or an unknown one at MAX_SENDS with absence proved.
    Retry {
        #[arg(add = complete::effects())]
        effect: String,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Resolve an unknown effect on your word, as confirmed or failed.
    Resolve {
        #[arg(add = complete::effects())]
        effect: String,
        #[arg(long = "as", value_parser = ["confirmed", "failed"])]
        as_: String,
        #[arg(long)]
        reason: String,
        /// For a confirmed pr_create effect, the PR number on GitHub.
        #[arg(long)]
        pr: Option<u64>,
        /// Optional GitHub URL for `--pr` (defaults to https://github.com/<repo>/pull/<pr>).
        #[arg(long, requires = "pr")]
        url: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Ask the publisher to look up an unknown effect on GitHub now.
    Lookup {
        #[arg(add = complete::effects())]
        effect: String,
        #[arg(long)]
        json: bool,
    },
}

/// `wh lineage`: writable workspace lineages.
#[derive(Subcommand)]
pub enum LineageCmd {
    /// One lineage, its home worker, state, last writer and verified checkpoint.
    Show {
        #[arg(add = complete::lineages())]
        lineage: String,
        #[arg(long)]
        json: bool,
    },
    /// Preview moving a lineage without writing anything.
    Preview {
        #[arg(add = complete::lineages())]
        lineage: String,
        #[arg(long, add = complete::workers())]
        to: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Move a lineage to a new home: previews first and asks at a terminal.
    Move {
        #[arg(add = complete::lineages())]
        lineage: String,
        #[arg(long, add = complete::workers())]
        to: Option<String>,
        /// Show the preview only and move nothing.
        #[arg(long)]
        preview: bool,
        /// Accept losing the last writer's uncheckpointed work when moving from an older verified checkpoint.
        #[arg(long)]
        accept_loss: bool,
        /// The attempt whose work is lost (`<run_id>.<n>`), used with `--accept-loss`.
        #[arg(long)]
        lost_attempt: Option<String>,
        /// Explicit verified checkpoint digest to restore with `--accept-loss`.
        #[arg(long)]
        checkpoint: Option<String>,
        /// Skip the confirmation prompt at a terminal.
        #[arg(long)]
        yes: bool,
        #[arg(long, required_unless_present = "preview")]
        reason: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Restore a parked lineage from a remote branch tip on GitHub.
    Restore {
        #[arg(add = complete::lineages())]
        lineage: String,
        /// The remote branch name (defaults to `wh/<docket>` when given with no value).
        #[arg(long = "from-branch", required = true, num_args = 0..=1, default_missing_value = "")]
        from_branch: String,
        /// The attempt whose unpushed work is lost (`<run_id>.<n>`); defaults to the lineage's last writer.
        #[arg(long)]
        lost_attempt: Option<String>,
        /// Skip the confirmation prompt at a terminal.
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        json: bool,
    },
}

/// How `wh run` and `wh workers` end: their exit code, and what's said on
/// stderr (nothing with `--json`, which said it on stdout).
#[derive(Debug)]
pub struct Exit(pub i32, pub Option<String>);

impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.1.as_deref().unwrap_or(""))
    }
}

impl std::error::Error for Exit {}

fn exit(code: i32, msg: Option<String>) -> anyhow::Error {
    Exit(code, msg).into()
}

/// A hub's answer: its status and body.
#[derive(Debug)]
struct Answer {
    status: u16,
    body: Value,
}

impl Answer {
    fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    fn code(&self) -> &str {
        self.body["error"]["code"].as_str().unwrap_or_default()
    }

    fn message(&self) -> String {
        match &self.body["error"] {
            Value::String(s) => s.clone(),
            e => e["message"].as_str().map(str::to_string).unwrap_or_else(|| self.body.to_string()),
        }
    }
}

/// The exit code for an answer that isn't a success.
pub fn exit_code(status: u16, code: &str) -> i32 {
    match (status, code) {
        (_, "outcome_unknown") | (502, _) => 3,
        (409, "stale_revision") => 1,
        (400..=499, _) => 2,
        _ => 1,
    }
}

/// One call. A failure after the request went out is uncertain (exit 3):
/// `what` says what to look at.
fn ask(method: &str, path: &str, headers: &[(&str, &str)], body: Option<&Value>, json_out: bool, what: &str) -> Result<Answer> {
    let timeout = Duration::from_secs(45);
    match client::call_with(method, path, headers, body, timeout) {
        Ok((status, bytes)) => {
            let body = serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
            Ok(Answer { status, body })
        }
        Err(e) if e.downcast_ref::<client::AfterSend>().is_some() => {
            let msg = format!("{e}. It may have gone through: {what}");
            if json_out {
                println!("{}", json!({ "error": { "code": "outcome_unknown", "message": msg, "retry": "same_request", "correlation": "local" } }));
            }
            Err(exit(3, (!json_out).then_some(msg)))
        }
        Err(e) => {
            if json_out {
                println!("{}", json!({ "error": { "code": "unavailable", "message": format!("{e:#}"), "retry": "later", "correlation": "local" } }));
            }
            Err(exit(1, (!json_out).then(|| format!("{e:#}"))))
        }
    }
}

/// An answer that isn't a success, as an exit: printed whole with `--json`.
fn refused(a: &Answer, json_out: bool) -> anyhow::Error {
    if json_out {
        println!("{}", a.body);
    }
    exit(exit_code(a.status, a.code()), (!json_out).then(|| a.message()))
}

/// A run's or worker's name in a path: `D-57/r1` as `D-57%2Fr1`.
fn seg(s: &str) -> String {
    crate::enc(s.trim())
}

/// A new 128-bit ID, as 32 hex.
pub fn new_id() -> String {
    crate::control::store::new_id().hex()
}

pub fn run(cmd: RunCmd) -> Result<()> {
    match cmd {
        RunCmd::Start { codex, agy, pi, docket, dir, title, on, auto, pool, requires, priority, repo, head, base, preview, request_id, wait, json: json_out, prompt } => {
            let app = if codex {
                "codex"
            } else if agy {
                "agy"
            } else if pi {
                "pi"
            } else {
                "claude-code"
            };
            let prompt = match prompt.as_deref() {
                Some("-") => crate::text_or_stdin(prompt.clone())?,
                _ => prompt.unwrap_or_default(),
            };
            let workspace = match (&repo, &head) {
                (Some(r), Some(h)) => {
                    let mut w = json!({ "kind": "git", "repo": r.trim(), "head": h.trim(), "mode": "isolated" });
                    if let Some(b) = &base {
                        w["base"] = json!(b.trim());
                    }
                    w
                }
                _ => {
                    let dir = dir.unwrap_or_else(|| ".".into());
                    json!({ "kind": "folder", "path": std::fs::canonicalize(&dir).map(|p| p.to_string_lossy().into_owned()).unwrap_or(dir) })
                }
            };
            let pin = match &on {
                Some(w) => Some(worker_id(w, json_out)?),
                None => None,
            };
            let placement = placement_of(pin.as_deref(), auto, pool.as_deref(), repo.is_some(), &requires);
            let target = match docket {
                Some(d) => json!({ "kind": "docket", "docket": crate::normalize(&d) }),
                None => json!({ "kind": "new_docket" }),
            };
            let mut spec = json!({ "v": 1, "target": target, "role": { "kind": "agent" }, "agent": { "app": app }, "workspace": workspace, "placement": placement });
            if !prompt.trim().is_empty() {
                spec["prompt"] = json!({ "text": prompt });
            }
            if let Some(t) = title {
                spec["title"] = json!(t);
            }
            if let Some(p) = priority {
                spec["priority"] = json!(p);
            }
            if preview {
                return preview_run(&spec, json_out);
            }
            let id = request_id.map(|r| r.trim().to_ascii_lowercase()).unwrap_or_else(new_id);
            let body = json!({ "v": 1, "request_id": id, "spec": spec });
            // Its first 8 characters, whatever was typed.
            let short: String = id.chars().take(8).collect();
            let a = busy_retry(
                || ask("POST", "/api/v1/runs", &[], Some(&body), json_out, &format!("request {short}; wh run ls shows the runs")),
                &id,
                true,
                json_out,
                |ms| std::thread::sleep(Duration::from_millis(ms)),
            )?;
            if !a.ok() {
                return Err(refused(&a, json_out));
            }
            let r = &a.body["run"];
            let alias = r["alias"].as_str().unwrap_or("?").to_string();
            if json_out && !wait {
                println!("{}", a.body);
                return Ok(());
            }
            if !json_out {
                let replayed = if a.body["request"]["replayed"] == true || r["revision"].as_u64() > Some(1) { ", replayed" } else { "" };
                let why = r["queue"]["text"].as_str().map(|t| format!(": {t}")).unwrap_or_default();
                println!("{alias} {} (request {short}{replayed}){why}", r["status"].as_str().unwrap_or("?"));
            }
            if wait {
                return follow(r["run"].as_str().unwrap_or(&alias), json_out, true);
            }
            Ok(())
        }
        RunCmd::Ls { docket, project, worker, status, all, json: json_out } => ls(&Listing { docket, project, worker, queued: status.is_some(), all }, json_out),
        RunCmd::Why { run, json: json_out } => {
            let a = ask("GET", &format!("/api/v1/runs/{}/placement", seg(&run)), &[], None, json_out, "")?;
            if !a.ok() {
                return Err(refused(&a, json_out));
            }
            if json_out {
                println!("{}", a.body);
            } else {
                print!("{}", why_text(&a.body));
            }
            Ok(())
        }
        RunCmd::Show { run, json: json_out } => {
            let a = ask("GET", &format!("/api/v1/runs/{}", seg(&run)), &[], None, json_out, "")?;
            if !a.ok() {
                return Err(refused(&a, json_out));
            }
            if json_out {
                println!("{}", a.body);
            } else {
                print!("{}", show_text(&a.body));
            }
            Ok(())
        }
        RunCmd::Follow { run, json: json_out } => follow(&run, json_out, false),
        RunCmd::Cancel { run, reason, keep_pane, json: json_out } => {
            command(&run, json!({ "action": "cancel", "reason": reason, "keep_pane": keep_pane }), "Cancel it now?", json_out)
        }
        RunCmd::Retry { run, supersede, json: json_out } => command(&run, json!({ "action": "retry", "supersede": supersede }), "Retry it now?", json_out),
        RunCmd::Resolve { run, as_, reason, json: json_out } => command(&run, json!({ "action": "resolve", "as": as_, "reason": reason }), "Resolve it now?", json_out),
        RunCmd::MarkLost { run, reason, json: json_out } => command(&run, json!({ "action": "mark_lost", "reason": reason }), "Mark it lost now?", json_out),
        RunCmd::Wake { run, json: json_out } => command(&run, json!({ "action": "wake" }), "Wake it now?", json_out),
    }
}

/// How long `wh run start` and `wh start` keep sending a request that
/// was answered 429.
pub const BUSY_FOR: Duration = Duration::from_secs(30);

/// How long a 429 asks to wait: `retry_after_ms` in the owner API's
/// error, or in the legacy route's body.
fn retry_ms(body: &Value) -> Option<u64> {
    body["error"]["retry_after_ms"].as_u64().or_else(|| body["retry_after_ms"].as_u64())
}

/// On a 429, wait what it asks and send the same request again (the
/// same request ID), for up to [`BUSY_FOR`] in all, saying `Wheelhouse is
/// busy: trying again in 6 s`. Still busy: exit 2 with the request ID.
/// `has_request_id` is true for `wh run start` (which accepts `--request-id`)
/// and false for `wh start` (which does not). Any other answer is the
/// caller's. `wait` sleeps (a test's doesn't).
fn busy_retry(mut send: impl FnMut() -> Result<Answer>, request: &str, has_request_id: bool, json_out: bool, mut wait: impl FnMut(u64)) -> Result<Answer> {
    let mut waited = 0u64;
    loop {
        let a = send()?;
        if a.status != 429 {
            return Ok(a);
        }
        let ms = retry_ms(&a.body).unwrap_or(1000).max(1);
        if Duration::from_millis(waited + ms) > BUSY_FOR {
            if json_out {
                println!("{}", a.body);
            }
            let short: String = request.chars().take(8).collect();
            let next = if has_request_id { format!("Try again later with --request-id {request}") } else { "Run the same wh start command again later.".into() };
            return Err(exit(2, (!json_out).then(|| format!("{}\nWheelhouse was busy for {} s: request {short} wasn't taken. {next}", a.message(), BUSY_FOR.as_secs()))));
        }
        if !json_out {
            eprintln!("Wheelhouse is busy: trying again in {} s", ms.div_ceil(1000));
        }
        wait(ms);
        waited += ms;
    }
}

/// A worker's ID, from its label or ID.
fn worker_id(w: &str, json_out: bool) -> Result<String> {
    let a = ask("GET", &format!("/api/v1/workers/{}", seg(w)), &[], None, json_out, "")?;
    if !a.ok() {
        return Err(refused(&a, json_out));
    }
    Ok(a.body["worker"].as_str().unwrap_or_default().to_string())
}

/// What `wh run ls` asks for.
pub struct Listing {
    pub docket: Option<String>,
    pub project: Option<String>,
    pub worker: Option<String>,
    pub queued: bool,
    pub all: bool,
}

/// A project as `--project` takes it: a key as it is (`repo:…`,
/// `folder:…`), a folder that's here as its path, else `owner/name`.
pub fn project_arg(p: &str) -> String {
    let p = p.trim();
    if p.starts_with("repo:") || p.starts_with("folder:") {
        return p.to_string();
    }
    let path = crate::paths::expand(p);
    if p.starts_with(['/', '~', '.']) || path.is_dir() {
        return format!("folder:{}", std::fs::canonicalize(&path).unwrap_or(path).to_string_lossy());
    }
    format!("repo:{p}")
}

fn ls(l: &Listing, json_out: bool) -> Result<()> {
    let status = if l.queued {
        "queued"
    } else if l.all {
        "all"
    } else {
        "live"
    };
    let mut q = format!("status={status}&limit=200");
    if let Some(d) = &l.docket {
        q.push_str(&format!("&docket={}", seg(&crate::normalize(d))));
    }
    if let Some(p) = &l.project {
        q.push_str(&format!("&project={}", seg(&project_arg(p))));
    }
    if let Some(w) = &l.worker {
        q.push_str(&format!("&worker={}", seg(w)));
    }
    let mut runs: Vec<Value> = Vec::new();
    let mut elsewhere: Vec<Value> = Vec::new();
    let mut after: Option<String> = None;
    // Every page, to a few thousand runs.
    for _ in 0..20 {
        let path = match &after {
            Some(a) => format!("/api/v1/runs?{q}&after={a}"),
            None => format!("/api/v1/runs?{q}"),
        };
        let a = ask("GET", &path, &[], None, json_out, "")?;
        if !a.ok() {
            return Err(refused(&a, json_out));
        }
        runs.extend(a.body["runs"].as_array().cloned().unwrap_or_default());
        elsewhere.extend(a.body["elsewhere"].as_array().cloned().unwrap_or_default());
        match a.body["next"].as_str() {
            Some(n) => after = Some(n.to_string()),
            None => break,
        }
    }
    if json_out {
        let mut v = json!({ "runs": runs, "next": Value::Null });
        if !elsewhere.is_empty() {
            v["elsewhere"] = json!(elsewhere);
        }
        println!("{v}");
        return Ok(());
    }
    if runs.is_empty() && elsewhere.is_empty() {
        println!(
            "{}",
            if l.queued {
                "No runs waiting."
            } else if l.all {
                "No runs yet."
            } else {
                "No live runs. wh run ls --all shows every one."
            }
        );
    }
    for r in &runs {
        println!("{}", ls_line(r));
    }
    if !elsewhere.is_empty() {
        println!("Placed on this Mac by another control plane (query that control plane with WH_CONTROL=<url> wh run show RUN):");
        for e in &elsewhere {
            println!("{}", elsewhere_line(e));
        }
    }
    Ok(())
}

/// A run another control plane placed on this Mac, as its worker's journal
/// has it: run and attempt, state, whose, pane, since.
pub fn elsewhere_line(e: &Value) -> String {
    let run = e["run"].as_str().unwrap_or("?");
    let id = format!("{}.{}", run.get(..8).unwrap_or(run), e["attempt"].as_u64().unwrap_or(1));
    let when = e["since"].as_str().and_then(|t| t.get(..16)).map(|t| t.replace('T', " ")).unwrap_or_default();
    let pane = e["pane"].as_str().map(|p| format!(" · pane {p}")).unwrap_or_default();
    format!("  {id:<10} {:<9} on {}{pane} · since {when}", e["state"].as_str().unwrap_or("?"), e["name"].as_str().unwrap_or("?"))
}

/// One run in `wh run ls`: alias, status, role, worker, last change.
pub fn ls_line(r: &Value) -> String {
    let current = current_attempt(r);
    let worker = current.and_then(|a| a["worker_label"].as_str()).filter(|w| !w.is_empty()).unwrap_or("-");
    let status = match (r["status"].as_str(), r["outcome"].as_str()) {
        (Some("ended"), Some(o)) => format!("ended: {}", o.replace('_', " ")),
        (Some(s), _) => s.to_string(),
        _ => "?".into(),
    };
    let at = r["updated_at"].as_str().unwrap_or_default();
    let when = at.get(..16).map(|t| t.replace('T', " ")).unwrap_or_default();
    let line = format!("{:<10} {:<18} {:<8} {:<8} {}", r["alias"].as_str().unwrap_or("?"), status, r["role"]["kind"].as_str().unwrap_or("?"), worker, when);
    // A queued run's WHY: its queue code's words.
    match r["queue"]["text"].as_str().filter(|_| r["status"] == "queued") {
        Some(why) => format!("{line:<64} {why}"),
        None => line,
    }
}

fn current_attempt(r: &Value) -> Option<&Value> {
    let n = r["current"].as_u64()?;
    r["attempts"].as_array()?.iter().find(|a| a["attempt"]["n"].as_u64() == Some(n))
}

/// `wh run show`'s text: the run, then each attempt, then what it permits.
pub fn show_text(r: &Value) -> String {
    let mut out = String::new();
    let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let words = |v: &Value| s(v).replace('_', " ");
    let status = match r["outcome"].as_str() {
        Some(o) => format!("ended: {}", o.replace('_', " ")),
        None => words(&r["status"]),
    };
    let id = s(&r["run"]);
    out.push_str(&format!("{}  {status}  (run {}, revision {})\n", s(&r["alias"]), id.get(..8).unwrap_or(&id), r["revision"]));
    let role = match r["role"]["instance"].as_str() {
        Some(i) => format!("{} {i}", words(&r["role"]["kind"])),
        None => words(&r["role"]["kind"]),
    };
    out.push_str(&format!("    {role} on {}, requested {}\n", s(&r["docket"]), s(&r["created_at"]).replace('T', " ")));
    if r["desired"] == "cancel" && r["status"] != "ended" {
        out.push_str("    canceling\n");
    }
    if r["status"] == "ended" && r["attempts"].as_array().and_then(|as_| as_.last()).and_then(|a| a["end"]["reason"].as_str()) == Some("sandbox_start_timeout") {
        out.push_str("    reason: sandbox never started (start allowance expired)\n");
    }
    if let Some(at) = r["finish_requested_at"].as_str()
        && r["status"] != "ended"
    {
        out.push_str(&format!("    finish requested {}\n", at.replace('T', " ")));
    }
    // The placement's one line and its stage (the run's `placement`);
    // a run that has none says what its queue says.
    match (r["placement"]["text"].as_str(), r["queue"]["text"].as_str()) {
        (Some(t), _) => out.push_str(&format!("    {t} ({})\n", r["placement"]["stage"].as_str().unwrap_or("?").replace('_', " "))),
        (None, Some(t)) => out.push_str(&format!("    waiting: {t}\n")),
        (None, None) => {}
    }
    for a in r["attempts"].as_array().into_iter().flatten() {
        let mut line = format!("  {}  {}", s(&a["alias"]), words(&a["phase"]));
        if let Some(w) = a["worker_label"].as_str().filter(|w| !w.is_empty()) {
            line.push_str(&format!(" on {w}"));
        }
        if let Some(b) = a["binding"].as_object() {
            line.push_str(&format!(" · pane {}", b.get("block").and_then(Value::as_str).unwrap_or("?")));
        }
        out.push_str(&line);
        out.push('\n');
        if let Some(why) = a["reason"].as_str() {
            let was = a["prior_phase"].as_str().map(|p| format!(" (was {})", p.replace('_', " "))).unwrap_or_default();
            out.push_str(&format!("      why: {}{was}\n", why.replace('_', " ")));
        }
        if a["observation"]["quality"] != "current" && a["phase"] != "ended" {
            let o = &a["observation"];
            let why = o["reason"].as_str().map(|r| format!(": {}", r.replace('_', " "))).unwrap_or_default();
            out.push_str(&format!("      seen: {}{why}\n", words(&o["quality"])));
        }
        if let Some(e) = a["end"].as_object() {
            let exit = e.get("exit").and_then(Value::as_i64).map(|x| format!(", exit {x}")).unwrap_or_default();
            let reason = match e.get("reason").and_then(Value::as_str).unwrap_or("?") {
                "sandbox_start_timeout" => "sandbox never started (start allowance expired)".to_string(),
                other => other.replace('_', " "),
            };
            out.push_str(&format!(
                "      ended {}: {reason}{exit}, {}\n",
                e.get("outcome").and_then(Value::as_str).unwrap_or("?").replace('_', " "),
                e.get("at").and_then(Value::as_str).unwrap_or("").replace('T', " ")
            ));
        }
    }
    if let Some(results) = r["results"].as_array().filter(|rs| !rs.is_empty()) {
        for res in results {
            let n = res["attempt"]["n"].as_u64().unwrap_or(0);
            let name = res["name"].as_str().unwrap_or("?");
            let version = res["version"].as_u64().unwrap_or(1);
            let marker = res["marker"].as_str().unwrap_or("?");
            let files = res["files"].as_array().map_or(0, Vec::len);
            let at = res["at"].as_str().unwrap_or("").replace('T', " ");
            out.push_str(&format!("  result {name} v{version} (attempt {n}, marker {marker} · {files} file{} · {at})\n", if files == 1 { "" } else { "s" }));
        }
    }
    let can: Vec<String> = r["permitted"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|p| p.replace('_', "-")).collect();
    if !can.is_empty() {
        out.push_str(&format!("  can: {}\n", can.join(", ")));
    }
    out
}

/// A command on a run: its revision read first, then the command
/// with a new ID. On `stale_revision`, the run as it is now, and (at a
/// terminal) the question again.
fn command(run: &str, mut body: Value, again: &str, json_out: bool) -> Result<()> {
    let path = format!("/api/v1/runs/{}", seg(run));
    let mut read = ask("GET", &path, &[], None, json_out, "")?;
    loop {
        if !read.ok() {
            return Err(refused(&read, json_out));
        }
        body["command_id"] = json!(new_id());
        body["expected_revision"] = read.body["revision"].clone();
        let id = read.body["run"].as_str().unwrap_or(run).to_string();
        let alias = read.body["alias"].as_str().unwrap_or(run).to_string();
        let a = ask("POST", &format!("/api/v1/runs/{id}/commands"), &[], Some(&body), json_out, &format!("wh run show {alias}"))?;
        if a.ok() {
            if json_out {
                println!("{}", a.body);
            } else {
                let r = &a.body["run"];
                let status = match (r["status"].as_str(), r["outcome"].as_str()) {
                    (Some("ended"), Some(o)) => format!("ended: {}", o.replace('_', " ")),
                    (Some(s), _) => s.to_string(),
                    _ => "?".into(),
                };
                if body["action"] == "wake" && matches!(status.as_str(), "running" | "waiting") {
                    println!("{alias} already active ({status})");
                } else {
                    println!("{alias} {status}");
                }
            }
            return Ok(());
        }
        if a.code() != "stale_revision" {
            return Err(refused(&a, json_out));
        }
        read = ask("GET", &path, &[], None, json_out, "")?;
        let tty = std::io::IsTerminal::is_terminal(&std::io::stdin()) && !json_out;
        if !tty || !read.ok() {
            if !json_out && read.ok() {
                eprint!("{}", show_text(&read.body));
            }
            return Err(refused(&a, json_out));
        }
        eprintln!("{}", a.message());
        eprint!("{}", show_text(&read.body));
        eprint!("{again} [y/N] ");
        let mut yes = String::new();
        std::io::stdin().read_line(&mut yes)?;
        if !matches!(yes.trim(), "y" | "Y" | "yes") {
            return Err(exit(1, Some("left as it is".into())));
        }
    }
}

/// `wh run start`'s placement (a `RawPlacement`): a pin (`--on`), a
/// pool, `auto`; else `auto` for a Git workspace and this device for a
/// folder (the default). `--requires` goes with any of them.
pub fn placement_of(pin: Option<&str>, auto: bool, pool: Option<&str>, git: bool, requires: &[String]) -> Value {
    let mut p = match (pin, pool) {
        (Some(w), _) => json!({ "mode": "pin", "worker": w }),
        (None, Some(pool)) => json!({ "mode": "pool", "pool": pool.trim() }),
        (None, None) if auto || git => json!({ "mode": "auto" }),
        (None, None) => json!({ "mode": "this_device" }),
    };
    let requires: Vec<&str> = requires.iter().map(|r| r.trim()).filter(|r| !r.is_empty()).collect();
    if !requires.is_empty() {
        p["requires"] = json!(requires);
    }
    p
}

/// `wh run start --preview`: where the run would start, or why it
/// would wait, from `POST /api/v1/placement/preview`; nothing is accepted.
fn preview_run(spec: &Value, json_out: bool) -> Result<()> {
    let a = ask("POST", "/api/v1/placement/preview", &[], Some(&json!({ "spec": spec })), json_out, "")?;
    if !a.ok() {
        return Err(refused(&a, json_out));
    }
    if json_out {
        println!("{}", a.body);
    } else {
        print!("{}", why_text(&a.body));
    }
    Ok(())
}

/// An `Explanation` as `wh run why` and `--preview` print it: its
/// one line and stage, each candidate (eligible or its reasons, slots,
/// score, chosen), the accounts' permits, and its place in the queue.
pub fn why_text(e: &Value) -> String {
    let words = |v: &Value| v.as_str().unwrap_or_default().replace('_', " ");
    let mut out = format!("{} ({})\n", e["text"].as_str().unwrap_or("?"), words(&e["stage"]));
    for c in e["candidates"].as_array().into_iter().flatten() {
        let mark = if c["chosen"] == true { "→" } else { " " };
        let slots = match c["slots"].as_array() {
            Some(s) if s.len() == 2 => format!("{} of {} slots used", s[0], s[1]),
            _ => "no slot limit".into(),
        };
        let fit = if c["eligible"] == true {
            format!("eligible · {slots} · score {}", c["score"])
        } else {
            let why: Vec<String> = c["reasons"].as_array().into_iter().flatten().map(words).collect();
            format!("not eligible: {}", if why.is_empty() { "?".into() } else { why.join(", ") })
        };
        out.push_str(&format!("  {mark} {:<12} {:<6} {fit}\n", c["label"].as_str().unwrap_or("?"), c["kind"].as_str().unwrap_or("?")));
    }
    for p in e["permits"].as_array().into_iter().flatten() {
        out.push_str(&format!("  account {}: {} of {} in use\n", p["account"].as_str().unwrap_or("?"), p["charged"], p["max"]));
    }
    if let Some(q) = e["queue"].as_object() {
        let waited = q.get("waited_ms").and_then(Value::as_u64).unwrap_or(0) / 1000;
        let ahead = q.get("ahead_in_flow").and_then(Value::as_u64).unwrap_or(0);
        let (asked, now) = (q.get("priority").and_then(Value::as_str).unwrap_or("?"), q.get("effective").and_then(Value::as_str).unwrap_or("?"));
        let aged = if asked == now { String::new() } else { format!(", aged to {now}") };
        out.push_str(&format!("  queued {waited} s as {asked}{aged} · {ahead} ahead of it in its flow\n"));
    }
    out
}

/// Where a run is, as `follow` compares it: its status, its current
/// attempt's phase, its outcome.
fn follow_state(r: &Value) -> String {
    let phase = current_attempt(r).and_then(|x| x["phase"].as_str()).unwrap_or("");
    format!("{} {phase} {}", r["status"].as_str().unwrap_or(""), r["outcome"].as_str().unwrap_or(""))
}

/// What `follow` does with a run as it is now: go on, or end with an exit
/// (none: done).
fn follow_end(r: &Value, until_bound: bool, json_out: bool, run: &str) -> Option<Result<()>> {
    let status = r["status"].as_str().unwrap_or("");
    if status == "ended" {
        return Some(match r["outcome"].as_str() {
            Some("exited" | "completed") => Ok(()),
            _ => Err(exit(4, None)),
        });
    }
    if until_bound && matches!(status, "running" | "waiting" | "suspended" | "waking" | "finishing") {
        return Some(Ok(()));
    }
    if until_bound && status == "uncertain" {
        let alias = r["alias"].as_str().unwrap_or(run);
        return Some(Err(exit(3, (!json_out).then(|| format!("{alias}'s start is uncertain: wh run show {alias} says what Wheelhouse finds")))));
    }
    None
}

/// A cursor into the change feed for one docket's runs: a fresh
/// snapshot's, from its first page.
fn feed_cursor(docket: &str, json_out: bool) -> Result<Option<String>> {
    let a = ask("GET", &format!("/api/v1/snapshot?kinds=run&docket={}&limit=1", seg(docket)), &[], None, json_out, "")?;
    Ok(a.ok().then(|| a.body["cursor"].as_str().map(str::to_string)).flatten())
}

/// Follow a run: a line for each change, until it ends; with
/// `until_bound`, until its agent runs (`--wait`). It reads the change
/// feed: a cursor from a fresh snapshot of its docket's runs, the
/// run read once, then long polls of `kinds=run&docket=…`; a cursor that
/// expired (410) takes a fresh snapshot. A hub without the feed is read
/// every half second, as before.
fn follow(run: &str, json_out: bool, until_bound: bool) -> Result<()> {
    let path = format!("/api/v1/runs/{}", seg(run));
    let first = ask("GET", &path, &[], None, json_out, "")?;
    if !first.ok() {
        return Err(refused(&first, json_out));
    }
    let id = first.body["run"].as_str().unwrap_or(run).to_string();
    let docket = first.body["docket"].as_str().unwrap_or_default().to_string();
    let mut last = String::new();
    let mut cursor: Option<String> = None;
    loop {
        // (Re)start: a cursor, then the run as it is at or after it.
        if cursor.is_none() {
            cursor = feed_cursor(&docket, json_out)?;
            let a = ask("GET", &path, &[], None, json_out, "")?;
            if !a.ok() {
                return Err(refused(&a, json_out));
            }
            if let Some(end) = follow_shown(&a.body, &mut last, until_bound, json_out, run) {
                return end;
            }
            if cursor.is_none() {
                // No feed here: read it again in a moment.
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
        }
        let c = cursor.clone().unwrap_or_default();
        let a = ask("GET", &format!("/api/v1/changes?cursor={}&kinds=run&docket={}&wait_ms=25000", seg(&c), seg(&docket)), &[], None, json_out, "")?;
        if a.status == 410 || !a.ok() {
            // Expired (or the hub restarted on a copy): a fresh snapshot.
            if !a.ok() && a.status != 410 {
                std::thread::sleep(Duration::from_millis(500));
            }
            cursor = None;
            continue;
        }
        for ch in a.body["changes"].as_array().into_iter().flatten() {
            let Some(obj) = ch["object"].as_object() else { continue };
            if obj.get("run").and_then(Value::as_str) != Some(id.as_str()) {
                continue;
            }
            if let Some(end) = follow_shown(&ch["object"], &mut last, until_bound, json_out, run) {
                return end;
            }
        }
        cursor = a.body["next"].as_str().map(str::to_string).or(Some(c));
    }
}

/// One reading of the run in `follow`: printed when it moved, then
/// whether that's the end.
fn follow_shown(r: &Value, last: &mut String, until_bound: bool, json_out: bool, run: &str) -> Option<Result<()>> {
    let now = follow_state(r);
    if now != *last {
        if json_out {
            println!("{r}");
        } else {
            println!("{}", ls_line(r));
        }
        *last = now;
    }
    follow_end(r, until_bound, json_out, run)
}

pub fn workers(cmd: WorkersCmd) -> Result<()> {
    if !matches!(cmd, WorkersCmd::Ls { .. } | WorkersCmd::Show { .. }) {
        return workers_m2(cmd);
    }
    match cmd {
        WorkersCmd::Ls { json: json_out } => {
            let a = ask("GET", "/api/v1/workers", &[], None, json_out, "")?;
            if !a.ok() {
                return Err(refused(&a, json_out));
            }
            if json_out {
                println!("{}", a.body);
                return Ok(());
            }
            let ws = a.body["workers"].as_array().cloned().unwrap_or_default();
            if ws.is_empty() {
                println!("No workers yet: this hub's own starts when it does.");
                return Ok(());
            }
            let control_commit = control_commit_from_workers(&a.body);
            println!("{}", worker_header());
            for w in &ws {
                println!("{}", worker_line_with_control(w, control_commit));
            }
            Ok(())
        }
        WorkersCmd::Show { worker, json: json_out } => {
            let a = ask("GET", &format!("/api/v1/workers/{}", seg(&worker)), &[], None, json_out, "")?;
            if !a.ok() {
                return Err(refused(&a, json_out));
            }
            if json_out {
                println!("{}", a.body);
                return Ok(());
            }
            let control_commit = fetch_control_commit();
            print!("{}", worker_text_with_control(&a.body, control_commit.as_deref()));
            Ok(())
        }
        _ => unreachable!("handled by workers_m2"),
    }
}

/// `wh workers invite|drain|undrain|revoke` (M2).
fn workers_m2(cmd: WorkersCmd) -> Result<()> {
    match cmd {
        WorkersCmd::Invite { name, projects, roles, slots, pools, labels, rotate, provider, ttl, json: json_out } => {
            let ttl_s = duration_s(&ttl).ok_or_else(|| exit(2, Some(format!("{ttl} isn't a duration: say 15m, 90s or 1h"))))?;
            let mut grant = json!({});
            if !projects.is_empty() {
                grant["projects"] = json!(projects);
            }
            if !roles.is_empty() {
                grant["roles"] = json!(roles);
            }
            if let Some(n) = slots {
                grant["max_slots"] = json!(n);
            }
            if !pools.is_empty() {
                grant["pools"] = json!(pools);
            }
            if !labels.is_empty() {
                grant["labels"] = json!(labels);
            }
            let mut body = json!({ "label": name, "kind": if provider { "provider" } else { "host" }, "grant": grant, "ttl_s": ttl_s });
            if rotate {
                body["rotate"] = json!(true);
                // A rotation keeps the worker's grant unless one is given.
                if body["grant"].as_object().is_some_and(|g| g.is_empty()) {
                    body.as_object_mut().map(|b| b.remove("grant"));
                }
            }
            let a = ask("POST", "/api/v1/workers/invites", &[], Some(&body), json_out, "wh workers ls shows the workers")?;
            if !a.ok() {
                return Err(refused(&a, json_out));
            }
            if json_out {
                println!("{}", a.body);
                return Ok(());
            }
            print!("{}", invite_text(&name, &a.body));
            Ok(())
        }
        WorkersCmd::Grant { worker, pools, labels, projects, roles, slots, reason, json: json_out } => {
            let mut grant = json!({});
            for (k, v) in [("pools", pools), ("labels", labels), ("projects", projects), ("roles", roles)] {
                if let Some(v) = v {
                    grant[k] = json!(v.iter().map(|x| x.trim()).filter(|x| !x.is_empty()).collect::<Vec<_>>());
                }
            }
            if let Some(n) = slots {
                grant["max_slots"] = json!(n);
            }
            if grant.as_object().is_some_and(|g| g.is_empty()) {
                return Err(exit(2, Some("Say what to change: --pools, --labels, --projects, --roles or --slots.".into())));
            }
            worker_command_with(&worker, "grant", reason, Some(grant), json_out)
        }
        WorkersCmd::Config {
            worker,
            slots,
            min_disk,
            register_deadline,
            rex,
            keep_awake,
            on_battery,
            report_unmanaged,
            checkouts,
            unset_checkouts,
            allowed_folders,
            path_dirs,
            clear,
            json: json_out,
        } => workers_config(
            &worker, slots, min_disk, register_deadline, rex, keep_awake, on_battery, report_unmanaged, checkouts, unset_checkouts, allowed_folders, path_dirs, clear, json_out,
        ),
        WorkersCmd::Drain { worker, reason, json: json_out } => worker_command(&worker, "drain", reason, json_out),
        WorkersCmd::Undrain { worker, reason, json: json_out } => worker_command(&worker, "undrain", reason, json_out),
        WorkersCmd::Revoke { worker, reason, json: json_out } => worker_command(&worker, "revoke", Some(reason), json_out),
        WorkersCmd::Ls { .. } | WorkersCmd::Show { .. } => unreachable!("handled by workers"),
    }
}

/// What `wh workers invite` prints: the code once, and what to run on the worker.
pub fn invite_text(name: &str, v: &Value) -> String {
    let code = v["code"].as_str().unwrap_or("?");
    let until = v["expires_at"].as_str().map(|t| t.replace('T', " ")).unwrap_or_default();
    let server = v["control"]["endpoint"].as_str().filter(|e| !e.is_empty()).unwrap_or("https://<this Mac>.<tailnet>.ts.net:7500");
    let fp = v["control"]["fingerprint"].as_str().unwrap_or("?");
    if v["rotates"].is_string() {
        return format!(
            "A new key for {name}, good until {until}:\n  {code}\nOn {name}: wh worker rotate\nIt asks for the code (or give --code - and pipe it in), and proves the new key with its old one. Its runs keep going. The control key's fingerprint is {fp}. The code is shown once: Wheelhouse keeps only its hash.\n"
        );
    }
    format!(
        "Invite for {name}, good until {until}:\n  {code}\nOn {name}: wh worker enroll --server {server}\nIt asks for the code (or give --code - and pipe it in): it never goes on the command line. The control key's fingerprint is {fp}. The code is shown once: Wheelhouse keeps only its hash.\n"
    )
}

/// A duration as `15m`, `90s`, `1h` or plain seconds, in seconds.
pub fn duration_s(s: &str) -> Option<u64> {
    let s = s.trim();
    let (n, mul) = match s.chars().last()? {
        's' => (&s[..s.len() - 1], 1),
        'm' => (&s[..s.len() - 1], 60),
        'h' => (&s[..s.len() - 1], 3600),
        _ => (s, 1),
    };
    n.trim().parse::<u64>().ok().and_then(|n| n.checked_mul(mul))
}

/// Drain, undrain or revoke, checked against the enrollment just read.
fn worker_command(worker: &str, action: &str, reason: Option<String>, json_out: bool) -> Result<()> {
    worker_command_with(worker, action, reason, None, json_out)
}

#[allow(clippy::too_many_arguments)]
fn workers_config(
    worker: &str,
    slots: Option<u32>,
    min_disk: Option<u64>,
    register_deadline: Option<u64>,
    rex: Option<String>,
    keep_awake: Option<bool>,
    on_battery: Option<bool>,
    report_unmanaged: Option<bool>,
    checkouts: Vec<String>,
    unset_checkouts: Vec<String>,
    allowed_folders: Vec<String>,
    path_dirs: Vec<String>,
    clear: Vec<String>,
    json_out: bool,
) -> Result<()> {
    let cur = ask("GET", &format!("/api/v1/workers/{}/config", seg(worker)), &[], None, json_out, "")?;
    if !cur.ok() {
        return Err(refused(&cur, json_out));
    }
    let has_edits = slots.is_some()
        || min_disk.is_some()
        || register_deadline.is_some()
        || rex.is_some()
        || keep_awake.is_some()
        || on_battery.is_some()
        || report_unmanaged.is_some()
        || !checkouts.is_empty()
        || !unset_checkouts.is_empty()
        || !allowed_folders.is_empty()
        || !path_dirs.is_empty()
        || !clear.is_empty();
    if !has_edits {
        if json_out {
            println!("{}", cur.body);
        } else {
            print!("{}", worker_config_text(&cur.body));
        }
        return Ok(());
    }
    let id = cur.body["worker"].as_str().unwrap_or(worker).to_string();
    let expected_revision = cur.body["revision"].as_u64().unwrap_or(0);
    let mut patch = serde_json::Map::new();
    for k in &clear {
        let key = match k.trim() {
            "min-disk" | "min_disk" => "min_disk_mb",
            "register-deadline" | "register_deadline" => "register_deadline_s",
            "keep-awake" | "keep_awake" => "power_keep_awake",
            "on-battery" | "on_battery" => "power_on_battery",
            "report-unmanaged" => "report_unmanaged",
            "allowed-folders" => "allowed_folders",
            "path-dirs" => "path_dirs",
            other => other,
        };
        patch.insert(key.to_string(), Value::Null);
    }
    if let Some(v) = slots {
        patch.insert("slots".into(), json!(v));
    }
    if let Some(v) = min_disk {
        patch.insert("min_disk_mb".into(), json!(v));
    }
    if let Some(v) = register_deadline {
        patch.insert("register_deadline_s".into(), json!(v));
    }
    if let Some(v) = rex {
        patch.insert("rex".into(), json!(v));
    }
    if let Some(v) = keep_awake {
        patch.insert("power_keep_awake".into(), json!(v));
    }
    if let Some(v) = on_battery {
        patch.insert("power_on_battery".into(), json!(v));
    }
    if let Some(v) = report_unmanaged {
        patch.insert("report_unmanaged".into(), json!(v));
    }
    if !checkouts.is_empty() || !unset_checkouts.is_empty() {
        let mut map = serde_json::Map::new();
        if !clear.iter().any(|k| k.trim() == "checkouts")
            && let Some(existing) = cur.body["desired"]["checkouts"].as_object()
        {
            for (k, v) in existing {
                map.insert(k.clone(), v.clone());
            }
        }
        for spec in &checkouts {
            let Some((repo, path)) = spec.split_once('=') else {
                return Err(exit(2, Some(format!("--checkout takes owner/name=/path, not {spec:?}"))));
            };
            map.insert(repo.trim().to_ascii_lowercase(), json!(path.trim()));
        }
        for repo in &unset_checkouts {
            map.remove(&repo.trim().to_ascii_lowercase());
        }
        patch.insert("checkouts".into(), if map.is_empty() { Value::Null } else { Value::Object(map) });
    }
    if !allowed_folders.is_empty() {
        patch.insert("allowed_folders".into(), json!(allowed_folders));
    }
    if !path_dirs.is_empty() {
        patch.insert("path_dirs".into(), json!(path_dirs));
    }
    let body = json!({
        "expected_revision": expected_revision,
        "command_id": new_id(),
        "patch": Value::Object(patch),
    });
    let a = ask("PATCH", &format!("/api/v1/workers/{}/config", seg(&id)), &[], Some(&body), json_out, &format!("wh workers config {worker} shows it"))?;
    if !a.ok() {
        return Err(refused(&a, json_out));
    }
    if json_out {
        println!("{}", a.body);
    } else {
        print!("{}", worker_config_text(&a.body));
    }
    Ok(())
}

/// Human-readable output for `wh workers config WORKER`.
pub fn worker_config_text(v: &Value) -> String {
    let label = v["label"].as_str().unwrap_or("?");
    let rev = v["revision"].as_u64().unwrap_or(0);
    let report = &v["report"];
    let sync = if report.is_null() {
        "no report yet".to_string()
    } else {
        let applied = report["applied_revision"].as_u64().unwrap_or(0);
        if applied >= rev { format!("applied rev {applied}") } else { format!("pending sync (applied rev {applied} < rev {rev})") }
    };
    let mut out = format!("{label} · config rev {rev} ({sync})\n");
    if let Some(ver) = report["version"].as_str() {
        let commit_part = match (report["commit"].as_str().and_then(usable_commit), report["branch"].as_str().and_then(usable_commit)) {
            (Some(c), Some(b)) => format!(" ({c} on {b})"),
            (Some(c), None) => format!(" ({c})"),
            (None, _) => String::new(),
        };
        let rex = report["rex_backend"].as_str().unwrap_or("?");
        let reason = report["rex_reason"].as_str().map(|r| format!(" ({r})")).unwrap_or_default();
        out.push_str(&format!("  build: {ver}{commit_part} · rex: {rex}{reason}\n"));
    }
    if let Some(cap) = report["slots_ceiling"].as_u64() {
        out.push_str(&format!("  local slots_ceiling: {cap}\n"));
    }
    let locked: std::collections::BTreeSet<&str> = v["locked_keys"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let desired = &v["desired"];
    let local = &report["local"];
    let effective = &v["effective"];
    let source = |key: &str| -> &'static str {
        if locked.contains(key) {
            "locked"
        } else if !desired[key].is_null() {
            "control plane"
        } else if !local[key].is_null() {
            "worker local"
        } else {
            "default"
        }
    };
    let fmt_val = |key: &str, val: &Value| -> String {
        match (key, val) {
            ("slots", Value::Number(n)) if n.as_u64() == Some(0) => "unlimited".into(),
            (_, Value::Null) => "-".into(),
            (_, Value::Bool(b)) => b.to_string(),
            (_, Value::Number(n)) => n.to_string(),
            (_, Value::String(s)) => s.clone(),
            (_, Value::Array(a)) => {
                if a.is_empty() {
                    "(any)".into()
                } else {
                    a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")
                }
            }
            (_, Value::Object(m)) => {
                if m.is_empty() {
                    "-".into()
                } else {
                    m.iter().map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or("?"))).collect::<Vec<_>>().join(", ")
                }
            }
        }
    };
    for key in crate::execution::worker::WORKER_CONFIG_KEYS {
        let eff = fmt_val(key, &effective[key]);
        let src = source(key);
        let extra = if locked.contains(key) && !desired[key].is_null() { format!(" (control plane asked for {})", fmt_val(key, &desired[key])) } else { String::new() };
        out.push_str(&format!("  {key:<20} {eff:<28} [{src}]{extra}\n"));
    }
    if let Some(tools) = v["capabilities"]["tools"].as_array()
        && !tools.is_empty()
    {
        let names: Vec<&str> = tools.iter().filter_map(Value::as_str).collect();
        out.push_str(&format!("  tools: {}\n", names.join(", ")));
    }
    if let Some(agents) = v["capabilities"]["agents"].as_array()
        && !agents.is_empty()
    {
        let items: Vec<String> = agents
            .iter()
            .filter_map(|a| {
                let app = a["app"].as_str()?;
                let hooks = a["hooks"].as_bool().unwrap_or(true);
                Some(if hooks { app.to_string() } else { format!("{app} (no hooks)") })
            })
            .collect();
        out.push_str(&format!("  agents: {}\n", items.join(", ")));
    }
    out
}

/// A worker command, with a grant's change when it's one.
fn worker_command_with(worker: &str, action: &str, reason: Option<String>, grant: Option<Value>, json_out: bool) -> Result<()> {
    let a = ask("GET", &format!("/api/v1/workers/{}", seg(worker)), &[], None, json_out, "")?;
    if !a.ok() {
        return Err(refused(&a, json_out));
    }
    let id = a.body["worker"].as_str().unwrap_or(worker).to_string();
    let enrollment = a.body["enrollment"].as_u64().unwrap_or(1);
    let mut body = json!({ "command_id": new_id(), "action": action, "expected_enrollment": enrollment, "reason": reason });
    if let Some(g) = grant {
        body["grant"] = g;
    }
    let a = ask("POST", &format!("/api/v1/workers/{}/commands", seg(&id)), &[], Some(&body), json_out, &format!("wh workers show {worker} shows it"))?;
    if !a.ok() {
        return Err(refused(&a, json_out));
    }
    if json_out {
        println!("{}", a.body);
    } else {
        let done = worker_command_done_text(action, &a.body);
        println!("{} {done}.", a.body["label"].as_str().unwrap_or(worker));
    }
    Ok(())
}

/// Summary sentence printed after a worker command succeeds.
pub(crate) fn worker_command_done_text(action: &str, body: &Value) -> String {
    match action {
        "drain" => "is draining: it gets no new runs".to_string(),
        "undrain" => "takes runs again".to_string(),
        "grant" => format!("takes, from now: {}", grant_words(&body["grant"])),
        _ if body["kind"].as_str() == Some("sandbox") => {
            "is revoked: its key stops working, its live runs go uncertain until they're settled, and this sandbox name won't reactivate; the provider must use a new sandbox name"
                .to_string()
        }
        _ => "is revoked: its key stops working, and its live runs go uncertain until they're settled".to_string(),
    }
}

/// `wh auth token create|ls|revoke`: owner client tokens.
pub fn auth(cmd: AuthCmd) -> Result<()> {
    match cmd {
        AuthCmd::Token { cmd } => match cmd {
            AuthTokenCmd::Create { label, save, json: json_out } => {
                let body = json!({ "label": label });
                let a = ask("POST", "/api/v1/auth/tokens", &[], Some(&body), json_out, "wh auth token ls")?;
                if !a.ok() {
                    return Err(refused(&a, json_out));
                }
                let raw = a.body["token"].as_str().unwrap_or_default();
                let saved_path = if save && !raw.is_empty() { Some(crate::control::auth::save_token(raw)?) } else { None };
                if json_out {
                    let mut out = a.body.clone();
                    if let Some(p) = &saved_path {
                        out["saved_to"] = json!(p.to_string_lossy());
                    }
                    println!("{out}");
                } else {
                    let id = a.body["token_id"].as_str().unwrap_or("?");
                    let lbl = a.body["label"].as_str().unwrap_or(&label);
                    println!("Created owner token {lbl} ({}):", &id[..8.min(id.len())]);
                    println!("  {raw}");
                    println!("It won't be shown again: Wheelhouse stores only its SHA-256 hash.");
                    if let Some(p) = saved_path {
                        println!("Saved with mode 0600 to {}", crate::paths::tilde(&p.to_string_lossy()));
                    }
                }
                Ok(())
            }
            AuthTokenCmd::Ls { json: json_out } => {
                let a = ask("GET", "/api/v1/auth/tokens", &[], None, json_out, "")?;
                if !a.ok() {
                    return Err(refused(&a, json_out));
                }
                if json_out {
                    println!("{}", a.body);
                } else {
                    let rows = a.body["tokens"].as_array().cloned().unwrap_or_default();
                    if rows.is_empty() {
                        println!("No owner tokens yet. Mint one with: wh auth token create --label mbp --save");
                    } else {
                        for r in rows {
                            let id = r["token_id"].as_str().unwrap_or("?");
                            let lbl = r["label"].as_str().unwrap_or("?");
                            let state = if r["revoked_at"].is_string() { "revoked" } else { "active" };
                            let used = r["last_used_at"].as_str().map(|s| format!("last used {s}")).unwrap_or_else(|| "never used".into());
                            println!("{}  {lbl:<16}  {state:<7}  {used}", &id[..8.min(id.len())]);
                        }
                    }
                }
                Ok(())
            }
            AuthTokenCmd::Revoke { id, json: json_out } => {
                let path = format!("/api/v1/auth/tokens/{}", crate::enc(&id));
                let a = ask("DELETE", &path, &[], None, json_out, "wh auth token ls")?;
                if !a.ok() {
                    return Err(refused(&a, json_out));
                }
                if json_out {
                    println!("{}", a.body);
                } else {
                    let tid = a.body["token_id"].as_str().unwrap_or(&id);
                    let lbl = a.body["label"].as_str().unwrap_or("?");
                    println!("Revoked owner token {lbl} ({}).", &tid[..8.min(tid.len())]);
                }
                Ok(())
            }
        },
    }
}

/// `wh worker serve|enroll|status|rotate|leave`: this Mac's worker.
pub fn worker(cmd: WorkerCmd) -> Result<()> {
    match cmd {
        WorkerCmd::Serve { sandbox: true, bootstrap } => crate::worker::sandbox::run_cli(bootstrap),
        WorkerCmd::Serve { sandbox: false, .. } => crate::worker::serve::run_cli(),
        WorkerCmd::Enroll { server, code, name, json: json_out } => {
            // The code never goes in argv, where `ps` shows it.
            let code = match code.as_deref() {
                Some("-") => crate::text_or_stdin(Some("-".into()))?.trim().to_string(),
                Some(_) => return Err(exit(2, Some("The code never goes on the command line: leave --code out to be asked for it, or give --code - and pipe it in.".into()))),
                None => rpassword::prompt_password("Invite code (from wh workers invite): ")?.trim().to_string(),
            };
            let body = json!({ "server": server, "code": code, "name": name });
            let a = ask("POST", "/api/v1/worker/enroll", &[], Some(&body), json_out, "wh worker status shows what it's enrolled with")?;
            if !a.ok() {
                return Err(refused(&a, json_out));
            }
            if json_out {
                println!("{}", a.body);
            } else {
                let p = &a.body["pin"];
                println!(
                    "Enrolled with {} as {} (worker {}, enrollment {}). Its key is pinned: wh worker status shows the link.",
                    p["endpoint"].as_str().unwrap_or("?"),
                    p["label"].as_str().unwrap_or("?"),
                    p["worker"].as_str().map(|w| &w[..8.min(w.len())]).unwrap_or("?"),
                    p["enrollment"]
                );
            }
            // Enrolled, but execution.control wasn't saved: say why and fail,
            // so neither you nor a script takes it as done.
            if a.body["control_set"] == json!(false) {
                let why = a.body["control_error"].as_str().unwrap_or("its settings couldn't be saved");
                let url = a.body["pin"]["endpoint"].as_str().unwrap_or("URL");
                return Err(exit(
                    1,
                    Some(format!(
                        "Enrolled, but execution.control wasn't set ({why}), so local Review/Build intake stays enabled and socketless CLI won't default to this control plane. Once that's fixed: wh settings set execution.control {url}"
                    )),
                ));
            }
            Ok(())
        }
        WorkerCmd::Rotate { control, code, json: json_out } => {
            // The code never goes in argv, where `ps` shows it.
            let code = match code.as_deref() {
                Some("-") => crate::text_or_stdin(Some("-".into()))?.trim().to_string(),
                Some(_) => return Err(exit(2, Some("The code never goes on the command line: leave --code out to be asked for it, or give --code - and pipe it in.".into()))),
                None => rpassword::prompt_password("Rotation code (from wh workers invite NAME --rotate): ")?.trim().to_string(),
            };
            let body = json!({ "code": code, "control": control });
            let a = ask("POST", "/api/v1/worker/rotate", &[], Some(&body), json_out, "wh worker status shows the rotation")?;
            if !a.ok() {
                return Err(refused(&a, json_out));
            }
            if json_out {
                println!("{}", a.body);
            } else if a.status == 202 {
                eprintln!(
                    "Sent; no answer yet ({}). The worker sends it again until the control plane answers: wh worker status shows it.",
                    a.body["why"].as_str().unwrap_or("no answer")
                );
            } else {
                let k = a.body["key"].as_str().unwrap_or("?");
                println!("This worker has a new key ({}), proven by its old one: its runs go on under it.", &k[..k.len().min(24)]);
            }
            // Sent and not answered yet: uncertain.
            if a.status == 202 {
                return Err(exit(3, None));
            }
            Ok(())
        }
        WorkerCmd::Status { json: json_out } => {
            let a = ask("GET", "/api/v1/worker/status", &[], None, json_out, "")?;
            if !a.ok() {
                return Err(refused(&a, json_out));
            }
            if json_out {
                println!("{}", a.body);
            } else {
                print!("{}", worker_status_text(&a.body));
            }
            Ok(())
        }
        WorkerCmd::Leave { control, new_key, json: json_out } => {
            let body = json!({ "control": control, "new_key": new_key });
            let a = ask("POST", "/api/v1/worker/leave", &[], Some(&body), json_out, "wh worker status")?;
            if !a.ok() {
                return Err(refused(&a, json_out));
            }
            if json_out {
                println!("{}", a.body);
            } else {
                if let Some(e) = a.body["left"]["endpoint"].as_str() {
                    println!("Left {e}: this worker takes nothing more from it.");
                }
                if let Some(k) = a.body["key"].as_str() {
                    println!("This worker has a new key ({}): enroll it with a new invite, as a machine of its own.", &k[..k.len().min(24)]);
                }
            }
            Ok(())
        }
    }
}

/// Human-readable signing key algorithm label (`ML-DSA-65` vs `Ed25519 (legacy)`).
fn key_alg_label(alg_or_keyid: &str) -> Option<&'static str> {
    if alg_or_keyid == "mldsa65" || alg_or_keyid.starts_with("mldsa65:") {
        Some("ML-DSA-65")
    } else if alg_or_keyid == "ed25519" || alg_or_keyid.starts_with("ed25519:") {
        Some("Ed25519 (legacy)")
    } else {
        None
    }
}

/// What `wh worker status` prints: the worker, its build, its Rex backend and
/// why, each link, a rotation under way, what it holds, its worktrees.
pub fn worker_status_text(v: &Value) -> String {
    let short = |v: &Value| v.as_str().map(|w| w[..8.min(w.len())].to_string()).unwrap_or_else(|| "?".into());
    let key_alg = v["key_algorithm"].as_str().or_else(|| v["key"].as_str()).and_then(key_alg_label);
    let mut out = match key_alg {
        Some(alg) => format!("Worker {} · {} live · key {alg}\n", short(&v["worker"]), v["live"].as_u64().unwrap_or(0)),
        None => format!("Worker {} · {} live\n", short(&v["worker"]), v["live"].as_u64().unwrap_or(0)),
    };
    let ver = v["version"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let commit = v["commit"].as_str().and_then(usable_commit);
    let branch = v["branch"].as_str().and_then(usable_commit);
    let build_line = match (ver, commit, branch) {
        (Some(v), Some(c), Some(b)) => Some(format!("{v} ({c}) · {b}")),
        (Some(v), Some(c), None) => Some(format!("{v} ({c})")),
        (Some(v), None, _) => Some(v.to_string()),
        (None, Some(c), Some(b)) => Some(format!("{c} · {b}")),
        (None, Some(c), None) => Some(c.to_string()),
        (None, None, _) => None,
    };
    if let Some(b) = build_line {
        out.push_str(&format!("  Build: {b}\n"));
    }
    if let Some(why) = v["backend"].as_str() {
        out.push_str(&format!("  Rex: {why}"));
        if let Some(i) = v["rex"]["instance"].as_str().filter(|i| !i.is_empty()) {
            out.push_str(&format!(" · host {}", &i[..i.len().min(12)]));
        }
        out.push('\n');
    }
    if v["journal"]["ok"] == false {
        out.push_str(&format!("  journal: {}\n", v["journal"]["fault"].as_str().unwrap_or("it doesn't read")));
    }
    let links = v["links"].as_array().cloned().unwrap_or_default();
    let controls = v["controls"].as_array().cloned().unwrap_or_default();
    if links.is_empty() && controls.is_empty() {
        out.push_str("  Not enrolled with another control plane (wh worker enroll).\n");
    }
    for c in controls {
        let l = &c["link"];
        let state = l["state"].as_str().filter(|s| !s.is_empty()).unwrap_or(if c["stopped"].is_string() { "stopped" } else { "starting" });
        let ago = l["last_exchange_ms"].as_u64().map(|ms| format!(" · last exchange {} s ago", ms / 1000)).unwrap_or_default();
        let ctrl_alg = c["key"].as_str().and_then(key_alg_label).map(|alg| format!(" · control key {alg}")).unwrap_or_default();
        out.push_str(&format!("  {} as {} · {state}{ago} · enrollment {}{ctrl_alg}\n", c["endpoint"].as_str().unwrap_or("?"), c["label"].as_str().unwrap_or("?"), c["enrollment"]));
        if l["draining"] == true {
            out.push_str("    drained: it sends no new runs\n");
        }
        if let Some(e) = l["error"].as_str().or(c["stopped"].as_str()) {
            out.push_str(&format!("    {e}\n"));
        }
        let o = &c["outbox"];
        if o["full"] == true {
            out.push_str(&format!("    outbox full ({} events unsent): new runs are declined until it drains\n", o["unacked"]));
        } else if o["unacked"].as_u64().unwrap_or(0) > 0 {
            out.push_str(&format!("    {} events to send\n", o["unacked"]));
        }
    }
    if let Some(p) = v["rotation"]["pending"].as_str() {
        out.push_str(&format!("  A new key is waiting for {p} to answer: it's sent again until it does\n"));
    }
    if let Some(why) = v["rotation"]["stopped"].as_str() {
        out.push_str(&format!("  The rotation stopped: {why}\n"));
    }
    let n = v["partition"].as_u64().unwrap_or(0);
    if n > 0 {
        out.push_str(&format!("  {n} pane{} held for other control planes\n", if n == 1 { "" } else { "s" }));
    }
    for w in v["workspaces"].as_array().into_iter().flatten() {
        let mb = w["bytes"].as_u64().unwrap_or(0) / 1_000_000;
        out.push_str(&format!("  worktree {} · {} · {mb} MB\n", w["path"].as_str().unwrap_or("?"), w["state"].as_str().unwrap_or("?").replace('_', " ")));
    }
    out
}

/// `wh workers ls`'s header, over [`worker_line`]'s columns.
pub fn worker_header() -> String {
    format!("{:<10} {:<9} {:<11} {:<14} {:<12} {:<7} {:<8} LIVE", "WORKER", "KIND", "STATE", "SEEN", "POOLS", "SLOTS", "BACKEND")
}

/// How a worker was last seen (its observation): `current`, `stale 40s`,
/// `unreachable 5m`.
pub fn seen_words(w: &Value) -> String {
    let o = &w["observation"];
    let ago = |ms: u64| match ms / 1000 {
        s if s < 90 => format!("{s}s"),
        s if s < 90 * 60 => format!("{}m", s / 60),
        s => format!("{}h", s / 3600),
    };
    match o["quality"].as_str().unwrap_or("?") {
        "stale" => format!("stale {}", ago(o["age_ms"].as_u64().unwrap_or(0))),
        "unreachable" => {
            let since = o["since"].as_str().and_then(crate::time::parse).map(|t| (time::OffsetDateTime::now_utc() - t).whole_milliseconds().max(0) as u64);
            match since {
                Some(ms) => format!("unreachable {}", ago(ms)),
                None => "unreachable".into(),
            }
        }
        q => q.to_string(),
    }
}

fn usable_commit(s: &str) -> Option<&str> {
    let t = s.trim();
    (!t.is_empty() && !t.eq_ignore_ascii_case("unknown")).then_some(t)
}

fn short_commit(s: &str) -> &str {
    let t = s.trim();
    t.get(..7).unwrap_or(t)
}

/// Control-plane commit from `GET /api/v1/workers` (`control_commit`, or the
/// embedded worker's `config_report.commit`).
pub fn control_commit_from_workers(body: &Value) -> Option<&str> {
    body["control_commit"]
        .as_str()
        .and_then(usable_commit)
        .or_else(|| body["workers"].as_array()?.iter().find(|w| w["kind"].as_str() == Some("embedded")).and_then(|w| w["config_report"]["commit"].as_str()).and_then(usable_commit))
}

/// Best-effort read of the control plane's commit from `GET /api/status`
/// for `wh workers show`.
fn fetch_control_commit() -> Option<String> {
    let (status, bytes) = client::call_with("GET", "/api/status", &[], None, Duration::from_secs(5)).ok()?;
    if status != 200 {
        return None;
    }
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    v["commit"].as_str().and_then(usable_commit).map(str::to_string)
}

/// One worker in `wh workers ls`: label, kind, state, seen, pools,
/// slots used of total, Rex backend, live attempts.
#[cfg(test)]
pub fn worker_line(w: &Value) -> String {
    worker_line_with_control(w, None)
}

/// Like [`worker_line`], appending a compact skew marker when a non-embedded
/// worker's build commit differs from `control_commit`.
pub fn worker_line_with_control(w: &Value, control_commit: Option<&str>) -> String {
    let pools: Vec<&str> = w["pools"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let pools = if pools.is_empty() { "-".to_string() } else { pools.join(",") };
    let slots = match w["slots"].as_u64() {
        Some(n) => format!("{}/{n}", w["charged"].as_u64().unwrap_or(0)),
        None => format!("{}/-", w["charged"].as_u64().unwrap_or(0)),
    };
    let mut backends: Vec<&str> = w["runtimes"].as_array().into_iter().flatten().filter_map(|r| r["backend"].as_str()).collect();
    backends.dedup();
    let backend = if backends.is_empty() { "-".to_string() } else { backends.join(",") };
    let n = w["attempts"].as_array().map_or(0, Vec::len);
    let mut line = format!(
        "{:<10} {:<9} {:<11} {:<14} {:<12} {:<7} {:<8} {n}",
        w["label"].as_str().unwrap_or("?"),
        w["kind"].as_str().unwrap_or("?"),
        w["state"].as_str().unwrap_or("?"),
        seen_words(w),
        pools,
        slots,
        backend
    );
    if w["kind"].as_str() != Some("embedded")
        && let Some(cc) = control_commit.and_then(usable_commit)
        && let Some(rep) = w["config_report"].as_object()
    {
        match rep.get("commit").and_then(Value::as_str) {
            Some(wc) if crate::control::health::commits_differ(wc, cc) => {
                line.push_str(&format!("  [outdated: {}]", short_commit(wc)));
            }
            None => {
                line.push_str("  [outdated: legacy]");
            }
            Some(_) => {}
        }
    }
    line
}

/// What a grant allows, in a line: its pools, labels, projects, roles and slots.
pub fn grant_words(g: &Value) -> String {
    let list = |k: &str| -> Vec<String> { g[k].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect() };
    let mut out = Vec::new();
    let roles = list("roles");
    out.push(if roles.is_empty() { "agents".to_string() } else { roles.join(", ") });
    let projects = list("projects");
    out.push(if projects.is_empty() { "folders only".to_string() } else { format!("for {}", projects.join(", ")) });
    let pools = list("pools");
    if !pools.is_empty() {
        out.push(format!("in {}", pools.join(", ")));
    }
    let labels = list("labels");
    if !labels.is_empty() {
        out.push(format!("labeled {}", labels.join(", ")));
    }
    match g["max_slots"].as_u64() {
        Some(n) if n > 0 && n < u64::from(u32::MAX) => out.push(format!("{n} at once")),
        _ => out.push("no slot limit".into()),
    }
    out.join(" · ")
}

/// `wh workers show`'s text: the worker in full, then its live
/// attempts.
#[cfg(test)]
pub fn worker_text(w: &Value) -> String {
    worker_text_with_control(w, None)
}

/// Like [`worker_text`], highlighting build commit skew when `control_commit`
/// is known.
pub fn worker_text_with_control(w: &Value, control_commit: Option<&str>) -> String {
    let mut out = format!("{}\n{}\n", worker_header(), worker_line_with_control(w, control_commit));
    let id = w["worker"].as_str().unwrap_or_default();
    let key_alg = w["key_algorithm"].as_str().and_then(key_alg_label).map(|alg| format!(" · key {alg}")).unwrap_or_default();
    out.push_str(&format!("    {id} · enrollment {} · revision {}{key_alg}\n", w["enrollment"], w["revision"]));
    out.push_str(&format!("    takes {} · trust {}\n", grant_words(&w["grant"]), w["grant"]["trust"].as_str().unwrap_or("?")));
    if let Some(why) = w["quarantine_reason"].as_str() {
        out.push_str(&format!("    quarantined: {why}\n"));
    }
    if let Some(rep) = w["config_report"].as_object() {
        let ver = rep.get("version").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let commit = rep.get("commit").and_then(Value::as_str).and_then(usable_commit);
        let branch = rep.get("branch").and_then(Value::as_str).and_then(usable_commit);
        let build_line = match (ver, commit, branch) {
            (Some(v), Some(c), Some(b)) => Some(format!("{v} ({c} on {b})")),
            (Some(v), Some(c), None) => Some(format!("{v} ({c})")),
            (Some(v), None, _) => Some(format!("{v} (commit not reported)")),
            (None, Some(c), Some(b)) => Some(format!("{c} on {b}")),
            (None, Some(c), None) => Some(c.to_string()),
            (None, None, _) => None,
        };
        if let Some(b) = build_line {
            out.push_str(&format!("    Build: {b}\n"));
        }
        if w["kind"].as_str() != Some("embedded")
            && let Some(cc) = control_commit.and_then(usable_commit)
        {
            let label = w["label"].as_str().unwrap_or("this worker");
            match rep.get("commit").and_then(Value::as_str) {
                Some(wc) if crate::control::health::commits_differ(wc, cc) => {
                    out.push_str(&format!("    WARNING: build commit {} differs from control plane ({cc}); on {label}: git pull && just update\n", wc.trim()));
                }
                None => {
                    out.push_str(&format!("    NOTE: build does not report its commit (control plane is {cc}); on {label}: git pull && just update\n"));
                }
                Some(_) => {}
            }
        }
    }
    if let Some(c) = w["capabilities"].as_object() {
        let os = c
            .get("os")
            .map(|o| o.as_str().map(str::to_string).unwrap_or_else(|| [o["family"].as_str(), o["version"].as_str()].into_iter().flatten().collect::<Vec<_>>().join(" ")));
        let agents: Vec<String> = c.get("agents").and_then(Value::as_array).into_iter().flatten().filter_map(|a| a["app"].as_str().or(a.as_str()).map(str::to_string)).collect();
        out.push_str(&format!("    {} · {}\n", os.unwrap_or_else(|| "?".into()), agents.join(", ")));
    }
    for r in w["runtimes"].as_array().into_iter().flatten() {
        let inst = r["instance"].as_str().unwrap_or("?");
        let cov = r["coverage"]["coverage"].as_str().unwrap_or("?");
        out.push_str(&format!(
            "    Rex {} · {} · coverage {cov}{}\n",
            &inst[..inst.len().min(12)],
            r["backend"].as_str().unwrap_or("?"),
            if r["quarantined"] == true { " · quarantined" } else { "" }
        ));
    }
    if let Some(l) = w["link"].as_object() {
        out.push_str(&format!(
            "    link: connection {} · protocol 1.{} · {} commands pending · {} events held · {} streams stopped\n",
            l.get("connection").cloned().unwrap_or(Value::Null),
            l.get("minor").cloned().unwrap_or(Value::Null),
            l.get("commands_pending").cloned().unwrap_or(json!(0)),
            l.get("events_held").cloned().unwrap_or(json!(0)),
            l.get("streams_stopped").cloned().unwrap_or(json!(0))
        ));
    }
    if let Some(mb) = w["capacity"]["disk_free_mb"].as_u64().filter(|mb| *mb > 0) {
        out.push_str(&format!("    {} GB free\n", mb / 1024));
    }
    if let Some(at) = w["last_seen_at"].as_str() {
        out.push_str(&format!("    last heard {}\n", at.replace('T', " ")));
    }
    for x in w["live"].as_array().into_iter().flatten() {
        let pane = x["binding"]["block"].as_str().map(|b| format!(" · pane {b}")).unwrap_or_default();
        out.push_str(&format!("  {}  {}{pane}\n", x["alias"].as_str().unwrap_or("?"), x["phase"].as_str().unwrap_or("?").replace('_', " ")));
    }
    out
}

/// `wh pools`.
pub fn pools(cmd: PoolsCmd) -> Result<()> {
    let list = |json_out: bool| -> Result<Vec<Value>> {
        let a = ask("GET", "/api/v1/pools", &[], None, json_out, "")?;
        if !a.ok() {
            return Err(refused(&a, json_out));
        }
        Ok(a.body["pools"].as_array().cloned().unwrap_or_default())
    };
    let find = |name: &str, json_out: bool| -> Result<Option<Value>> { Ok(list(json_out)?.into_iter().find(|p| p["name"] == name.trim())) };
    match cmd {
        PoolsCmd::Ls { json: json_out } => {
            let ps = list(json_out)?;
            if json_out {
                println!("{}", json!({ "pools": ps }));
                return Ok(());
            }
            if ps.is_empty() {
                println!("No pools yet: wh pools set NAME makes one, and wh workers grant W --pools NAME puts a worker in it.");
            }
            for p in &ps {
                println!("{}", pool_line(p));
            }
            Ok(())
        }
        PoolsCmd::Show { name, json: json_out } => {
            let Some(p) = find(&name, json_out)? else {
                let e = json!({ "error": { "code": "not_found", "message": format!("There's no pool {name}."), "retry": "never", "correlation": "local" } });
                if json_out {
                    println!("{e}");
                }
                return Err(exit(2, (!json_out).then(|| format!("There's no pool {name}: wh pools ls lists them"))));
            };
            if json_out {
                println!("{p}");
            } else {
                print!("{}", pool_text(&p));
            }
            Ok(())
        }
        PoolsCmd::Set { name, description, projects, roles, json: json_out } => {
            let had = find(&name, json_out)?;
            let mut body = json!({ "command_id": new_id() });
            if let Some(d) = description {
                body["description"] = json!(d);
            }
            if let Some(p) = projects {
                body["projects"] = json!(p.iter().map(|x| x.trim()).filter(|x| !x.is_empty()).collect::<Vec<_>>());
            }
            if let Some(r) = roles {
                body["roles"] = json!(r.iter().map(|x| x.trim()).filter(|x| !x.is_empty()).collect::<Vec<_>>());
            }
            if let Some(p) = &had {
                body["expected_revision"] = p["revision"].clone();
            }
            let a = ask("PUT", &format!("/api/v1/pools/{}", seg(&name)), &[], Some(&body), json_out, &format!("wh pools show {name} shows it"))?;
            if !a.ok() {
                return Err(refused(&a, json_out));
            }
            if json_out {
                println!("{}", a.body);
            } else {
                println!("{} {}.", if had.is_some() { "Changed" } else { "Made" }, pool_line(&a.body).trim_end());
            }
            Ok(())
        }
        PoolsCmd::Rm { name, json: json_out } => {
            let Some(p) = find(&name, json_out)? else {
                if json_out {
                    println!("{}", json!({ "error": { "code": "not_found", "message": format!("There's no pool {name}."), "retry": "never", "correlation": "local" } }));
                }
                return Err(exit(2, (!json_out).then(|| format!("There's no pool {name}"))));
            };
            let body = json!({ "command_id": new_id(), "expected_revision": p["revision"] });
            let a = ask("DELETE", &format!("/api/v1/pools/{}", seg(&name)), &[], Some(&body), json_out, &format!("wh pools show {name}"))?;
            if !a.ok() {
                return Err(refused(&a, json_out));
            }
            if json_out {
                println!("{}", a.body);
            } else {
                println!("Pool {name} is removed.");
            }
            Ok(())
        }
    }
}

/// `wh providers ls|show|grant|drain|undrain|revoke`.
pub fn providers(cmd: ProvidersCmd) -> Result<()> {
    match cmd {
        ProvidersCmd::Ls { json: json_out } => {
            let a = ask("GET", "/api/v1/providers", &[], None, json_out, "")?;
            if !a.ok() {
                return Err(refused(&a, json_out));
            }
            if json_out {
                println!("{}", a.body);
                return Ok(());
            }
            let ps = a.body["providers"].as_array().cloned().unwrap_or_default();
            if ps.is_empty() {
                println!("No providers enrolled (wh workers invite NAME --provider).");
                return Ok(());
            }
            println!("{}", provider_header());
            for p in &ps {
                println!("{}", provider_line(p));
            }
            Ok(())
        }
        ProvidersCmd::Show { provider, json: json_out } => {
            let a = ask("GET", &format!("/api/v1/providers/{}", seg(&provider)), &[], None, json_out, "")?;
            if !a.ok() {
                return Err(refused(&a, json_out));
            }
            if json_out {
                println!("{}", a.body);
            } else {
                print!("{}", provider_text(&a.body));
            }
            Ok(())
        }
        ProvidersCmd::Grant { provider, pools, labels, projects, roles, reason, json: json_out } => {
            let mut grant = json!({});
            for (k, v) in [("pools", pools), ("labels", labels), ("projects", projects), ("roles", roles)] {
                if let Some(v) = v {
                    grant[k] = json!(v.iter().map(|x| x.trim()).filter(|x| !x.is_empty()).collect::<Vec<_>>());
                }
            }
            if grant.as_object().is_some_and(|g| g.is_empty()) {
                return Err(exit(2, Some("Say what to change: --pools, --labels, --projects or --roles.".into())));
            }
            provider_command(&provider, "grant", reason, Some(grant), json_out)
        }
        ProvidersCmd::Drain { provider, reason, json: json_out } => provider_command(&provider, "drain", reason, None, json_out),
        ProvidersCmd::Undrain { provider, reason, json: json_out } => provider_command(&provider, "undrain", reason, None, json_out),
        ProvidersCmd::Revoke { provider, reason, json: json_out } => provider_command(&provider, "revoke", Some(reason), None, json_out),
    }
}

fn provider_command(provider: &str, action: &str, reason: Option<String>, grant: Option<Value>, json_out: bool) -> Result<()> {
    let a = ask("GET", &format!("/api/v1/providers/{}", seg(provider)), &[], None, json_out, "")?;
    if !a.ok() {
        return Err(refused(&a, json_out));
    }
    let id = a.body["provider"].as_str().unwrap_or(provider).to_string();
    let revision = a.body["revision"].as_u64().unwrap_or(1);
    let mut body = json!({ "command_id": new_id(), "action": action, "expected_revision": revision, "reason": reason });
    if let Some(g) = grant {
        body["grant"] = g;
    }
    let a = ask("POST", &format!("/api/v1/providers/{}/commands", seg(&id)), &[], Some(&body), json_out, &format!("wh providers show {provider} shows it"))?;
    if !a.ok() {
        return Err(refused(&a, json_out));
    }
    if json_out {
        println!("{}", a.body);
    } else {
        let done = match action {
            "drain" => "is draining: it gets no new runs".to_string(),
            "undrain" => "takes runs again".to_string(),
            "grant" => format!("takes, from now: {}", grant_words(&a.body["grant"])),
            _ => "is revoked: its credentials and its sandboxes' run tokens stopped".to_string(),
        };
        println!("{} {done}.", a.body["label"].as_str().unwrap_or(provider));
    }
    Ok(())
}

pub fn provider_header() -> String {
    format!("{:<12} {:<8} {:<11} {:<14} POOLS", "PROVIDER", "KIND", "STATE", "SEEN")
}

pub fn provider_line(p: &Value) -> String {
    let pools: Vec<&str> = p["pools"].as_array().into_iter().flatten().filter_map(|x| x["pool"].as_str()).collect();
    let pools = if pools.is_empty() { "-".to_string() } else { pools.join(",") };
    format!("{:<12} {:<8} {:<11} {:<14} {pools}", p["label"].as_str().unwrap_or("?"), p["kind"].as_str().unwrap_or("?"), p["state"].as_str().unwrap_or("?"), seen_words(p),)
}

pub fn provider_text(p: &Value) -> String {
    let id = p["provider"].as_str().unwrap_or("?");
    let short = &id[..id.len().min(8)];
    let mut out = format!(
        "{} ({short}) · {} · {} · rev {} · {}\n",
        p["label"].as_str().unwrap_or("?"),
        p["kind"].as_str().unwrap_or("?"),
        p["state"].as_str().unwrap_or("?"),
        p["revision"].as_u64().unwrap_or(0),
        seen_words(p),
    );
    out.push_str(&format!("  grant: {}\n", grant_words(&p["grant"])));
    let pools = p["pools"].as_array().cloned().unwrap_or_default();
    if pools.is_empty() {
        out.push_str("  pools: none registered\n");
    } else {
        for po in &pools {
            let max = po["max"].as_u64().map(|m| format!("max {m}")).unwrap_or_else(|| "elastic".into());
            out.push_str(&format!("  pool {} (template {}, {max})\n", po["pool"].as_str().unwrap_or("?"), po["template"].as_str().unwrap_or("?")));
        }
    }
    if let Some(l) = p["link"].as_object() {
        out.push_str(&format!(
            "  link: connection {} · minor {} · {} pending\n",
            l.get("connection").and_then(Value::as_u64).unwrap_or(0),
            l.get("minor").and_then(Value::as_u64).unwrap_or(0),
            l.get("commands_pending").and_then(Value::as_u64).unwrap_or(0),
        ));
    }
    if let Some(h) = p["health"].as_object() {
        let yard = if h.get("yard_ok").and_then(Value::as_bool) == Some(true) {
            "ok".to_string()
        } else {
            format!("error ({})", h.get("yard_error").and_then(Value::as_str).unwrap_or("unreachable"))
        };
        let mut parts = vec![format!("yard {yard}")];
        if let Some(ca) = h.get("codex_auth").and_then(Value::as_str) {
            let detail = h.get("codex_auth_detail").and_then(Value::as_str).map(|d| format!(" ({d})")).unwrap_or_default();
            parts.push(format!("codex_auth {ca}{detail}"));
        }
        if let Some(ts_ok) = h.get("tailscale_socks5_ok").and_then(Value::as_bool) {
            let ts = if ts_ok { "ok".to_string() } else { format!("error ({})", h.get("tailscale_error").and_then(Value::as_str).unwrap_or("unreachable")) };
            parts.push(format!("tailscale_socks5 {ts}"));
        }
        out.push_str(&format!("  health: {}\n", parts.join(" · ")));
    }
    out
}

/// One pool in `wh pools ls`: name, kind, members, what it allows.
pub fn pool_line(p: &Value) -> String {
    let members: Vec<&str> = p["members"].as_array().into_iter().flatten().filter_map(|m| m["label"].as_str()).collect();
    let members = if members.is_empty() { "no workers".to_string() } else { members.join(", ") };
    let list = |k: &str, none: &str| {
        let v: Vec<&str> = p[k].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if v.is_empty() { none.to_string() } else { v.join(", ") }
    };
    format!("{:<14} {:<9} {:<24} {} · {}", p["name"].as_str().unwrap_or("?"), p["kind"].as_str().unwrap_or("?"), members, list("projects", "any repo"), list("roles", "any role"))
}

/// `wh pools show`'s text.
pub fn pool_text(p: &Value) -> String {
    let mut out = format!("{}\n", pool_line(p));
    if let Some(d) = p["description"].as_str() {
        out.push_str(&format!("    {d}\n"));
    }
    out.push_str(&format!("    generation {} · revision {}\n", p["generation"], p["revision"]));
    for m in p["members"].as_array().into_iter().flatten() {
        out.push_str(&format!("  {} · {}\n", m["label"].as_str().unwrap_or("?"), m["state"].as_str().unwrap_or("?")));
    }
    out
}

/// `wh start`: the legacy route, with a request ID made for this
/// invocation in `x-wh-request-id`. Its 200 prints as before. On 502
/// `outcome_unknown` (or a hub that went quiet after the request went
/// out), it says the request ID and the command that shows the run, and
/// exits 3.
pub fn start(body: &Value, label: &str) -> Result<()> {
    let id = new_id();
    let short = id[..8].to_string();
    // Longer than Rex may take to open the pane (30 s), so its outcome is
    // said here, not a timeout. A 429 is sent again with the same request
    // ID.
    let send = || -> Result<Answer> {
        match client::call_with("POST", "/api/agents/start", &[(REQUEST_ID_HEADER, &id)], Some(body), Duration::from_secs(50)) {
            Ok((status, bytes)) => Ok(Answer { status, body: serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned())) }),
            Err(e) if e.downcast_ref::<client::AfterSend>().is_some() => Err(exit(3, Some(format!("{e}. The agent may have started: request {short}; wh run ls shows the runs")))),
            Err(e) => Err(e),
        }
    };
    let a = busy_retry(send, &id, false, false, |ms| std::thread::sleep(Duration::from_millis(ms)))?;
    let (status, v) = (a.status, a.body);
    if (200..300).contains(&status) {
        println!("{}", started_line(&v, label));
        return Ok(());
    }
    if status == 502 || v["code"] == "outcome_unknown" {
        return Err(exit(3, Some(uncertain_start(&v, &short, alias_of))));
    }
    let msg = v["error"].as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
    anyhow::bail!("{msg}")
}

/// `wh start`'s line for a started agent, as it always was.
pub fn started_line(v: &Value, label: &str) -> String {
    let beside = match v["others"].as_u64().unwrap_or(0) {
        0 => String::new(),
        1 => ", beside 1 other agent".into(),
        n => format!(", beside {n} other agents"),
    };
    // A start this Mac sent the Studio: its docket is the Studio's.
    let whose = v["control"].as_str().map(|c| format!(" (on {c})")).unwrap_or_default();
    format!("{label} started in {}{whose}: {}{beside}", v["docket"].as_str().unwrap_or("?"), v["pane"].as_str().unwrap_or("?"))
}

/// What `wh start` says of a start whose outcome isn't known (a 502):
/// the hub's words, the request ID, and the command that shows the run.
pub fn uncertain_start(v: &Value, short: &str, alias: impl Fn(&str) -> Option<String>) -> String {
    let said = v["error"].as_str().unwrap_or("The agent may have started, and Wheelhouse can't tell yet");
    let short = v["request_id"].as_str().and_then(|r| r.get(..8)).unwrap_or(short);
    let run = v["run"].as_str().map(|r| alias(r).unwrap_or_else(|| r.get(..8).unwrap_or(r).to_string()));
    match run {
        Some(r) => format!("{said}\nrequest {short}: wh run show {r}"),
        None => format!("{said}\nrequest {short}: wh run ls shows the runs"),
    }
}

/// A run's alias, by asking the hub.
fn alias_of(run: &str) -> Option<String> {
    let (status, bytes) = client::call("GET", &format!("/api/v1/runs/{}", seg(run)), None, Duration::from_secs(5)).ok()?;
    let v: Value = (status == 200).then(|| serde_json::from_slice(&bytes).ok())??;
    v["alias"].as_str().map(str::to_string)
}

// ---- `wh effect` -----------------------------------------

/// Run a `wh effect` subcommand with complete JSON and the CLI's exit codes.
pub fn effect(cmd: EffectCmd) -> Result<()> {
    match cmd {
        EffectCmd::Ls { docket, state, limit, after, json: json_out } => effect_ls(docket.as_deref(), state.as_deref(), limit, after.as_deref(), json_out),
        EffectCmd::Show { effect, json: json_out } => {
            let id = resolve_effect_id(&effect, json_out)?;
            let a = ask("GET", &format!("/api/v1/effects/{}", seg(&id)), &[], None, json_out, "")?;
            if !a.ok() {
                return Err(refused(&a, json_out));
            }
            if json_out {
                println!("{}", a.body);
            } else {
                print!("{}", effect_text(&a.body));
            }
            Ok(())
        }
        EffectCmd::Authorize { effect, reason, json: json_out } => effect_command(&effect, "authorize", None, reason, None, None, "Authorize it now?", json_out),
        EffectCmd::Deny { effect, reason, json: json_out } => effect_command(&effect, "deny", None, reason, None, None, "Deny it now?", json_out),
        EffectCmd::Retry { effect, reason, json: json_out } => effect_command(&effect, "retry", None, reason, None, None, "Retry it now?", json_out),
        EffectCmd::Lookup { effect, json: json_out } => effect_command(&effect, "lookup", None, None, None, None, "Look it up now?", json_out),
        EffectCmd::Resolve { effect, as_, reason, pr, url, json: json_out } => {
            if pr.is_some() && as_ != "confirmed" {
                let msg = "--pr only goes with --as confirmed.";
                if json_out {
                    println!("{}", json!({ "error": { "code": "invalid_spec", "message": msg, "retry": "never", "correlation": "local" } }));
                }
                return Err(exit(2, (!json_out).then(|| msg.to_string())));
            }
            effect_command(&effect, "resolve", Some(&as_), Some(reason), pr, url.as_deref(), "Resolve it now?", json_out)
        }
    }
}

/// Collect up to `max_pages` pages of `/api/v1/effects`, preserving the server's
/// `next` cursor truthfully whenever more pages remain.
fn collect_effect_pages<E>(
    mut after: Option<String>,
    max_pages: usize,
    mut fetch_page: impl FnMut(Option<&str>) -> std::result::Result<(Vec<Value>, Option<String>), E>,
) -> std::result::Result<(Vec<Value>, Option<String>), E> {
    let mut effects = Vec::new();
    let mut next_cursor = None;
    for _ in 0..max_pages.max(1) {
        let (page, next) = fetch_page(after.as_deref())?;
        effects.extend(page);
        next_cursor = next;
        match &next_cursor {
            Some(n) => after = Some(n.clone()),
            None => break,
        }
    }
    Ok((effects, next_cursor))
}

fn effect_ls(docket: Option<&str>, state: Option<&str>, limit: Option<u32>, after: Option<&str>, json_out: bool) -> Result<()> {
    let single_page = limit.is_some() || after.is_some();
    let page_limit = limit.unwrap_or(200);
    let mut q = format!("limit={page_limit}");
    if let Some(d) = docket {
        q.push_str(&format!("&docket={}", seg(&crate::normalize(d))));
    }
    if let Some(s) = state {
        q.push_str(&format!("&state={}", seg(s)));
    }
    let max_pages = if single_page { 1 } else { 20 };
    let (effects, next_cursor) = collect_effect_pages(after.map(str::to_string), max_pages, |cursor| {
        let path = match cursor {
            Some(a) => format!("/api/v1/effects?{q}&after={}", seg(a)),
            None => format!("/api/v1/effects?{q}"),
        };
        let a = ask("GET", &path, &[], None, json_out, "")?;
        if !a.ok() {
            return Err(refused(&a, json_out));
        }
        let page = a.body["effects"].as_array().cloned().unwrap_or_default();
        let next = a.body["next"].as_str().map(str::to_string);
        Ok((page, next))
    })?;
    if json_out {
        println!("{}", json!({ "effects": effects, "next": next_cursor }));
        return Ok(());
    }
    if effects.is_empty() {
        println!("No effects.");
        return Ok(());
    }
    println!("{}", effect_header());
    for e in &effects {
        println!("{}", effect_line(e));
    }
    if let Some(n) = next_cursor {
        println!("… more effects available: wh effect ls --after {n}");
    }
    Ok(())
}

/// Resolve an effect argument (full 32-hex ID, or a unique hex prefix) to its
/// full 32-hex `EffectId`. Non-hex inputs pass through so the API answers 400
/// `malformed`.
fn resolve_effect_id(raw: &str, json_out: bool) -> Result<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.len() == 32 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(trimmed);
    }
    if trimmed.len() < 4 || trimmed.len() > 32 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(trimmed);
    }
    let mut matches: Vec<String> = Vec::new();
    let mut after: Option<String> = None;
    for _ in 0..20 {
        let path = match &after {
            Some(a) => format!("/api/v1/effects?limit=200&after={}", seg(a)),
            None => "/api/v1/effects?limit=200".to_string(),
        };
        let a = ask("GET", &path, &[], None, json_out, "")?;
        if !a.ok() {
            return Err(refused(&a, json_out));
        }
        for e in a.body["effects"].as_array().into_iter().flatten() {
            if let Some(id) = e["effect"].as_str()
                && id.starts_with(&trimmed)
            {
                matches.push(id.to_string());
            }
        }
        match a.body["next"].as_str() {
            Some(n) => after = Some(n.to_string()),
            None => break,
        }
    }
    match matches.len() {
        1 => Ok(matches.remove(0)),
        0 => {
            let msg = format!("There is no effect {trimmed}.");
            if json_out {
                println!("{}", json!({ "error": { "code": "not_found", "message": msg, "retry": "never", "correlation": "local" } }));
            }
            Err(exit(2, (!json_out).then_some(msg)))
        }
        n => {
            let msg = format!("{trimmed} matches {n} effects: give more characters of the ID.");
            if json_out {
                println!("{}", json!({ "error": { "code": "invalid_spec", "message": msg, "retry": "never", "correlation": "local" } }));
            }
            Err(exit(2, (!json_out).then_some(msg)))
        }
    }
}

/// Caller tags (`block` from the pane environment and any run token) forwarded
/// so the server refuses agent panes and run tokens with 403 `forbidden` while
/// allowing the owner's plain shell pane.
fn effect_caller_tags() -> (Option<String>, Option<String>) {
    let block = crate::runtime::pane_from_env();
    let token = client::run_token()
        .or_else(|| (std::env::var_os("WH_RUN").is_some_and(|v| !v.is_empty()) || std::env::var_os("WH_RUN_TOKEN_FILE").is_some_and(|v| !v.is_empty())).then(|| "env".to_string()));
    (block, token)
}

#[allow(clippy::too_many_arguments)]
fn effect_command(effect: &str, action: &str, resolve_as: Option<&str>, reason: Option<String>, pr: Option<u64>, url: Option<&str>, again: &str, json_out: bool) -> Result<()> {
    let id = resolve_effect_id(effect, json_out)?;
    let path = format!("/api/v1/effects/{}", seg(&id));
    let mut read = ask("GET", &path, &[], None, json_out, "")?;
    let (block_tag, token_tag) = effect_caller_tags();
    loop {
        if !read.ok() {
            return Err(refused(&read, json_out));
        }
        let full_id = read.body["effect"].as_str().unwrap_or(&id).to_string();
        let short = &full_id[..full_id.len().min(8)];
        let mut body = json!({
            "command_id": new_id(),
            "action": action,
            "expected_revision": read.body["revision"],
        });
        if let Some(as_) = resolve_as {
            body["as"] = json!(as_);
        }
        if let Some(ref r) = reason {
            body["reason"] = json!(r);
        }
        if let Some(pr_num) = pr {
            let repo = read.body["repo"].as_str().unwrap_or("");
            let pr_url = url.map(str::to_string).unwrap_or_else(|| format!("https://github.com/{repo}/pull/{pr_num}"));
            body["receipt"] = json!({ "kind": "pr", "number": pr_num, "url": pr_url, "reused": false });
        }
        if let Some(ref b) = block_tag {
            body["block"] = json!(b);
        }
        let mut hdrs: Vec<(&str, &str)> = Vec::new();
        if let Some(ref b) = block_tag {
            hdrs.push(("x-wh-block", b.as_str()));
        }
        if let Some(ref t) = token_tag {
            hdrs.push(("x-wh-run-token", t.as_str()));
        }
        let a = ask("POST", &format!("/api/v1/effects/{}/commands", seg(&full_id)), &hdrs, Some(&body), json_out, &format!("wh effect show {short}"))?;
        if a.ok() {
            if json_out {
                println!("{}", a.body);
            } else {
                let state = a.body["state"].as_str().unwrap_or("?");
                let target = a.body["target"].as_str().unwrap_or("");
                if action == "lookup" {
                    println!("{short} lookup requested ({state} · {target})");
                } else {
                    println!("{short} {state} ({target})");
                }
            }
            return Ok(());
        }
        if a.code() != "stale_revision" {
            return Err(refused(&a, json_out));
        }
        read = ask("GET", &path, &[], None, json_out, "")?;
        let tty = std::io::IsTerminal::is_terminal(&std::io::stdin()) && !json_out;
        if !tty || !read.ok() {
            if !json_out && read.ok() {
                eprint!("{}", effect_text(&read.body));
            }
            return Err(refused(&a, json_out));
        }
        eprintln!("{}", a.message());
        eprint!("{}", effect_text(&read.body));
        eprint!("{again} [y/N] ");
        let mut yes = String::new();
        std::io::stdin().read_line(&mut yes)?;
        if !matches!(yes.trim(), "y" | "Y" | "yes") {
            return Err(exit(1, Some("left as it is".into())));
        }
    }
}

pub fn effect_header() -> String {
    format!("{:<10} {:<12} {:<18} {:<8} {:<6} {:<16} {}", "EFFECT", "STATE", "KIND", "DOCKET", "SENDS", "UPDATED", "TARGET")
}

/// One row of `wh effect ls`.
pub fn effect_line(e: &Value) -> String {
    let id = e["effect"].as_str().unwrap_or("?");
    let short = id.get(..8).unwrap_or(id);
    let state = e["state"].as_str().unwrap_or("?");
    let kind = e["kind"].as_str().unwrap_or("?").replace('_', " ");
    let docket = e["docket"].as_str().unwrap_or("-");
    let sends = e["sends"].as_u64().unwrap_or(0);
    let updated = e["updated_at"].as_str().and_then(|t| t.get(..16)).map(|t| t.replace('T', " ")).unwrap_or_default();
    let target = e["target"].as_str().unwrap_or("");
    format!("{short:<10} {state:<12} {kind:<18} {docket:<8} {sends:<6} {updated:<16} {target}")
}

/// `wh effect show`'s human-readable output.
pub fn effect_text(e: &Value) -> String {
    let id = e["effect"].as_str().unwrap_or("?");
    let short = id.get(..8).unwrap_or(id);
    let state = e["state"].as_str().unwrap_or("?");
    let kind = e["kind"].as_str().unwrap_or("?").replace('_', " ");
    let rev = e["revision"].as_u64().unwrap_or(0);
    let mut out = format!("{short}  {state}  ({kind}, revision {rev})\n");
    out.push_str(&format!(
        "    {} on {} ({}) · controller {} · sends {}\n",
        e["target"].as_str().unwrap_or("?"),
        e["docket"].as_str().unwrap_or("?"),
        e["repo"].as_str().unwrap_or("?"),
        e["controller"].as_str().unwrap_or("?"),
        e["sends"].as_u64().unwrap_or(0),
    ));
    out.push_str(&format!("    op_key: {}\n", e["op_key"].as_str().unwrap_or("?")));
    if let Some(p) = e["parent"].as_str() {
        out.push_str(&format!("    parent: {}\n", p.get(..8).unwrap_or(p)));
    }
    if let Some(b) = e["basis"].as_object() {
        let bk = b.get("kind").and_then(Value::as_str).unwrap_or("?");
        let bd = b.get("detail").and_then(Value::as_str).unwrap_or("");
        out.push_str(&format!("    basis: {bk}: {bd}\n"));
    }
    if let Some(r) = e["receipt"].as_object() {
        let summary = match r.get("kind").and_then(Value::as_str) {
            Some("pr") => format!("PR #{} {}", r.get("number").and_then(Value::as_u64).unwrap_or(0), r.get("url").and_then(Value::as_str).unwrap_or("")),
            Some("pushed") => {
                let sha = r.get("sha").and_then(Value::as_str).unwrap_or("?");
                format!("pushed {} @ {}", r.get("branch").and_then(Value::as_str).unwrap_or("?"), sha.get(..7).unwrap_or(sha))
            }
            Some("review") => format!(
                "review #{} ({}) {}",
                r.get("id").and_then(Value::as_u64).unwrap_or(0),
                r.get("state").and_then(Value::as_str).unwrap_or(""),
                r.get("url").and_then(Value::as_str).unwrap_or("")
            ),
            Some("comment") => format!("comment #{} {}", r.get("id").and_then(Value::as_u64).unwrap_or(0), r.get("url").and_then(Value::as_str).unwrap_or("")),
            Some("requested") => {
                let revs: Vec<&str> = r.get("reviewers").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
                format!("requested {}", revs.join(", "))
            }
            _ => serde_json::to_string(r).unwrap_or_default(),
        };
        out.push_str(&format!("    receipt: {}\n", summary.trim()));
    }
    if let Some(why) = e["reason"].as_str() {
        let by = e["resolved_by"].as_str().map(|b| format!(" by {b}")).unwrap_or_default();
        out.push_str(&format!("    reason: {}{by}\n", why.replace('_', " ")));
    }
    if let Some(detail) = e["detail"].as_str().filter(|d| !d.trim().is_empty()) {
        out.push_str(&format!("    detail: {detail}\n"));
    }
    if let Some(lookups) = e["lookups"].as_array().filter(|ls| !ls.is_empty()) {
        out.push_str("  lookups:\n");
        for l in lookups {
            let at = l["at"].as_str().unwrap_or("").replace('T', " ");
            let found = l["found"].as_str().unwrap_or("?");
            let detail = l["detail"].as_str().map(|d| format!(" · {d}")).unwrap_or_default();
            out.push_str(&format!("    {at}  {found}{detail}\n"));
        }
    }
    let can: Vec<&str> = e["permitted"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if !can.is_empty() {
        out.push_str(&format!("  can: {}\n", can.join(", ")));
    }
    out
}

// ---- `wh lineage` --------------------------------------

/// Parse `<run_id>.<n>` into `{"run": ..., "n": ...}`.
pub fn parse_attempt_ref(raw: &str) -> Option<Value> {
    let (run, n_str) = raw.trim().rsplit_once('.')?;
    let rid = crate::execution::ids::RunId::parse(run).ok()?;
    let n: u32 = n_str.parse().ok()?;
    (n >= 1).then(|| json!({ "run": rid.hex(), "n": n }))
}

/// Run a `wh lineage` subcommand with complete JSON and the CLI's exit codes.
pub fn lineage(cmd: LineageCmd) -> Result<()> {
    match cmd {
        LineageCmd::Show { lineage, json: json_out } => {
            let a = ask("GET", &format!("/api/v1/lineages/{}", seg(&lineage)), &[], None, json_out, "")?;
            if !a.ok() {
                return Err(refused(&a, json_out));
            }
            if json_out {
                println!("{}", a.body);
            } else {
                print!("{}", lineage_text(&a.body));
            }
            Ok(())
        }
        LineageCmd::Preview { lineage, to, json: json_out } => {
            let to_id = match &to {
                Some(w) => Some(worker_id(w, json_out)?),
                None => None,
            };
            let (block_tag, token_tag) = effect_caller_tags();
            let mut body = json!({ "command_id": new_id(), "action": "preview_move" });
            if let Some(w) = to_id {
                body["to"] = json!(w);
            }
            if let Some(ref b) = block_tag {
                body["block"] = json!(b);
            }
            let mut hdrs: Vec<(&str, &str)> = Vec::new();
            if let Some(ref b) = block_tag {
                hdrs.push(("x-wh-block", b.as_str()));
            }
            if let Some(ref t) = token_tag {
                hdrs.push(("x-wh-run-token", t.as_str()));
            }
            let a = ask("POST", &format!("/api/v1/lineages/{}/commands", seg(&lineage)), &hdrs, Some(&body), json_out, "")?;
            if !a.ok() {
                return Err(refused(&a, json_out));
            }
            if json_out {
                println!("{}", a.body);
            } else {
                print!("{}", lineage_preview_text(&lineage, &a.body));
            }
            Ok(())
        }
        LineageCmd::Move { lineage, to, preview: preview_only, accept_loss, lost_attempt, checkpoint, yes, reason, json: json_out } => {
            let to_id = match &to {
                Some(w) => Some(worker_id(w, json_out)?),
                None => None,
            };
            let path = format!("/api/v1/lineages/{}", seg(&lineage));
            let cmd_path = format!("/api/v1/lineages/{}/commands", seg(&lineage));

            // Always preview first.
            let (block_tag, token_tag) = effect_caller_tags();
            let mut hdrs: Vec<(&str, &str)> = Vec::new();
            if let Some(ref b) = block_tag {
                hdrs.push(("x-wh-block", b.as_str()));
            }
            if let Some(ref t) = token_tag {
                hdrs.push(("x-wh-run-token", t.as_str()));
            }
            let mut preview_body = json!({ "command_id": new_id(), "action": "preview_move" });
            if let Some(ref w) = to_id {
                preview_body["to"] = json!(w);
            }
            if let Some(ref b) = block_tag {
                preview_body["block"] = json!(b);
            }
            let prev = ask("POST", &cmd_path, &hdrs, Some(&preview_body), json_out, "")?;
            if !prev.ok() {
                return Err(refused(&prev, json_out));
            }
            if preview_only {
                if json_out {
                    println!("{}", prev.body);
                } else {
                    print!("{}", lineage_preview_text(&lineage, &prev.body));
                }
                return Ok(());
            }

            let cur = ask("GET", &path, &[], None, json_out, "")?;
            if !cur.ok() {
                return Err(refused(&cur, json_out));
            }

            let explicit_lost = match &lost_attempt {
                Some(raw) => match parse_attempt_ref(raw) {
                    Some(a) => Some(a),
                    None => {
                        let msg = format!("{raw:?} isn't an attempt ref (expected <32-hex-run-id>.<n>).");
                        if json_out {
                            println!("{}", json!({ "error": { "code": "invalid_spec", "message": msg, "retry": "never", "correlation": "local" } }));
                        }
                        return Err(exit(2, (!json_out).then_some(msg)));
                    }
                },
                None => None,
            };
            let accept_loss_obj = if accept_loss || explicit_lost.is_some() {
                let lost = explicit_lost
                    .or_else(|| (!prev.body["lost_attempt"].is_null()).then(|| prev.body["lost_attempt"].clone()))
                    .or_else(|| (!cur.body["last_writer"].is_null()).then(|| cur.body["last_writer"].clone()));
                let Some(lost) = lost else {
                    let msg = format!("{lineage} has no lost attempt to accept loss for.");
                    if json_out {
                        println!("{}", json!({ "error": { "code": "invalid_spec", "message": msg, "retry": "never", "correlation": "local" } }));
                    }
                    return Err(exit(2, (!json_out).then_some(msg)));
                };
                let mut al = json!({ "lost_attempt": lost });
                if let Some(cp) = checkpoint.as_deref().or_else(|| prev.body["checkpoint"].as_str()) {
                    al["checkpoint"] = json!(cp);
                }
                Some(al)
            } else {
                None
            };

            let tty = std::io::IsTerminal::is_terminal(&std::io::stdin()) && !json_out;
            if let Some(ref al) = accept_loss_obj {
                let run_info = al["lost_attempt"]["run"].as_str().and_then(fetch_run_object);
                if !tty && !yes {
                    let who = lost_attempt_desc(&al["lost_attempt"], &cur.body, run_info.as_ref());
                    let msg = format!("Moving {lineage} with --accept-loss (loses {who}) requires --yes without a terminal.");
                    if json_out {
                        println!("{}", json!({ "error": { "code": "invalid_spec", "message": msg, "retry": "never", "correlation": "local" } }));
                    }
                    return Err(exit(2, (!json_out).then_some(msg)));
                }
                if tty && !yes {
                    eprint!("{}", lineage_preview_text(&lineage, &prev.body));
                    eprint!("{}", lineage_move_prompt(&lineage, Some(al), &cur.body, run_info.as_ref()));
                    let mut answer = String::new();
                    std::io::stdin().read_line(&mut answer)?;
                    if !matches!(answer.trim(), "y" | "Y" | "yes") {
                        return Err(exit(1, Some("left as it is".into())));
                    }
                }
            } else if tty && !yes {
                eprint!("{}", lineage_preview_text(&lineage, &prev.body));
                eprint!("{}", lineage_move_prompt(&lineage, None, &cur.body, None));
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                if !matches!(answer.trim(), "y" | "Y" | "yes") {
                    return Err(exit(1, Some("left as it is".into())));
                }
            }

            let mut move_body = json!({
                "command_id": new_id(),
                "action": "move",
                "expected_checkpoint": prev.body["expected_checkpoint"],
                "expected_revision": cur.body["revision"],
                "reason": reason.unwrap_or_default(),
            });
            if let Some(ref w) = to_id {
                move_body["to"] = json!(w);
            }
            if let Some(ref al) = accept_loss_obj {
                move_body["accept_loss"] = al.clone();
            }
            if let Some(ref b) = block_tag {
                move_body["block"] = json!(b);
            }
            let a = ask("POST", &cmd_path, &hdrs, Some(&move_body), json_out, &format!("wh lineage show {lineage}"))?;
            if !a.ok() {
                return Err(refused(&a, json_out));
            }
            if json_out {
                println!("{}", a.body);
            } else {
                println!("{}", lineage_moved_text(&a.body, accept_loss_obj.as_ref()));
            }
            Ok(())
        }
        LineageCmd::Restore { lineage, from_branch, lost_attempt, yes, reason, json: json_out } => {
            let path = format!("/api/v1/lineages/{}", seg(&lineage));
            let cmd_path = format!("/api/v1/lineages/{}/commands", seg(&lineage));
            let cur = ask("GET", &path, &[], None, json_out, "")?;
            if !cur.ok() {
                return Err(refused(&cur, json_out));
            }
            let lost = match &lost_attempt {
                Some(raw) => match parse_attempt_ref(raw) {
                    Some(a) => Some(a),
                    None => {
                        let msg = format!("{raw:?} isn't an attempt ref (expected <32-hex-run-id>.<n>).");
                        if json_out {
                            println!("{}", json!({ "error": { "code": "invalid_spec", "message": msg, "retry": "never", "correlation": "local" } }));
                        }
                        return Err(exit(2, (!json_out).then_some(msg)));
                    }
                },
                None => (!cur.body["last_writer"].is_null()).then(|| cur.body["last_writer"].clone()),
            };
            let branch = (!from_branch.trim().is_empty()).then(|| from_branch.trim().to_string());
            let shown_branch = branch.clone().unwrap_or_else(|| format!("wh/{}", cur.body["docket"].as_str().unwrap_or("?")));
            let run_info = lost.as_ref().and_then(|l| l["run"].as_str()).and_then(fetch_run_object);
            let tty = std::io::IsTerminal::is_terminal(&std::io::stdin()) && !json_out;
            if !tty && !yes {
                let msg = match lost.as_ref() {
                    Some(l) => {
                        let who = lost_attempt_desc(l, &cur.body, run_info.as_ref());
                        format!("Restoring {lineage} from branch {shown_branch} (loses {who}) requires --yes without a terminal.")
                    }
                    None => format!("Restoring {lineage} from branch {shown_branch} requires --yes without a terminal."),
                };
                if json_out {
                    println!("{}", json!({ "error": { "code": "invalid_spec", "message": msg, "retry": "never", "correlation": "local" } }));
                }
                return Err(exit(2, (!json_out).then_some(msg)));
            }
            if tty && !yes {
                eprint!("{}", lineage_restore_prompt(&lineage, &shown_branch, lost.as_ref(), &cur.body, run_info.as_ref()));
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                if !matches!(answer.trim(), "y" | "Y" | "yes") {
                    return Err(exit(1, Some("left as it is".into())));
                }
            }
            let (block_tag, token_tag) = effect_caller_tags();
            let mut hdrs: Vec<(&str, &str)> = Vec::new();
            if let Some(ref b) = block_tag {
                hdrs.push(("x-wh-block", b.as_str()));
            }
            if let Some(ref t) = token_tag {
                hdrs.push(("x-wh-run-token", t.as_str()));
            }
            let mut body = json!({
                "command_id": new_id(),
                "action": "restore_from_branch",
                "expected_revision": cur.body["revision"],
                "reason": reason,
            });
            if let Some(ref b) = branch {
                body["branch"] = json!(b);
            }
            if let Some(ref l) = lost {
                body["accept_loss"] = json!({ "lost_attempt": l });
            }
            if let Some(ref b) = block_tag {
                body["block"] = json!(b);
            }
            let a = ask("POST", &cmd_path, &hdrs, Some(&body), json_out, &format!("wh lineage show {lineage}"))?;
            if !a.ok() {
                return Err(refused(&a, json_out));
            }
            if json_out {
                println!("{}", a.body);
            } else {
                let shown_branch = branch.unwrap_or_else(|| format!("wh/{}", a.body["docket"].as_str().unwrap_or("?")));
                println!("{} moving (generation {}, restored from {shown_branch})", a.body["lineage"].as_str().unwrap_or(&lineage), a.body["generation"].as_u64().unwrap_or(0));
            }
            Ok(())
        }
    }
}

fn short_attempt(a: &Value) -> String {
    let run = a["run"].as_str().unwrap_or("?");
    let n = a["n"].as_u64().unwrap_or(0);
    format!("{}.{n}", run.get(..8).unwrap_or(run))
}

fn fetch_run_object(run_id: &str) -> Option<Value> {
    let (status, bytes) = client::call("GET", &format!("/api/v1/runs/{}", seg(run_id)), None, Duration::from_secs(5)).ok()?;
    (status == 200).then(|| serde_json::from_slice(&bytes).ok())?
}

/// Describe a lost attempt and whose it was (alias, role, worker/docket) for
/// `wh lineage move --accept-loss` and `wh lineage restore` prompts.
pub fn lost_attempt_desc(lost: &Value, lineage_view: &Value, run_obj: Option<&Value>) -> String {
    let short = short_attempt(lost);
    let n = lost["n"].as_u64();
    let run = run_obj.and_then(|v| v.get("run").or(Some(v)));
    let attempt_row = run.and_then(|r| r["attempts"].as_array()).and_then(|arr| arr.iter().find(|a| a["attempt"]["n"].as_u64() == n));
    let alias = attempt_row
        .and_then(|a| a["alias"].as_str())
        .map(str::to_string)
        .or_else(|| run.and_then(|r| r["alias"].as_str()).map(|al| n.map_or_else(|| al.to_string(), |n| format!("{al}.{n}"))));
    let role = run.and_then(|r| r["role"]["label"].as_str().or_else(|| r["role"]["kind"].as_str())).map(str::trim).filter(|s| !s.is_empty());
    let worker = attempt_row.and_then(|a| a["worker_label"].as_str()).or_else(|| lineage_view["label"].as_str()).map(str::trim).filter(|s| !s.is_empty());
    let docket = run.and_then(|r| r["docket"].as_str()).or_else(|| lineage_view["docket"].as_str()).map(str::trim).filter(|s| !s.is_empty());

    let mut owner_parts: Vec<String> = Vec::new();
    if let Some(al) = alias {
        owner_parts.push(al);
    } else if let Some(d) = docket {
        owner_parts.push(d.to_string());
    }
    match (role, worker) {
        (Some(r), Some(w)) => owner_parts.push(format!("{r} on {w}")),
        (Some(r), None) => owner_parts.push(r.to_string()),
        (None, Some(w)) => owner_parts.push(format!("on {w}")),
        (None, None) => {}
    }
    if owner_parts.is_empty() { format!("attempt {short}") } else { format!("attempt {short} ({})", owner_parts.join(", ")) }
}

/// Interactive confirmation prompt for `wh lineage move`.
pub fn lineage_move_prompt(lineage: &str, accept_loss: Option<&Value>, lineage_view: &Value, run_obj: Option<&Value>) -> String {
    match accept_loss.filter(|al| al["lost_attempt"].is_object()) {
        Some(al) => format!("Move {lineage} and lose {}'s uncheckpointed work? [y/N] ", lost_attempt_desc(&al["lost_attempt"], lineage_view, run_obj)),
        None => format!("Move {lineage}? [y/N] "),
    }
}

/// Interactive confirmation prompt for `wh lineage restore`.
pub fn lineage_restore_prompt(lineage: &str, branch: &str, lost: Option<&Value>, lineage_view: &Value, run_obj: Option<&Value>) -> String {
    match lost {
        Some(l) => format!("Restore {lineage} from branch {branch} and lose {}'s unpushed work? [y/N] ", lost_attempt_desc(l, lineage_view, run_obj)),
        None => format!("Restore {lineage} from branch {branch}? [y/N] "),
    }
}

fn short_digest(s: &str) -> &str {
    let hex = s.strip_prefix("sha256:").unwrap_or(s);
    hex.get(..8).unwrap_or(hex)
}

/// `wh lineage show`'s human-readable output.
pub fn lineage_text(v: &Value) -> String {
    let name = v["lineage"].as_str().unwrap_or("?");
    let state = v["state"].as_str().unwrap_or("?");
    let generation = v["generation"].as_u64().unwrap_or(0);
    let rev = v["revision"].as_u64().unwrap_or(0);
    let repo = v["repo"].as_str().unwrap_or("?");
    let docket = v["docket"].as_str().unwrap_or("?");
    let home = v["label"].as_str().or_else(|| v["worker"].as_str().and_then(|w| w.get(..8))).unwrap_or("-");
    let mut out = format!("{name}  {state}  (generation {generation}, revision {rev})\n");
    out.push_str(&format!("    {repo} on {docket} · home {home}\n"));
    if let Some(why) = v["reason"].as_str() {
        out.push_str(&format!("    reason: {}\n", why.replace('_', " ")));
    }
    if v["last_writer"].is_object() {
        out.push_str(&format!("    last writer: {}\n", short_attempt(&v["last_writer"])));
    }
    if let Some(cp) = v["checkpoint"].as_object() {
        let dig = short_digest(cp.get("digest").and_then(Value::as_str).unwrap_or("?"));
        let tip = cp.get("tip").and_then(Value::as_str).unwrap_or("?");
        let tip_s = tip.get(..7).unwrap_or(tip);
        let at = cp.get("at").and_then(Value::as_str).unwrap_or("").replace('T', " ");
        out.push_str(&format!("    checkpoint: {dig} @ {tip_s} (by {}, {at})\n", short_attempt(&cp["creator"])));
        if let Some(ex) = cp.get("excluded").and_then(Value::as_array).filter(|x| !x.is_empty()) {
            out.push_str("    excluded:\n");
            for item in ex {
                let p = item["path"].as_str().unwrap_or("?");
                let why = item["why"].as_str().unwrap_or("?").replace('_', " ");
                out.push_str(&format!("      {p} ({why})\n"));
            }
        }
    }
    out
}

/// `wh lineage preview` / `move --preview`'s human-readable output.
pub fn lineage_preview_text(lineage: &str, p: &Value) -> String {
    let cp = short_digest(p["checkpoint"].as_str().unwrap_or("?"));
    let tip = p["tip"].as_str().unwrap_or("?");
    let tip_s = tip.get(..7).unwrap_or(tip);
    let mut out = format!("Preview move of {lineage}: checkpoint {cp} @ {tip_s}\n");
    if p["lost_attempt"].is_object() {
        out.push_str(&format!("  loses attempt {}'s uncheckpointed work (requires --accept-loss)\n", short_attempt(&p["lost_attempt"])));
    }
    if let Some(ex) = p["excluded"].as_array().filter(|x| !x.is_empty()) {
        out.push_str("  excluded (won't be carried):\n");
        for item in ex {
            let path = item["path"].as_str().unwrap_or("?");
            let why = item["why"].as_str().unwrap_or("?").replace('_', " ");
            out.push_str(&format!("    {path} ({why})\n"));
        }
    } else {
        out.push_str("  excluded: none\n");
    }
    out
}

fn lineage_moved_text(v: &Value, accept_loss: Option<&Value>) -> String {
    let name = v["lineage"].as_str().unwrap_or("?");
    let generation = v["generation"].as_u64().unwrap_or(0);
    let cp = v["checkpoint"]["digest"].as_str().map(short_digest).unwrap_or("?");
    match accept_loss.filter(|al| al["lost_attempt"].is_object()) {
        Some(al) => format!("{name} moving (generation {generation}): restores {cp}, losing attempt {}'s work", short_attempt(&al["lost_attempt"])),
        None => format!("{name} moving (generation {generation}, checkpoint {cp})"),
    }
}

#[cfg(test)]
mod t16;

#[cfg(test)]
mod tests {
    use super::*;

    /// The exit codes for the answers that aren't successes.
    #[test]
    fn exit_codes_follow_the_status() {
        for (status, code, want) in [
            (400, "malformed", 2),
            (404, "not_found", 2),
            (409, "docket_held", 2),
            (409, "already_ended", 2),
            (409, "stale_revision", 1),
            (409, "invalid_state", 2),
            (422, "invalid_spec", 2),
            (429, "admission_pressure", 2),
            (502, "outcome_unknown", 3),
            (503, "unavailable", 1),
            (500, "", 1),
        ] {
            assert_eq!(exit_code(status, code), want, "{status} {code}");
        }
    }

    /// A 429 is sent again after its wait with the same
    /// request, until it's taken or 30 s have gone; then exit 2 naming the
    /// request. Both routes' shapes give the wait.
    #[test]
    fn a_busy_hub_is_asked_again_for_up_to_30_s() {
        let busy = |ms: u64| Answer {
            status: 429,
            body: json!({ "error": { "code": "admission_pressure", "message": "Wheelhouse has 1000 runs waiting: try again in a few seconds.", "retry_after_ms": ms } }),
        };
        let legacy = |ms: u64| Answer {
            status: 429,
            body: json!({ "error": "acme/api has 200 runs waiting: try again in a few seconds", "code": "admission_pressure", "retry_after_ms": ms }),
        };
        let mut answers = vec![busy(5412), legacy(5088), busy(162), Answer { status: 202, body: json!({ "run": {} }) }].into_iter();
        let mut waits = Vec::new();
        let a = busy_retry(|| Ok(answers.next().unwrap()), "6029fe570537de3c5d8c36888c560915", true, true, |ms| waits.push(ms)).unwrap();
        assert_eq!((a.status, waits), (202, vec![5412, 5088, 162]));

        let mut sent = 0;
        let mut waits = Vec::new();
        let e = busy_retry(
            || {
                sent += 1;
                Ok(busy(6000))
            },
            "6029fe570537de3c5d8c36888c560915",
            true,
            false,
            |ms| waits.push(ms),
        )
        .unwrap_err();
        let Exit(code, msg) = e.downcast_ref::<Exit>().unwrap();
        assert_eq!((*code, waits.iter().sum::<u64>(), sent), (2, 30_000, 6));
        assert!(msg.as_deref().unwrap().ends_with("request 6029fe57 wasn't taken. Try again later with --request-id 6029fe570537de3c5d8c36888c560915"), "{msg:?}");

        // `wh start` has no `--request-id` flag.
        let e = busy_retry(|| Ok(legacy(31_000)), "6029fe570537de3c5d8c36888c560915", false, false, |_| {}).unwrap_err();
        let Exit(code, msg) = e.downcast_ref::<Exit>().unwrap();
        let msg = msg.as_deref().unwrap();
        assert_eq!(*code, 2);
        assert!(msg.contains("request 6029fe57 wasn't taken. Run the same wh start command again later."), "{msg}");
        assert!(!msg.contains("--request-id"), "{msg}");
    }

    fn m3(name: &str) -> Value {
        serde_json::from_str(&std::fs::read_to_string(format!("{}/tests/fixtures/execution/v1/m3/{name}.json", env!("CARGO_MANIFEST_DIR"))).unwrap()).unwrap()
    }

    /// `wh run why` (and `--preview`) prints the explanation's line
    /// and stage, each candidate with its reasons and slots, the permits and
    /// the queue: `m3/placement.json`'s explanation.
    #[test]
    fn why_says_the_explanation() {
        let e = &m3("placement")["explanation"];
        assert_eq!(
            why_text(e),
            "Waiting · other runs took the free slots first this pass (queue)\n    studio       worker not eligible: no capacity, permit exhausted\n    mbp          worker not eligible: missing tool, no source, permit exhausted\n    mini         worker not eligible: worker unreachable, permit exhausted\n  account claude: 6 of 6 in use\n  account codex: 2 of 2 in use\n  queued 660 s as normal, aged to interactive · 0 ahead of it in its flow\n"
        );
        let mut chosen = e.clone();
        chosen["candidates"][0] = json!({ "kind": "worker", "label": "studio", "eligible": true, "slots": [2, 8], "score": 61, "chosen": true });
        assert!(why_text(&chosen).contains("  → studio       worker eligible · 2 of 8 slots used · score 61\n"), "{}", why_text(&chosen));
    }

    /// `wh run start`'s placement (the default): a pin, a pool, auto;
    /// else auto for a Git workspace and this device for a folder; and a
    /// project as `--project` takes it.
    #[test]
    fn a_start_places_as_asked() {
        let none: Vec<String> = Vec::new();
        assert_eq!(placement_of(Some("a3c5"), false, None, true, &none), json!({ "mode": "pin", "worker": "a3c5" }));
        assert_eq!(placement_of(None, false, Some("mac"), true, &["gpu".into()]), json!({ "mode": "pool", "pool": "mac", "requires": ["gpu"] }));
        assert_eq!(placement_of(None, false, None, true, &none), json!({ "mode": "auto" }));
        assert_eq!(placement_of(None, true, None, false, &none), json!({ "mode": "auto" }));
        assert_eq!(placement_of(None, false, None, false, &[" ".into()]), json!({ "mode": "this_device" }));
        assert_eq!(project_arg("acme/api"), "repo:acme/api");
        assert_eq!(project_arg("repo:acme/api"), "repo:acme/api");
        assert_eq!(project_arg("/no/such/folder"), "folder:/no/such/folder");
    }

    /// `wh workers ls`'s columns (POOLS, SLOTS used/total, SEEN,
    /// BACKEND) and `show`, for `m3/feed.json`'s mbp.
    #[test]
    fn workers_read_in_full() {
        let f = m3("feed");
        let items = f["snapshot"].as_array().into_iter().flatten().flat_map(|p| p["response"]["body"]["items"].as_array().cloned().unwrap_or_default());
        let mbp = items.map(|i| i["object"].clone()).find(|o| o["label"] == "mbp").expect("mbp in feed.json's snapshot");
        assert_eq!(worker_line(&mbp), "mbp        host      active      current        mac          1/4     api      1");
        assert_eq!(worker_header().split_whitespace().collect::<Vec<_>>(), ["WORKER", "KIND", "STATE", "SEEN", "POOLS", "SLOTS", "BACKEND", "LIVE"]);
        let text = worker_text(&mbp);
        assert!(text.contains("    takes agent, reviewer · for acme/* · in mac · 4 at once · trust owner\n"), "{text}");
        assert!(text.contains("    macos · claude-code, codex\n"), "{text}");
        assert!(text.contains("    Rex 3f1c2b7a-5d4 · api · coverage complete\n"), "{text}");
        assert!(text.contains("    link: connection 3 · protocol 1.0 · 0 commands pending · 0 events held · 0 streams stopped\n"), "{text}");
        let unlimited = json!({ "label": "studio", "kind": "embedded", "state": "active", "observation": { "quality": "current", "age_ms": 0 }, "pools": [], "slots": null, "charged": 3, "runtimes": [], "attempts": [1, 2, 3] });
        assert_eq!(worker_line(&unlimited), "studio     embedded  active      current        -            3/-     -        3");
        let stale = json!({ "observation": { "quality": "stale", "age_ms": 40_000 } });
        assert_eq!(seen_words(&stale), "stale 40s");
        assert_eq!(
            grant_words(&json!({ "roles": ["agent"], "projects": ["acme/*"], "pools": ["mac"], "labels": ["gpu"], "max_slots": 4 })),
            "agent · for acme/* · in mac · labeled gpu · 4 at once"
        );
    }

    /// `wh workers invite --rotate` says to run `wh worker rotate` there.
    #[test]
    fn a_rotation_invite_says_to_rotate() {
        let v = json!({ "code": "whinv1_abc.ff", "expires_at": "2026-12-12T18:19:11.120Z", "rotates": "a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3", "control": { "fingerprint": "ff" } });
        let t = invite_text("mbp", &v);
        assert!(t.starts_with("A new key for mbp, good until 2026-12-12 18:19:11.120Z:\n  whinv1_abc.ff\nOn mbp: wh worker rotate\n"), "{t}");
    }

    /// A 502 `outcome_unknown` says the hub's words, the request ID
    /// and `wh run show <alias>`; with no run named, `wh run ls`.
    #[test]
    fn an_uncertain_start_names_its_request_and_run() {
        let f: Value = serde_json::from_str(&std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/execution/v1/api/unknown.json")).unwrap()).unwrap();
        let body = &f["legacy_route"]["body"];
        let said = uncertain_start(body, "00000000", |r| (r == "7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c").then(|| "D-57/r1".to_string()));
        assert_eq!(said, format!("{}\nrequest d799ea38: wh run show D-57/r1", body["error"].as_str().unwrap()));
        let said = uncertain_start(body, "00000000", |_| None);
        assert!(said.ends_with("request d799ea38: wh run show 7c1e5a0b"), "{said}");
        let said = uncertain_start(&json!({ "error": "Rex didn't answer", "code": "outcome_unknown" }), "abcdef01", |_| None);
        assert_eq!(said, "Rex didn't answer\nrequest abcdef01: wh run ls shows the runs");
    }

    /// `wh workers invite`'s TTL, and what it prints: the code once, the
    /// command to run on the worker, the key's fingerprint.
    #[test]
    fn an_invite_prints_its_code_once_with_what_to_run() {
        assert_eq!(
            [duration_s("15m"), duration_s("90s"), duration_s("1h"), duration_s("600"), duration_s("x"), duration_s("")],
            [Some(900), Some(90), Some(3600), Some(600), None, None]
        );
        let fp = "0123456789abcdef0123456789abcdef";
        let v = json!({ "invite": "0".repeat(32), "code": format!("whinv1_abc.{fp}"), "expires_at": "2026-12-12T18:19:11.120Z",
            "control": { "id": "c9f0f895fb98ab9159f51fd0297e236d", "fingerprint": fp, "endpoint": "https://studio.tail1.ts.net:7500" } });
        assert_eq!(
            invite_text("mbp", &v),
            format!(
                "Invite for mbp, good until 2026-12-12 18:19:11.120Z:\n  whinv1_abc.{fp}\nOn mbp: wh worker enroll --server https://studio.tail1.ts.net:7500\nIt asks for the code (or give --code - and pipe it in): it never goes on the command line. The control key's fingerprint is {fp}. The code is shown once: Wheelhouse keeps only its hash.\n"
            )
        );
    }

    /// `wh worker status` says each link, a drain, an error and the outbox.
    #[test]
    fn worker_status_says_each_link() {
        let v = json!({ "worker": "a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3", "live": 1, "controls": [
            { "endpoint": "https://studio.tail1.ts.net:7500", "label": "mbp", "enrollment": 2,
              "link": { "state": "linked", "draining": true, "last_exchange_ms": 4200 }, "outbox": { "unacked": 3, "full": false } },
            { "endpoint": "http://127.0.0.1:7501", "label": "mbp", "enrollment": 1, "stopped": "refused: This worker isn't enrolled here, or it was revoked.",
              "link": { "state": "stopped" }, "outbox": { "unacked": 20000, "full": true } },
        ] });
        assert_eq!(
            worker_status_text(&v),
            "Worker a3c5e7f9 · 1 live\n  https://studio.tail1.ts.net:7500 as mbp · linked · last exchange 4 s ago · enrollment 2\n    drained: it sends no new runs\n    3 events to send\n  http://127.0.0.1:7501 as mbp · stopped · enrollment 1\n    refused: This worker isn't enrolled here, or it was revoked.\n    outbox full (20000 events unsent): new runs are declined until it drains\n"
        );
        assert!(worker_status_text(&json!({ "worker": "a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3", "live": 0, "controls": [] })).contains("Not enrolled"));
    }

    #[test]
    fn a_started_agent_reads_as_before() {
        assert_eq!(started_line(&json!({ "docket": "D-3", "pane": "D-3", "others": 0 }), "Claude Code"), "Claude Code started in D-3: D-3");
        assert_eq!(started_line(&json!({ "docket": "D-3", "pane": "x", "others": 2, "run": "r" }), "Codex"), "Codex started in D-3: x, beside 2 other agents");
        // One this Mac sent the Studio: its docket is the Studio's.
        assert_eq!(
            started_line(&json!({ "docket": "S-4", "pane": "wheelhouse/S-4", "others": 0, "control": "studio" }), "Claude Code"),
            "Claude Code started in S-4 (on studio): wheelhouse/S-4"
        );
    }

    /// A run another control plane placed here, as `wh run ls` lists it.
    #[test]
    fn a_run_placed_here_by_the_studio_reads_as_its() {
        let e = json!({ "control": "ab", "name": "studio", "run": "0123456789abcdef0123456789abcdef", "attempt": 1, "pane": "wheelhouse/S-4", "state": "running", "since": "2026-12-13T10:20:30.000Z" });
        assert_eq!(elsewhere_line(&e), "  01234567.1 running   on studio · pane wheelhouse/S-4 · since 2026-12-13 10:20");
    }

    /// `wh run show` and `ls` say what the API gives: stalled.json's run.
    #[test]
    fn show_and_ls_read_a_run() {
        let f: Value = serde_json::from_str(&std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/execution/v1/api/stalled.json")).unwrap()).unwrap();
        let mut r = f["steps"][1]["run"].clone();
        r["permitted"] = json!(["retry", "resolve", "mark_lost"]);
        let text = show_text(&r);
        assert_eq!(
            text,
            "D-61/r1  uncertain  (run 6f8a0c2e, revision 9)\n    agent on D-61, requested 2026-12-12 20:00:00.000Z\n  D-61/r1.1  quarantined on mbp\n      why: stalled\n      seen: unknown: coverage failed\n  can: retry, resolve, mark-lost\n"
        );
        assert_eq!(ls_line(&r), "D-61/r1    uncertain          agent    mbp      2026-12-12 20:00");
        // With M3's placement: its line and stage.
        r["placement"] = m3("placement")["explanation"].clone();
        assert!(show_text(&r).contains("\n    Waiting · other runs took the free slots first this pass (queue)\n"), "{}", show_text(&r));
        // With M4's admitted results and finish_requested_at: both shown.
        r["finish_requested_at"] = json!("2026-12-13T11:20:00.000Z");
        r["results"] = json!([{
            "attempt": { "run": "6f8a0c2e000000000000000000000000", "n": 1 },
            "name": "draft",
            "version": 2,
            "marker": "READY_TO_POST",
            "files": [{ "path": ".tmp/review.json", "digest": "sha256:aa", "bytes": 42 }],
            "at": "2026-12-13T11:19:50.000Z",
        }]);
        let with_res = show_text(&r);
        assert!(with_res.contains("    finish requested 2026-12-13 11:20:00.000Z\n"), "{with_res}");
        assert!(with_res.contains("  result draft v2 (attempt 1, marker READY_TO_POST · 1 file · 2026-12-13 11:19:50.000Z)\n"), "{with_res}");
    }

    #[test]
    fn effect_and_lineage_formatting_and_attempt_ref_parsing() {
        let e = json!({
            "effect": "5ff69b3ad5bb7e468bc7b922752f60d2",
            "op_key": "build:D-40:open:pr:wh/D-40:v1",
            "kind": "pr_create",
            "controller": "build",
            "docket": "D-40",
            "repo": "acme/api",
            "target": "acme/api#88",
            "state": "unknown",
            "sends": 1,
            "revision": 3,
            "updated_at": "2026-12-13T11:30:00.000Z",
            "permitted": ["lookup", "resolve"],
            "lookups": [{ "at": "2026-12-13T11:32:00.000Z", "found": "failed", "detail": "HTTP 502" }],
        });
        assert_eq!(effect_line(&e), "5ff69b3a   unknown      pr create          D-40     1      2026-12-13 11:30 acme/api#88");
        let text = effect_text(&e);
        assert!(text.contains("5ff69b3a  unknown  (pr create, revision 3)\n"), "{text}");
        assert!(text.contains("  lookups:\n    2026-12-13 11:32:00.000Z  failed · HTTP 502\n"), "{text}");
        assert!(text.contains("  can: lookup, resolve\n"), "{text}");

        let lin = json!({
            "lineage": "build:D-40",
            "repo": "acme/api",
            "docket": "D-40",
            "label": "mbp",
            "generation": 2,
            "state": "parked",
            "reason": "checkpoint_mismatch",
            "last_writer": { "run": "6f8a0c2e000000000000000000000000", "n": 1 },
            "checkpoint": {
                "digest": "sha256:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
                "tip": "4a5b6c7890123456789012345678901234567890",
                "tree": "sha256:aa",
                "excluded": [{ "path": "target/debug", "why": "ignored" }],
                "creator": { "run": "6f8a0c2e000000000000000000000000", "n": 1 },
                "at": "2026-12-13T11:00:00.000Z",
            },
            "revision": 4,
        });
        let lt = lineage_text(&lin);
        assert!(lt.contains("build:D-40  parked  (generation 2, revision 4)\n"), "{lt}");
        assert!(lt.contains("    checkpoint: 12345678 @ 4a5b6c7 (by 6f8a0c2e.1, 2026-12-13 11:00:00.000Z)\n"), "{lt}");
        assert!(lt.contains("      target/debug (ignored)\n"), "{lt}");

        let prev = json!({
            "checkpoint": "sha256:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
            "tip": "4a5b6c7890123456789012345678901234567890",
            "excluded": [{ "path": "big.bin", "why": "oversized" }],
            "lost_attempt": { "run": "6f8a0c2e000000000000000000000000", "n": 2 },
        });
        let pt = lineage_preview_text("build:D-40", &prev);
        assert!(pt.contains("loses attempt 6f8a0c2e.2's uncheckpointed work (requires --accept-loss)"), "{pt}");
        assert!(pt.contains("    big.bin (oversized)\n"), "{pt}");

        assert_eq!(parse_attempt_ref("6f8a0c2e000000000000000000000000.2"), Some(json!({ "run": "6f8a0c2e000000000000000000000000", "n": 2 })));
        assert_eq!(parse_attempt_ref("6f8a0c2e000000000000000000000000.0"), None);
        assert_eq!(parse_attempt_ref("not-an-id.1"), None);
    }

    /// `wh lineage move --accept-loss` and `wh lineage restore`
    /// prompts name both the lost attempt and whose it was (alias, role, worker).
    #[test]
    fn r1_n4_lineage_loss_prompts_name_attempt_and_owner() {
        let lost = json!({ "run": "6f8a0c2e000000000000000000000000", "n": 2 });
        let lineage_view = json!({ "lineage": "build:D-40", "docket": "D-40", "label": "mbp" });
        let run_obj = json!({
            "run": {
                "alias": "D-40/r3",
                "docket": "D-40",
                "role": { "kind": "builder", "label": "Build builder" },
                "attempts": [{
                    "attempt": { "run": "6f8a0c2e000000000000000000000000", "n": 2 },
                    "alias": "D-40/r3.2",
                    "worker_label": "mbp"
                }]
            }
        });
        let al = json!({ "lost_attempt": lost });
        let mp = lineage_move_prompt("build:D-40", Some(&al), &lineage_view, Some(&run_obj));
        assert!(mp.contains("6f8a0c2e.2") && mp.contains("D-40/r3.2") && mp.contains("Build builder") && mp.contains("mbp"), "{mp}");

        let rp = lineage_restore_prompt("build:D-40", "wh/D-40", Some(&lost), &lineage_view, Some(&run_obj));
        assert!(rp.contains("wh/D-40") && rp.contains("6f8a0c2e.2") && rp.contains("D-40/r3.2") && rp.contains("Build builder") && rp.contains("mbp"), "{rp}");

        // Fallback when run lookup is unavailable still names attempt, docket, and worker.
        let rp_fallback = lineage_restore_prompt("build:D-40", "wh/D-40", Some(&lost), &lineage_view, None);
        assert!(rp_fallback.contains("6f8a0c2e.2") && rp_fallback.contains("D-40") && rp_fallback.contains("mbp"), "{rp_fallback}");
    }

    /// `collect_effect_pages` keeps the real `next` cursor when
    /// the page cap stops early instead of falsely reporting `null`.
    #[test]
    fn r1_n5_effect_ls_pages_truthfully_keeps_next() {
        let pages: [(&str, Option<&str>); 3] = [("e1", Some("e1")), ("e2", Some("e2")), ("e3", None)];
        let mut idx = 0usize;
        let (items, next) = collect_effect_pages::<()>(None, 2, |_| {
            let (id, n) = pages[idx];
            idx += 1;
            Ok((vec![json!({ "effect": id })], n.map(str::to_string)))
        })
        .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(next.as_deref(), Some("e2"), "stopped at page cap: must return truthful next cursor");

        // Resuming from `next` drains the final page and returns `None`.
        let (rest, end_next) = collect_effect_pages::<()>(next, 2, |cursor| {
            assert_eq!(cursor, Some("e2"));
            let (id, n) = pages[idx];
            idx += 1;
            Ok((vec![json!({ "effect": id })], n.map(str::to_string)))
        })
        .unwrap();
        assert_eq!(rest.len(), 1);
        assert_eq!(end_next, None);
    }

    #[test]
    fn s173_worker_key_algorithm_cli_formatting() {
        let pq_worker = json!({
            "worker": "0123456789abcdef0123456789abcdef",
            "label": "mbp",
            "kind": "host",
            "state": "active",
            "enrollment": 2,
            "key_algorithm": "mldsa65",
            "observation": { "quality": "current", "age_ms": 100 },
            "grant": { "roles": ["agent"], "projects": [], "pools": [], "labels": [], "trust": "owner" },
            "attempts": []
        });
        let wt = worker_text(&pq_worker);
        assert!(wt.contains("· key ML-DSA-65"), "{wt}");

        let ed_worker = json!({
            "worker": "0123456789abcdef0123456789abcdef",
            "label": "old-mac",
            "kind": "host",
            "state": "active",
            "enrollment": 1,
            "key_algorithm": "ed25519",
            "observation": { "quality": "current", "age_ms": 100 },
            "grant": { "roles": ["agent"], "projects": [], "pools": [], "labels": [], "trust": "owner" },
            "attempts": []
        });
        let wt_ed = worker_text(&ed_worker);
        assert!(wt_ed.contains("· key Ed25519 (legacy)"), "{wt_ed}");

        let status = json!({
            "worker": "0123456789abcdef0123456789abcdef",
            "key": "mldsa65:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
            "key_algorithm": "mldsa65",
            "boot": "fedcba9876543210fedcba9876543210",
            "backend": "socket",
            "live": 0,
            "controls": [{
                "control": "11111111111111111111111111111111",
                "endpoint": "https://studio.tailnet.ts.net:7500",
                "label": "mbp",
                "worker": "0123456789abcdef0123456789abcdef",
                "enrollment": 2,
                "key": "ed25519:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "link": { "state": "linked", "connection": 1, "draining": false },
                "outbox": { "unacked": 0, "limit": 1000, "full": false }
            }]
        });
        let st = worker_status_text(&status);
        assert!(st.contains("· key ML-DSA-65"), "{st}");
        assert!(st.contains("· control key Ed25519 (legacy)"), "{st}");
    }

    /// `wh workers ls`, `show`, `config`, and `wh worker status` render build
    /// commit/branch info and highlight commit skew without altering legacy
    /// fixtures lacking `config_report`.
    #[test]
    fn worker_cli_commit_skew_and_build_display() {
        let base_worker = |label: &str, kind: &str, report: Value| {
            json!({
                "worker": "a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3",
                "label": label,
                "kind": kind,
                "state": "active",
                "enrollment": 1,
                "revision": 2,
                "observation": { "quality": "current", "age_ms": 0 },
                "pools": [],
                "slots": 4,
                "charged": 0,
                "runtimes": [{ "instance": "3f1c2b7a-5d4", "boot": "b1", "backend": "api", "coverage": { "coverage": "complete" }, "quarantined": false }],
                "grant": { "roles": ["agent"], "projects": [], "pools": [], "labels": [], "max_slots": 4, "trust": "owner" },
                "attempts": [],
                "config_report": report,
            })
        };
        let studio = base_worker("studio", "embedded", json!({ "version": "0.1.0", "commit": "f231cc413a", "branch": "main" }));
        let mbp_skew = base_worker("mbp", "host", json!({ "version": "0.1.0", "commit": "b1c7cf6999", "branch": "main" }));
        let mbp_same = base_worker("air", "host", json!({ "version": "0.1.0", "commit": "f231cc413a", "branch": "main" }));
        let mbp_legacy = base_worker("mini", "host", json!({ "version": "0.1.0" }));

        let list_body = json!({ "workers": [&studio, &mbp_skew, &mbp_same, &mbp_legacy], "control_commit": "f231cc413a" });
        assert_eq!(control_commit_from_workers(&list_body), Some("f231cc413a"));
        // Falls back to embedded worker's commit when control_commit is absent.
        assert_eq!(control_commit_from_workers(&json!({ "workers": [&studio, &mbp_skew] })), Some("f231cc413a"));

        // `wh workers ls` skew markers
        assert!(!worker_line_with_control(&studio, Some("f231cc413a")).contains("outdated"));
        assert!(!worker_line_with_control(&mbp_same, Some("f231cc413a")).contains("outdated"));
        assert!(worker_line_with_control(&mbp_skew, Some("f231cc413a")).ends_with("  [outdated: b1c7cf6]"));
        assert!(worker_line_with_control(&mbp_legacy, Some("f231cc413a")).ends_with("  [outdated: legacy]"));

        // `wh workers show` Build line + skew warning
        let shown_skew = worker_text_with_control(&mbp_skew, Some("f231cc413a"));
        assert!(shown_skew.contains("    Build: 0.1.0 (b1c7cf6999 on main)\n"), "{shown_skew}");
        assert!(shown_skew.contains("    WARNING: build commit b1c7cf6999 differs from control plane (f231cc413a); on mbp: git pull && just update\n"), "{shown_skew}");

        let shown_same = worker_text_with_control(&mbp_same, Some("f231cc413a"));
        assert!(shown_same.contains("    Build: 0.1.0 (f231cc413a on main)\n"), "{shown_same}");
        assert!(!shown_same.contains("WARNING:") && !shown_same.contains("NOTE:"), "{shown_same}");

        let shown_legacy = worker_text_with_control(&mbp_legacy, Some("f231cc413a"));
        assert!(shown_legacy.contains("    Build: 0.1.0 (commit not reported)\n"), "{shown_legacy}");
        assert!(shown_legacy.contains("    NOTE: build does not report its commit (control plane is f231cc413a); on mini: git pull && just update\n"), "{shown_legacy}");

        // `wh workers config` build line includes commit
        let cfg = json!({
            "label": "mbp",
            "revision": 1,
            "desired": {},
            "effective": {},
            "locked_keys": [],
            "report": {
                "applied_revision": 1,
                "local": {},
                "effective": {},
                "version": "0.1.0",
                "commit": "b1c7cf6999",
                "branch": "main",
                "rex_backend": "api",
                "rex_reason": "unix socket"
            }
        });
        let cfg_text = worker_config_text(&cfg);
        assert!(cfg_text.contains("  build: 0.1.0 (b1c7cf6999 on main) · rex: api (unix socket)\n"), "{cfg_text}");

        // `wh worker status` shows local Build line
        let st = json!({
            "worker": "a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3",
            "version": "0.1.0",
            "commit": "f231cc413a",
            "branch": "main",
            "live": 0,
            "controls": []
        });
        let st_text = worker_status_text(&st);
        assert!(st_text.contains("  Build: 0.1.0 (f231cc413a) · main\n"), "{st_text}");
    }
}
