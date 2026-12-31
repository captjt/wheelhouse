//! Mac notifications for what needs you: an agent waiting on a prompt or
//! failed, and a message to you. `WH_NOTIFY=off` turns them off.
//!
//! Each waits two seconds and is dropped if it resolved meanwhile. While
//! rex-inbox runs, it already notifies for prompts and failures, so
//! Wheelhouse notifies only for its own messages.
//!
//! While Wheelhouse.app listens (`/api/events?client=mac`), it gets each as a
//! `notify` event and posts it, with actions (Approve, a reply, Post); the
//! hub posts nothing itself. Otherwise, with terminal-notifier on PATH, a
//! click opens the docket; without it, osascript posts it.

use serde_json::Value;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::hub::Shared;

const GRACE: Duration = Duration::from_secs(2);
const BURST: usize = 5;
const WINDOW: Duration = Duration::from_secs(30);

/// Whether notifications and push are enabled: `WH_NOTIFY` wins over
/// `notify.enabled` in `settings.json`, defaulting to `true`.
pub fn enabled() -> bool {
    if let Ok(v) = std::env::var("WH_NOTIFY") {
        return !(v == "off" || v == "0" || v.eq_ignore_ascii_case("false"));
    }
    crate::settings::get_setting(&["notify", "enabled"]).and_then(|v| v.as_bool()).unwrap_or(true)
}

pub async fn run(shared: Shared) {
    let mut rx = shared.lock().events.subscribe();
    let mut recent: VecDeque<Instant> = VecDeque::new();
    let mut recent_peers: std::collections::HashMap<String, VecDeque<Instant>> = std::collections::HashMap::new();
    loop {
        let ev = match rx.recv().await {
            Ok(ev) => ev,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(_) => return,
        };
        if !enabled() {
            continue;
        }
        let kind = ev["type"].as_str().unwrap_or_default();
        if kind != "needs" && kind != "review" && kind != "build" && kind != "turn" && !(kind == "message" && ev["to"] == "me") {
            continue;
        }
        // rex-inbox says this Mac's own prompts; it can't see another Mac's
        // or a Fleet v2 remote worker's.
        let remote = kind == "needs" && (ev["node"].is_string() || ev["binding"].is_string());
        if kind == "needs" && !remote && rex_inbox_running() {
            continue;
        }
        let shared = shared.clone();
        // Another Mac's or worker's have their own budget: they never crowd out
        // this Mac's, and one can't crowd out another either.
        let bucket = ev["node"].as_str().or_else(|| ev["worker"].as_str()).unwrap_or_default();
        let recent = if remote { recent_peers.entry(bucket.to_string()).or_default() } else { &mut recent };
        while recent.front().is_some_and(|t| t.elapsed() > WINDOW) {
            recent.pop_front();
        }
        if recent.len() >= BURST {
            continue;
        }
        recent.push_back(Instant::now());
        tokio::spawn(async move {
            tokio::time::sleep(GRACE).await;
            if let Some(n) = still_due(&shared, &ev) {
                let app = {
                    let core = shared.lock();
                    let _ = core.events.send(n.event());
                    core.mac_apps.load(std::sync::atomic::Ordering::SeqCst) > 0
                };
                if !app {
                    let url = format!("http://{}{}", crate::server::http_addr().map(|a| a.to_string()).unwrap_or_else(|| "127.0.0.1:7500".into()), n.path);
                    post(&n.title, &n.subtitle, &n.body, &url, &n.group).await;
                }
            }
        });
    }
}

/// A notification: what, where, and the app's path to open on a click.
pub struct Note {
    pub title: String,
    pub subtitle: String,
    pub body: String,
    pub path: String,
    pub group: String,
    /// What it's about, for the actions Wheelhouse.app offers on it: the
    /// event's type, its docket, and a message's id or a review's PR.
    pub kind: &'static str,
    pub docket: Option<String>,
    pub message: Option<i64>,
    pub key: Option<String>,
    /// Its sound, as a sound pack's category (CESP: openpeon.com/spec):
    /// `input.required` when it waits on you, `task.complete` when work
    /// finished, `task.error` when it failed or stalled. Wheelhouse.app
    /// plays one from the pack you picked, if you picked one.
    pub sound: &'static str,
    /// What an answer from the banner must match: a prompt as it was shown
    /// (record, time, words), or the checked review's digest.
    pub seen: Value,
}

impl Note {
    /// The `notify` event Wheelhouse.app posts.
    pub fn event(&self) -> Value {
        serde_json::json!({
            "type": "notify",
            "kind": self.kind,
            "title": self.title,
            "subtitle": self.subtitle,
            "body": self.body,
            "group": self.group,
            "docket": self.docket,
            "message": self.message,
            "key": self.key,
            "sound": self.sound,
            "seen": self.seen,
        })
    }
}

