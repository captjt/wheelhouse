//! The wrapper's pid checks are
//! strict. `/register` takes the caller's own pid or an ancestor's, live
//! or not nothing else; `/activate` only from the live registered wrapper
//! or below it.

use super::tests::raw;
use super::*;
use crate::worker::local::{Ancestry, may_activate, may_register, own_agents_hook};
use crate::worker::remote::tests::{pair, until_phase};

/// A process tree: 1 ← 10 (a shell) ← 20 (curl); 1 ← 30 (unrelated).
fn tree() -> Ancestry {
    [(1, (0, "launchd")), (10, (1, "bash")), (20, (10, "curl")), (30, (1, "zsh"))].into_iter().map(|(p, (pp, n))| (p, (pp, n.to_string()))).collect()
}

#[test]
fn r3_register_takes_the_callers_own_pid_or_an_ancestors() {
    let t = tree();
    assert!(may_register(&t, 20, 20), "its own");
    assert!(may_register(&t, 20, 10), "its parent: fake-rex's played wrapper, whose curl calls");
    assert!(!may_register(&t, 20, 30), "an unrelated live pid");
    assert!(!may_register(&t, 20, 99_999), "a dead pid, or one no process has");
    assert!(!may_register(&t, 10, 20), "a child's");
}

#[test]
fn r3_activate_only_from_the_live_wrapper_or_below_it() {
    let t = tree();
    assert!(may_activate(&t, 10, 10), "the wrapper itself");
    assert!(may_activate(&t, 20, 10), "a process under it");
    assert!(!may_activate(&t, 30, 10), "outside its tree");
    let mut dead = t.clone();
    dead.remove(&10);
    assert!(!may_activate(&dead, 10, 10) && !may_activate(&dead, 20, 10), "a dead wrapper's activate is refused");
}

/// A pane's tree, from its registered process (100) down. Each hook is `wh`,
/// run by a shell of the agent's.
fn pane(rows: &[(i32, i32, &str)]) -> Ancestry {
    rows.iter().map(|&(p, pp, n)| (p, (pp, n.to_string()))).collect()
}

#[test]
fn a_wrapped_agents_hooks_speak_for_its_run() {
    // `claude` on the worker's PATH is a wrapper that stays: proxy → claude.
    let t = pane(&[
        (100, 1, "proxy"),
        (110, 100, "claude"),
        (111, 110, "sh"),
        (112, 111, "wh"),
        // `claude -p` from that Claude's tool, and its hook.
        (120, 110, "zsh"),
        (121, 120, "claude"),
        (122, 121, "sh"),
        (123, 122, "wh"),
        // Something else the wrapper runs.
        (130, 100, "node"),
        (131, 130, "wh"),
    ]);
    assert!(own_agents_hook(&t, 112, 100, "claude"), "the pane's own agent, under its wrapper");
    assert!(own_agents_hook(&t, 112, 100, "/opt/bin/claude"), "the program by its path");
    assert!(!own_agents_hook(&t, 123, 100, "claude"), "one the agent runs");
    assert!(!own_agents_hook(&t, 131, 100, "claude"), "another program under the wrapper");
    assert!(!own_agents_hook(&t, 112, 100, ""), "a launch that names no program");
    // The same, with a wrapper that starts the agent through a shell script.
    let t = pane(&[(100, 1, "proxy"), (105, 100, "sh"), (110, 105, "claude"), (112, 110, "wh")]);
    assert!(own_agents_hook(&t, 112, 100, "claude"));
}

#[test]
fn an_unwrapped_agents_rule_is_as_it_was() {
    let t = pane(&[(100, 1, "claude"), (101, 100, "sh"), (102, 101, "wh"), (110, 100, "zsh"), (111, 110, "claude"), (112, 111, "wh"), (120, 1, "claude"), (121, 120, "wh")]);
    assert!(own_agents_hook(&t, 102, 100, "claude"), "its own");
    assert!(!own_agents_hook(&t, 112, 100, "claude"), "one from an agent it runs");
    assert!(!own_agents_hook(&t, 121, 100, "claude"), "another pane's");
}

/// Over the worker's socket, from this test's own process: a dead pid and
/// an unrelated live one are refused at `/register`; this process's parent
/// passes the check (and finds no launch); `/activate` for a live run's
/// launch, from outside its wrapper's tree, is refused.
#[tokio::test]
async fn r3_the_worker_socket_holds_the_strict_rule() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r3pid").await;
    let sock = b.dir.0.join("w.sock");
    let register = |pid: u32| json!({ "correlation": cs::new_id(), "block": "block:x", "pid": pid }).to_string();
    let dead = {
        let mut c = std::process::Command::new("true").spawn().unwrap();
        let pid = c.id();
        c.wait().unwrap();
        pid
    };
    let (status, resp) = raw(&sock, "POST", "/worker/local/v1/register", "", &register(dead)).await;
    assert_eq!(status, 403, "a dead pid: {resp}");
    let (status, resp) = raw(&sock, "POST", "/worker/local/v1/register", "", &register(1)).await;
    assert_eq!(status, 403, "an unrelated live pid: {resp}");
    let (status, resp) = raw(&sock, "POST", "/worker/local/v1/register", "", &register(std::os::unix::process::parent_id())).await;
    assert_eq!(status, 404, "its parent passes the check: {resp}");
    // A live run: its real wrapper registered and activated itself.
    let run = a.submit(pin.worker, &b.work, "First");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let l = b.w.read(crate::worker::open_launches).unwrap().into_iter().find(|l| l.attempt.run == run).unwrap();
    let (status, resp) = raw(&sock, "POST", "/worker/local/v1/activate", "", &json!({ "correlation": l.correlation }).to_string()).await;
    assert_eq!(status, 403, "outside the wrapper's tree: {resp}");
}

