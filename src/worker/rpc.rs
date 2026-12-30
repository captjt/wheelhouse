//! Worker-side execution of transient `"interactive.v1"` RPCs (`RpcCommand`).
//!
//! Every RPC executes off-lock (`tokio::spawn` from `worker::link::pump`),
//! verifies strict ownership by `control` (and `TrustClass::Owner` for
//! `BrowseFolders`), bounds its reply size so `ExchangeRequest` stays well
//! under `Tuning::default().max_body_bytes`, and returns an `RpcReply`.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

use super::Worker;
use crate::execution::codes::ErrorCode;
use crate::execution::ids::{AttemptRef, BindingId, CommandId, ControlId};
use crate::execution::spec::WorkspaceSpec;
use crate::execution::wire::{RpcCommand, RpcReply, RpcRequest};
use crate::execution::worker::TrustClass;

/// Maximum git patch bytes returned in a single `GitDiff` RPC reply (leaving
/// generous headroom inside the 1 MiB exchange body limit).
pub const REMOTE_DIFF_PATCH_MAX: usize = 512 << 10;

fn ok(rpc_id: CommandId, payload: Value) -> RpcReply {
    RpcReply { rpc_id, ok: true, payload, error: None, code: None }
}

fn err(rpc_id: CommandId, code: ErrorCode, msg: impl Into<String>) -> RpcReply {
    RpcReply { rpc_id, ok: false, payload: Value::Null, error: Some(msg.into()), code: Some(code) }
}

/// Execute one `RpcCommand` from `control` and produce its `RpcReply`.
pub async fn execute(w: &Worker, control: ControlId, cmd: RpcCommand) -> RpcReply {
    let id = cmd.rpc_id;
    if crate::time::unix_ms() > cmd.expires_ms {
        return err(id, ErrorCode::Unavailable, "Interactive request expired before the worker could run it.");
    }
    match cmd.req {
        RpcRequest::CaptureScreen { binding, lines, format } => capture_screen(w, control, id, binding, lines, format).await,
        RpcRequest::ReadPicker { binding } => read_picker(w, control, id, binding).await,
        RpcRequest::Pick { binding, act } => pick(w, control, id, binding, act, cmd.expires_ms).await,
        RpcRequest::FocusPane { binding } => focus_pane(w, control, id, binding).await,
        RpcRequest::BrowseFolders { path } => browse_folders(w, control, id, path).await,
        RpcRequest::GitDiff { attempt, docket, live, base, ask } => git_diff(w, control, id, attempt, docket, live, base, ask).await,
        RpcRequest::TerminalWrite { binding, data } => terminal_write(w, control, id, binding, data).await,
        RpcRequest::SendKeys { binding, keys } => send_keys(w, control, id, binding, keys).await,
        RpcRequest::OpenTerminalStream { stream_id, binding, expires_ms } => open_terminal_stream(w, control, id, stream_id, binding, expires_ms).await,
    }
}

async fn capture_screen(w: &Worker, control: ControlId, id: CommandId, binding: BindingId, lines: usize, format: Option<String>) -> RpcReply {
    let Some((session, block)) = w.live_pane_any(control, binding) else {
        return err(id, ErrorCode::NotFound, "That pane isn't open on this worker.");
    };
    let n = lines.clamp(1, 600);
    let want_vt = match format.as_deref() {
        None | Some("text") => false,
        Some("vt") => true,
        Some(other) => return err(id, ErrorCode::Malformed, format!("Unknown screen capture format {other:?}.")),
    };
    let captured = if want_vt { w.rex.capture_vt(&session, &block, n).await } else { w.rex.capture(&session, &block, n).await };
    match captured {
        Ok(raw) => {
            let text = if want_vt { crate::runtime::screen_vt(&raw) } else { crate::runtime::screen_text(&raw) };
            ok(id, json!({ "text": text, "format": if want_vt { "vt" } else { "text" }, "at": crate::time::now_ms() }))
        }
        Err(e) => err(id, ErrorCode::InvalidState, format!("Wheelhouse can't read that pane's screen now: {e:#}")),
    }
}