/// The notification, if what it's about still needs you.
pub fn still_due(shared: &Shared, ev: &Value) -> Option<Note> {
    let core = shared.lock();
    let base = "";
    match ev["type"].as_str()? {
        // A Fleet v2 remote worker's agent (`control::live`), identified by its binding.
        "needs" if ev["binding"].is_string() => {
            use crate::execution::binding::BindingState;
            use crate::execution::state::AttemptPhase;
            use rusqlite::OptionalExtension;
            let binding = crate::execution::ids::BindingId::parse(ev["binding"].as_str()?).ok()?;
            let c = core.store.conn();
            let agent = crate::control::live::agent(c, binding).ok()??;
            if !matches!(agent.phase, AttemptPhase::Running | AttemptPhase::Waiting) {
                return None;
            }
            match (crate::control::store::run(c, agent.run).ok()?, crate::control::store::binding(c, binding).ok()?) {
                (Some(run), Some(row)) => {
                    if run.current_n != Some(agent.attempt.n) || row.state == BindingState::Released {
                        return None;
                    }
                }
                _ => {
                    // Adopted remote hand-opened panes (`unmanaged.v1`) live in
                    // `exec_adopted_panes` with `attempt.n == 0` and no `exec_runs` /
                    // `exec_bindings` rows.
                    let active_adopted: bool =
                        c.query_row("SELECT EXISTS(SELECT 1 FROM exec_adopted_panes WHERE binding_id = ?1 AND ended_at IS NULL)", [binding.hex()], |r| r.get(0)).unwrap_or(false);
                    if !active_adopted {
                        return None;
                    }
                }
            }
            let w = crate::control::store::worker(c, agent.worker).ok()??;
            if !matches!(w.state.as_str(), "active" | "draining") {
                return None;
            }
            let docket = ev["docket"].as_str()?;
            if docket != agent.docket {
                return None;
            }
            let view = core.live.get(binding)?;
            let want_what = ev["what"].as_str()?;
            let want_at = ev["updated_at"].as_str();
            let strip_hidden = |s: &str| -> String { s.chars().filter(|ch| !crate::approve::hidden(*ch)).collect() };
            let (what, body, sound, seen) = if want_what == "error" {
                if view.state.as_deref() != Some("error") || view.state_since.as_deref() != want_at {
                    return None;
                }
                ("failed".to_string(), String::new(), "task.error", Value::Null)
            } else if want_what == "blocked" {
                if let Some(p) = view.prompt.as_ref().filter(|_| crate::approve::answers(&agent.app)) {
                    if Some(p.updated_at.as_str()) != want_at {
                        return None;
                    }
                    let what = if p.kind.is_empty() { "waits on you".to_string() } else { format!("waits on you ({})", p.kind) };
                    let body = p.words.as_deref().map(strip_hidden).unwrap_or_default();
                    let w_obs: Option<String> =
                        c.query_row("SELECT obs_quality FROM exec_workers WHERE worker_id = ?1", [agent.worker.hex()], |r| r.get(0)).optional().ok().flatten();
                    let a_obs: Option<String> = c
                        .query_row("SELECT obs_quality FROM exec_attempts WHERE run_id = ?1 AND n = ?2", rusqlite::params![agent.run.hex(), agent.attempt.n], |r| r.get(0))
                        .optional()
                        .ok()
                        .flatten();
                    let reachable = w_obs.as_deref() != Some("unreachable") && a_obs.as_deref() != Some("unreachable");
                    let short = reachable && crate::approve::plain(p.words.as_deref()) && crate::approve::short(p.words.as_deref());
                    let seen = if short {
                        serde_json::json!({
                            "record": p.record,
                            "updated_at": p.updated_at,
                            "msg": p.words.as_deref().map(strip_hidden),
                            "digest": p.digest.as_str(),
                            "binding": binding.hex(),
                            "generation": agent.generation,
                        })
                    } else {
                        Value::Null
                    };
                    (what, body, "input.required", seen)
                } else {
                    if view.state.as_deref() != Some("blocked") || view.state_since.as_deref() != want_at {
                        return None;
                    }
                    ("waits on you".to_string(), String::new(), "input.required", Value::Null)
                }
            } else {
                return None;
            };
            let title = core.store.state(docket).ok()??.title;
            let app = crate::mirror::app_name(&agent.app).to_string();
            let worker = ev["worker"].as_str().filter(|s| !s.is_empty()).unwrap_or(&agent.worker_label);
            Some(Note {
                title: format!("{app} on {worker} {what}"),
                subtitle: format!("{docket} · {title}"),
                body,
                path: format!("{base}/#/d/{docket}"),
                group: format!("wh-{docket}"),
                kind: "needs",
                docket: Some(docket.to_string()),
                message: None,
                key: None,
                sound,
                seen,
            })
        }
        "needs" => {
            let block = ev["block"].as_str()?;
            let p = core.mirror.panes.get(block)?;
            let h = p.headline()?;
            if h.state != ev["what"].as_str()? || h.updated_at.as_deref() != ev["updated_at"].as_str() {
                return None;
            }
            let docket = ev["docket"].as_str()?.to_string();
            let title = core.store.state(&docket).ok()??.title;
            let app = crate::mirror::app_name(p.app().unwrap_or("agent")).to_string();
            let what = if h.state == "error" { "failed".to_string() } else { h.kind.clone().map(|k| format!("waits on you ({k})")).unwrap_or("waits on you".into()) };
            let msg = p.prompt_msg(h);
            Some(Note {
                title: format!("{app} {what}"),
                subtitle: format!("{docket} · {title}"),
                body: msg.clone().unwrap_or_default(),
                path: format!("{base}/#/d/{docket}"),
                group: format!("wh-{docket}"),
                kind: "needs",
                docket: Some(docket),
                message: None,
                key: None,
                sound: if h.state == "error" { "task.error" } else { "input.required" },
                // Approve and Deny on the banner only for a prompt it shows
                // whole; otherwise it opens the docket, where it's shown in full.
                seen: if crate::agents::live(&core, &p.block_id).is_some_and(|l| l.short) {
                    serde_json::json!({ "record": h.id, "updated_at": h.updated_at, "msg": msg.or_else(|| h.title.clone()), "block": p.block_id })
                } else {
                    Value::Null
                },
            })
        }
        // An agent answered what you sent it from the app (or a remote worker turn finished).
        "turn" => {
            let docket = ev["docket"].as_str()?.to_string();
            let st = core.store.state(&docket).ok()??;
            // The agent that answered: prefer explicit remote `app` / binding,
            // falling back to local `st.agents` by block.
            let block = ev["block"].as_str();
            let remote_app = ev["app"].as_str().filter(|s| !s.is_empty()).map(str::to_string).or_else(|| {
                ev["binding"]
                    .as_str()
                    .and_then(|h| crate::execution::ids::BindingId::parse(h).ok())
                    .and_then(|b| crate::control::live::agent(core.store.conn(), b).ok().flatten())
                    .map(|a| a.app)
            });
            let app = remote_app
                .as_deref()
                .map(|a| crate::mirror::app_name(a).to_string())
                .or_else(|| {
                    st.agents
                        .iter()
                        .rev()
                        .find(|a| Some(a.agent.block.as_str()) == block)
                        .map(|a| &a.agent)
                        .or(st.agent.as_ref())
                        .map(|a| crate::mirror::app_name(&a.app).to_string())
                })
                .unwrap_or_else(|| "The agent".into());
            let worker = ev["worker"].as_str().filter(|s| !s.is_empty());
            let title = match worker {
                Some(w) => format!("{app} on {w} replied"),
                None => format!("{app} replied"),
            };
            let raw_text = ev["text"].as_str().unwrap_or_default();
            let body = if ev["binding"].is_string() { raw_text.chars().filter(|ch| !crate::approve::hidden(*ch)).collect() } else { raw_text.to_string() };
            Some(Note {
                title,
                subtitle: format!("{docket} · {}", st.title),
                body,
                path: format!("{base}/#/d/{docket}"),
                group: format!("wh-{docket}"),
                kind: "turn",
                docket: Some(docket),
                message: None,
                key: None,
                sound: "task.complete",
                seen: Value::Null,
            })
        }
        "message" => {
            let m = core.store.message(ev["id"].as_i64()?).ok()??;
            if m.status != "open" {
                return None;
            }
            let from = crate::messages::view(&core, &m)["from_app"].as_str().map(str::to_string).unwrap_or(m.from_addr.clone());
            let title = if m.options.is_empty() { format!("{from} wrote to you") } else { format!("{from} asks you") };
            let sub = [m.docket.clone(), m.subject.clone()].into_iter().flatten().collect::<Vec<_>>().join(" · ");
            let url = m.docket.as_ref().map(|d| format!("{base}/#/d/{d}")).unwrap_or(format!("{base}/#/inbox"));
            Some(Note {
                title,
                subtitle: sub,
                body: m.body.lines().next().unwrap_or_default().to_string(),
                path: url,
                group: format!("wh-msg-{}", m.id),
                kind: "message",
                docket: m.docket.clone(),
                message: Some(m.id),
                key: None,
                sound: "input.required",
                seen: Value::Null,
            })
        }
        "build" => {
            let docket = ev["docket"].as_str()?.to_string();
            let a = core.build.attention.get(&docket)?;
            if a.kind != ev["kind"].as_str()? {
                return None;
            }
            let title = core.store.state(&docket).ok()??.title;
            Some(Note {
                title: format!(
                    "Build {}",
                    match a.kind.as_str() {
                        "blocked" => "is blocked",
                        "stalled" => "stalled",
                        "start-failed" => "didn't start",
                        "pane-closed" => "lost a pane",
                        _ => "needs you",
                    }
                ),
                subtitle: format!("{docket} · {title}"),
                body: a.text.clone(),
                path: format!("{base}/#/d/{docket}"),
                group: format!("wh-build-{docket}"),
                kind: "build",
                docket: Some(docket),
                message: None,
                key: None,
                sound: sound(&a.kind),
                seen: Value::Null,
            })
        }
        "review" => {
            let key = ev["key"].as_str()?;
            let a = core.review.attention.get(key)?;
            if a.kind != ev["kind"].as_str()? {
                return None;
            }
            let docket = ev["docket"].as_str()?.to_string();
            let title = core.store.state(&docket).ok()??.title;
            let short = key.rsplit('/').next().unwrap_or(key);
            let what = match a.kind.as_str() {
                "ready" => "is ready to post".to_string(),
                "blocked" => "is blocked".to_string(),
                "start-failed" => "didn't start".to_string(),
                "stalled" => "stalled".to_string(),
                "pane-closed" => "lost a pane".to_string(),
                _ => "needs you".to_string(),
            };
            Some(Note {
                title: format!("Review of {short} {what}"),
                subtitle: format!("{docket} · {title}"),
                body: a.text.clone(),
                path: format!("{base}/#/d/{docket}"),
                group: format!("wh-review-{key}"),
                kind: "review",
                docket: Some(docket),
                message: None,
                key: Some(key.to_string()),
                sound: sound(&a.kind),
                seen: crate::review::all(&core)
                    .ok()
                    .and_then(|prs| prs.into_iter().find(|p| p.key() == key))
                    .map(|p| {
                        let draft = if p.is_v2() { crate::review::v2::draft_summary(&core, &p) } else { crate::review::watch::draft_summary(&p) };
                        serde_json::json!({ "digest": draft["digest"] })
                    })
                    .unwrap_or(Value::Null),
            })
        }
        _ => None,
    }
}

