//! End-to-end CLI tests for `wh hook --agent agy` over a scratch Unix socket,
//! verifying reactive-wakeup tagging, legitimate repeated prompts, subagent
//! filtering (local hub and remote run-token paths), and genuine new sessions.

use serde_json::{Value, json};
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

fn write_agy_meta_db(db: &Path, fields: &[(u64, &str)]) {
    if let Some(p) = db.parent() {
        std::fs::create_dir_all(p).unwrap();
    }
    let mut blob = Vec::new();
    for (field_num, val) in fields {
        let mut tag = (*field_num << 3) | 2;
        loop {
            let mut b = (tag & 0x7f) as u8;
            tag >>= 7;
            if tag != 0 {
                b |= 0x80;
            }
            blob.push(b);
            if tag == 0 {
                break;
            }
        }
        let bytes = val.as_bytes();
        let mut ln = bytes.len() as u64;
        loop {
            let mut b = (ln & 0x7f) as u8;
            ln >>= 7;
            if ln != 0 {
                b |= 0x80;
            }
            blob.push(b);
            if ln == 0 {
                break;
            }
        }
        blob.extend_from_slice(bytes);
    }
    let c = rusqlite::Connection::open(db).unwrap();
    c.execute_batch("CREATE TABLE IF NOT EXISTS trajectory_metadata_blob (id TEXT PRIMARY KEY, data BLOB)").unwrap();
    c.execute("INSERT OR REPLACE INTO trajectory_metadata_blob VALUES ('main', ?1)", [blob]).unwrap();
}

type RecordedRequests = Arc<Mutex<Vec<(String, Value)>>>;