/// Write raw terminal input bytes into a worker's Rex pane: uses live
/// `com.superlogical.terminal.write` in API mode, or falls back to
/// `translate_vt_input` -> `rex.keys` / `rex.paste` in CLI mode.
pub(crate) async fn write_terminal_input(rex: &super::rex::RexAdapter, session: &str, block: &str, data: &str) -> anyhow::Result<()> {
    if rex.terminal_write(session, block, data).await?.is_some() {
        return Ok(());
    }
    let Some(action) = crate::server::translate_vt_input(data) else {
        return Ok(());
    };
    match action {
        crate::server::FallbackInput::Key(k) => rex.keys(session, block, &[k]).await,
        crate::server::FallbackInput::Paste(text) => rex.paste(session, block, text).await,
    }
}

async fn terminal_write(w: &Worker, control: ControlId, id: CommandId, binding: BindingId, data: String) -> RpcReply {
    if data.is_empty() {
        return err(id, ErrorCode::Malformed, "empty terminal input");
    }
    if data.len() > crate::server::MAX_TERMINAL_INPUT {
        return err(id, ErrorCode::Malformed, "terminal input chunk is too large");
    }
    let Some((session, block)) = w.live_pane_any(control, binding) else {
        return err(id, ErrorCode::NotFound, "That pane isn't open on this worker.");
    };
    match write_terminal_input(&w.rex, &session, &block, &data).await {
        Ok(()) => ok(id, json!({ "ok": true })),
        Err(e) => err(id, ErrorCode::InvalidState, format!("writing to Rex pane: {e:#}")),
    }
}

async fn send_keys(w: &Worker, control: ControlId, id: CommandId, binding: BindingId, keys: Vec<String>) -> RpcReply {
    let valid = match crate::server::validate_terminal_keys(&keys) {
        Ok(v) => v,
        Err(e) => return err(id, ErrorCode::Malformed, e),
    };
    let Some((session, block)) = w.live_pane_any(control, binding) else {
        return err(id, ErrorCode::NotFound, "That pane isn't open on this worker.");
    };
    let _typing = match crate::runtime::Typing::wait(&block).await {
        Ok(g) => g,
        Err(e) => return err(id, ErrorCode::InvalidState, format!("{e:#}")),
    };
    let refs: Vec<&str> = valid.iter().map(String::as_str).collect();
    match w.rex.keys(&session, &block, &refs).await {
        Ok(()) => ok(id, json!({ "ok": true, "keys": valid, "at": crate::time::now_ms() })),
        Err(e) => err(id, ErrorCode::InvalidState, format!("{e:#}")),
    }
}

async fn open_terminal_stream(w: &Worker, control: ControlId, id: CommandId, stream_id: CommandId, binding: BindingId, expires_ms: i64) -> RpcReply {
    super::terminal::open_stream(w, control, id, stream_id, binding, expires_ms).await
}

fn app_from_records(w: &Worker, block: &str, records: &[crate::mirror::Record]) -> String {
    records
        .iter()
        .filter(|r| !r.is_wrapper())
        .find_map(|r| r.effective_app.as_deref().or(r.app.as_deref()))
        .map(|a| crate::mirror::canonical_app(a).to_string())
        .or_else(|| w.app_named(block))
        .unwrap_or_default()
}