/// A build's or a review's attention, as its sound: ready to post is work
/// done, blocked waits on you, and the rest (stalled, didn't start, lost a
/// pane) went wrong.
fn sound(attention: &str) -> &'static str {
    match attention {
        "ready" => "task.complete",
        "blocked" => "input.required",
        _ => "task.error",
    }
}

pub fn rex_inbox_running() -> bool {
    let sock = crate::paths::home().join(".local/state/rex-inbox/hub.sock");
    std::os::unix::net::UnixStream::connect(sock).is_ok()
}

fn on_path(bin: &str) -> Option<std::path::PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(bin)).find(|p| p.is_file())
}

async fn post(title: &str, subtitle: &str, body: &str, url: &str, group: &str) {
    let r = match on_path("terminal-notifier") {
        Some(tn) => {
            tokio::process::Command::new(tn)
                .args(["-title", title, "-subtitle", subtitle, "-message", if body.is_empty() { " " } else { body }, "-open", url, "-group", group])
                .output()
                .await
        }
        None => {
            let q = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
            let script = format!("display notification \"{}\" with title \"{}\" subtitle \"{}\"", q(body), q(title), q(subtitle));
            tokio::process::Command::new("osascript").args(["-e", &script]).output().await
        }
    };
    if let Err(e) = r {
        say!("notify: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_app_gets_what_its_actions_need() {
        let n = Note {
            title: "Claude Code asks you".into(),
            subtitle: "D-1 · Ship it?".into(),
            body: "Tests pass.".into(),
            path: "/#/d/D-1".into(),
            group: "wh-msg-1".into(),
            kind: "message",
            docket: Some("D-1".into()),
            message: Some(1),
            key: None,
            sound: "input.required",
            seen: Value::Null,
        };
        let ev = n.event();
        assert_eq!(ev["type"], "notify");
        assert_eq!(ev["kind"], "message");
        assert_eq!(ev["group"], "wh-msg-1");
        assert_eq!(ev["docket"], "D-1");
        assert_eq!(ev["message"], 1);
        assert!(ev["key"].is_null());
        assert_eq!(ev["sound"], "input.required");
    }

    #[test]
    fn attention_sounds_as_done_waiting_or_wrong() {
        assert_eq!(sound("ready"), "task.complete");
        assert_eq!(sound("blocked"), "input.required");
        for k in ["stalled", "start-failed", "pane-closed", "anything-new"] {
            assert_eq!(sound(k), "task.error", "{k}");
        }
    }

    #[test]
    fn still_due_matches_remote_v2_prompt_and_withdraws_when_resolved() {
        use crate::execution::wire::{CapacityNow, Coverage, Inventory, PaneSeen, RuntimeInventory};

        let (mut c, docket, me, worker, binding) = crate::control::live::tests::remote_binding_fixture("b2000000000000000000000000000001");
        let mut rx = c.events.subscribe();
        let prompt = crate::control::live::tests::valid_test_prompt("perm-99", "2026-12-24T13:00:00.000Z", "Bash: cargo test");
        let make_inv = |rev: u64, state: &str, p: Option<crate::execution::wire::PromptSeen>| Inventory {
            revision: rev,
            base: None,
            runtimes: vec![RuntimeInventory {
                instance: "rex".into(),
                boot: "b1".into(),
                coverage: Coverage::Complete,
                panes: vec![PaneSeen {
                    block: "block:77".into(),
                    session: "wheelhouse".into(),
                    label: docket.clone(),
                    binding: Some((binding, 1)),
                    correlation: None,
                    state: Some(state.into()),
                    input: None,
                    prompt: p,
                }],
                unmanaged: 0,
                unmanaged_panes: Vec::new(),
            }],
            reservations: Vec::new(),
            launches: Vec::new(),
            subagents: Vec::new(),
            capacity: CapacityNow { slots_free: 1, slots_total: 2, unmanaged_agents: 0, disk_free_mb: 1000, draining: false },
        };

        crate::control::worker_api::apply_inventory_live(&mut c, worker, &make_inv(1, "blocked", Some(prompt.clone())));
        let needs_ev = loop {
            let ev = rx.try_recv().unwrap();
            if ev["type"] == "needs" {
                break ev;
            }
        };
        let shared = Shared::new(c);

        // 1. Live prompt matches -> Note populated with worker label, body, and `seen`.
        let note = still_due(&shared, &needs_ev).expect("active remote prompt must be due");
        assert_eq!(note.kind, "needs");
        assert_eq!(note.title, "Claude Code on laptop waits on you (permission)");
        assert_eq!(note.body, "Bash: cargo test");
        assert_eq!(note.sound, "input.required");
        assert_eq!(note.seen["record"], "perm-99");
        assert_eq!(note.seen["updated_at"], "2026-12-24T13:00:00.000Z");
        assert_eq!(note.seen["digest"], prompt.digest.as_str());
        assert_eq!(note.seen["binding"], binding.hex());
        assert_eq!(note.seen["generation"], 1);

        // 2. Stale `updated_at` -> withdrawn (`None`).
        let mut stale_ev = needs_ev.clone();
        stale_ev["updated_at"] = serde_json::json!("2026-12-24T12:59:00.000Z");
        assert!(still_due(&shared, &stale_ev).is_none(), "stale prompt timestamp must withdraw");

        // 3. Unreachable worker -> still shown, but `seen` is null (no banner approve/deny).
        shared.lock().store.conn().execute("UPDATE exec_workers SET obs_quality = 'unreachable' WHERE worker_id = ?1", [worker.hex()]).unwrap();
        let unreach_note = still_due(&shared, &needs_ev).expect("unreachable prompt still produces note");
        assert!(unreach_note.seen.is_null(), "unreachable worker prompt must not expose banner seen: {}", unreach_note.seen);
        shared.lock().store.conn().execute("UPDATE exec_workers SET obs_quality = 'current' WHERE worker_id = ?1", [worker.hex()]).unwrap();

        // 4. Prompt resolved (pane back to `working`) -> withdrawn (`None`).
        crate::control::worker_api::apply_inventory_live(&mut shared.lock(), worker, &make_inv(2, "working", None));
        assert!(still_due(&shared, &needs_ev).is_none(), "resolved prompt must be withdrawn");

        // 5. Remote `turn` event formats worker label and strips hidden characters.
        let turn_ev = serde_json::json!({
            "type": "turn",
            "docket": docket,
            "binding": binding.hex(),
            "block": "block:77",
            "worker": "laptop",
            "app": "claude-code",
            "text": "Done!\u{202E}hidden",
        });
        let turn_note = still_due(&shared, &turn_ev).expect("remote turn must produce note");
        assert_eq!(turn_note.kind, "turn");
        assert_eq!(turn_note.title, "Claude Code on laptop replied");
        assert_eq!(turn_note.body, "Done!hidden");
        assert_eq!(turn_note.sound, "task.complete");
        let _ = me;
    }

    #[test]
    fn still_due_review_v2_uses_blob_backed_draft_summary_digest() {
        use crate::execution::ids::{Digest, EffectId, GitOid, RunId};
        use crate::execution::spec::{AgentApp, AgentProfile, IsolationMode, Placement, Priority, Resources, RoleKind, RoleSpec, RunSpec, SPEC_VERSION, Target, WorkspaceSpec};
        use crate::execution::wire::FileRef;
        use std::collections::BTreeSet;

        let mut core = crate::hub::test_core();
        let docket = core.open(&crate::hub::Who::Owner, "Review acme/api#77", serde_json::json!({})).unwrap();
        let head = "3333333333333333333333333333333333333333";
        let run_id = RunId(crate::control::store::new_id());
        let effect_id = EffectId(crate::control::store::new_id());
        let at = "2026-12-24T13:00:00.000Z";

        // Store the verified draft JSON in `blobs` (no disk worktree at all).
        let verified_json = serde_json::json!({
            "event": "APPROVE",
            "verdict": "Looks good to ship",
            "findings": [],
        })
        .to_string();
        let verified_digest = Digest::of(verified_json.as_bytes());
        core.store.put_blob(verified_digest.hex(), verified_json.as_bytes(), at).unwrap();

        let effect_payload_digest = Digest::of(b"rendered-review-post-payload");
        let spec = RunSpec {
            v: SPEC_VERSION,
            target: Target::Docket { docket: docket.clone() },
            role: RoleSpec { kind: RoleKind::Checker, instance: None, label: None, round: Some(1) },
            agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
            prompt: None,
            workspace: WorkspaceSpec::Git { repo: "acme/api".into(), base: None, head: GitOid::parse(head).unwrap(), mode: IsolationMode::Isolated, lineage: None },
            placement: Placement::Auto { requires: BTreeSet::new() },
            resources: Resources { slots: 1 },
            priority: Priority::Normal,
            title: None,
        };
        let spec_s = serde_json::to_string(&spec).unwrap();
        let files_json =
            serde_json::to_string(&vec![FileRef { path: ".tmp/rounds/1/review.verified.json".into(), digest: verified_digest, bytes: verified_json.len() as u64 }]).unwrap();

        {
            let c = core.store.conn_for_tests();
            c.execute(
                "INSERT INTO exec_runs (run_id, docket, ordinal, role_kind, spec, spec_digest, policy, principal, origin, desired, status, revision, current_n, created_at, updated_at)
                 VALUES (?1, ?2, 1, 'checker', ?3, ?4, '{}', 'controller:review', 'review', 'run', 'ended', 1, 1, ?5, ?5)",
                rusqlite::params![run_id.hex(), docket, spec_s, Digest::of(spec_s.as_bytes()).as_str(), at],
            )
            .unwrap();
            c.execute(
                "INSERT INTO exec_results (run_id, n, name, version, marker, files, disposition, at)
                 VALUES (?1, 1, 'verified', 1, 'AWAITING_APPROVAL', ?2, 'admitted', ?3)",
                rusqlite::params![run_id.hex(), files_json, at],
            )
            .unwrap();
            c.execute(
                "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, revision, created_at, updated_at)
                 VALUES (?1, 'review:acme/api#77:r1:post:v1', 'review', 'review_post', ?2, 'acme/api', 'acme/api#77', ?3, 'proposed', 1, ?4, ?4)",
                rusqlite::params![effect_id.hex(), docket, effect_payload_digest.as_str(), at],
            )
            .unwrap();
        }

        let mut pr = crate::review::pr::Pr::new("acme/api", 77);
        pr.engine = Some("v2".into());
        pr.state = "reviewing".into();
        pr.phase = Some("awaiting".into());
        pr.round = 1;
        pr.round_head = Some(head.into());
        pr.worktree = None;
        pr.checker_run = Some(run_id.hex());
        pr.review_effect = Some(effect_id.hex());
        let key = pr.key();
        core.store.put_review_pr(&key, &pr.repo, pr.pr, Some(&docket), &serde_json::to_string(&pr).unwrap()).unwrap();
        core.review.attention.insert(key.clone(), crate::review::Attention { kind: "ready".into(), text: "the checked review is ready to post".into(), round: 1 });

        let shared = Shared::new(core);
        let ev = serde_json::json!({ "type": "review", "key": key, "docket": docket, "kind": "ready" });
        let note = still_due(&shared, &ev).expect("v2 review notification must be due");
        assert_eq!(note.kind, "review");
        assert_eq!(note.seen["digest"], effect_payload_digest.as_str(), "v2 review notification must populate seen.digest from blob-backed draft_summary");
    }

    #[tokio::test]
    async fn web_push_delivers_remote_v2_worker_prompt_and_turn_without_fleet_v1() {
        use crate::execution::wire::{CapacityNow, Coverage, Inventory, PaneSeen, RuntimeInventory};
        use base64::Engine;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;

        let _env_guard = crate::settings::ENV_LOCK.lock().await;
        let sink_path = std::env::temp_dir().join(format!("wh-push-v2-test-{}.jsonl", crate::control::store::new_id().short()));
        let _ = std::fs::remove_file(&sink_path);
        struct SinkGuard {
            prev: Option<std::ffi::OsString>,
            path: std::path::PathBuf,
        }
        impl Drop for SinkGuard {
            fn drop(&mut self) {
                unsafe {
                    match &self.prev {
                        Some(v) => std::env::set_var("WH_PUSH_SINK", v),
                        None => std::env::remove_var("WH_PUSH_SINK"),
                    }
                }
                let _ = std::fs::remove_file(&self.path);
            }
        }
        let prev = std::env::var_os("WH_PUSH_SINK");
        unsafe { std::env::set_var("WH_PUSH_SINK", &sink_path) };
        let _guard = SinkGuard { prev, path: sink_path.clone() };

        let (mut c, docket, _me, worker, binding) = crate::control::live::tests::remote_binding_fixture("b3000000000000000000000000000001");
        c.store.push_subscribe("https://push.example/phone1", &B64.encode([4u8; 65]), &B64.encode([1u8; 16]), Some("test")).unwrap();

        let mut rx = c.events.subscribe();
        let prompt = crate::control::live::tests::valid_test_prompt("perm-push-1", "2026-12-24T13:10:00.000Z", "Bash: npm test");
        let inv = Inventory {
            revision: 1,
            base: None,
            runtimes: vec![RuntimeInventory {
                instance: "rex".into(),
                boot: "b1".into(),
                coverage: Coverage::Complete,
                panes: vec![PaneSeen {
                    block: "block:77".into(),
                    session: "wheelhouse".into(),
                    label: docket.clone(),
                    binding: Some((binding, 1)),
                    correlation: None,
                    state: Some("blocked".into()),
                    input: None,
                    prompt: Some(prompt),
                }],
                unmanaged: 0,
                unmanaged_panes: Vec::new(),
            }],
            reservations: Vec::new(),
            launches: Vec::new(),
            subagents: Vec::new(),
            capacity: CapacityNow { slots_free: 1, slots_total: 2, unmanaged_agents: 0, disk_free_mb: 1000, draining: false },
        };
        crate::control::worker_api::apply_inventory_live(&mut c, worker, &inv);
        let needs_ev = loop {
            let ev = rx.try_recv().unwrap();
            if ev["type"] == "needs" {
                break ev;
            }
        };
        let turn_ev = serde_json::json!({
            "type": "turn",
            "docket": docket,
            "binding": binding.hex(),
            "block": "block:77",
            "worker": "laptop",
            "app": "claude-code",
            "text": "All tests pass.",
        });

        // Fleet v2 remote `needs` and `turn` are accepted even when `rex-inbox` is running locally.
        assert!(crate::push::accepts(&needs_ev, true), "remote Fleet v2 needs must not be suppressed by local rex-inbox");
        assert!(crate::push::accepts(&turn_ev, true), "remote Fleet v2 turn must be accepted for push");
        assert!(!crate::push::accepts(&serde_json::json!({ "type": "needs", "docket": docket, "block": "b1" }), true), "local needs defers to rex-inbox");

        let shared = Shared::new(c);
        assert!(crate::push::deliver_event(&shared, &needs_ev).await);
        assert!(crate::push::deliver_event(&shared, &turn_ev).await);

        let lines: Vec<Value> = std::fs::read_to_string(&sink_path).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 2, "expected 2 delivered Web Push lines: {lines:?}");
        assert_eq!(lines[0]["note"]["title"], "Claude Code on laptop waits on you (permission)");
        assert!(lines[0]["note"]["body"].as_str().unwrap().contains("Bash: npm test"));
        assert_eq!(lines[0]["note"]["url"], format!("/#/d/{docket}"));
        assert_eq!(lines[1]["note"]["title"], "Claude Code on laptop replied");
        assert!(lines[1]["note"]["body"].as_str().unwrap().contains("All tests pass."));
    }

    #[test]
    fn premerge_still_due_supports_adopted_remote_panes() {
        use crate::execution::ids::{BindingId, WorkerId};
        use crate::execution::wire::{CapacityNow, Coverage, Inventory, PaneSeen, RuntimeInventory};

        let mut c = crate::hub::test_core();
        let docket = c.open(&crate::hub::Who::Owner, "Laptop hand pane", serde_json::json!({})).unwrap();
        let worker = WorkerId(crate::control::store::new_id());
        let binding = BindingId(crate::control::store::new_id());
        let now = "2026-12-25T12:00:00.000Z";
        {
            let conn = c.store.conn_for_tests();
            conn.execute(
                "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, obs_quality, created_at, updated_at)
                 VALUES (?1, 'host', 'mbp', 'k1', 1, 'active', '{}', 'current', ?2, ?2)",
                rusqlite::params![worker.hex(), now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO exec_adopted_panes (worker_id, block, binding_id, generation, docket, app, cwd, label, created_at, ended_at)
                 VALUES (?1, 'block:hand-9', ?2, 1, ?3, 'claude-code', '/tmp', 'hand', ?4, NULL)",
                rusqlite::params![worker.hex(), binding.hex(), docket, now],
            )
            .unwrap();
        }
        let prompt = crate::control::live::tests::valid_test_prompt("perm-adopt-1", now, "Allow git status?");
        let inv = Inventory {
            revision: 1,
            base: None,
            runtimes: vec![RuntimeInventory {
                instance: "rex".into(),
                boot: "b1".into(),
                coverage: Coverage::Complete,
                panes: vec![PaneSeen {
                    block: "block:hand-9".into(),
                    session: "hand".into(),
                    label: "hand".into(),
                    binding: Some((binding, 1)),
                    correlation: None,
                    state: Some("blocked".into()),
                    input: None,
                    prompt: Some(prompt),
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
        let shared = Shared::new(c);
        let ev = serde_json::json!({
            "type": "needs",
            "docket": docket,
            "binding": binding.hex(),
            "worker": "mbp",
            "what": "blocked",
            "updated_at": now,
        });

        let note = still_due(&shared, &ev).expect("adopted remote pane prompt must produce notification");
        assert_eq!(note.title, "Claude Code on mbp waits on you (permission)");
        assert_eq!(note.body, "Allow git status?");
        assert_eq!(note.seen["binding"], binding.hex());

        // Ending the adopted pane stops further notifications.
        shared.lock().store.conn_for_tests().execute("UPDATE exec_adopted_panes SET ended_at = ?2 WHERE binding_id = ?1", rusqlite::params![binding.hex(), now]).unwrap();
        assert!(still_due(&shared, &ev).is_none(), "ended adopted pane must not produce notifications");
    }

    #[test]
    fn local_codex_notification_uses_screen_derived_summary() {
        let mut core = crate::hub::test_core();
        let fg = serde_json::json!({ "foreground": { "name": "codex", "cwd": "/Users/you/git/api" } });
        let at = "2026-12-29T16:50:14Z";
        let rec = crate::mirror::Record {
            id: String::new(),
            state: "blocked".into(),
            kind: Some("permission".into()),
            app: Some("codex".into()),
            updated_at: Some(at.into()),
            ..Default::default()
        };
        core.mirror.apply_pane_status("s1", "cx-note", vec![rec], Some(&fg), None);
        crate::agents::reconcile(&mut core, ["cx-note".to_string()]);
        let docket = crate::agents::docket_of(&core, "cx-note").unwrap();
        let screen = std::fs::read_to_string(format!("{}/tests/fixtures/codex/command.txt", env!("CARGO_MANIFEST_DIR"))).unwrap();
        core.mirror.panes.get_mut("cx-note").unwrap().prompt_screen = Some(crate::mirror::PromptScreen {
            record_id: String::new(),
            updated_at: Some(at.into()),
            summary: crate::approve::codex_prompt_summary(&screen),
            options: Vec::new(),
        });
        let shared = Shared::new(core);
        let ev = serde_json::json!({
            "type": "needs",
            "docket": docket,
            "block": "cx-note",
            "what": "blocked",
            "updated_at": at,
        });
        let note = still_due(&shared, &ev).expect("codex local prompt notification");
        assert_eq!(note.title, "Codex waits on you (permission)");
        assert_eq!(note.body, "Run command: touch /tmp/s171-spike/work/touched.txt");
        assert_eq!(note.seen["msg"], "Run command: touch /tmp/s171-spike/work/touched.txt");
        assert_eq!(note.seen["record"], "");
        assert_eq!(note.seen["updated_at"], at);
    }
}