/// Start a tiny HTTP/1.1 server on a Unix socket that records every
/// `(path, parsed_json_body)` and replies 200 with `reply_json`.
fn start_mock_socket(sock: &Path, reply_json: &'static str) -> (RecordedRequests, impl FnOnce()) {
    let _ = std::fs::remove_file(sock);
    let listener = UnixListener::bind(sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen_t = seen.clone();
    let stop_t = stop.clone();
    let handle = thread::spawn(move || {
        while !stop_t.load(std::sync::atomic::Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    while let Ok(n) = stream.read(&mut tmp) {
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if header_end.is_none()
                            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let head = String::from_utf8_lossy(&buf[..pos]);
                            for line in head.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && buf.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    if let Some(end) = header_end {
                        let head = String::from_utf8_lossy(&buf[..end]);
                        let path = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("").to_string();
                        let body_bytes = &buf[end..buf.len().min(end + content_len)];
                        let body: Value = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);
                        seen_t.lock().unwrap().push((path, body));
                        let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply_json}", reply_json.len());
                        let _ = stream.write_all(resp.as_bytes());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    let shutdown = move || {
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = handle.join();
    };
    (seen, shutdown)
}

#[test]
fn wh_hook_agy_cli_filters_subagents_and_tags_reactive_wakeups_on_local_and_remote_paths() {
    let dir = std::path::PathBuf::from(format!("/tmp/wh-agy-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("wh.sock");
    let agy_root = dir.join("antigravity-cli");
    let root_id = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
    let sub_id = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
    let fresh_id = "cccccccc-cccc-cccc-cccc-cccccccccccc";

    write_agy_meta_db(&agy_root.join(format!("conversations/{root_id}.db")), &[(6, root_id)]);
    write_agy_meta_db(&agy_root.join(format!("conversations/{sub_id}.db")), &[(5, root_id), (6, root_id)]);
    write_agy_meta_db(&agy_root.join(format!("conversations/{fresh_id}.db")), &[(6, fresh_id)]);

    let root_tp = agy_root.join(format!("brain/{root_id}/.system_generated/logs/transcript.jsonl"));
    std::fs::create_dir_all(root_tp.parent().unwrap()).unwrap();
    let sub_tp = agy_root.join(format!("brain/{sub_id}/.system_generated/logs/transcript.jsonl"));
    let fresh_tp = agy_root.join(format!("brain/{fresh_id}/.system_generated/logs/transcript.jsonl"));

    let (seen, shutdown) = start_mock_socket(&sock, r#"{"docket":"D-1","context":"Remember just check"}"#);

    let run_hook = |event: &str, payload: &Value, token_file: Option<&Path>| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_wh"));
        c.args(["hook", "--agent", "agy", event])
            .env("HOME", &dir)
            .env("WH_STATE", dir.join("state"))
            .env("WH_SOCKET", &sock)
            .env("WH_SETTINGS", dir.join("settings.json"))
            .env("REX_BLOCK", "block:agy-cli")
            .env_remove("ANTIGRAVITY_CONVERSATION_ID")
            .env_remove("ANTIGRAVITY_ROOT_CONVERSATION_ID")
            .env_remove("ANTIGRAVITY_APP_DATA_DIR")
            .env_remove("WH_RUN_TOKEN")
            .env_remove("WH_RUN_TOKEN_FILE")
            .env_remove("WH_CONTROL")
            .env_remove("WH_MEMORY_MODE")
            .env_remove("WH_MEMORY_AUTO")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(tf) = token_file {
            c.env("WH_RUN_TOKEN_FILE", tf);
        }
        let mut child = c.spawn().unwrap();
        child.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "wh hook {event} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // 1. Subagent SessionStart (before transcript exists!) returns `{}` and sends ZERO requests to hub.
    let out = run_hook("SessionStart", &json!({ "conversationId": sub_id, "transcriptPath": sub_tp }), None);
    assert_eq!(out, "{}");
    assert!(seen.lock().unwrap().is_empty(), "subagent hook must not call /api/hook");

    // 2. Reactive wakeup PreInvocation tags wh_reactive_wakeup: true and sends to /api/hook.
    std::fs::write(
        &root_tp,
        [
            json!({ "step_index": 0, "type": "USER_INPUT", "source": "USER_EXPLICIT", "content": "<USER_REQUEST>\nContinue\n</USER_REQUEST>" }),
            json!({ "step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE", "content": "Waiting on task." }),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n",
    )
    .unwrap();
    let _ = run_hook("PreInvocation", &json!({ "conversationId": root_id, "invocationNum": 0, "lastUserInput": "Continue", "transcriptPath": root_tp }), None);
    {
        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].0, "/api/hook");
        assert_eq!(reqs[0].1["payload"]["wh_reactive_wakeup"], json!(true));
    }

    // 3. Legitimate repeated prompt ("Continue" again) appends a new USER_INPUT after PLANNER_RESPONSE -> NOT tagged!
    std::fs::write(
        &root_tp,
        [
            json!({ "step_index": 0, "type": "USER_INPUT", "source": "USER_EXPLICIT", "content": "<USER_REQUEST>\nContinue\n</USER_REQUEST>" }),
            json!({ "step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE", "content": "Waiting on task." }),
            json!({ "step_index": 2, "type": "USER_INPUT", "source": "USER_EXPLICIT", "content": "<USER_REQUEST>\nContinue\n</USER_REQUEST>" }),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n",
    )
    .unwrap();
    let out = run_hook("PreInvocation", &json!({ "conversationId": root_id, "invocationNum": 0, "lastUserInput": "Continue", "transcriptPath": root_tp }), None);
    let parsed_out: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(parsed_out["injectSteps"][0]["systemMessage"]["systemMessage"], "Remember just check");
    {
        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(reqs[1].1["payload"].get("wh_reactive_wakeup").is_none());
    }

    // 4. Genuine new root session still reaches /api/hook without wh_subagent.
    let _ = run_hook("SessionStart", &json!({ "conversationId": fresh_id, "transcriptPath": fresh_tp }), None);
    {
        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[2].1["event"], "SessionStart");
        assert!(reqs[2].1["payload"].get("wh_subagent").is_none());
    }

    // 5. Remote managed run path (`WH_TOKEN_FILE` -> `/agent/v1/hook`): subagent skipped, reactive wakeup tagged.
    let token_file = dir.join("run.token");
    std::fs::write(&token_file, "whrun1_testtoken\n").unwrap();
    let out_sub_remote = run_hook("SessionStart", &json!({ "conversationId": sub_id, "transcriptPath": sub_tp }), Some(&token_file));
    assert_eq!(out_sub_remote, "{}");
    assert_eq!(seen.lock().unwrap().len(), 3, "remote subagent must not call /agent/v1/hook");

    // Put root transcript back in reactive-wakeup state and run over /agent/v1/hook.
    std::fs::write(
        &root_tp,
        [
            json!({ "step_index": 0, "type": "USER_INPUT", "source": "USER_EXPLICIT", "content": "<USER_REQUEST>\nRemote task\n</USER_REQUEST>" }),
            json!({ "step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE", "content": "Waiting." }),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n",
    )
    .unwrap();
    let _ = run_hook("PreInvocation", &json!({ "conversationId": root_id, "invocationNum": 0, "lastUserInput": "Remote task", "transcriptPath": root_tp }), Some(&token_file));
    {
        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.len(), 4);
        assert_eq!(reqs[3].0, "/agent/v1/hook");
        assert_eq!(reqs[3].1["payload"]["wh_reactive_wakeup"], json!(true));
    }

    shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wh_hook_cli_filters_subagents_and_passes_root_prompts_across_claude_codex_and_pi() {
    let dir = std::path::PathBuf::from(format!("/tmp/wh-all-hooks-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("wh.sock");
    let codex_home = dir.join("codex");
    std::fs::create_dir_all(&codex_home).unwrap();

    // Seed Codex state_5.sqlite with one root thread and one thread_spawn subagent thread.
    let db = rusqlite::Connection::open(codex_home.join("state_5.sqlite")).unwrap();
    db.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, source TEXT NOT NULL)").unwrap();
    db.execute("INSERT INTO threads (id, source) VALUES ('cx-root', 'cli')", []).unwrap();
    db.execute("INSERT INTO threads (id, source) VALUES ('cx-sub', '{\"subagent\":{\"thread_spawn\":{\"parent_thread_id\":\"cx-root\"}}}')", []).unwrap();
    drop(db);

    let (seen, shutdown) = start_mock_socket(&sock, r#"{"docket":"D-1","context":"Keep tests green"}"#);

    let run_hook = |agent: &str, event: &str, payload: &Value| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_wh"));
        c.args(["hook", "--agent", agent, event])
            .env("HOME", &dir)
            .env("CODEX_HOME", &codex_home)
            .env("WH_STATE", dir.join("state"))
            .env("WH_SOCKET", &sock)
            .env("WH_SETTINGS", dir.join("settings.json"))
            .env("REX_BLOCK", format!("block:{agent}"))
            .env_remove("WH_RUN_TOKEN")
            .env_remove("WH_RUN_TOKEN_FILE")
            .env_remove("WH_CONTROL")
            .env_remove("WH_MEMORY_MODE")
            .env_remove("WH_MEMORY_AUTO")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = c.spawn().unwrap();
        child.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "wh hook --agent {agent} {event} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // 1. Subagent hooks for Claude Code (agent_id), Codex (DB thread_spawn without agent_id, plus parent_thread_id), and Pi (agent_id)
    //    never reach /api/hook.
    assert_eq!(run_hook("claude-code", "UserPromptSubmit", &json!({ "session_id": "cc-sub", "agent_id": "a1", "prompt": "sub" })), "");
    assert_eq!(run_hook("codex", "SessionStart", &json!({ "thread_id": "cx-sub" })), "");
    assert_eq!(run_hook("codex", "UserPromptSubmit", &json!({ "thread_id": "cx-sub", "prompt": "sub" })), "");
    assert_eq!(run_hook("codex", "UserPromptSubmit", &json!({ "thread_id": "cx-sub2", "parent_thread_id": "cx-root", "prompt": "sub" })), "");
    assert_eq!(run_hook("pi", "UserPromptSubmit", &json!({ "session_id": "pi-sub", "agent_id": "p1", "prompt": "sub" })), "");
    assert!(seen.lock().unwrap().is_empty(), "subagent hooks across claude-code/codex/pi must not call /api/hook");

    // 2. Root prompts for Claude Code, Codex, and Pi reach /api/hook and format memory context in each harness's output schema.
    let cc_out: Value = serde_json::from_str(&run_hook("claude-code", "UserPromptSubmit", &json!({ "session_id": "cc-root", "prompt": "Ship it" }))).unwrap();
    assert_eq!(cc_out["hookSpecificOutput"]["additionalContext"], "Keep tests green");

    let cx_out: Value = serde_json::from_str(&run_hook("codex", "UserPromptSubmit", &json!({ "thread_id": "cx-root", "prompt": "Ship it" }))).unwrap();
    assert_eq!(cx_out["hookSpecificOutput"]["additionalContext"], "Keep tests green");

    let pi_out: Value = serde_json::from_str(&run_hook("pi", "UserPromptSubmit", &json!({ "session_id": "pi-root", "prompt": "Ship it" }))).unwrap();
    assert_eq!(pi_out["context"], "Keep tests green");

    assert_eq!(seen.lock().unwrap().len(), 3, "all three root harness prompts reached /api/hook");

    shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