async fn read_picker(w: &Worker, control: ControlId, id: CommandId, binding: BindingId) -> RpcReply {
    let Some((session, block)) = w.live_pane_any(control, binding) else {
        return err(id, ErrorCode::NotFound, "That pane isn't open on this worker.");
    };
    let records = match w.rex.records(&session, &block).await {
        Ok(r) => r,
        Err(e) => return err(id, ErrorCode::InvalidState, format!("Wheelhouse can't read that pane's status now: {e:#}")),
    };
    let (mut picker, mut since) = (None, None);
    if let Ok(r) = crate::picker::asking(&records) {
        since = r.updated_at.clone();
        let app = app_from_records(w, &block, &records);
        if crate::picker::answers(&app) {
            match w.rex.capture(&session, &block, crate::picker::CAPTURE).await {
                Ok(screen) => {
                    picker = crate::picker::parse_for(&app, &screen).filter(|p| crate::approve::plain(Some(&p.text())));
                }
                Err(e) => return err(id, ErrorCode::InvalidState, format!("Wheelhouse can't read the question screen now: {e:#}")),
            }
        }
    }
    let typed = picker.as_ref().is_some_and(crate::picker::Picker::typed);
    ok(id, json!({ "picker": picker, "since": since, "typed": typed }))
}

async fn pick(w: &Worker, control: ControlId, id: CommandId, binding: BindingId, raw_act: Value, expires_ms: i64) -> RpcReply {
    let act: crate::picker::Act = match serde_json::from_value(raw_act) {
        Ok(a) => a,
        Err(e) => return err(id, ErrorCode::Malformed, format!("Invalid picker action: {e}")),
    };
    let Some((session, block)) = w.live_pane_any(control, binding) else {
        return err(id, ErrorCode::NotFound, "That pane isn't open on this worker.");
    };
    let Some(_answering) = crate::approve::Answering::take(&block) else {
        return err(id, ErrorCode::InvalidState, "That question is being answered already. Nothing was sent.");
    };
    let records = match w.rex.records(&session, &block).await {
        Ok(r) => r,
        Err(e) => return err(id, ErrorCode::InvalidState, format!("Wheelhouse can't read that pane's status now: {e:#}")),
    };
    let app = app_from_records(w, &block, &records);
    if !crate::picker::answers(&app) {
        return err(id, ErrorCode::InvalidState, format!("Wheelhouse doesn't answer {}'s questions yet. Answer it in Rex.", crate::mirror::app_name(&app)));
    }
    let r = match crate::picker::asking(&records) {
        Ok(r) => r,
        Err(e) => return err(id, ErrorCode::InvalidState, format!("{e:#}")),
    };
    if !crate::picker::same_asking(r, act.since.as_deref()) {
        return err(id, ErrorCode::StaleRevision, "The agent asked again since you saw it. Nothing was sent: look at the question again.");
    }
    let screen = match w.rex.capture(&session, &block, crate::picker::CAPTURE).await {
        Ok(s) => s,
        Err(e) => return err(id, ErrorCode::InvalidState, format!("Wheelhouse can't read the question screen now: {e:#}")),
    };
    let Some(before) = crate::picker::parse_for(&app, &screen) else {
        return err(id, ErrorCode::InvalidState, "Wheelhouse can't read the question on the pane's screen. Answer it in Rex.");
    };
    if !crate::approve::plain(Some(&before.text())) {
        return err(id, ErrorCode::InvalidState, "That question has characters in it that don't show, so what you'd pick isn't what you read. Answer it in Rex.");
    }
    let (steps, said) = match crate::picker::plan(&before, &act) {
        Ok(p) => p,
        Err(e) => return err(id, ErrorCode::InvalidState, format!("{e:#}")),
    };

    let mut done: Vec<String> = Vec::new();
    let mut failed: Option<anyhow::Error> = None;
    for (i, step) in steps.iter().enumerate() {
        if i > 0 {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let res = match step {
            crate::picker::Step::Keys(ks) => {
                let refs: Vec<&str> = ks.iter().map(String::as_str).collect();
                w.rex.keys(&session, &block, &refs).await
            }
            crate::picker::Step::Text(t) => w.rex.type_into_dialog(&session, &block, t).await,
        };
        match res {
            Ok(()) => done.push(match step {
                crate::picker::Step::Keys(ks) if ks.len() > 3 => format!("{} and {} more keys", ks[..2].join(" "), ks.len() - 2),
                crate::picker::Step::Keys(ks) => ks.join(" "),
                crate::picker::Step::Text(_) => "your words and Enter".to_string(),
            }),
            Err(e) => {
                failed = Some(e);
                break;
            }
        }
    }

    if done.is_empty()
        && let Some(e) = failed
    {
        if matches!(steps.first(), Some(crate::picker::Step::Text(_))) && !crate::runtime::pasted(&e) {
            return err(id, ErrorCode::InvalidState, format!("Nothing was sent: {e:#}"));
        }
        return err(id, ErrorCode::OutcomeUnknown, format!("{e:#}. It may have gone in: look at the pane before answering again."));
    }

    let typed_words = steps.iter().find_map(|s| if let crate::picker::Step::Text(t) = s { Some(t.clone()) } else { None });
    let choice = act
        .n
        .and_then(|n| before.options.iter().find(|o| o.n == n))
        .map(|o| if o.kind == crate::picker::Kind::Other { typed_words.clone().unwrap_or_default() } else { o.label.clone() });
    let keys: Vec<String> = steps.iter().flat_map(|s| if let crate::picker::Step::Keys(ks) = s { ks.clone() } else { Vec::new() }).collect();
    let body = if failed.is_some() { format!("{said} (only partly: {})", done.join(", then ")) } else { said.clone() };
    let record_meta = json!({
        "body": body,
        "action": act.action,
        "question": (!before.review).then(|| before.question.clone()),
        "choice": choice,
        "keys": keys,
        "partial": failed.is_some(),
        "block": block,
    });

    if let Some(e) = failed {
        return ok(
            id,
            json!({
                "did": said,
                "partial": true,
                "error": format!("Only part of that went in ({}), then: {e:#}. Look at the pane before answering again.", done.join(", then ")),
                "record_meta": record_meta,
            }),
        );
    }

    // Poll briefly for the next question, review screen, or cleared state (leaving margin before expires_ms).
    for _ in 0..16 {
        if crate::time::unix_ms() + 600 >= expires_ms {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        let Ok(now_records) = w.rex.records(&session, &block).await else { continue };
        let Ok(now_r) = crate::picker::asking(&now_records) else {
            return ok(id, json!({ "did": said, "cleared": true, "picker": null, "record_meta": record_meta }));
        };
        let since = now_r.updated_at.clone();
        if let Ok(screen) = w.rex.capture(&session, &block, crate::picker::CAPTURE).await
            && let Some(now) = crate::picker::parse_for(&app, &screen)
            && now != before
        {
            let typed = now.typed();
            return ok(id, json!({ "did": said, "cleared": false, "picker": now, "since": since, "typed": typed, "record_meta": record_meta }));
        }
    }
    ok(id, json!({ "did": said, "cleared": false, "picker": null, "now": "the pane didn't change in 4s", "record_meta": record_meta }))
}

async fn focus_pane(w: &Worker, control: ControlId, id: CommandId, binding: BindingId) -> RpcReply {
    let Some((session, block)) = w.live_pane_any(control, binding) else {
        return err(id, ErrorCode::NotFound, "That pane isn't open on this worker.");
    };
    let window = match w.observe.pane(&block) {
        super::observe::Seen::Here(p) => p.window,
        _ => None,
    };
    match w.rex.focus(&session, &block, window.as_deref()).await {
        Ok(()) => ok(id, json!({ "ok": true })),
        Err(e) => err(id, ErrorCode::InvalidState, format!("Wheelhouse couldn't focus that pane in Rex: {e:#}")),
    }
}

async fn browse_folders(w: &Worker, control: ControlId, id: CommandId, path: Option<String>) -> RpcReply {
    if w.is_remote(control) && !w.grant(control).is_some_and(|g| g.trust == TrustClass::Owner) {
        return err(id, ErrorCode::Forbidden, "This worker doesn't grant owner-level folder browsing to this control plane.");
    }
    let checked = match crate::hosts::check_path(path.as_deref().unwrap_or("")) {
        Ok(p) => p.to_string(),
        Err(e) => return err(id, ErrorCode::Malformed, format!("{e:#}")),
    };
    match tokio::task::spawn_blocking(move || crate::hosts::list_local(&checked)).await {
        Ok(Ok(listing)) => ok(id, listing.json("worker")),
        Ok(Err(e)) => err(id, ErrorCode::NotFound, format!("{e:#}")),
        Err(e) => err(id, ErrorCode::Unavailable, format!("listing folders stopped: {e}")),
    }
}

struct LocatedWorkspace {
    dir: PathBuf,
    source: &'static str,
    live: bool,
    repo: Option<String>,
    base: crate::diffs::Base,
    docket: String,
}

#[allow(clippy::too_many_arguments)]
async fn git_diff(
    w: &Worker,
    control: ControlId,
    id: CommandId,
    attempt: AttemptRef,
    docket: String,
    live_hint: Option<bool>,
    base_hint: Option<String>,
    ask: crate::execution::wire::DiffAsk,
) -> RpcReply {
    let ask = crate::diffs::Ask { from: ask.from, to: ask.to, path: ask.path, old_path: ask.old_path, stat: ask.stat };
    if let Err(e) = ask.check() {
        return err(id, ErrorCode::Malformed, format!("{e:#}"));
    }
    let located: Option<LocatedWorkspace> = if let Some(meta) = w.workspace_meta(control, attempt) {
        let base = base_hint
            .as_deref()
            .filter(|b| b.len() >= 7 && b.bytes().all(|c| c.is_ascii_hexdigit()))
            .map(|b| crate::diffs::Base::Commit(b.to_string()))
            .or_else(|| meta.base.as_ref().map(|b| crate::diffs::Base::Commit(b.as_str().to_string())))
            .unwrap_or_else(|| crate::diffs::Base::MergeBase(vec!["origin/HEAD".into(), "origin/main".into(), "origin/master".into()]));
        let d = if docket.is_empty() { meta.docket.clone() } else { docket };
        Some(LocatedWorkspace { dir: PathBuf::from(&meta.cwd), source: "worktree", live: live_hint.unwrap_or(true), repo: Some(meta.repo), base, docket: d })
    } else if let Ok(Some(res)) = w.read(|t| t.reservation_of(control, attempt)) {
        let folder = w
            .mem(|m| match m.spaces.get(&res.offer) {
                Some((WorkspaceSpec::Folder { path }, cwd)) => Some(cwd.clone().unwrap_or_else(|| path.clone())),
                Some((_, Some(cwd))) => Some(cwd.clone()),
                _ => None,
            })
            .or_else(|| w.launched_folder(&res));
        folder.map(|p| {
            let base = base_hint
                .as_deref()
                .filter(|b| b.len() >= 7 && b.bytes().all(|c| c.is_ascii_hexdigit()))
                .map(|b| crate::diffs::Base::Commit(b.to_string()))
                .unwrap_or_else(|| crate::diffs::Base::MergeBase(vec!["origin/HEAD".into(), "origin/main".into(), "origin/master".into()]));
            LocatedWorkspace { dir: PathBuf::from(p), source: "folder", live: live_hint.unwrap_or(true), repo: None, base, docket }
        })
    } else {
        None
    };

    let Some(LocatedWorkspace { dir, source, live, repo, base, docket }) = located else {
        return err(id, ErrorCode::NotFound, "This worker doesn't hold a workspace for that attempt.");
    };
    if !dir.is_dir() {
        return err(id, ErrorCode::NotFound, "That attempt's workspace folder is no longer on this worker.");
    }
    match crate::diffs::diff_in_dir(&dir, &docket, source, live, repo.as_deref(), &base, &ask, REMOTE_DIFF_PATCH_MAX).await {
        Ok(v) => ok(id, v),
        Err(e) => err(id, ErrorCode::InvalidState, format!("{e:#}")),
    }
}
