//! T10 on stand-ins: the two-hub harness, a run pinned to mbp, and a stand-in agent in its
//! pane that runs the real `wh` CLI as its own children, the way an agent's
//! tool does. It reads its brief and memory, sends a message and answers
//! one, attaches a binary and an image against a reference, runs its
//! checks (reported) and opens a share; its hooks reach the Studio as
//! `Hook` events. An unrelated local process can't read through the
//! worker's endpoint, and another run's token is refused.

use super::*;
use crate::control::dispatch::tests::wh_bin;
use crate::execution::ids::{AttemptRef, RunId};
use crate::messages::{Caller, ME};
use crate::worker::remote::tests::{Mac, Plane, entries, pair, until_phase};
use std::path::{Path, PathBuf};

/// The stand-in agent: it runs, as its own children, each command the
/// test leaves in its run's queue, in order, and keeps what each printed.
/// One queue per run (`WH_RUN`), so two runs' agents never share one.
pub(crate) fn driver(b: &Mac) {
    let q = b.dir.0.join("q");
    std::fs::create_dir_all(&q).unwrap();
    let script = format!(
        r#"#!/bin/sh
{{ pwd; for a in "$@"; do printf '%s\n' "$a"; done; }} > '{ran}'
Q='{q}'/$WH_RUN
mkdir -p "$Q"
n=0
while [ -e '{world}' ]; do
  if [ -f "$Q/$n.sh" ]; then
    sh "$Q/$n.sh" > "$Q/$n.out" 2> "$Q/$n.err" < /dev/null
    echo $? > "$Q/$n.tmp" && mv "$Q/$n.tmp" "$Q/$n.rc"
    n=$((n+1))
  else
    sleep 0.05
  fi
done
"#,
        ran = b.dir.0.join("ran").display(),
        q = q.display(),
        world = b.dir.0.join("world.json").display()
    );
    let agent = b.dir.0.join("bin").join("claude");
    std::fs::write(&agent, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A run's pane, as the test drives its stand-in agent.
pub(crate) struct Pane {
    q: PathBuf,
    n: usize,
}

impl Pane {
    pub(crate) fn of(b: &Mac, run: RunId) -> Pane {
        Pane { q: b.dir.0.join("q").join(run.hex()), n: 0 }
    }

    /// Run `script` in the pane, as the agent's child: its exit, stdout, stderr.
    pub(crate) async fn sh(&mut self, script: &str) -> (i32, String, String) {
        let i = self.n;
        self.n += 1;
        std::fs::create_dir_all(&self.q).unwrap();
        let tmp = self.q.join(format!("{i}.new"));
        std::fs::write(&tmp, script).unwrap();
        std::fs::rename(&tmp, self.q.join(format!("{i}.sh"))).unwrap();
        let rc = self.q.join(format!("{i}.rc"));
        for _ in 0..1200 {
            if let Ok(s) = std::fs::read_to_string(&rc) {
                let out = std::fs::read_to_string(self.q.join(format!("{i}.out"))).unwrap_or_default();
                let err = std::fs::read_to_string(self.q.join(format!("{i}.err"))).unwrap_or_default();
                return (s.trim().parse().unwrap_or(-1), out, err);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the pane's agent didn't run `{script}`");
    }

    /// `wh ARGS` in the pane: the real CLI, from the agent.
    pub(crate) async fn wh(&mut self, args: &str) -> (i32, String, String) {
        self.sh(&format!("'{}' {args}", wh_bin().display())).await
    }

    /// `wh ARGS`, which must succeed: its stdout.
    pub(crate) async fn ok(&mut self, args: &str) -> String {
        let (rc, out, err) = self.wh(args).await;
        assert_eq!(rc, 0, "wh {args}: {err}{out}");
        out
    }
}

/// A real PNG's header, as the images module reads one: `w` by `h`.
pub(crate) fn png(w: u32, h: u32, salt: u8) -> Vec<u8> {
    let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    b.extend(w.to_be_bytes());
    b.extend(h.to_be_bytes());
    b.extend([8, 6, 0, 0, 0, 0, 0, 0, salt]);
    b
}

pub(crate) fn sha(b: &[u8]) -> String {
    format!("sha256:{}", crate::record::hex::encode(&sha2::Sha256::digest(b)))
}

/// A repo whose origin is acme/api: what the run's folder's memories are
/// (its worker reads it).
pub(crate) fn git_repo(dir: &Path) {
    for args in [
        vec!["init", "-q"],
        vec!["remote", "add", "origin", "git@github.com:acme/api.git"],
        vec!["-c", "user.name=Dana", "-c", "user.email=dana@acme.test", "commit", "-q", "--allow-empty", "-m", "start"],
    ] {
        let ok = std::process::Command::new("git").args(&args).current_dir(dir).status().unwrap().success();
        assert!(ok, "git {args:?}");
    }
}

pub(crate) fn owner() -> Caller {
    Caller { addr: ME.into(), block: None, session: None, who: Who::Owner }
}

/// The run's binding on the Studio, live.
pub(crate) fn bound(a: &Plane, run: RunId) -> cs::BindingRow {
    cs::binding_of(a.shared.lock().store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap()
}

/// The pid of the process in `block`: the run's agent (its wrapper's, after exec).
pub(crate) fn agent_pid(b: &Mac, block: &str) -> i32 {
    b.world.blocks(None).into_iter().find(|x| x["block_id"] == block).and_then(|x| x["pid"].as_i64()).expect("the pane runs a process") as i32
}

pub(crate) fn token_of(b: &Mac, run: RunId) -> String {
    std::fs::read_to_string(b.w.run_dir(AttemptRef { run, n: 1 }).unwrap().join("token")).unwrap()
}

pub(crate) async fn until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..400 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting until {what}");
}

/// One request over a unix socket, from this process: not a run's pane.
pub(crate) async fn raw(sock: &Path, method: &str, path: &str, token: &str, body: &str) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::UnixStream::connect(sock).await.unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nX-Wheelhouse: cli\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).await.unwrap();
    let status = resp.split_whitespace().nth(1).and_then(|x| x.parse().ok()).unwrap_or(0);
    (status, resp.split("\r\n\r\n").nth(1).unwrap_or_default().to_string())
}

/// T10's CLI half: the real `wh` from a remote run's pane on mbp does what
/// it does from a local pane, through mbp's worker and its token, against
/// the Studio: the same thread, digests, pins, actor and status.
#[tokio::test]
async fn t10_wh_from_a_remote_runs_pane_reads_writes_and_shares_on_the_studio() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("t10").await;
    driver(&b);
    git_repo(&b.work);
    // mbp's own settings: the run's folder is acme/api's checkout, with a
    // required check and an optional one that fails.
    let build = b.dir.0.join("build.lua");
    let checks = r#"checks = { test = { run = "echo all good", required = true }, lint = { run = "echo nope; exit 3", required = false } }"#;
    std::fs::write(&build, format!(r#"return {{ repos = {{ ["acme/api"] = {{ checkout = "{}", {checks} }} }} }}"#, b.work.display())).unwrap();
    let _env = crate::settings::EnvGuard::set(&[("WH_BUILD_CONFIG", Some(&build)), ("WH_TAILSCALE", Some(Path::new("/usr/bin/true")))]);
    {
        let mut core = b.hub.lock();
        core.tailnet_host = Some("mbp.tail1.ts.net".into());
        core.tailnet_owner = Some("you@example.com".into());
    }
    // A memory on the Studio, for acme/api.
    {
        let mut core = a.shared.lock();
        let w: crate::memory::Write = serde_json::from_value(json!({ "repo": "acme/api", "body": "The retry test is flaky because its clock is mocked twice." })).unwrap();
        crate::memory::remember(&mut core, &Who::Owner, w).unwrap();
    }
    let run = a.submit(pin.worker, &b.work, "Fix the flaky retry test");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let docket = a.run(run).docket;
    let bind = bound(&a, run);
    let block = bind.block.clone().unwrap();
    let mut p = Pane::of(&b, run);

    // The token: a file in the run's folder, 0600; only its hash on the Studio.
    let token = token_of(&b, run);
    assert!(is_secret(token.trim()), "a run token's secret: {token}");
    {
        use std::os::unix::fs::PermissionsExt;
        let f = b.w.run_dir(AttemptRef { run, n: 1 }).unwrap().join("token");
        assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
    }
    let env = p.sh("env").await.1;
    assert!(env.contains(&format!("WH_RUN={}", run.hex())) && env.contains(&format!("WH_BINDING={}", bind.binding_id.hex())), "{env}");
    assert!(env.contains(&format!("WH_SOCKET={}", b.dir.0.join("w.sock").display())), "the worker's own socket: {env}");
    assert!(!env.contains(token.trim()), "the secret is never in the agent's environment");

    // Its brief and its memory.
    let brief = p.ok("brief").await;
    assert!(brief.starts_with(&format!("# {docket}: ")), "{brief}");
    let recall = p.ok("recall --repo acme/api clock mocked").await;
    assert!(recall.contains("clock is mocked twice"), "{recall}");

    // It sends a question, you answer, and it reads your answer.
    let out = p.ok("send --to me --subject 'Ship it?' --option Yes --option No 'The retry fix is ready.'").await;
    let n: i64 = out.trim_start_matches('#').split_whitespace().next().unwrap().parse().unwrap();
    assert!(out.contains("in your inbox"), "{out}");
    let (m, answer) = {
        let mut core = a.shared.lock();
        let m = core.store.message(n).unwrap().unwrap();
        let answer = crate::messages::reply(&mut core, &owner(), n, "", Some("Yes")).unwrap();
        (m, answer)
    };
    assert_eq!((m.from_addr.as_str(), m.to_addr.as_str(), m.docket.as_deref()), (format!("mbp/{}", bind.label).as_str(), ME, Some(docket.as_str())), "threaded on its docket");
    let waited = p.ok(&format!("wait --thread {n} --timeout 20")).await;
    assert!(waited.contains("Chose: Yes") && waited.contains(&format!("#{} from me", answer.id)), "{waited}");
    assert_eq!(a.shared.lock().store.message(answer.id).unwrap().unwrap().status, "read", "it read your answer");
    // It answers your message, on the same thread.
    let replied = p.ok(&format!("reply {} 'Shipping it now.'", answer.id)).await;
    assert!(replied.contains("to me"), "{replied}");
    let e = entries(&a, &docket);
    let q = e.iter().find(|x| x.kind == "question" && x.data["message"] == n).expect("its question is on the record");
    assert_eq!((q.actor.typ.as_str(), q.actor.extra.get("block").and_then(|v| v.as_str())), ("agent", Some(block.as_str())), "as the agent, in its pane");
    let d = e.iter().find(|x| x.kind == "decision" && x.data["replies_to"] == n).expect("your answer");
    let r = e.iter().find(|x| x.kind == "note" && x.data["replies_to"] == answer.id).expect("its answer to yours");
    assert_eq!(r.data["answers"].as_str(), answer.entry.as_deref(), "it answers your entry");
    assert_eq!((d.actor.typ.as_str(), r.actor.typ.as_str()), ("person", "agent"));

    // A binary and an image against your reference: the same bytes, pinned.
    let blob: Vec<u8> = (0..=255u8).cycle().take(3000).collect();
    std::fs::write(b.work.join("trace.bin"), &blob).unwrap();
    let kept = p.ok("attach trace.bin --title 'Retry trace'").await;
    assert!(kept.starts_with(&format!("{docket} #")) && kept.contains("kept"), "{kept}");
    let reference = png(4, 3, 1);
    let r1 = {
        use base64::Engine;
        let mut core = a.shared.lock();
        let req: crate::server::Attach =
            serde_json::from_value(json!({ "name": "mock.png", "content": base64::engine::general_purpose::STANDARD.encode(&reference), "title": "What it should look like" }))
                .unwrap();
        crate::server::attach_as(&mut core, &docket, &owner(), req).unwrap().0["seq"].as_i64().unwrap()
    };
    let shot = png(4, 3, 2);
    std::fs::write(b.work.join("shot.png"), &shot).unwrap();
    let kept = p.ok(&format!("attach shot.png --against {r1}")).await;
    assert!(kept.contains("kept"), "{kept}");
    let arts = crate::artifacts::list(&a.shared.lock(), &docket).unwrap();
    let bin = arts.iter().find(|x| x["digest"] == sha(&blob)).expect("the binary, by its digest");
    assert_eq!((bin["source"].as_str(), bin["pinned"].as_bool()), (Some("agent"), Some(true)), "{bin}");
    let against = arts.iter().find(|x| x["digest"] == sha(&shot)).expect("the screenshot, by its digest");
    assert_eq!(against["against"], json!(r1), "{against}");
    // `wh images` here: both, each written where the agent can open it.
    let listed = p.ok("images").await;
    let paths: Vec<&str> = listed.lines().map(str::trim).filter(|l| l.starts_with('/')).collect();
    assert_eq!(paths.len(), 2, "{listed}");
    let mut got: Vec<String> = paths.iter().map(|x| sha(&std::fs::read(x).unwrap())).collect();
    got.sort();
    let mut want = vec![sha(&reference), sha(&shot)];
    want.sort();
    assert_eq!(got, want, "the bytes the Studio keeps");
    assert!(paths.iter().all(|x| x.starts_with(&b.w.run_dir(AttemptRef { run, n: 1 }).unwrap().display().to_string())), "in the run's folder: {listed}");

    // Its checks run here, on mbp, and are reported, never witnessed.
    let (rc, out, err) = p.wh(&format!("check {docket} --wait")).await;
    assert_eq!(rc, 0, "an optional check failing doesn't fail it: {err}{out}");
    assert!(out.contains("✓ test") && out.contains("✗ lint") && out.contains("optional"), "{out}");
    until("both checks are on the Studio's record", || entries(&a, &docket).iter().filter(|x| x.kind == "observed" && x.data["what"] == "check-report").count() == 2).await;
    let e = entries(&a, &docket);
    let test = e.iter().find(|x| x.kind == "observed" && x.data["what"] == "check-report" && x.data["name"] == "test").unwrap();
    assert_eq!(test.data["reported_by"], json!({ "worker": pin.worker, "label": "mbp" }));
    assert_eq!((test.data["ok"].as_bool(), crate::record::mark(test)), (Some(true), "said"), "reported, never witnessed");
    let out_hex = test.data["output"].as_str().unwrap().trim_start_matches("sha256:").to_string();
    assert_eq!(String::from_utf8(a.shared.lock().store.blob(&out_hex).unwrap().unwrap()).unwrap().trim(), "all good");
    assert!(crate::checks::latest(&e).is_empty(), "a gate never counts a reported check");

    // A note, as the agent; a docket it names is ignored (the token's is used).
    let noted = p.ok("note S-999 'The clock is mocked once now.'").await;
    assert!(noted.starts_with(&docket), "{noted}");
    let e = entries(&a, &docket);
    assert!(e.iter().any(|x| x.kind == "note" && x.body.as_deref() == Some("The clock is mocked once now.") && x.actor.typ == "agent"));

    // A share: the preview opens on mbp's loopback service; its message is the Studio's.
    let app = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = app.local_addr().unwrap().port();
    let shared = p.ok(&format!("share {port} --title 'The retry page'")).await;
    assert!(shared.contains("https://mbp.tail1.ts.net:75"), "{shared}");
    let k: i64 = shared.trim_start_matches('#').split_whitespace().next().unwrap().parse().unwrap();
    let msg = a.shared.lock().store.message(k).unwrap().unwrap();
    let preview = msg.preview.clone().unwrap();
    assert_eq!((preview["app_port"].as_u64(), preview["worker"].as_str(), msg.subject.as_deref()), (Some(u64::from(port)), Some("mbp"), Some("The retry page")));
    let up = b.hub.lock().previews.values().any(|v| v.remote && v.app_port == port && v.block.as_deref() == Some(block.as_str()));
    assert!(up, "the preview is mbp's own");
    // You answer it: it comes down on mbp, and the Studio hears.
    crate::messages::reply(&mut a.shared.lock(), &owner(), k, "", Some("Looks right")).unwrap();
    until("the preview comes down on mbp", || !b.hub.lock().previews.values().any(|v| v.app_port == port)).await;
    until("the Studio hears it's down", || a.shared.lock().store.message(k).unwrap().unwrap().preview.unwrap()["down"].is_string()).await;
    drop(app);
}

/// T10's hooks: a remote run's SessionStart, UserPromptSubmit and Stop reach
/// the Studio as `Hook` events and write the entries a local pane's hooks
/// write (`agents::hook`): its session's claim, a prompt's note (the run's
/// own first prompt isn't noted twice), its turn. The remote block never
/// enters the Studio's tracker, and mbp's hub makes no docket for it. A
/// `/clear` (another session in the pane) ends the attempt, `new_session`,
/// as it ends a local one, and its token dies with it.
#[tokio::test]
async fn t10_hooks_from_a_remote_pane_write_what_a_local_panes_do() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("t10h").await;
    driver(&b);
    let run = a.submit(pin.worker, &b.work, "Fix the flaky retry test");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let docket = a.run(run).docket;
    let block = bound(&a, run).block.unwrap();
    let mut p = Pane::of(&b, run);
    let hook = |event: &str, payload: Value| format!("printf '%s' '{}' | '{}' hook --agent claude-code {event}", payload.to_string().replace('\'', ""), wh_bin().display());
    let before = entries(&a, &docket).len();
    assert_eq!(p.sh(&hook("SessionStart", json!({ "session_id": "s-1", "source": "startup", "cwd": b.work }))).await.0, 0);
    until("its claim", || entries(&a, &docket).iter().any(|x| x.kind == "claim" && x.data["session"] == "s-1")).await;
    let claim = entries(&a, &docket).into_iter().find(|x| x.kind == "claim" && x.data["session"] == "s-1").unwrap();
    assert_eq!(
        (claim.data["source"].as_str(), claim.data["agent"]["host"].as_str(), claim.data["agent"]["block"].as_str()),
        (Some("startup"), Some("worker:mbp"), Some(block.as_str()))
    );
    assert_eq!(bound(&a, run).agent_session.as_deref(), Some("s-1"));
    // The run's own prompt: on the record already, from its start (A11).
    assert_eq!(p.sh(&hook("UserPromptSubmit", json!({ "session_id": "s-1", "prompt": "Fix the flaky retry test" }))).await.0, 0);
    assert_eq!(p.sh(&hook("UserPromptSubmit", json!({ "session_id": "s-1", "prompt": "Also cover the timeout path" }))).await.0, 0);
    assert_eq!(p.sh(&hook("Stop", json!({ "session_id": "s-1", "last_assistant_message": "Done: the clock is mocked once, and the timeout path is covered." }))).await.0, 0);
    until("its turn", || entries(&a, &docket).iter().any(|x| x.kind == "turn")).await;
    let e = entries(&a, &docket);
    let prompts: Vec<_> = e.iter().filter(|x| x.kind == "note" && x.data["via"] == "prompt").collect();
    assert_eq!(prompts.iter().filter(|x| x.body.as_deref() == Some("Fix the flaky retry test")).count(), 1, "the first prompt once");
    let second = prompts.iter().find(|x| x.body.as_deref() == Some("Also cover the timeout path")).expect("the second prompt");
    assert_eq!(
        (second.actor.typ.as_str(), second.data["session"].as_str(), second.data["block"].as_str()),
        ("person", Some("s-1"), Some(block.as_str())),
        "as agents::hook notes yours"
    );
    let turn = e.iter().find(|x| x.kind == "turn").unwrap();
    assert_eq!((turn.data["state"].as_str(), turn.data["block"].as_str(), turn.actor.typ.as_str()), (Some("done"), Some(block.as_str()), "hub"));
    assert!(turn.data["summary"].as_str().is_some_and(|s| s.starts_with("Done")), "{}", turn.data);
    assert!(e.len() > before);
    // The Studio's view of the binding, and no tracker entry for its block.
    let binding = bound(&a, run).binding_id;
    let view = a.shared.lock().live.get(binding).unwrap();
    assert_eq!((view.session.as_deref(), view.state.as_deref()), (Some("s-1"), Some("idle")));
    assert!(!a.shared.lock().agents.by_block.contains_key(&block), "a remote block never enters the tracker");
    assert!(b.hub.lock().store.docket_ids().unwrap().is_empty(), "mbp's hub makes no docket for the run's pane");
    // A hook that reached mbp's hub without the run's token (a Rex restore
    // lost the pane's variables): the worker makes it the same event, for
    // a process in the pane (its agent's own here), never for this test's.
    let agent_pid = agent_pid(&b, &block);
    assert!(!b.w.remote_hook("block:nobody", agent_pid, "Stop", "claude-code", &json!({})).await.unwrap(), "no run holds that pane");
    let said = json!({ "session_id": "s-1", "last_assistant_message": "Back after a restore." });
    assert!(b.w.remote_hook(&block, std::process::id() as i32, "Stop", "claude-code", &said).await.is_err(), "not from the pane");
    assert!(b.w.remote_hook(&block, agent_pid, "Stop", "claude-code", &said).await.unwrap());
    until("its second turn", || entries(&a, &docket).iter().any(|x| x.kind == "turn" && x.body.as_deref() == Some("Back after a restore."))).await;
    // The other shape a worker may send: the payload whole, under `payload`.
    let control = a.shared.lock().store.conn().query_row("SELECT v FROM meta WHERE k = ?1", [cs::META_CONTROL], |r| r.get::<_, String>(0)).unwrap();
    let nested = json!({ "agent": "claude-code", "payload": { "session_id": "s-1", "last_assistant_message": "Nested, as the partition sends it." } });
    let body = crate::execution::wire::EventBody::Hook { event: "Stop".into(), session: Some("s-1".into()), data: nested };
    b.w.emit(crate::execution::ids::ControlId::parse(&control).unwrap(), AttemptRef { run, n: 1 }, crate::execution::wire::Lane::Run, body).unwrap();
    until("the nested hook's turn", || entries(&a, &docket).iter().any(|x| x.kind == "turn" && x.body.as_deref() == Some("Nested, as the partition sends it."))).await;
    // `/clear`: another session in the pane ends the attempt, new_session.
    let token = token_of(&b, run);
    assert!(check(a.shared.lock().store.conn(), token.trim(), Some(pin.worker)).unwrap().is_ok());
    assert_eq!(p.sh(&hook("SessionStart", json!({ "session_id": "s-2", "source": "clear" }))).await.0, 0);
    until_phase(&b, &a, run, 1, AttemptPhase::Ended).await;
    let at = a.attempt(run, 1);
    assert_eq!((at.outcome, at.end_reason), (Some(crate::execution::codes::Outcome::Exited), Some(crate::execution::codes::ReasonCode::NewSession)));
    assert!(!entries(&a, &docket).iter().any(|x| x.kind == "claim" && x.data["session"] == "s-2"), "the new session isn't the run's");
    let refused = check(a.shared.lock().store.conn(), token.trim(), Some(pin.worker)).unwrap().unwrap_err();
    assert_eq!(refused.code, ErrorCode::Unauthenticated, "its token died with it: {}", refused.message);
}

/// The peer-pid check and the token's scope: a
/// local process that isn't in the run's pane can't use its token through
/// the worker; a pane with another run's token is refused; a token is
/// claimed once and kept only as its hash; a docket in a body is ignored;
/// there's no route to approve, deny, pick, change Settings, pass a pen,
/// start, cancel or publish; a token dies with a new generation, expires,
/// and is renewed while its binding lives.
#[tokio::test]
async fn t10_only_the_runs_own_pane_and_token_reach_the_studio() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("t10p").await;
    driver(&b);
    let run = a.submit(pin.worker, &b.work, "First");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let run2 = a.submit(pin.worker, &b.work, "Second");
    until_phase(&b, &a, run2, 1, AttemptPhase::Running).await;
    let (docket, docket2) = (a.run(run).docket, a.run(run2).docket);
    let token = token_of(&b, run);
    let sock = b.dir.0.join("w.sock");

    // This test's own process isn't in the run's pane: refused, though its
    // token is right.
    let (status, body) = raw(&sock, "GET", "/agent/v1/brief", token.trim(), "").await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("isn't in a Wheelhouse run's pane"), "{body}");
    // The pane with another run's token: refused, and nothing of the other run read.
    let mut p = Pane::of(&b, run);
    let other = b.w.run_dir(AttemptRef { run: run2, n: 1 }).unwrap().join("token");
    let (rc, out, err) = p.sh(&format!("WH_RUN_TOKEN_FILE='{}' '{}' brief", other.display(), wh_bin().display())).await;
    assert_ne!(rc, 0, "{out}");
    assert!(err.contains("isn't this pane's run's") && !out.contains(&docket2), "{err}{out}");
    // Its own works.
    assert!(p.ok("brief").await.starts_with(&format!("# {docket}: ")));

    // Claimed once; only the hash kept.
    let binding = bound(&a, run).binding_id;
    let (hash_kept, rows): (String, i64) = {
        let core = a.shared.lock();
        let c = core.store.conn();
        let rows: i64 = c.query_row("SELECT COUNT(*) FROM exec_tokens WHERE binding_id = ?1", [binding.hex()], |r| r.get(0)).unwrap();
        let h: String = c.query_row("SELECT hash FROM exec_tokens WHERE binding_id = ?1", [binding.hex()], |r| r.get(0)).unwrap();
        (h, rows)
    };
    assert_eq!((rows, hash_kept), (1, hash(token.trim())));
    let dump: String = a.shared.lock().store.conn().query_row("SELECT group_concat(token_id || hash || scope || expires_at) FROM exec_tokens", [], |r| r.get(0)).unwrap();
    assert!(!dump.contains(token.trim()), "the secret isn't kept");
    let activation = cs::activation_of(a.shared.lock().store.conn(), binding).unwrap().unwrap().0;
    let other_hash = hash("whrun1_someoneelsessecretsomeoneelsessecretsomeo");
    let again = claim(a.shared.lock().store.conn(), pin.worker, &ClaimReq { activation, generation: 1, hash: other_hash }).unwrap().unwrap_err();
    assert_eq!(again.code, ErrorCode::Gone, "another hash for a claimed binding and generation is 410");

    // From the pane, raw: a docket in the body is ignored.
    let raw_note = format!(
        "curl -s --unix-socket \"$WH_SOCKET\" -H \"Authorization: Bearer $(cat \"$WH_RUN_TOKEN_FILE\")\" -H 'Content-Type: application/json' -d '{}' http://localhost/agent/v1/note",
        json!({ "body": "Scoped by its token.", "docket": docket2 })
    );
    let (rc, out, err) = p.sh(&raw_note).await;
    assert_eq!(rc, 0, "{out}{err}");
    assert!(entries(&a, &docket).iter().any(|x| x.body.as_deref() == Some("Scoped by its token.")), "{out}");
    let client = reqwest::Client::new();
    assert!(!entries(&a, &docket2).iter().any(|x| x.body.as_deref() == Some("Scoped by its token.")), "never the docket the body named");
    for path in ["approve", "deny", "pick", "settings", "pen", "start", "cancel", "publish", "runs", "dockets/S-1/approve"] {
        let res = client.post(format!("{}/agent/v1/{path}", a.url())).bearer_auth(token.trim()).json(&json!({})).send().await.unwrap();
        assert!(!res.status().is_success(), "/agent/v1/{path} answered {}", res.status());
    }
    let res = client.get(format!("{}/agent/v1/brief", a.url())).send().await.unwrap();
    assert_eq!(res.status(), 401, "no token, no brief");
    let res = client.get(format!("{}/agent/v1/brief", a.url())).bearer_auth(token.trim()).send().await.unwrap();
    assert_eq!(res.status(), 401, "a host worker's run's token alone, without its worker, is refused");

    // Renewed while its binding lives; expired; dead with a new generation.
    let c = || a.shared.lock();
    c().store.conn().execute("UPDATE exec_tokens SET expires_at = ?1", [crate::time::ms_ago(-3600)]).unwrap();
    assert!(check(c().store.conn(), token.trim(), Some(pin.worker)).unwrap().is_ok());
    let renewed: String = c().store.conn().query_row("SELECT expires_at FROM exec_tokens WHERE hash = ?1", [hash(token.trim())], |r| r.get(0)).unwrap();
    assert!(renewed > crate::time::ms_ago(-11 * 3600), "renewed to 12 hours: {renewed}");
    c().store.conn().execute("UPDATE exec_tokens SET expires_at = ?1 WHERE hash = ?2", params![crate::time::ms_ago(60), hash(token.trim())]).unwrap();
    assert!(check(c().store.conn(), token.trim(), Some(pin.worker)).unwrap().unwrap_err().message.contains("expired"));
    c().store.conn().execute("UPDATE exec_tokens SET expires_at = ?1 WHERE hash = ?2", params![crate::time::ms_ago(-3600), hash(token.trim())]).unwrap();
    c().store.conn().execute("UPDATE exec_bindings SET generation = generation + 1 WHERE binding_id = ?1", [binding.hex()]).unwrap();
    assert!(check(c().store.conn(), token.trim(), Some(pin.worker)).unwrap().is_err(), "a newer generation revokes it");
    let revoked: Option<String> = c().store.conn().query_row("SELECT revoked_at FROM exec_tokens WHERE hash = ?1", [hash(token.trim())], |r| r.get(0)).unwrap();
    assert!(revoked.is_some());
    // Through another worker than its run's: refused.
    let token2 = token_of(&b, run2);
    let other_worker = WorkerId(cs::new_id());
    assert_eq!(check(c().store.conn(), token2.trim(), Some(other_worker)).unwrap().unwrap_err().code, ErrorCode::Forbidden);
    // The sweep revokes a token whose attempt ended.
    c().store.conn().execute("UPDATE exec_attempts SET phase = 'ended' WHERE run_id = ?1", [run2.hex()]).unwrap();
    let revoked = sweep(c().store.conn()).unwrap();
    assert_eq!(revoked, 1);
}

