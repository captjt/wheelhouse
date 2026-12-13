//! `wh run`, `wh workers` and `wh worker` (docs/fleet-v2.md §9.5): the
//! owner API from a shell, and `wh start`'s request ID and uncertain
//! outcome (§7.2).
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
        #[arg(short = 'C', long, default_value = ".", value_hint = clap::ValueHint::DirPath)]
        dir: String,
        #[arg(long)]
        title: Option<String>,
        /// The worker to run it on, by label or ID (wh workers ls).
        #[arg(long, add = complete::workers(), conflicts_with = "auto")]
        on: Option<String>,
        /// Let the control plane place it. Without --on or --auto, it runs
        /// on this Mac, where its folder is.
        #[arg(long)]
        auto: bool,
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
    /// Runs: the live ones (--all: every one), newest first.
    Ls {
        #[arg(long, add = complete::dockets())]
        docket: Option<String>,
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
    /// Invite a Mac to enroll as a worker here: prints a one-use code,
    /// once (it lasts 15 minutes; only its hash is kept).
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
        /// A provider's pool (after M5).
        #[arg(long)]
        pool: Option<String>,
        /// Invite a provider instead of a host (after M5).
        #[arg(long)]
        provider: bool,
        /// How long the code lasts: `15m`, `90s`, `1h`.
        #[arg(long, default_value = "15m")]
        ttl: String,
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

/// `wh worker` (§9.5): this Mac's worker, as another control plane's.
#[derive(Subcommand)]
pub enum WorkerCmd {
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
    /// What this Mac's worker is enrolled with, and how each link is.
    Status {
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

/// §9.5's exit code for an answer that isn't a success.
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
        RunCmd::Start { codex, agy, pi, docket, dir, title, on, auto, request_id, wait, json: json_out, prompt } => {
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
            let path = std::fs::canonicalize(&dir).map(|p| p.to_string_lossy().into_owned()).unwrap_or(dir);
            let placement = match (on, auto) {
                (Some(w), _) => json!({ "mode": "pin", "worker": worker_id(&w, json_out)? }),
                (None, true) => json!({ "mode": "auto" }),
                (None, false) => json!({ "mode": "this_device" }),
            };
            let target = match docket {
                Some(d) => json!({ "kind": "docket", "docket": crate::normalize(&d) }),
                None => json!({ "kind": "new_docket" }),
            };
            let mut spec =
                json!({ "v": 1, "target": target, "role": { "kind": "agent" }, "agent": { "app": app }, "workspace": { "kind": "folder", "path": path }, "placement": placement });
            if !prompt.trim().is_empty() {
                spec["prompt"] = json!({ "text": prompt });
            }
            if let Some(t) = title {
                spec["title"] = json!(t);
            }
            let id = request_id.map(|r| r.trim().to_ascii_lowercase()).unwrap_or_else(new_id);
            let body = json!({ "v": 1, "request_id": id, "spec": spec });
            // Its first 8 characters, whatever was typed (review r1, E7).
            let short: String = id.chars().take(8).collect();
            let a = busy_retry(
                || ask("POST", "/api/v1/runs", &[], Some(&body), json_out, &format!("request {short}; wh run ls shows the runs")),
                &id,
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
        RunCmd::Ls { docket, all, json: json_out } => ls(docket, all, json_out),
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
    }
}

/// How long `wh run start` and `wh start` keep sending a request that
/// was answered 429 (§20.3).
pub const BUSY_FOR: Duration = Duration::from_secs(30);

/// How long a 429 asks to wait: `retry_after_ms` in the owner API's
/// error, or in the legacy route's body.
fn retry_ms(body: &Value) -> Option<u64> {
    body["error"]["retry_after_ms"].as_u64().or_else(|| body["retry_after_ms"].as_u64())
}

/// §20.3: on a 429, wait what it asks and send the same request again (the
/// same request ID), for up to [`BUSY_FOR`] in all, saying `Wheelhouse is
/// busy: trying again in 6 s`. Still busy: exit 2 with the request ID. Any
/// other answer is the caller's. `wait` sleeps (a test's doesn't).
fn busy_retry(mut send: impl FnMut() -> Result<Answer>, request: &str, json_out: bool, mut wait: impl FnMut(u64)) -> Result<Answer> {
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
            return Err(exit(
                2,
                (!json_out).then(|| {
                    format!("{}\nWheelhouse was busy for {} s: request {short} wasn't taken. Try again later with --request-id {request}", a.message(), BUSY_FOR.as_secs())
                }),
            ));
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

fn ls(docket: Option<String>, all: bool, json_out: bool) -> Result<()> {
    let mut q = format!("status={}&limit=200", if all { "all" } else { "live" });
    if let Some(d) = &docket {
        q.push_str(&format!("&docket={}", seg(&crate::normalize(d))));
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
        println!("{}", if all { "No runs yet." } else { "No live runs. wh run ls --all shows every one." });
    }
    for r in &runs {
        println!("{}", ls_line(r));
    }
    if !elsewhere.is_empty() {
        println!("Placed on this Mac by another control plane (wh run show RUN asks it):");
        for e in &elsewhere {
            println!("{}", elsewhere_line(e));
        }
    }
    Ok(())
}

/// A run another control plane placed on this Mac, as its worker's journal
/// has it (S9): run and attempt, state, whose, pane, since.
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
    format!("{:<10} {:<18} {:<8} {:<8} {}", r["alias"].as_str().unwrap_or("?"), status, r["role"]["kind"].as_str().unwrap_or("?"), worker, when)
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
    if let Some(t) = r["queue"]["text"].as_str() {
        out.push_str(&format!("    waiting: {t}\n"));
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
            out.push_str(&format!(
                "      ended {}: {}{exit}, {}\n",
                e.get("outcome").and_then(Value::as_str).unwrap_or("?").replace('_', " "),
                e.get("reason").and_then(Value::as_str).unwrap_or("?").replace('_', " "),
                e.get("at").and_then(Value::as_str).unwrap_or("").replace('T', " ")
            ));
        }
    }
    let can: Vec<String> = r["permitted"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|p| p.replace('_', "-")).collect();
    if !can.is_empty() {
        out.push_str(&format!("  can: {}\n", can.join(", ")));
    }
    out
}

/// A command on a run (§9.5): its revision read first, then the command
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
                println!("{alias} {status}");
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

/// Follow a run (§9.5): a line for each change, until it ends; with
/// `until_bound`, until its agent runs (`--wait`).
fn follow(run: &str, json_out: bool, until_bound: bool) -> Result<()> {
    let path = format!("/api/v1/runs/{}", seg(run));
    let mut last = String::new();
    loop {
        let a = ask("GET", &path, &[], None, json_out, "")?;
        if !a.ok() {
            return Err(refused(&a, json_out));
        }
        let r = &a.body;
        let phase = current_attempt(r).and_then(|x| x["phase"].as_str()).unwrap_or("");
        let now = format!("{} {phase} {}", r["status"].as_str().unwrap_or(""), r["outcome"].as_str().unwrap_or(""));
        if now != last {
            if json_out {
                println!("{r}");
            } else {
                println!("{}", ls_line(r));
            }
            last = now;
        }
        let status = r["status"].as_str().unwrap_or("");
        let bound = matches!(status, "running" | "waiting" | "suspended" | "finishing");
        if status == "ended" {
            return match r["outcome"].as_str() {
                Some("exited" | "completed") => Ok(()),
                _ => Err(exit(4, None)),
            };
        }
        if until_bound && bound {
            return Ok(());
        }
        if until_bound && status == "uncertain" {
            let alias = r["alias"].as_str().unwrap_or(run);
            return Err(exit(3, (!json_out).then(|| format!("{alias}'s start is uncertain: wh run show {alias} says what Wheelhouse finds"))));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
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
            }
            for w in &ws {
                println!("{}", worker_line(w));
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
            let w = &a.body;
            println!("{}", worker_line(w));
            println!("    {} · trust {}", w["worker"].as_str().unwrap_or_default(), w["grant"]["trust"].as_str().unwrap_or("?"));
            if let Some(c) = w["capabilities"].as_object() {
                let agents: Vec<&str> = c.get("agents").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
                println!("    {} · {}", c.get("os").and_then(Value::as_str).unwrap_or("?"), agents.join(", "));
            }
            if let Some(at) = w["last_seen_at"].as_str() {
                println!("    last heard {}", at.replace('T', " "));
            }
            for x in w["live"].as_array().into_iter().flatten() {
                let pane = x["binding"]["block"].as_str().map(|b| format!(" · pane {b}")).unwrap_or_default();
                println!("  {}  {}{pane}", x["alias"].as_str().unwrap_or("?"), x["phase"].as_str().unwrap_or("?").replace('_', " "));
            }
            Ok(())
        }
        _ => unreachable!("handled by workers_m2"),
    }
}

/// `wh workers invite|drain|undrain|revoke` (§9.5, M2).
fn workers_m2(cmd: WorkersCmd) -> Result<()> {
    match cmd {
        WorkersCmd::Invite { name, projects, roles, slots, pool, provider, ttl, json: json_out } => {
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
            if let Some(p) = pool {
                grant["pools"] = json!([p]);
            }
            let body = json!({ "label": name, "kind": if provider { "provider" } else { "host" }, "grant": grant, "ttl_s": ttl_s });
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
    let a = ask("GET", &format!("/api/v1/workers/{}", seg(worker)), &[], None, json_out, "")?;
    if !a.ok() {
        return Err(refused(&a, json_out));
    }
    let id = a.body["worker"].as_str().unwrap_or(worker).to_string();
    let enrollment = a.body["enrollment"].as_u64().unwrap_or(1);
    let body = json!({ "command_id": new_id(), "action": action, "expected_enrollment": enrollment, "reason": reason });
    let a = ask("POST", &format!("/api/v1/workers/{}/commands", seg(&id)), &[], Some(&body), json_out, &format!("wh workers show {worker} shows it"))?;
    if !a.ok() {
        return Err(refused(&a, json_out));
    }
    if json_out {
        println!("{}", a.body);
    } else {
        let done = match action {
            "drain" => "is draining: it gets no new runs",
            "undrain" => "takes runs again",
            _ => "is revoked: its key stops working, and its live runs go uncertain until they're settled",
        };
        println!("{} {done}.", a.body["label"].as_str().unwrap_or(worker));
    }
    Ok(())
}

/// `wh worker enroll|status|leave` (§9.5): this hub's worker.
pub fn worker(cmd: WorkerCmd) -> Result<()> {
    match cmd {
        WorkerCmd::Enroll { server, code, name, json: json_out } => {
            // V14b: the code never goes in argv, where `ps` shows it.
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
            Ok(())
        }
        WorkerCmd::Status { json: json_out } => {
            let a = ask("GET", "/api/v1/worker", &[], None, json_out, "")?;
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

/// What `wh worker status` prints.
pub fn worker_status_text(v: &Value) -> String {
    let mut out = format!("Worker {} · {} live\n", v["worker"].as_str().map(|w| &w[..8.min(w.len())]).unwrap_or("?"), v["live"].as_u64().unwrap_or(0));
    let cs = v["controls"].as_array().cloned().unwrap_or_default();
    if cs.is_empty() {
        out.push_str("  Not enrolled with another control plane (wh worker enroll).\n");
    }
    for c in cs {
        let l = &c["link"];
        let state = l["state"].as_str().filter(|s| !s.is_empty()).unwrap_or(if c["stopped"].is_string() { "stopped" } else { "starting" });
        let ago = l["last_exchange_ms"].as_u64().map(|ms| format!(" · last exchange {} s ago", ms / 1000)).unwrap_or_default();
        out.push_str(&format!("  {} as {} · {state}{ago} · enrollment {}\n", c["endpoint"].as_str().unwrap_or("?"), c["label"].as_str().unwrap_or("?"), c["enrollment"]));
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
    out
}

/// One worker in `wh workers ls`: label, kind, state, what's seen of it,
/// its live attempts and its slots.
pub fn worker_line(w: &Value) -> String {
    let total = w["capacity"]["slots_total"].as_u64().unwrap_or(0);
    let slots = if total >= u32::MAX as u64 { "no slot limit".to_string() } else { format!("{} of {total} slots free", w["capacity"]["slots_free"].as_u64().unwrap_or(0)) };
    let n = w["attempts"].as_array().map_or(0, Vec::len);
    format!(
        "{:<8} {:<9} {:<9} {:<12} {n} live · {slots}",
        w["label"].as_str().unwrap_or("?"),
        w["kind"].as_str().unwrap_or("?"),
        w["state"].as_str().unwrap_or("?"),
        w["observation"]["quality"].as_str().unwrap_or("?")
    )
}

/// `wh start` (§7.2): the legacy route, with a request ID made for this
/// invocation in `x-wh-request-id`. Its 200 prints as before. On 502
/// `outcome_unknown` (or a hub that went quiet after the request went
/// out), it says the request ID and the command that shows the run, and
/// exits 3.
pub fn start(body: &Value, label: &str) -> Result<()> {
    let id = new_id();
    let short = id[..8].to_string();
    // Longer than Rex may take to open the pane (30 s), so its outcome is
    // said here, not a timeout. A 429 is sent again with the same request
    // ID (§20.3).
    let send = || -> Result<Answer> {
        match client::call_with("POST", "/api/agents/start", &[(REQUEST_ID_HEADER, &id)], Some(body), Duration::from_secs(50)) {
            Ok((status, bytes)) => Ok(Answer { status, body: serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned())) }),
            Err(e) if e.downcast_ref::<client::AfterSend>().is_some() => Err(exit(3, Some(format!("{e}. The agent may have started: request {short}; wh run ls shows the runs")))),
            Err(e) => Err(e),
        }
    };
    let a = busy_retry(send, &id, false, |ms| std::thread::sleep(Duration::from_millis(ms)))?;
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
    // A start this Mac sent the Studio (S9): its docket is the Studio's.
    let whose = v["control"].as_str().map(|c| format!(" (on {c})")).unwrap_or_default();
    format!("{label} started in {}{whose}: {}{beside}", v["docket"].as_str().unwrap_or("?"), v["pane"].as_str().unwrap_or("?"))
}

/// What `wh start` says of a start whose outcome isn't known (§7.2's 502):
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

#[cfg(test)]
mod tests {
    use super::*;

    /// §9.5's exit codes for the answers that aren't successes.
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

    /// §20.3's callers: a 429 is sent again after its wait with the same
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
        let a = busy_retry(|| Ok(answers.next().unwrap()), "6029fe570537de3c5d8c36888c560915", true, |ms| waits.push(ms)).unwrap();
        assert_eq!((a.status, waits), (202, vec![5412, 5088, 162]));

        let mut sent = 0;
        let mut waits = Vec::new();
        let e = busy_retry(
            || {
                sent += 1;
                Ok(busy(6000))
            },
            "6029fe570537de3c5d8c36888c560915",
            false,
            |ms| waits.push(ms),
        )
        .unwrap_err();
        let Exit(code, msg) = e.downcast_ref::<Exit>().unwrap();
        assert_eq!((*code, waits.iter().sum::<u64>(), sent), (2, 30_000, 6));
        assert!(msg.as_deref().unwrap().ends_with("request 6029fe57 wasn't taken. Try again later with --request-id 6029fe570537de3c5d8c36888c560915"), "{msg:?}");
    }

    /// §7.2: a 502 `outcome_unknown` says the hub's words, the request ID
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
    /// command to run on the worker, the key's fingerprint (M2-A).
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
        // One this Mac sent the Studio (S9): its docket is the Studio's.
        assert_eq!(
            started_line(&json!({ "docket": "S-4", "pane": "wheelhouse/S-4", "others": 0, "control": "studio" }), "Claude Code"),
            "Claude Code started in S-4 (on studio): wheelhouse/S-4"
        );
    }

    /// S9: a run another control plane placed here, as `wh run ls` lists it.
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
    }
}