/// `t05`'s `launch.created`: when the socket peer equals the
/// registered wrapper's pid, `/activate` skips `ps` (just as `/register`
/// does). Spawning `ps` adds ~30 ms to every real wrapper's activate and
/// stalls it past `launch.created`, leaving the activation unconsumed
/// across a restart (`ActivationExpired`). A synthetic peer pid outside
/// `ps` proves the handler takes `peer == r.pid` without running `ps` and
/// consumes the activation, while any other peer still goes through `ps`
/// and is refused (403).
#[tokio::test]
async fn r5_activate_from_the_registered_wrapper_itself_skips_ps() {
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use tower::ServiceExt;

    use crate::execution::ids::{ActivationId, AttemptRef, BindingId, ControlId, CorrelationId, RunId};
    use crate::execution::journal::WrapperRegistration;
    use crate::execution::wire::{Activate, Launch};
    use crate::worker::journal::random_id;
    use crate::worker::local::{self, Peer};
    use crate::worker::{Settings, Worker, observe, rex};

    let dir = crate::worker::journal::temp_dir("r5act");
    let mut settings = Settings::new("/bin/wh".into(), dir.0.join("w.sock"));
    settings.path = Some("/usr/bin:/bin".into());
    let w = Worker::open(&dir.0.join("worker"), settings, std::sync::Arc::new(observe::Later::default()), rex::RexAdapter::open(Default::default())).unwrap();

    // A pid guaranteed absent from `ps`: proves `/activate` skips `ps` when
    // `peer == r.pid`, and still refuses any other peer via `ps`.
    let synthetic_pid = {
        let mut c = std::process::Command::new("true").spawn().unwrap();
        let pid = c.id();
        c.wait().unwrap();
        pid
    };
    let setup_launch = |pid: u32| {
        let control = ControlId(random_id());
        let attempt = AttemptRef { run: RunId(random_id()), n: 1 };
        let binding = BindingId(random_id());
        let corr = CorrelationId(random_id());
        let act = Activate {
            attempt,
            activation: ActivationId(random_id()),
            binding,
            generation: 1,
            intent_revision: 1,
            ttl_ms: 60_000,
            launch: Launch {
                argv: vec!["/bin/true".into()],
                env: Default::default(),
                unset: vec![],
                cwd: "/tmp".into(),
                then_deliver: None,
                token: false,
                disable_codex_mcp: false,
            },
            results: vec![],
            docket: None,
            lineage_generation: None,
        };
        w.tx(|t| {
            t.put_launch(control, attempt, binding, 1, 1, corr, None)?;
            t.set_registered(binding, 1, &WrapperRegistration { block: "block:1".into(), pid, at: crate::time::now_ms() })?;
            t.put_activation(control, &act, w.boot, w.mono_ms() + 60_000)?;
            Ok(())
        })
        .unwrap();
        (binding, corr)
    };
    let post_activate = |corr: CorrelationId, peer_pid: i32| {
        let app = local::router(w.clone());
        async move {
            let mut req = Request::builder()
                .method("POST")
                .uri(local::ACTIVATE)
                .header("content-type", "application/json")
                .body(Body::from(json!({ "correlation": corr }).to_string()))
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(Peer { pid: Some(peer_pid), uid: None }));
            app.oneshot(req).await.unwrap().status().as_u16()
        }
    };

    let (binding, corr) = setup_launch(synthetic_pid);
    // Another caller (this test process) for a launch whose wrapper isn't in `ps`: refused.
    assert_eq!(post_activate(corr, std::process::id() as i32).await, 403, "non-matching peer still checks ps and refuses");
    assert!(w.read(|t| t.launch(binding, 1)).unwrap().unwrap().activation.unwrap().consumed_at.is_none(), "refused call never consumes");

    // The registered wrapper's own peer pid: skips `ps`, consumes the activation, returns 200.
    assert_eq!(post_activate(corr, synthetic_pid as i32).await, 200, "matching peer skips ps and activates");
    assert!(w.read(|t| t.launch(binding, 1)).unwrap().unwrap().activation.unwrap().consumed_at.is_some(), "activation consumed");

    // Strict check still holds for a live wrapper: an unrelated live peer (pid 1) is refused,
    // while a child of the live wrapper (this test process under its parent) still passes via `ps`.
    let (_b2, corr2) = setup_launch(std::process::id());
    assert_eq!(post_activate(corr2, 1).await, 403, "unrelated live peer is still refused");
    let (_b3, corr3) = setup_launch(std::os::unix::process::parent_id());
    assert_eq!(post_activate(corr3, std::process::id() as i32).await, 200, "child of live wrapper passes via ps");
}