#[test]
fn whrun1_hkdf_prf_is_deterministic_across_restarts_with_hedged_mldsa65_keys() {
    use crate::crypto::Algorithm;
    use crate::record::Key;

    let seed = [0x9cu8; 32];
    let control = ControlId(cs::new_id());
    let binding = BindingId(cs::new_id());

    // Simulate two worker boots loading the same ML-DSA-65 seed.
    let boot1 = Key::from_seed_with_alg("worker", Algorithm::MlDsa65, &seed).unwrap();
    let boot2 = Key::from_seed_with_alg("worker", Algorithm::MlDsa65, &seed).unwrap();

    let t1 = mint(&boot1, control, binding, 1);
    let t2 = mint(&boot1, control, binding, 1);
    let t3 = mint(&boot2, control, binding, 1);
    let t_gen2 = mint(&boot1, control, binding, 2);

    assert!(is_secret(&t1), "v2 token must keep exact 50-char whrun1_ wire format: {t1}");
    assert_eq!(t1, t2, "repeated mint on same ML-DSA-65 key must be identical");
    assert_eq!(t1, t3, "mint after worker restart from same seed must be identical");
    assert_ne!(t1, t_gen2, "different generation must derive a distinct token");
    assert!(mint_legacy_ed25519(&boot1, control, binding, 1).is_none(), "legacy fallback applies only to Ed25519 keys");

    // Ed25519 worker key also derives deterministic v2 tokens AND offers legacy v1 fallback.
    let ed = Key::from_seed("worker", &seed).unwrap();
    let ed_v2 = mint(&ed, control, binding, 1);
    let ed_legacy = mint_legacy_ed25519(&ed, control, binding, 1).unwrap();
    assert_eq!(ed_v2, t1, "HKDF PRF depends only on 32-byte seed, not signature algorithm");
    assert!(is_secret(&ed_legacy));
    assert_ne!(ed_v2, ed_legacy, "v2 HKDF PRF is domain-separated from legacy v1 signature hash");
}
