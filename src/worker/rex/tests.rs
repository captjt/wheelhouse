//! The Rex adapter on rex-rs: every operation on
//! `rex::testing::MockServer`, the resend rule for a lost create reply, and
//! the backend's choice and fallback. MockServer doesn't implement
//! Rex's idempotency key, so these test the adapter's rules, not Rex's
//! dedupe.

use super::mock::MockRex;
use super::*;
use crate::execution::ids::BindingId;
use serde_json::json;

const WRAPPER_CORRELATION: &str = "0123456789abcdef0123456789abcdef";

fn quick() -> Waits {
    Waits {
        create: Duration::from_millis(200),
        create_hard: Duration::from_millis(700),
        call: Duration::from_secs(5),
        enter: [Duration::from_millis(5); 3],
        backoff: Duration::from_millis(20),
        capture: Duration::from_secs(5),
        connect: Duration::from_secs(5),
        join: Duration::from_millis(200),
    }
}

/// A world with the `wheelhouse` session and one agent's pane in it.
fn world() -> Value {
    json!({
        "host_id": "host-m3c", "instance_id": "rex-boot-1",
        "sessions": [{ "session_id": "session:wh", "label": "wheelhouse", "windows": [{ "window_id": "window:ship", "label": "ship", "blocks": [
            { "block_id": "block:ship", "label": "ship", "cwd": "/w", "process": "claude", "pid": 4242,
              "screen": "line 1\nline 2\n> ",
              "records": [{ "state": "idle", "app": "claude-code", "updated_at": "2026-12-13T00:00:00Z" }] }
        ] }] }]
    })
}

fn argv() -> Vec<String> {
    ["/usr/local/bin/wh", "__activate", "--correlation", WRAPPER_CORRELATION, "--socket", "/tmp/w.sock"].map(str::to_string).to_vec()
}

fn req<'a>(session_label: &'a str, label: &'a str, argv: &'a [String], place: &'a Place, anchor: Option<&'a str>, key: Option<&'a str>) -> CreateReq<'a> {
    CreateReq { session_label, session: None, label, cwd: "/w", argv, place, anchor, idempotency_key: key }
}

/// A Created outcome's ids.
fn made(o: &CreateOutcome) -> Option<(&str, Option<&str>, &str)> {
    match o {
        CreateOutcome::Created { session, window, block } => Some((session, window.as_deref(), block)),
        _ => None,
    }
}

async fn api(m: &MockRex) -> RexAdapter {
    let a = RexAdapter::with_waits(RexSetting::Api, m.server.endpoint(), quick());
    a.choose().await;
    a
}

/// Every operation on the Api backend, each by its rex-rs call, with what
/// it answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_operation_goes_through_rex_rs() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    assert_eq!(a.in_use(), InUse { backend: "api", why: "api".into() });
    assert!(matches!(a.backend(), RexBackend::Api(_)));

    // ids: server.status, read on the connection, and again on each refresh.
    assert_eq!(a.ids(), RexIds { instance: "host-m3c".into(), boot: "rex-boot-1".into() });
    assert_eq!(a.refresh().await.unwrap(), None, "unchanged");
    m.edit(|w| w["instance_id"] = json!("rex-boot-1b"));
    assert_eq!(a.refresh().await.unwrap().map(|b| b.boot), Some("rex-boot-1".to_string()), "a new instance_id gives the ids before");
    m.edit(|w| w["instance_id"] = json!("rex-boot-1"));
    a.refresh().await.unwrap();
    let cap = a.capability();
    assert_eq!((cap.instance.as_str(), cap.boot.as_str()), ("host-m3c", "rex-boot-1"));
    assert_eq!(matches!(cap.create_idempotency, CreateIdempotency::ServerLifetime), KEYS_WIRED, "Rex's key claimed once the creates send one");

    // create: in a session that's there, a tab of its own, with the key.
    let argv = argv();
    let o = a.create(&req("wheelhouse", "D-1", &argv, &Place::Tab, None, Some("wh-b1-1"))).await;
    let CreateOutcome::Created { session, window, block } = o else { panic!("{o:?}") };
    assert_eq!(session, "session:wh");
    assert!(window.is_some() && m.blocks().contains(&block));
    let nw = m.calls("session.new_window");
    assert_eq!(nw.len(), 1);
    assert_eq!(nw[0]["idempotency_key"], "wh-b1-1");
    assert_eq!(nw[0]["window_label"], "D-1");
    assert_eq!(nw[0]["focus"], false, "never takes focus, as `rex run --focus=false`");
    assert_eq!(nw[0]["layout"]["block"]["label"], "D-1");
    assert_eq!(nw[0]["layout"]["block"]["options"]["command"], json!(argv));
    assert_eq!(nw[0]["layout"]["block"]["options"]["cwd"], "/w");
    assert!(nw[0]["layout"]["block"]["options"].get("env").is_none(), "nothing per-run in Rex's saved environment");
    assert!(a.0.api.keys_in_flight().is_empty(), "the key is in flight only during its call");

    // create: beside an anchor, a split.
    let beside = Place::Beside { anchor: BindingId(crate::worker::journal::random_id()), dir: "right".into() };
    let o = a.create(&req("wheelhouse", "D-1b", &argv, &beside, Some("block:ship"), Some("wh-b2-1"))).await;
    assert!(matches!(&o, CreateOutcome::Created { window: None, .. }), "{o:?}");
    let ns = m.calls("session.new_split");
    assert_eq!((ns[0]["anchor_id"].as_str(), ns[0]["direction"].as_str(), ns[0]["side"].as_str()), (Some("block:ship"), Some("horizontal"), Some("after")));
    assert_eq!(ns[0]["idempotency_key"], "wh-b2-1");

    // create: no such session yet, so a new one, labeled.
    let o = a.create(&req("Review", "R-1", &argv, &Place::Tab, None, Some("wh-b3-1"))).await;
    let CreateOutcome::Created { session: review, .. } = o else { panic!("{o:?}") };
    let c = m.calls("session.create");
    assert_eq!((c[0]["label"].as_str(), c[0]["idempotency_key"].as_str()), (Some("Review"), Some("wh-b3-1")));
    assert_eq!(c[0]["initial_windows"][0]["window_label"], "R-1");
    assert!(m.read()["sessions"].as_array().unwrap().iter().any(|s| s["session_id"] == review.as_str() && s["label"] == "Review"));

    // records, foreground, capture, readiness.
    let records = a.records("session:wh", "block:ship").await.unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].state, "idle");
    assert_eq!(a.foreground("session:wh", "block:ship").await.unwrap(), Some(Foreground { name: "claude".into(), pid: Some(4242) }));
    assert_eq!(a.capture("session:wh", "block:ship", 2).await.unwrap(), "line 2\n> ");
    assert_eq!(
        m.calls(&format!("{}.format", crate::mirror::TERMINAL))[0]["args"],
        json!({ "format": "text", "trim": true, "max_bytes": 983040 }),
        "in parts, through rex-rs's Terminal::format"
    );
    let (ready, lines) = a.readiness("session:wh", "block:ship", AgentApp::Codex).await;
    assert_eq!(ready, InputReadiness::Ready, "{lines:?}");

    // type_text: read first, the paste as Rex's paste event, then Enter alone, as a key.
    assert_eq!(a.type_text("session:wh", "block:ship", "Fix the bug").await, Typed::Sent);
    let w = m.read();
    assert_eq!(w["pasted"], json!([{ "block": "block:ship", "text": "Fix the bug" }]));
    assert_eq!(
        w["keys"].as_array().map(|k| k.iter().map(|k| (k["key"]["key"].as_str(), k["key"]["action"].as_str())).collect::<Vec<_>>()),
        Some(vec![(Some("enter"), Some("press")), (Some("enter"), Some("release"))])
    );

    // An agent mid-turn isn't typed into, and nothing is pasted.
    m.edit(|w| w["sessions"][0]["windows"][0]["blocks"][0]["records"][0]["state"] = json!("working"));
    assert!(matches!(a.type_text("session:wh", "block:ship", "Again").await, Typed::NotSent(_)));
    assert_eq!(m.read()["pasted"].as_array().unwrap().len(), 1);

    // keys: each as Rex's key event, all known before any is pressed.
    a.keys("session:wh", "block:ship", &["escape", "1", "enter"]).await.unwrap();
    assert_eq!(m.read()["keys"].as_array().unwrap().len(), 2 + 6);
    assert!(a.keys("session:wh", "block:ship", &["1", "hyper-f13"]).await.is_err());
    assert_eq!(m.read()["keys"].as_array().unwrap().len(), 8, "a key it doesn't know presses nothing");

    // rename and close.
    a.rename("session:wh", "block:ship", "ship-2").await.unwrap();
    assert_eq!(m.read()["sessions"][0]["windows"][0]["blocks"][0]["label"], "ship-2");
    a.close("session:wh", "block:ship").await.unwrap();
    assert!(!m.blocks().contains(&"block:ship".to_string()));
    assert!(a.close("session:wh", "block:ship").await.is_err(), "a pane that's gone");
}

/// M0's three outcomes on the Api backend: Created with its ids;
/// NotCreated only when Rex refused (or nothing was sent); Unknown when a
/// reply names no pane, or Rex fails in a way that may come after the pane.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_create_is_created_not_created_or_unknown() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    let argv = argv();
    let tab = req("wheelhouse", "D-2", &argv, &Place::Tab, None, Some("wh-b-1"));
    for (code, status) in [(::rex::ErrorCode::Conflict, 409), (::rex::ErrorCode::NotFound, 404), (::rex::ErrorCode::BadRequest, 400)] {
        m.server.fail("session.new_window", code.clone(), status, "refused");
        let o = a.create(&tab).await;
        assert!(matches!(o, CreateOutcome::NotCreated { .. }), "{code:?}: {o:?}");
    }
    for (code, status) in [(::rex::ErrorCode::Internal, 500), (::rex::ErrorCode::Timeout, 504)] {
        m.server.fail("session.new_window", code.clone(), status, "may have made it");
        let o = a.create(&tab).await;
        assert!(matches!(o, CreateOutcome::Unknown { .. }), "{code:?}: {o:?}");
    }
    m.server.reply("session.new_window", json!({ "window_id": "window:x", "block_ids": [], "revision": 1 }));
    let o = a.create(&tab).await;
    assert!(matches!(&o, CreateOutcome::Unknown { why } if why.contains("names no pane")), "{o:?}");
    // A split in a direction there's none of: nothing is sent.
    let odd = Place::Beside { anchor: BindingId(crate::worker::journal::random_id()), dir: "sideways".into() };
    let before = m.calls("session.new_split").len();
    assert!(matches!(a.create(&req("wheelhouse", "D-3", &argv, &odd, Some("block:ship"), None)).await, CreateOutcome::NotCreated { .. }));
    assert_eq!(m.calls("session.new_split").len(), before);
    // A session list that fails: nothing was sent.
    m.server.fail("session.list", ::rex::ErrorCode::Internal, 500, "busy");
    assert!(matches!(a.create(&tab).await, CreateOutcome::NotCreated { .. }));
}

/// On a timeout the first call may still finish, so it's
/// never sent again; the outcome is Unknown once the hard wait is out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_create_that_times_out_is_never_sent_again() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let rx = Mutex::new(rx);
    m.server.on("session.new_window", move |_| {
        // Rex takes its time: past the hard wait.
        let _ = rx.lock().unwrap().recv_timeout(Duration::from_secs(3));
        Ok(json!({ "window_id": "window:late", "block_ids": ["block:late"], "revision": 1 }))
    });
    let argv = argv();
    let o = a.create(&req("wheelhouse", "D-4", &argv, &Place::Tab, None, Some("wh-b4-1"))).await;
    let _ = tx.send(());
    assert!(matches!(&o, CreateOutcome::Unknown { why } if why.contains("may still finish")), "{o:?}");
    assert_eq!(m.calls("session.new_window").len(), 1, "sent once, never again while it may still run");
    assert!(m.calls("session.list_blocks").is_empty(), "no look either: the connection never closed");
}

/// The reply is lost with its connection. Rex made the pane:
/// the look finds it by its name, and nothing is sent again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_reply_is_looked_for_and_its_pane_found() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    let (server, world) = (m.server.clone(), m.world.clone());
    m.server.on("session.new_window", move |p| {
        // Made, then the connection drops before the reply.
        let b = json!({ "block_id": "block:made", "label": p["window_label"], "cwd": "/w", "process": "claude", "records": [] });
        world.lock().unwrap()["sessions"][0]["windows"].as_array_mut().unwrap().push(json!({ "window_id": "window:made", "label": p["window_label"], "blocks": [b] }));
        server.drop_controls();
        Ok(json!({ "window_id": "window:made", "block_ids": ["block:made"], "revision": 1 }))
    });
    let argv = argv();
    let o = a.create(&req("wheelhouse", "D-5", &argv, &Place::Tab, None, Some("wh-b5-1"))).await;
    assert_eq!(made(&o), Some(("session:wh", Some("window:made"), "block:made")), "{o:?}");
    assert_eq!(m.calls("session.new_window").len(), 1, "found by the look: never sent again");
    assert!(!m.calls("session.list_blocks").is_empty(), "the look read the session");
}

/// A lost reply, found by the wrapper's record: a pane Rex named otherwise is
/// found by the `wh` record whose title is the launch's correlation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_reply_is_found_by_the_wrappers_record() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    let (server, world) = (m.server.clone(), m.world.clone());
    m.server.on("session.new_window", move |_| {
        let wrapper = json!({ "state": "working", "app": "wh", "title": WRAPPER_CORRELATION });
        let b = json!({ "block_id": "block:wrapped", "label": "zsh", "cwd": "/w", "process": "wh", "records": [wrapper] });
        world.lock().unwrap()["sessions"][0]["windows"].as_array_mut().unwrap().push(json!({ "window_id": "window:w", "label": "zsh", "blocks": [b] }));
        server.drop_controls();
        Ok(json!({}))
    });
    let argv = argv();
    let o = a.create(&req("wheelhouse", "D-6", &argv, &Place::Tab, None, Some("wh-b6-1"))).await;
    assert_eq!(made(&o), Some(("session:wh", Some("window:w"), "block:wrapped")), "{o:?}");
    assert_eq!(m.calls("session.new_window").len(), 1);
}

/// The reply is lost, and a complete read on the same
/// server shows nothing made. Only then is the same call sent again, with
/// the same key, once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resend_comes_only_after_the_look_shows_nothing() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    let (server, sent) = (m.server.clone(), Arc::new(std::sync::atomic::AtomicU32::new(0)));
    let world = m.world.clone();
    let s2 = sent.clone();
    m.server.on("session.new_window", move |p| {
        if s2.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            // Lost before Rex made anything.
            server.drop_controls();
            return Ok(json!({}));
        }
        let b = json!({ "block_id": "block:second", "label": p["window_label"], "cwd": "/w", "process": "claude", "records": [] });
        world.lock().unwrap()["sessions"][0]["windows"].as_array_mut().unwrap().push(json!({ "window_id": "window:second", "label": p["window_label"], "blocks": [b] }));
        Ok(json!({ "window_id": "window:second", "block_ids": ["block:second"], "revision": 1 }))
    });
    let argv = argv();
    let o = a.create(&req("wheelhouse", "D-7", &argv, &Place::Tab, None, Some("wh-b7-1"))).await;
    assert_eq!(made(&o), Some(("session:wh", Some("window:second"), "block:second")), "{o:?}");
    let order: Vec<String> =
        m.server.requests().into_iter().map(|r| r.method).filter(|m| m == "session.new_window" || m == "session.list_blocks" || m == "server.status").collect();
    let first = order.iter().position(|m| m == "session.new_window").unwrap();
    let resend = order.iter().rposition(|m| m == "session.new_window").unwrap();
    assert!(first < resend, "{order:?}");
    assert!(
        order[first..resend].iter().any(|m| m == "server.status") && order[first..resend].iter().any(|m| m == "session.list_blocks"),
        "the server and the look, before the resend: {order:?}"
    );
    let calls = m.calls("session.new_window");
    assert_eq!(calls.len(), 2, "sent again once");
    assert_eq!(calls[0]["idempotency_key"], calls[1]["idempotency_key"], "with the same key");
    assert_eq!(calls[0]["idempotency_key"], "wh-b7-1");
}

/// A second failure, or a look that fails, is Unknown; nothing is
/// sent a third time, nor sent again without a complete look.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_failure_or_a_failed_look_is_unknown() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    let server = m.server.clone();
    m.server.on("session.new_window", move |_| {
        server.drop_controls();
        Ok(json!({}))
    });
    let argv = argv();
    let tab = req("wheelhouse", "D-8", &argv, &Place::Tab, None, Some("wh-b8-1"));
    let o = a.create(&tab).await;
    assert!(matches!(&o, CreateOutcome::Unknown { why } if why.contains("sent again")), "{o:?}");
    assert_eq!(m.calls("session.new_window").len(), 2, "once, and once again: never a third");

    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    let server = m.server.clone();
    m.server.on("session.new_window", move |_| {
        server.drop_controls();
        Ok(json!({}))
    });
    m.edit(|w| w["fail_list"] = json!(true));
    let o = a.create(&tab).await;
    assert!(matches!(&o, CreateOutcome::Unknown { why } if why.contains("look")), "{o:?}");
    assert_eq!(m.calls("session.new_window").len(), 1, "a look that fails sends nothing again");
}

/// A lost reply with no key (a caller that journaled none): the look still
/// runs, but a create Rex couldn't dedupe is never sent again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_reply_with_no_key_is_never_sent_again() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    let server = m.server.clone();
    m.server.on("session.new_window", move |_| {
        server.drop_controls();
        Ok(json!({}))
    });
    let argv = argv();
    let o = a.create(&req("wheelhouse", "D-12", &argv, &Place::Tab, None, None)).await;
    assert!(matches!(&o, CreateOutcome::Unknown { why } if why.contains("no key")), "{o:?}");
    assert_eq!(m.calls("session.new_window").len(), 1);
    assert!(!m.calls("session.list_blocks").is_empty(), "it looked first");
}

/// Rex restarted between the call and the look (another `instance_id`):
/// never sent again, whatever the look would show. The worker's recovery
/// settles it by the wrapper's record.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_reply_across_a_restart_is_never_sent_again() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    let (server, world) = (m.server.clone(), m.world.clone());
    m.server.on("session.new_window", move |_| {
        world.lock().unwrap()["instance_id"] = json!("rex-boot-2");
        server.drop_controls();
        Ok(json!({}))
    });
    let argv = argv();
    let o = a.create(&req("wheelhouse", "D-9", &argv, &Place::Tab, None, Some("wh-b9-1"))).await;
    assert!(matches!(&o, CreateOutcome::Unknown { why } if why.contains("restarted")), "{o:?}");
    assert_eq!(m.calls("session.new_window").len(), 1);
    assert!(m.calls("session.list_blocks").is_empty(), "no look across a restart");
    assert_eq!(a.ids().boot, "rex-boot-2", "the reconnect read the new instance");
}

/// On the Api backend, a create that Rex made is Created with its ids
/// even when naming the pane afterwards fails, since a rename is cosmetic
/// and the Api backend names the pane in its create call.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_rename_never_undoes_a_create() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    m.server.fail("session.set_block_label", ::rex::ErrorCode::Internal, 500, "not ready");
    let argv = argv();
    let o = a.create(&req("wheelhouse", "D-10", &argv, &Place::Tab, None, Some("wh-b10-1"))).await;
    let CreateOutcome::Created { session, block, .. } = o else { panic!("{o:?}") };
    assert!(a.rename(&session, &block, "D-10").await.is_err());
    assert!(m.blocks().contains(&block), "the pane stays, Created");
    assert!(m.calls("session.set_block_label").len() <= 1);
}

// ---- Choosing the backend -------------------------------------------------------

/// `auto` with `WH_REX` set is the CLI: the stand-in speaks only the CLI,
/// so every e2e suite runs unchanged. Rex's API isn't even tried.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_is_the_cli_under_wh_rex() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let fake = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");
    let _env = crate::settings::EnvGuard::set(&[("WH_REX", Some(&fake))]);
    let m = MockRex::start(world()).await;
    let a = RexAdapter::with_waits(RexSetting::Auto, m.server.endpoint(), quick());
    assert!(a.api_client().await.unwrap().is_none());
    assert_eq!(a.in_use(), InUse { backend: "cli", why: "cli: WH_REX set".into() });
    assert!(matches!(a.capability().create_idempotency, CreateIdempotency::None));
    assert!(m.server.hellos().is_empty(), "Rex's API never tried");
}

/// `auto` with no stand-in: Api when Rex answers on revision 31, Cli when
/// it shares no revision or isn't there. `cli` is the CLI whatever answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_is_the_api_when_rex_answers_else_the_cli() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let _env = crate::settings::EnvGuard::set(&[("WH_REX", None)]);
    let m = MockRex::start(world()).await;
    let a = RexAdapter::with_waits(RexSetting::Auto, m.server.endpoint(), quick());
    a.choose().await;
    assert_eq!(a.in_use(), InUse { backend: "api", why: "api".into() });
    assert!(matches!(a.backend(), RexBackend::Api(_)));
    let hello = &m.server.hellos()[0];
    assert_eq!((hello["client"]["name"].as_str(), hello["client"]["kind"].as_str()), (Some("wheelhouse-worker"), Some("wheelhouse")));
    assert!(!m.calls("session.attach_all").is_empty(), "every connection asks for every session's events");

    let old = MockRex::start(world()).await;
    old.server.set_revisions(0, ::rex::api::API_REVISION - 1);
    let a = RexAdapter::with_waits(RexSetting::Auto, old.server.endpoint(), quick());
    a.choose().await;
    assert_eq!(a.in_use(), InUse { backend: "cli", why: "cli: no common revision".into() });

    let gone = RexAdapter::with_waits(RexSetting::Auto, ::rex::Endpoint::Unix(std::env::temp_dir().join("wh-m3c-no-such.sock")), quick());
    gone.choose().await;
    assert!(gone.in_use().why.starts_with("cli: Rex's API didn't answer"), "{:?}", gone.in_use());

    let cli = RexAdapter::with_waits(RexSetting::Cli, m.server.endpoint(), quick());
    let hellos = m.server.hellos().len();
    cli.choose().await;
    assert_eq!(cli.in_use(), InUse { backend: "cli", why: "cli: execution.rex is cli".into() });
    assert_eq!(m.server.hellos().len(), hellos);
}

/// `api` never falls back: a Rex that doesn't answer is the worker's
/// fault, said by `in_use`, and a create sends nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api_never_falls_back() {
    let a = RexAdapter::with_waits(RexSetting::Api, ::rex::Endpoint::Unix(std::env::temp_dir().join("wh-m3c-none.sock")), quick());
    a.choose().await;
    let u = a.in_use();
    assert!(u.backend == "api" && u.why.starts_with("api: not connected"), "{u:?}");
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_millis(60)).await;
        let _ = a.api_client().await;
    }
    assert!(matches!(a.backend(), RexBackend::Api(_)), "still Api after failed reconnects");
    let argv = argv();
    assert!(matches!(a.create(&req("wheelhouse", "D-11", &argv, &Place::Tab, None, None)).await, CreateOutcome::NotCreated { .. }));
}

/// Under `auto`, three reconnects in a row that fail switch to the CLI:
/// `RuntimeCap` says `none` now, and a link waiting in
/// `until_switched` ends, to register again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_failed_reconnects_fall_back_to_the_cli_and_re_register() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let _env = crate::settings::EnvGuard::set(&[("WH_REX", None)]);
    let m = MockRex::start(world()).await;
    let a = Arc::new(RexAdapter::with_waits(RexSetting::Auto, m.server.endpoint(), quick()));
    a.choose().await;
    assert!(matches!(a.backend(), RexBackend::Api(_)));
    let link = {
        let a = a.clone();
        tokio::spawn(async move { a.until_switched(std::future::pending::<Result<()>>()).await })
    };
    // Rex goes away: its connections drop and its socket is gone.
    m.server.drop_controls();
    drop(m);
    let mut tries = 0;
    while matches!(a.backend(), RexBackend::Api(_)) && tries < 100 {
        tries += 1;
        tokio::time::sleep(Duration::from_millis(30)).await;
        let _ = a.api_client().await;
    }
    assert_eq!(a.in_use(), InUse { backend: "cli", why: format!("cli: fell back after {FALLBACK_AFTER} failed reconnects") });
    assert!(a.0.api.failures() >= FALLBACK_AFTER);
    assert!(matches!(a.capability().create_idempotency, CreateIdempotency::None));
    let ended = tokio::time::timeout(Duration::from_secs(2), link).await.expect("the link stops").unwrap();
    assert!(ended.is_err_and(|e| e.to_string().contains("backend changed")), "and registers again");
}

/// A Rex restart, under `auto` on the CLI with no stand-in, makes the
/// choice again; nothing else does.
#[test]
fn a_new_instance_makes_the_choice_again_only_under_auto_on_the_cli() {
    use RexSetting::*;
    assert!(choose_again(Auto, false, false, "boot-1", "boot-2"), "a restart");
    assert!(choose_again(Auto, false, false, "", "boot-1"), "a Rex that wasn't up at boot");
    assert!(!choose_again(Auto, false, false, "boot-1", "boot-1"));
    assert!(!choose_again(Auto, false, false, "boot-1", ""), "no instance read");
    assert!(!choose_again(Auto, true, false, "boot-1", "boot-2"), "WH_REX: the CLI for good");
    assert!(!choose_again(Auto, false, true, "boot-1", "boot-2"), "already on the API");
    assert!(!choose_again(Cli, false, false, "boot-1", "boot-2"));
    assert!(!choose_again(Api, false, false, "boot-1", "boot-2"));
}

/// The create key: on the Api backend
/// only, one per spawn, within Rex's 128 bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_create_key_is_the_bindings_and_spawns_on_the_api_only() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    let b = BindingId(crate::worker::journal::random_id());
    let k1 = a.create_key(b, 1).unwrap();
    assert_eq!(k1, format!("wh-{}-1", b.0.hex()));
    assert!(k1.len() <= 128);
    assert_ne!(Some(k1), a.create_key(b, 2), "a new spawn, a new key");
    let cli = RexAdapter::with_waits(RexSetting::Cli, m.server.endpoint(), quick());
    cli.choose().await;
    assert_eq!(cli.create_key(b, 1), None, "the CLI has no key");
}

#[test]
fn the_wrappers_correlation_and_the_keys_events() {
    assert_eq!(correlation_of(&argv()), Some(WRAPPER_CORRELATION));
    assert_eq!(correlation_of(&["claude".to_string()]), None);
    assert_eq!(key_event("enter"), Some(KeyEvent { key: "enter", mods: "", text: "\r", codepoint: 13 }));
    assert_eq!(key_event("escape"), Some(KeyEvent { key: "escape", mods: "", text: "", codepoint: 27 }));
    assert_eq!(key_event("7"), Some(KeyEvent { key: "digit_7", mods: "", text: "7", codepoint: 55 }));
    assert_eq!(key_event("up"), Some(KeyEvent { key: "arrow_up", mods: "", text: "", codepoint: 0 }));
    assert_eq!(key_event("ctrl+e"), Some(KeyEvent { key: "key_e", mods: "ctrl", text: "", codepoint: u32::from(b'e') }));
    assert_eq!(key_event("alt+m"), Some(KeyEvent { key: "key_m", mods: "alt", text: "", codepoint: u32::from(b'm') }));
    assert_eq!(key_event("f13"), None);
}

/// The Api backend on a real Rex: a scratch server of the test's own (its
/// socket, state folder and config under a scratch folder), never the
/// default one, with stand-in programs in its panes. Run by hand:
///
/// ```sh
/// d=$(mktemp -d); : >"$d/init.lua"
/// rex server run --listen "unix://$d/rex.sock" --state-dir "$d/state" --restore=false --config "$d/init.lua" &
/// REX_SCRATCH_SERVER="unix://$d/rex.sock" cargo test --bin wh scratch_rex -- --ignored --nocapture
/// kill %1; rm -rf "$d"
/// ```
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a scratch Rex server at REX_SCRATCH_SERVER"]
async fn on_a_scratch_rex_server() {
    let Ok(at) = std::env::var("REX_SCRATCH_SERVER") else { return };
    let a = RexAdapter::with_endpoint(RexSetting::Api, ::rex::Endpoint::parse(&at).unwrap());
    a.choose().await;
    assert_eq!(a.in_use(), InUse { backend: "api", why: "api".into() });
    let c = a.api_client().await.unwrap().expect("on its API");
    let list = api_call(&c, "session.list", json!({})).await.unwrap();
    assert!(list["sessions"].as_array().is_some_and(|s| s.iter().all(|s| s["label"] != "wh-scratch")), "a scratch server only: {list}");
    let ids = a.ids();
    assert!(!ids.boot.is_empty(), "{ids:?}");

    let argv = vec!["/bin/sleep".to_string(), "600".to_string()];
    let made_in = |o: &CreateOutcome| made(o).map(|(s, w, b)| (s.to_string(), w.map(str::to_string), b.to_string())).unwrap_or_else(|| panic!("{o:?}"));
    // A new session, a tab in it, and a split beside the first pane.
    // Keys new to this run: Rex dedupes a key across runs minutes apart,
    // answering with the earlier call's ids even once that session is gone.
    let run = crate::worker::journal::random_id().short();
    let key = |n: u32| format!("wh-scratch-{run}-{n}");
    let (k1, k2, k3) = (key(1), key(2), key(3));
    let (session, _, first) = made_in(&a.create(&req("wh-scratch", "D-1", &argv, &Place::Tab, None, Some(&k1))).await);
    let (s2, w2, second) = made_in(&a.create(&req("wh-scratch", "D-2", &argv, &Place::Tab, None, Some(&k2))).await);
    assert_eq!(s2, session);
    assert!(w2.is_some());
    let beside = Place::Beside { anchor: BindingId(crate::worker::journal::random_id()), dir: "right".into() };
    let (_, _, third) = made_in(&a.create(&req("wh-scratch", "D-3", &argv, &beside, Some(&first), Some(&k3))).await);
    let blocks = api_call(&c, "session.list_blocks", json!({ "session_id": session })).await.unwrap();
    let labels: BTreeMap<String, String> =
        blocks["blocks"].as_array().unwrap().iter().map(|b| (b["block_id"].as_str().unwrap().to_string(), b["label"].as_str().unwrap_or_default().to_string())).collect();
    assert_eq!((labels[&first].as_str(), labels[&second].as_str(), labels[&third].as_str()), ("D-1", "D-2", "D-3"), "named as the create asked: {blocks}");

    // Rex's own dedupe: the same call with the same key, a moment
    // later, makes nothing and answers the first call's pane.
    let again = req("wh-scratch", "D-2", &argv, &Place::Tab, None, Some(&k2));
    let replay = Call::of(&again, Some(&session)).unwrap().send(&c).await.unwrap();
    say!("scratch Rex: a create sent again with its key answered {replay:?}");
    let after = api_call(&c, "session.list_blocks", json!({ "session_id": session })).await.unwrap();
    assert_eq!(after["blocks"].as_array().unwrap().len(), 3, "the key made nothing new: {after}");
    assert_eq!(made(&replay).map(|(_, _, b)| b.to_string()), Some(second.clone()), "and answered the first call's pane");

    // The look finds a pane by its name.
    let found = a.0.api.look(&c, &req("wh-scratch", "D-2", &argv, &Place::Tab, None, None), Some(&session)).await.unwrap();
    assert!(matches!(&found, Look::Found(o) if made(o).map(|(_, _, b)| b) == Some(second.as_str())), "found by its name");
    assert!(matches!(a.0.api.look(&c, &req("wh-scratch", "D-9", &argv, &Place::Tab, None, None), Some(&session)).await.unwrap(), Look::Absent));

    // Reads, typing and keys.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let fg = a.foreground(&session, &first).await.unwrap().expect("a foreground process");
    assert_eq!(fg.name, "sleep", "{fg:?}");
    assert!(fg.pid.is_some());
    a.records(&session, &first).await.unwrap();
    a.capture(&session, &first, 10).await.unwrap();
    assert!(matches!(a.type_text(&session, &first, "never typed").await, Typed::NotSent(_)), "no agent between turns there");
    a.keys(&session, &first, &["escape"]).await.unwrap();
    a.rename(&session, &first, "D-1b").await.unwrap();

    // Closed, each; then the session, which Rex keeps once it's empty.
    for b in [&first, &second, &third] {
        a.close(&session, b).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let left = api_call(&c, "session.list_blocks", json!({ "session_id": session })).await.unwrap();
    assert!(left["blocks"].as_array().is_some_and(|b| b.is_empty()), "{left}");
    api_call(&c, "session.destroy", json!({ "session_id": session })).await.unwrap();
}

// ---- review regressions ---------------------------------------------------------

/// A Claude Code screen at its prompt, below `n` lines of output: what a
/// long-lived agent's pane holds.
fn long_screen(n: usize) -> String {
    let mut s: String = (0..n).map(|i| format!("line {i} xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n")).collect();
    s.push_str("────────────────────\n❯ \n");
    s
}

/// A pane whose screen and scrollback are larger than one reply (Rex
/// caps a control message at 1 MiB) is read in parts, through `max_bytes`
/// and `blob_read`, and its readiness still classifies.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_screen_larger_than_one_reply_is_read_in_parts() {
    let mut w = world();
    w["reply_cap"] = json!(4096);
    w["sessions"][0]["windows"][0]["blocks"][0]["screen"] = json!(long_screen(2000));
    w["sessions"][0]["windows"][0]["blocks"][0]["records"] = json!([]);
    let m = MockRex::start(w).await;
    let a = api(&m).await;
    let tail = a.capture("session:wh", "block:ship", 2).await.expect("read in parts");
    assert_eq!(tail.lines().map(str::trim_end).collect::<Vec<_>>(), ["────────────────────", "❯"]);
    let (ready, _) = a.readiness("session:wh", "block:ship", AgentApp::ClaudeCode).await;
    assert_eq!(ready, InputReadiness::Ready, "its readiness classifies");
    assert!(m.calls(&format!("{}.blob_read", crate::mirror::TERMINAL)).len() > 1, "the rest read with blob_read");
}

/// `RuntimeCap` says `server_lifetime` only when the worker's creates
/// carry Rex's key, which `worker::commands` passes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_capability_claims_a_key_only_when_creates_send_one() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    let sends = include_str!("../commands.rs").contains("rex.create_key(");
    let claims = matches!(a.capability().create_idempotency, CreateIdempotency::ServerLifetime);
    assert_eq!(claims, sends, "the capability says what the creates do");
}

/// A create that outlived its wait may still run on the server after
/// its connection closed, so it's never sent again, even to the same
/// instance after a look that shows nothing: Unknown, for recovery.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_create_that_outlived_its_wait_is_never_sent_again() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    let server = m.server.clone();
    m.server.on("session.new_window", move |_| {
        // Past the 200 ms wait, then the connection drops: Rex may still make it.
        std::thread::sleep(Duration::from_millis(400));
        server.drop_controls();
        Ok(json!({}))
    });
    let argv = argv();
    let o = a.create(&req("wheelhouse", "D-20", &argv, &Place::Tab, None, Some("wh-b20-1"))).await;
    assert!(matches!(&o, CreateOutcome::Unknown { .. }), "{o:?}");
    assert_eq!(m.calls("session.new_window").len(), 1, "never sent again");
}

/// The look takes a pane by its name only as the sweep does: one pane
/// with that name, and no wrapper's record on it. Two panes with the name
/// may be someone else's and ours: Unknown, never a guess.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_name_two_panes_share_is_never_taken_for_the_launchs() {
    let mut w = world();
    let theirs = json!({ "block_id": "block:theirs", "label": "D-21", "cwd": "/w", "process": "zsh", "records": [] });
    w["sessions"][0]["windows"].as_array_mut().unwrap().push(json!({ "window_id": "window:theirs", "label": "D-21", "blocks": [theirs] }));
    let m = MockRex::start(w).await;
    let a = api(&m).await;
    let (server, world) = (m.server.clone(), m.world.clone());
    m.server.on("session.new_window", move |p| {
        let b = json!({ "block_id": "block:ours", "label": p["window_label"], "cwd": "/w", "process": "zsh", "records": [] });
        world.lock().unwrap()["sessions"][0]["windows"].as_array_mut().unwrap().push(json!({ "window_id": "window:ours", "label": p["window_label"], "blocks": [b] }));
        server.drop_controls();
        Ok(json!({}))
    });
    let argv = argv();
    let o = a.create(&req("wheelhouse", "D-21", &argv, &Place::Tab, None, Some("wh-b21-1"))).await;
    assert!(matches!(&o, CreateOutcome::Unknown { .. }), "two panes named D-21: {o:?}");
    assert_eq!(m.calls("session.new_window").len(), 1, "and never sent again");
}

/// A pane named as the launch but carrying another launch's wrapper
/// record isn't this launch's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pane_with_another_wrappers_record_is_never_taken_by_its_name() {
    let mut w = world();
    let other = json!({ "state": "working", "app": "wh", "title": "ffffffffffffffffffffffffffffffff" });
    let b = json!({ "block_id": "block:other", "label": "D-22", "cwd": "/w", "process": "wh", "records": [other] });
    w["sessions"][0]["windows"].as_array_mut().unwrap().push(json!({ "window_id": "window:other", "label": "D-22", "blocks": [b] }));
    let m = MockRex::start(w).await;
    let a = api(&m).await;
    let server = m.server.clone();
    let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let world = m.world.clone();
    m.server.on("session.new_window", move |p| {
        if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
            server.drop_controls();
            return Ok(json!({}));
        }
        let b = json!({ "block_id": "block:mine", "label": p["window_label"], "cwd": "/w", "process": "zsh", "records": [] });
        world.lock().unwrap()["sessions"][0]["windows"].as_array_mut().unwrap().push(json!({ "window_id": "window:mine", "label": p["window_label"], "blocks": [b] }));
        Ok(json!({ "window_id": "window:mine", "block_ids": ["block:mine"], "revision": 1 }))
    });
    let argv = argv();
    let o = a.create(&req("wheelhouse", "D-22", &argv, &Place::Tab, None, Some("wh-b22-1"))).await;
    assert_ne!(made(&o).map(|(_, _, b)| b), Some("block:other"), "another launch's pane: {o:?}");
}

/// Keys go as Rex's key events, a press then a release, as `rex
/// send-key` sends them (so a pane in the kitty keyboard protocol gets what
/// the CLI would send), and so does the Enter after a paste.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keys_go_as_rex_send_key_sends_them() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    a.keys("session:wh", "block:ship", &["escape", "1", "enter"]).await.unwrap();
    assert_eq!(a.type_text("session:wh", "block:ship", "Fix it").await, Typed::Sent);
    let w = m.read();
    assert!(w["written"].as_array().is_none_or(|a| a.is_empty()), "no raw bytes: {}", w["written"]);
    let keys: Vec<(String, String, String, u64)> = w["keys"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|k| {
            let e = &k["key"];
            (
                e["key"].as_str().unwrap_or_default().into(),
                e["action"].as_str().unwrap_or_default().into(),
                e["text"].as_str().unwrap_or_default().into(),
                e["unshifted_codepoint"].as_u64().unwrap_or(0),
            )
        })
        .collect();
    let k = |key: &str, action: &str, text: &str, cp: u64| (key.to_string(), action.to_string(), text.to_string(), cp);
    assert_eq!(
        keys,
        [
            k("escape", "press", "", 27),
            k("escape", "release", "", 27),
            k("digit_1", "press", "1", 49),
            k("digit_1", "release", "", 49),
            k("enter", "press", "\r", 13),
            k("enter", "release", "", 13),
            // The Enter after the paste.
            k("enter", "press", "\r", 13),
            k("enter", "release", "", 13),
        ]
    );
}

/// The Enter after a paste is tried again on a new connection when its
/// connection dropped, as the CLI tries again with a new process; the
/// paste is never sent twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_enter_after_a_paste_is_tried_again_on_a_new_connection() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    let (server, world) = (m.server.clone(), m.world.clone());
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let d2 = dropped.clone();
    // The first Enter, however it's sent, loses its connection.
    let enter = move |p: &Value, w: &mut Value| -> Result<Value, ::rex::ApiError> {
        if !d2.swap(true, std::sync::atomic::Ordering::SeqCst) {
            server.drop_controls();
        }
        let _ = p;
        let _ = w;
        Ok(json!({}))
    };
    let enter = Arc::new(enter);
    let (e1, w1) = (enter.clone(), world.clone());
    m.server.on(&format!("{}.write", crate::mirror::TERMINAL), move |p| e1(&p, &mut w1.lock().unwrap()));
    let (e2, w2) = (enter.clone(), world.clone());
    m.server.on("block.event", move |p| {
        let mut w = w2.lock().unwrap();
        if p["event"]["type"] == "paste" {
            push_json(&mut w["pasted"], json!({ "block": p["block_id"], "text": p["event"]["payload"]["text"] }));
            return Ok(json!({}));
        }
        e2(&p, &mut w)
    });
    assert_eq!(a.type_text("session:wh", "block:ship", "Fix it").await, Typed::Sent);
    assert!(dropped.load(std::sync::atomic::Ordering::SeqCst), "the first Enter's connection dropped");
    assert_eq!(m.read()["pasted"].as_array().map(Vec::len), Some(1), "pasted once");
}

fn push_json(v: &mut Value, item: Value) {
    match v.as_array_mut() {
        Some(a) => a.push(item),
        None => *v = json!([item]),
    }
}

/// A call never waits long behind a connect under way: it fails fast,
/// and the connect goes on for the next.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_never_waits_long_behind_a_slow_connect() {
    let m = MockRex::start(world()).await;
    let a = Arc::new(api(&m).await);
    let slow = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (s2, world) = (slow.clone(), m.world.clone());
    m.server.on("server.status", move |_| {
        if s2.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1500));
        }
        let w = world.lock().unwrap();
        Ok(json!({ "host_id": w["host_id"], "instance_id": w["instance_id"] }))
    });
    slow.store(true, std::sync::atomic::Ordering::SeqCst);
    m.server.drop_controls();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let first = {
        let a = a.clone();
        tokio::spawn(async move { a.api_client().await.map(|c| c.is_some()) })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    let since = std::time::Instant::now();
    let second = a.records("session:wh", "block:ship").await;
    let took = since.elapsed();
    assert!(took < Duration::from_millis(900), "waited {took:?} behind the connect ({second:?})");
    assert!(first.await.unwrap().is_ok_and(|on| on), "the connect itself goes on");
}

/// A hard wait shorter than the soft one never panics.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hard_wait_below_the_soft_one_never_panics() {
    let m = MockRex::start(world()).await;
    let waits = Waits { create: Duration::from_millis(300), create_hard: Duration::from_millis(100), ..quick() };
    let a = RexAdapter::with_waits(RexSetting::Api, m.server.endpoint(), waits);
    a.choose().await;
    m.server.on("session.new_window", |_| {
        std::thread::sleep(Duration::from_millis(500));
        Ok(json!({ "window_id": "window:late", "block_ids": ["block:late"], "revision": 1 }))
    });
    let argv = argv();
    let o = a.create(&req("wheelhouse", "D-23", &argv, &Place::Tab, None, Some("wh-b23-1"))).await;
    assert!(matches!(o, CreateOutcome::Unknown { .. }), "{o:?}");
}

/// On a scratch Rex: a pane with about 2 MB of output reads its last
/// lines, and its readiness classifies (run as `on_a_scratch_rex_server`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a scratch Rex server at REX_SCRATCH_SERVER"]
async fn on_a_scratch_rex_a_long_pane_reads() {
    let Ok(at) = std::env::var("REX_SCRATCH_SERVER") else { return };
    let a = RexAdapter::with_endpoint(RexSetting::Api, ::rex::Endpoint::parse(&at).unwrap());
    a.choose().await;
    let script = "i=0; while [ $i -lt 30000 ]; do echo \"line $i xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\"; i=$((i+1)); done; printf '%s\\n' '────────────────────' '❯ '; exec sleep 600";
    let argv = vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()];
    let o = a.create(&req("wh-scratch-long", "L-1", &argv, &Place::Tab, None, None)).await;
    let (session, _, block) = made(&o).map(|(s, w, b)| (s.to_string(), w.map(str::to_string), b.to_string())).unwrap_or_else(|| panic!("{o:?}"));
    let mut last = Err(anyhow!("not read"));
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        last = a.capture(&session, &block, 2).await;
        if last.as_ref().is_ok_and(|t| t.contains('❯')) {
            break;
        }
    }
    let tail = last.expect("a pane past 1 MB reads");
    assert_eq!(tail.lines().map(str::trim_end).collect::<Vec<_>>(), ["────────────────────", "❯"], "{tail:?}");
    let (ready, lines) = a.readiness(&session, &block, AgentApp::ClaudeCode).await;
    assert_eq!(ready, InputReadiness::Ready, "{lines:?}");
    let c = a.api_client().await.unwrap().unwrap();
    api_call(&c, "session.destroy", json!({ "session_id": session })).await.unwrap();
}

/// On a scratch Rex: what a raw-mode program reads from the Api
/// backend's keys is byte for byte what it reads from `rex send-key`, with
/// the kitty keyboard protocol off, in mode 1, and in mode 31. `WH_REX`
/// names the same server for the CLI. The program keeps the bytes as hex,
/// one stream, since how many keys one `read` gets differs with timing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a scratch Rex server at REX_SCRATCH_SERVER, and WH_REX naming it"]
async fn on_a_scratch_rex_keys_are_what_rex_send_key_sends() {
    let (Ok(at), Some(_)) = (std::env::var("REX_SCRATCH_SERVER"), std::env::var_os("WH_REX")) else { return };
    let a = RexAdapter::with_endpoint(RexSetting::Api, ::rex::Endpoint::parse(&at).unwrap());
    a.choose().await;
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-m3c-keys-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(&dir.0).unwrap();
    let echo = dir.0.join("echo.py");
    std::fs::write(
        &echo,
        "import sys,tty,os\nmodes = sys.argv[1].encode().decode('unicode_escape').encode()\ntty.setraw(0)\nos.write(1, modes)\nos.write(1, b'ready\\r\\n')\nout = open(sys.argv[2], 'ab', buffering=0)\nwhile True:\n    out.write(os.read(0, 256).hex().encode())\n",
    )
    .unwrap();
    // The worker's keys, and every other key `key_event` / `validate_terminal_keys` names.
    let keys = ["enter", "escape", "1", "7", "y", "n", "tab", "shift+tab", "backspace", "space", "up", "down", "right", "left", "ctrl+c", "ctrl+e", "alt+m"];
    let mut session = None;
    for (name, modes) in [("plain", ""), ("kitty1", "\\x1b[>1u"), ("kitty31", "\\x1b[>31u")] {
        let out = dir.0.join(format!("{name}.txt"));
        let argv = vec!["/usr/bin/python3".to_string(), "-u".to_string(), echo.display().to_string(), modes.to_string(), out.display().to_string()];
        let o = a.create(&req("wh-scratch-keys", name, &argv, &Place::Tab, None, None)).await;
        let (s, _, b) = made(&o).map(|(s, w, b)| (s.to_string(), w, b.to_string())).unwrap_or_else(|| panic!("{o:?}"));
        session = Some(s.clone());
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let read = |p: &std::path::Path| std::fs::read_to_string(p).unwrap_or_default();
        a.0.cli.send_keys(&s, &b, &keys).await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let cli = read(&out);
        std::fs::write(&out, "").unwrap();
        a.keys(&s, &b, &keys).await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let api = read(&out);
        say!("scratch Rex keys in {name}: rex send-key {cli:?}, the Api backend {api:?}");
        assert!(!cli.is_empty(), "{name}: the program read the CLI's keys");
        assert_eq!(api, cli, "{name}: the same bytes as rex send-key");
    }
    let c = a.api_client().await.unwrap().unwrap();
    api_call(&c, "session.destroy", json!({ "session_id": session.unwrap() })).await.unwrap();
}

/// Rex's key lasts as long as its server, claimed only on the Api
/// backend whose creates send one.
#[test]
fn a_key_is_claimed_only_on_the_api_with_keys_sent() {
    assert!(matches!(create_idempotency(true, true), CreateIdempotency::ServerLifetime));
    assert!(matches!(create_idempotency(true, false), CreateIdempotency::None));
    assert!(matches!(create_idempotency(false, true), CreateIdempotency::None));
    assert!(matches!(create_idempotency(false, false), CreateIdempotency::None));
}

/// A switch after the count was taken (the follower read the backend,
/// then the switch landed, then it waited) ends the wait at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switch_since_the_count_was_taken_ends_the_wait_at_once() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    let seen = a.switch_count();
    a.set(!a.on_api(), "a switch in between".into());
    let waited = tokio::time::timeout(Duration::from_millis(500), a.until_switched_from(seen, std::future::pending::<Result<()>>())).await;
    assert!(waited.is_ok_and(|r| r.is_err()), "the switch in between ends the wait");
    // No switch since: it waits for `f`.
    let seen = a.switch_count();
    assert_eq!(a.until_switched_from(seen, async { Ok(7) }).await.unwrap(), 7);
}

/// A pane named as the launch but held for another launch (the
/// worker's partition) isn't this launch's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pane_held_for_another_launch_is_never_taken_by_its_name() {
    let mut w = world();
    let b = json!({ "block_id": "block:held", "label": "D-24", "cwd": "/w", "process": "zsh", "records": [] });
    w["sessions"][0]["windows"].as_array_mut().unwrap().push(json!({ "window_id": "window:held", "label": "D-24", "blocks": [b] }));
    let m = MockRex::start(w).await;
    let a = api(&m).await;
    a.set_held(Arc::new(|b: &str| b == "block:held"));
    let server = m.server.clone();
    m.server.on("session.new_window", move |_| {
        server.drop_controls();
        Ok(json!({}))
    });
    let argv = argv();
    let o = a.create(&req("wheelhouse", "D-24", &argv, &Place::Tab, None, None)).await;
    assert!(matches!(&o, CreateOutcome::Unknown { why } if why.contains("no key")), "not taken for its name: {o:?}");
}

/// A resent create with the same key makes one pane on
/// the Api backend (MockServer), and `worker::commands::bind` journals and
/// sends that key.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resent_create_with_the_same_key_makes_one_pane_on_the_api_backend() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    let b = BindingId(crate::worker::journal::random_id());
    let key = a.create_key(b, 1).expect("Api backend produces a create key");
    let argv = argv();
    let before = m.blocks().len();

    // Direct resend with the same key: one pane made, same block returned.
    let r = req("wheelhouse", "D-30", &argv, &Place::Tab, None, Some(&key));
    let first = a.create(&r).await;
    let second = a.create(&r).await;
    let (s1, w1, b1) = made(&first).expect("first create succeeded");
    let (s2, w2, b2) = made(&second).expect("resent create succeeded");
    assert_eq!((s1, w1, b1), (s2, w2, b2), "same pane returned for the same key");
    assert_eq!(m.blocks().len(), before + 1, "only one pane created across both calls");
    let calls = m.calls("session.new_window");
    assert_eq!(calls.len(), 2, "both calls reached MockServer");
    assert_eq!(calls[0]["idempotency_key"], key);
    assert_eq!(calls[1]["idempotency_key"], key);

    // End-to-end through `worker::commands::bind`: the key is journaled on
    // the launch and sent on `CreateReq`, and `KEYS_WIRED` claims it.
    let dir = crate::worker::journal::temp_dir("api-key");
    let cwd = dir.0.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut cfg = crate::worker::Settings::new(std::path::PathBuf::from("/bin/true"), dir.0.join("wh.sock"));
    cfg.tick = Duration::from_secs(60);
    let control = crate::execution::ids::ControlId(crate::worker::journal::random_id());
    let adapter = api(&m).await;
    let w = crate::worker::Worker::open(&dir.0.join("state"), cfg, Arc::new(crate::worker::observe::Later::default()), adapter).unwrap();
    let offer = crate::execution::ids::OfferId(crate::worker::journal::random_id());
    let attempt = crate::execution::ids::AttemptRef { run: crate::execution::ids::RunId(crate::worker::journal::random_id()), n: 1 };
    let binding = BindingId(crate::worker::journal::random_id());
    let expected_key = a.create_key(binding, 1).unwrap();
    let ws = crate::execution::spec::WorkspaceSpec::Folder { path: cwd.display().to_string() };
    let mut seq = 1u64;
    let mut next_cmd = |body: crate::execution::wire::Command| {
        let c = crate::execution::wire::WireCommand {
            cmd_seq: seq,
            command: crate::execution::ids::CommandId(crate::worker::journal::random_id()),
            lane: crate::execution::wire::Lane::Run,
            attempt: Some(attempt),
            expected_revision: None,
            body,
        };
        seq += 1;
        c
    };
    let o_cmd = next_cmd(crate::execution::wire::Command::Offer(crate::execution::wire::Offer {
        offer,
        attempt,
        spec_digest: crate::execution::ids::Digest::parse("sha256:0000000000000000000000000000000000000000000000000000000000000000").unwrap(),
        docket: "D-31".into(),
        role: crate::execution::spec::RoleSpec { kind: crate::execution::spec::RoleKind::Agent, label: None, instance: None, round: None },
        agent: crate::execution::spec::AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
        workspace: ws,
        workspace_key: crate::execution::workspace::WorkspaceKey(format!("folder:local:{}", cwd.display())),
        resources: crate::execution::spec::Resources { slots: 1 },
        ttl_ms: 60_000,
    }));
    w.apply(control, &o_cmd).await.unwrap();
    let p_cmd = next_cmd(crate::execution::wire::Command::Prepare(crate::execution::wire::Prepare {
        offer,
        attempt,
        source: None,
        inputs: vec![],
        lease_ms: 60_000,
        checkpoint: None,
        lineage_generation: None,
        offer_context: None,
    }));
    w.apply(control, &p_cmd).await.unwrap();
    let b_cmd = next_cmd(crate::execution::wire::Command::Bind(crate::execution::wire::Bind {
        attempt,
        binding,
        generation: 1,
        spawn: 1,
        session_label: "wheelhouse".into(),
        label: "D-31".into(),
        place: Place::Tab,
        correlation: crate::execution::ids::CorrelationId(crate::worker::journal::random_id()),
    }));
    let before_bind = m.blocks().len();
    w.apply(control, &b_cmd).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(Some(l)) = w.read(|t| t.launch(binding, 1))
            && matches!(l.create, CreateOutcome::Created { .. })
        {
            assert_eq!(l.idempotency_key.as_deref(), Some(expected_key.as_str()), "launch journaled the create key");
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "bind create did not complete");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(m.blocks().len(), before_bind + 1);
    let sent = m.calls("session.new_window");
    assert_eq!(sent.last().unwrap()["idempotency_key"], expected_key, "Bind sent the key on CreateReq");
    // Resending the exact same CreateReq with that key creates no second pane.
    let replay_req = req("wheelhouse", "D-31", &argv, &Place::Tab, None, Some(&expected_key));
    let _ = a.create(&replay_req).await;
    assert_eq!(m.blocks().len(), before_bind + 1, "resent create with Bind's key made no second pane");
}

/// `worker::commands::bind` automatically resends on a dropped
/// reply with the same create key, and after a worker restart on the same
/// journal directory, the restarted worker reads that persisted key from
/// `wj_launches` and resends the exact same key so Rex deduplicates to one pane.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worker_restarts_and_resends_with_journaled_create_key() {
    let m = MockRex::start(world()).await;
    let dir = crate::worker::journal::temp_dir("api-key-restart");
    let state_dir = dir.0.join("state");
    let cwd = dir.0.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut cfg = crate::worker::Settings::new(std::path::PathBuf::from("/bin/true"), dir.0.join("wh.sock"));
    cfg.tick = Duration::from_secs(60);
    let control = crate::execution::ids::ControlId(crate::worker::journal::random_id());
    let adapter1 = api(&m).await;
    let binding = BindingId(crate::worker::journal::random_id());
    let expected_key = adapter1.create_key(binding, 1).expect("Api backend produces a create key");

    // Drop the first `session.new_window` reply so the worker's own `after_loss`
    // path must resend the create using the same key.
    let (server, dropped) = (m.server.clone(), Arc::new(std::sync::atomic::AtomicBool::new(false)));
    let world_arc = m.world.clone();
    let d2 = dropped.clone();
    m.server.on("session.new_window", move |p| {
        if !d2.swap(true, std::sync::atomic::Ordering::SeqCst) {
            server.drop_controls();
            return Ok(json!({}));
        }
        // Check if already created for this idempotency_key (MockRex dedupe behavior).
        let mut w = world_arc.lock().unwrap();
        let wins = w["sessions"][0]["windows"].as_array_mut().unwrap();
        if let Some(existing) = wins.iter().find(|win| win["label"] == p["window_label"]) {
            let wid = existing["window_id"].as_str().unwrap().to_string();
            let bid = existing["blocks"][0]["block_id"].as_str().unwrap().to_string();
            return Ok(json!({ "window_id": wid, "block_ids": [bid], "revision": 1 }));
        }
        let b = json!({ "block_id": "block:restart-1", "label": p["window_label"], "cwd": "/w", "process": "claude", "records": [] });
        wins.push(json!({ "window_id": "window:restart-1", "label": p["window_label"], "blocks": [b] }));
        Ok(json!({ "window_id": "window:restart-1", "block_ids": ["block:restart-1"], "revision": 1 }))
    });

    let w1 = crate::worker::Worker::open(&state_dir, cfg.clone(), Arc::new(crate::worker::observe::Later::default()), adapter1).unwrap();
    let offer = crate::execution::ids::OfferId(crate::worker::journal::random_id());
    let attempt = crate::execution::ids::AttemptRef { run: crate::execution::ids::RunId(crate::worker::journal::random_id()), n: 1 };
    let ws = crate::execution::spec::WorkspaceSpec::Folder { path: cwd.display().to_string() };
    let mut seq = 1u64;
    let mut next_cmd = |body: crate::execution::wire::Command| {
        let c = crate::execution::wire::WireCommand {
            cmd_seq: seq,
            command: crate::execution::ids::CommandId(crate::worker::journal::random_id()),
            lane: crate::execution::wire::Lane::Run,
            attempt: Some(attempt),
            expected_revision: None,
            body,
        };
        seq += 1;
        c
    };
    let o_cmd = next_cmd(crate::execution::wire::Command::Offer(crate::execution::wire::Offer {
        offer,
        attempt,
        spec_digest: crate::execution::ids::Digest::parse("sha256:0000000000000000000000000000000000000000000000000000000000000000").unwrap(),
        docket: "D-32".into(),
        role: crate::execution::spec::RoleSpec { kind: crate::execution::spec::RoleKind::Agent, label: None, instance: None, round: None },
        agent: crate::execution::spec::AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
        workspace: ws,
        workspace_key: crate::execution::workspace::WorkspaceKey(format!("folder:local:{}", cwd.display())),
        resources: crate::execution::spec::Resources { slots: 1 },
        ttl_ms: 60_000,
    }));
    w1.apply(control, &o_cmd).await.unwrap();
    let p_cmd = next_cmd(crate::execution::wire::Command::Prepare(crate::execution::wire::Prepare {
        offer,
        attempt,
        source: None,
        inputs: vec![],
        lease_ms: 60_000,
        checkpoint: None,
        lineage_generation: None,
        offer_context: None,
    }));
    w1.apply(control, &p_cmd).await.unwrap();
    let b_cmd = next_cmd(crate::execution::wire::Command::Bind(crate::execution::wire::Bind {
        attempt,
        binding,
        generation: 1,
        spawn: 1,
        session_label: "wheelhouse".into(),
        label: "D-32".into(),
        place: Place::Tab,
        correlation: crate::execution::ids::CorrelationId(crate::worker::journal::random_id()),
    }));
    let before = m.blocks().len();
    w1.apply(control, &b_cmd).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let first_block = loop {
        if let Ok(Some(l)) = w1.read(|t| t.launch(binding, 1))
            && let CreateOutcome::Created { block, .. } = l.create
        {
            assert_eq!(l.idempotency_key.as_deref(), Some(expected_key.as_str()));
            break block;
        }
        assert!(tokio::time::Instant::now() < deadline, "w1 bind create did not finish");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(m.blocks().len(), before + 1, "worker resend after dropped reply made one pane");
    let calls_before_restart = m.calls("session.new_window");
    assert_eq!(calls_before_restart.len(), 2, "worker automatically resent after dropped reply");
    assert_eq!(calls_before_restart[0]["idempotency_key"], expected_key);
    assert_eq!(calls_before_restart[1]["idempotency_key"], expected_key);
    drop(w1);

    // Restart the worker on the same journal directory and resend with the journaled key.
    let adapter2 = api(&m).await;
    let w2 = crate::worker::Worker::open(&state_dir, cfg, Arc::new(crate::worker::observe::Later::default()), adapter2).unwrap();
    let persisted = w2.read(|t| t.launch(binding, 1)).unwrap().expect("launch survives worker restart");
    let journaled_key = persisted.idempotency_key.as_deref().expect("idempotency_key survives restart");
    assert_eq!(journaled_key, expected_key);
    assert_eq!(w2.rex.create_key(binding, 1).as_deref(), Some(journaled_key));

    let argv = argv();
    let resend = w2.rex.create(&req("wheelhouse", "D-32", &argv, &Place::Tab, None, Some(journaled_key))).await;
    let (_, _, block_after_restart) = made(&resend).expect("restarted worker resend succeeded");
    assert_eq!(block_after_restart, first_block, "restarted worker resend returned the original pane");
    assert_eq!(m.blocks().len(), before + 1, "still only one pane after restart resend");
    let calls_after_restart = m.calls("session.new_window");
    assert_eq!(calls_after_restart.len(), 3);
    assert_eq!(calls_after_restart[2]["idempotency_key"], journaled_key, "restarted worker sent the journaled key");
}

// ---- S-166: session.attach, live switching, key parity, endpoint hygiene, local routing ----

/// `MockRex` matches Rex 1.0.1's rule: `session.attach_all` alone is not enough
/// for `data.connect` (which must fail with `ErrorCode::Conflict` until
/// `session.attach` is called).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mock_rex_enforces_session_attach_before_data_connect() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    let c = a.api_client().await.unwrap().expect("connected");
    assert!(m.attached_sessions().is_empty(), "attach_all must not count as session.attach");
    let term = ::rex::Terminal::new(c, ::rex::BlockRef::new("session:wh", "block:ship"));
    let err = term.stream().await.unwrap_err();
    assert!(matches!(&err, ::rex::Error::Api { error, .. } if error.code == ::rex::ErrorCode::Conflict), "expected Conflict without session.attach, got {err:?}");
}

/// Refcounted `session.attach` / `session.detach` for `rex.data.terminal.v1`:
/// - Two concurrent streams on different blocks in the same session share one
///   `session.attach` RPC on the shared client, stream `Output`, `Resize`,
///   `Theme`, and `ChildExited` chunks, keep the session attached when the
///   first closes, and send `session.detach` once the last closes.
/// - Two concurrent viewers on the SAME block open a dedicated ephemeral client
///   for the second viewer so Rex's per-client `AlreadyConnected` limit never
///   blocks multi-viewer streaming, and both clean up on close.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_stream_refcounts_session_attach_and_streams_all_chunk_types() {
    let mut w = world();
    w["sessions"][0]["windows"][0]["blocks"].as_array_mut().unwrap().push(json!({
        "block_id": "block:ship-2",
        "label": "ship-2",
        "cwd": "/w",
        "process": "claude",
        "pid": 4243,
        "screen": "other pane",
        "records": []
    }));
    let m = MockRex::start(w).await;
    let a = api(&m).await;

    let mut s1 = a.terminal_stream("session:wh", "block:ship").await.unwrap().expect("live stream 1");
    let ms1 = m.next_terminal_stream().await;
    assert_eq!(m.calls("session.attach").len(), 1);
    assert!(m.attached_sessions().contains("session:wh"));

    // Second stream on a DIFFERENT block in the SAME session reuses the shared session.attach.
    let mut s2 = a.terminal_stream("session:wh", "block:ship-2").await.unwrap().expect("live stream 2");
    let ms2 = m.next_terminal_stream().await;
    assert_eq!(m.calls("session.attach").len(), 1, "second block in same session reuses existing session.attach");
    assert_eq!(m.calls("session.detach").len(), 0);

    // Concurrent second viewer on the SAME block (`block:ship`) uses a dedicated ephemeral client.
    let mut s1_dup = a.terminal_stream("session:wh", "block:ship").await.unwrap().expect("live stream 1 dup");
    let ms1_dup = m.next_terminal_stream().await;
    assert_eq!(m.calls("session.attach").len(), 2, "dedicated client attaches for concurrent viewer on same block");
    ms1_dup.push(b"viewer-2");
    assert!(matches!(s1_dup.next().await.unwrap(), Some(::rex::data::TerminalChunk::Output(ref b)) if b.as_ref() == b"viewer-2"));
    s1_dup.close().await.unwrap();
    assert_eq!(m.calls("session.detach").len(), 1, "dedicated viewer detaches on close");
    assert!(m.attached_sessions().contains("session:wh"), "shared attachment stays alive");

    // Emit Output, Resize, Theme, and ChildExited over rex.data.terminal.v1.
    ms1.push(b"\x1b[32mhello\x1b[0m");
    ms1.push_rex_message(json!({ "type": "resize", "cols": 120, "rows": 40 }));
    ms1.push_rex_message(json!({ "type": "theme", "foreground": "#ffffff", "background": "#000000", "scheme": "dark" }));
    ms1.push_rex_message(json!({ "type": "child_exited", "exit_code": 0 }));
    ms1.end(1000, "");

    assert!(matches!(s1.next().await.unwrap(), Some(::rex::data::TerminalChunk::Output(ref b)) if b.as_ref() == b"\x1b[32mhello\x1b[0m"));
    assert!(matches!(s1.next().await.unwrap(), Some(::rex::data::TerminalChunk::Resize(r)) if r.cols == 120 && r.rows == 40));
    assert!(matches!(s1.next().await.unwrap(), Some(::rex::data::TerminalChunk::Theme(t)) if t.scheme.as_deref() == Some("dark")));
    assert_eq!(s1.next().await.unwrap(), Some(::rex::data::TerminalChunk::ChildExited { exit_code: 0 }));
    assert_eq!(s1.next().await.unwrap(), None);

    // Closing the first shared stream must NOT detach while stream 2 is still open.
    s1.close().await.unwrap();
    assert_eq!(m.calls("session.detach").len(), 1, "shared attach still held by stream 2");
    assert!(m.attached_sessions().contains("session:wh"));

    // Stream 2 still receives data cleanly.
    ms2.push(b"still live");
    assert!(matches!(s2.next().await.unwrap(), Some(::rex::data::TerminalChunk::Output(ref b)) if b.as_ref() == b"still live"));

    // Closing the last stream detaches cleanly.
    s2.close().await.unwrap();
    assert_eq!(m.calls("session.detach").len(), 2);
    assert!(m.attached_sessions().is_empty());
    let c = a.api_client().await.unwrap().unwrap();
    let clients = api_call(&c, "session.list_clients", json!({ "session_id": "session:wh" })).await.unwrap();
    assert_eq!(clients["clients"], json!([]));
}

/// Failed `data.connect` releases `session.attach` immediately, and dropping a
/// `LiveTerminalStream` (without explicit `.close()`) still detaches cleanly.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_stream_failed_connect_and_drop_release_session_attach() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;

    // Nonexistent block: attach runs, data.connect returns NotFound, guard detaches immediately.
    let err = a.terminal_stream("session:wh", "block:missing").await.err().expect("missing block must fail");
    assert!(err.to_string().contains("terminal.stream"), "{err:#}");
    assert_eq!(m.calls("session.attach").len(), 1);
    assert_eq!(m.calls("session.detach").len(), 1);
    assert!(m.attached_sessions().is_empty());

    // Dropping a live stream without calling `.close()` still spawns `session.detach`.
    let stream = a.terminal_stream("session:wh", "block:ship").await.unwrap().expect("live stream");
    let _ms = m.next_terminal_stream().await;
    assert!(m.attached_sessions().contains("session:wh"));
    drop(stream);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !m.attached_sessions().is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "Drop must release session.attach");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(m.calls("session.detach").len(), 2);
}

/// Live Fit resize and automatic disown on `LiveTerminalStream`:
/// - `size()` reads Rex's authoritative initial `(cols, rows)`.
/// - `fit_resize()` claims ownership via `session.own_block` (`mode: "take"`) once
///   and calls `com.superlogical.terminal.resize`, emitting a `Resize` chunk.
/// - `disown()` releases ownership via `session.disown_block`.
/// - Closing or dropping a still-owned stream automatically calls `session.disown_block`
///   before `session.detach` so Rex.app immediately takes its desktop dimensions back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_terminal_stream_fit_resize_and_auto_disown() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;

    let mut s = a.terminal_stream("session:wh", "block:ship").await.unwrap().expect("live stream");
    let _ms = m.next_terminal_stream().await;
    assert_eq!(s.size().await.unwrap(), (120, 40));

    // Fit resize claims block once and resizes PTY; subsequent resizes don't re-claim.
    s.fit_resize(64, 28).await.unwrap();
    s.fit_resize(72, 30).await.unwrap();
    assert_eq!(m.calls("session.own_block").len(), 1);
    assert_eq!(m.calls("com.superlogical.terminal.resize").len(), 2);
    assert!(matches!(s.next().await.unwrap(), Some(::rex::data::TerminalChunk::Resize(r)) if r.cols == 64 && r.rows == 28));
    assert!(matches!(s.next().await.unwrap(), Some(::rex::data::TerminalChunk::Resize(r)) if r.cols == 72 && r.rows == 30));

    // Explicit disown releases ownership immediately; calling disown twice is a no-op.
    s.disown().await.unwrap();
    s.disown().await.unwrap();
    assert_eq!(m.calls("session.disown_block").len(), 1);

    // Re-claim via fit_resize, then close -> automatically disowns before detaching!
    s.fit_resize(80, 24).await.unwrap();
    assert_eq!(m.calls("session.own_block").len(), 2);
    s.close().await.unwrap();
    assert_eq!(m.calls("session.disown_block").len(), 2);
    assert!(m.attached_sessions().is_empty());
}

/// `LiveTerminalStream::next_vt_chunk` strips Rex's binary `GHOSTSNP` initial
/// snapshot (even split across chunks), reorders initial `Resize` + `Theme`
/// ahead of a clean `com.superlogical.terminal.format(format="vt")` `Replace`
/// snapshot, forwards live VT output untouched, and re-emits clean reflowed
/// `Replace` snapshots on subsequent live `Resize` events.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_terminal_stream_filters_ghostsnp_and_replaces_with_clean_vt() {
    let mut w = world();
    w["sessions"][0]["windows"][0]["blocks"][0]["screen_vt"] = json!("\x1b[32mclean-vt-snapshot\x1b[0m\r\n");
    let m = MockRex::start(w).await;
    let a = api(&m).await;

    let mut s = a.terminal_stream("session:wh", "block:ship").await.unwrap().expect("live stream");
    let ms = m.next_terminal_stream().await;

    // Simulate real Rex wire sequence: split GHOSTSNP header + binary garbage -> Resize -> Theme -> live VT.
    ms.push(b"GHOST");
    ms.push(b"SNP\x01\x00\x00\x03\x04binary-struct-payload");
    ms.push_rex_message(json!({ "type": "resize", "cols": 134, "rows": 69 }));
    ms.push_rex_message(json!({ "type": "theme", "foreground": "#d6dee8", "background": "#0b0e14", "cursor": "#ff7a1a", "palette": ["0=#151b26"] }));
    ms.push(b"live-vt-after-snap");

    assert!(matches!(s.next_vt_chunk().await.unwrap(), Some(LiveTerminalEvent::Resize(r)) if r.cols == 134 && r.rows == 69));
    assert!(matches!(s.next_vt_chunk().await.unwrap(), Some(LiveTerminalEvent::Theme(t)) if t.background.as_deref() == Some("#0b0e14")));
    assert!(matches!(s.next_vt_chunk().await.unwrap(), Some(LiveTerminalEvent::Replace(b)) if b.as_ref() == b"\x1b[32mclean-vt-snapshot\x1b[0m\r\n"));
    assert!(matches!(s.next_vt_chunk().await.unwrap(), Some(LiveTerminalEvent::Output(b)) if b.as_ref() == b"live-vt-after-snap"));

    // Subsequent live resize streams cleanly as Resize (browser libghostty-vt
    // reflows locally in <1ms without re-fetching a full format_vt snapshot).
    ms.push_rex_message(json!({ "type": "resize", "cols": 80, "rows": 24 }));
    ms.push(b"after-resize");
    assert!(matches!(s.next_vt_chunk().await.unwrap(), Some(LiveTerminalEvent::Resize(r)) if r.cols == 80 && r.rows == 24));
    assert!(matches!(s.next_vt_chunk().await.unwrap(), Some(LiveTerminalEvent::Output(b)) if b.as_ref() == b"after-resize"));

    s.close().await.unwrap();
}

/// Concurrent `attach_session` callers serialize on the per-session lock so
/// Rex only receives one `session.attach` RPC, and detaches only once all drop.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_attach_session_sends_single_attach_rpc() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    let (g1, g2, g3) = tokio::join!(a.attach_session("session:wh"), a.attach_session("session:wh"), a.attach_session("session:wh"));
    let (g1, g2, g3) = (g1.unwrap().unwrap(), g2.unwrap().unwrap(), g3.unwrap().unwrap());
    assert_eq!(m.calls("session.attach").len(), 1, "concurrent attaches must coalesce");
    g1.detach().await;
    g2.detach().await;
    assert_eq!(m.calls("session.detach").len(), 0);
    assert!(m.attached_sessions().contains("session:wh"));
    g3.detach().await;
    assert_eq!(m.calls("session.detach").len(), 1);
    assert!(m.attached_sessions().is_empty());
}

/// Live `set_setting()` switching:
/// - `Cli -> Api` connects off-lock, bumps `switches`, wakes `until_switched_from`, updates `in_use()`.
/// - `Api -> Auto` never transiently reports `backend: "cli"` and doesn't spuriously switch.
/// - `Api -> Cli` synchronously switches `in_use()` to `cli`, bumps `switches`, and wakes watchers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_set_setting_switches_backend_wakes_watchers_and_keeps_in_use_accurate() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let _env = crate::settings::EnvGuard::set(&[("WH_REX", None)]);
    let m = MockRex::start(world()).await;
    let a = RexAdapter::with_waits(RexSetting::Cli, m.server.endpoint(), quick());
    a.choose().await;
    assert_eq!(a.in_use(), InUse { backend: "cli", why: "cli: execution.rex is cli".into() });

    // 1. Live switch Cli -> Api wakes an active watcher and updates `in_use()`.
    let seen = a.switch_count();
    let watcher = {
        let a = a.clone();
        tokio::spawn(async move { a.until_switched_from(seen, std::future::pending::<Result<()>>()).await })
    };
    a.set_setting(RexSetting::Api);
    let woke = tokio::time::timeout(Duration::from_secs(2), watcher).await.expect("watcher wakes on Cli -> Api").unwrap();
    assert!(woke.is_err(), "until_switched_from ends on backend switch");
    assert_eq!(a.in_use(), InUse { backend: "api", why: "api".into() });
    assert!(matches!(a.capability().create_idempotency, CreateIdempotency::ServerLifetime));

    // 2. Live switch Api -> Auto keeps `in_use()` on `"api"` (never blips `"cli"`) and doesn't spuriously bump `switches`.
    let before_auto = a.switch_count();
    a.set_setting(RexSetting::Auto);
    assert_eq!(a.in_use().backend, "api", "must never transiently report cli during Api -> Auto");
    a.choose().await;
    assert_eq!(a.in_use(), InUse { backend: "api", why: "api".into() });
    assert_eq!(a.switch_count(), before_auto, "Api -> Auto stays on api without spuriously switching");

    // 3. Live switch Auto(api) -> Cli updates `in_use()` synchronously and wakes watchers immediately.
    let seen = a.switch_count();
    let watcher = {
        let a = a.clone();
        tokio::spawn(async move { a.until_switched_from(seen, std::future::pending::<Result<()>>()).await })
    };
    a.set_setting(RexSetting::Cli);
    assert_eq!(a.in_use(), InUse { backend: "cli", why: "cli: execution.rex is cli".into() });
    let woke = tokio::time::timeout(Duration::from_secs(2), watcher).await.expect("watcher wakes on Api -> Cli").unwrap();
    assert!(woke.is_err());
    assert!(matches!(a.capability().create_idempotency, CreateIdempotency::None));

    // 4. Live switch Cli -> Auto reconnects to API and wakes watchers.
    let seen = a.switch_count();
    let watcher = {
        let a = a.clone();
        tokio::spawn(async move { a.until_switched_from(seen, std::future::pending::<Result<()>>()).await })
    };
    a.set_setting(RexSetting::Auto);
    let woke = tokio::time::timeout(Duration::from_secs(2), watcher).await.expect("watcher wakes on Cli -> Auto").unwrap();
    assert!(woke.is_err());
    assert_eq!(a.in_use(), InUse { backend: "api", why: "api".into() });

    // 5. Through `Worker::apply_remote_config` (`config.v1`): pushing `rex: "cli"`
    //    and `rex: "api"` switches `w.rex.in_use()` live and wakes watchers.
    let dir = crate::worker::journal::temp_dir("live-cfg-rex");
    let cfg = crate::worker::Settings::new(std::path::PathBuf::from("/bin/true"), dir.0.join("wh.sock"));
    let w = crate::worker::Worker::open(&dir.0.join("state"), cfg, Arc::new(crate::worker::observe::Later::default()), a.clone()).unwrap();
    let control = crate::execution::ids::ControlId(crate::worker::journal::random_id());
    let seen = w.rex.switch_count();
    let watcher = {
        let rex = w.rex.clone();
        tokio::spawn(async move { rex.until_switched_from(seen, std::future::pending::<Result<()>>()).await })
    };
    w.apply_remote_config(control, crate::execution::worker::WorkerConfig { revision: 1, rex: Some("cli".into()), ..Default::default() });
    assert_eq!(w.rex.in_use(), InUse { backend: "cli", why: "cli: execution.rex is cli".into() });
    assert!(tokio::time::timeout(Duration::from_secs(2), watcher).await.expect("worker config.v1 wakes on Api -> Cli").unwrap().is_err());

    let seen = w.rex.switch_count();
    let watcher = {
        let rex = w.rex.clone();
        tokio::spawn(async move { rex.until_switched_from(seen, std::future::pending::<Result<()>>()).await })
    };
    w.apply_remote_config(control, crate::execution::worker::WorkerConfig { revision: 2, rex: Some("api".into()), ..Default::default() });
    assert!(tokio::time::timeout(Duration::from_secs(2), watcher).await.expect("worker config.v1 wakes on Cli -> Api").unwrap().is_err());
    assert_eq!(w.rex.in_use(), InUse { backend: "api", why: "api".into() });
}

/// Every key permitted by `server::validate_terminal_keys` maps to a Rex `KeyEvent`.
#[test]
fn key_event_covers_every_validate_terminal_keys_entry() {
    for &k in crate::server::ALLOWED_TERMINAL_KEYS {
        let validated = crate::server::validate_terminal_keys(&[k.to_string()]).unwrap_or_else(|e| panic!("ALLOWED_TERMINAL_KEYS entry {k:?} failed validation: {e}"));
        assert_eq!(validated, vec![k]);
        assert!(key_event(k).is_some(), "key_event must support validate_terminal_keys entry {k:?}");
    }
    assert_eq!(key_event("y"), Some(KeyEvent { key: "key_y", mods: "", text: "y", codepoint: u32::from(b'y') }));
    assert_eq!(key_event("n"), Some(KeyEvent { key: "key_n", mods: "", text: "n", codepoint: u32::from(b'n') }));
}

/// `local_endpoint_from` ignores ambient `REX_SERVER` (even a remote `wss://`
/// inherited from a Rex pane) and uses the default local socket unless an
/// explicit `WH_REX_ENDPOINT` override is provided.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_endpoint_ignores_ambient_rex_server_and_honors_explicit_override() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let _env = crate::settings::EnvGuard::set(&[("REX_SERVER", Some(std::path::Path::new("wss://studio.example.ts.net")))]);
    let default_ep = local_endpoint_from(None).expect("default local socket");
    let expected = ::rex::Endpoint::Unix(::rex::Endpoint::default_socket().unwrap());
    assert_eq!(default_ep, expected, "must ignore ambient REX_SERVER and match default local socket");

    let custom = local_endpoint_from(Some("unix:///tmp/wh-scratch-rex.sock")).expect("explicit override");
    assert_eq!(custom, ::rex::Endpoint::Unix(std::path::PathBuf::from("/tmp/wh-scratch-rex.sock")));
}

/// `ApiRex::create` honors `req.session` without calling `session.list`, and
/// falls back to `session.list` when Rex answers `session_not_found`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn create_honors_req_session_fast_path_and_falls_back_on_session_not_found() {
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    let argv = argv();

    let lists_before = m.calls("session.list").len();
    let mut fast = req("wheelhouse", "Fast-1", &argv, &Place::Tab, None, Some("wh-fast-1"));
    fast.session = Some("session:wh");
    let o = a.create(&fast).await;
    assert!(matches!(o, CreateOutcome::Created { ref session, .. } if session == "session:wh"), "{o:?}");
    assert_eq!(m.calls("session.list").len(), lists_before, "req.session fast path skips session.list");

    // Stale req.session -> SessionNotFound -> falls back to session.list and succeeds.
    let mut stale = req("wheelhouse", "Fast-2", &argv, &Place::Tab, None, Some("wh-fast-2"));
    stale.session = Some("session:gone");
    let o = a.create(&stale).await;
    assert!(matches!(o, CreateOutcome::Created { ref session, .. } if session == "session:wh"), "{o:?}");
    assert_eq!(m.calls("session.list").len(), lists_before + 1, "falls back to session.list on SessionNotFound");
}

/// `runtime::Runtime` routes local panes through `RexAdapter` in API mode
/// without touching `rex` CLI, while `rex -S` remote hosts stay on CLI.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn runtime_routes_local_panes_through_rex_adapter_and_keeps_rex_s_hosts_on_cli() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let _env = crate::settings::EnvGuard::set(&[("WH_REX", Some(std::path::Path::new("/nonexistent/rex-cli-must-not-run")))]);
    let m = MockRex::start(world()).await;
    let a = api(&m).await;
    let _guard = TestAdapterGuard::install(a.clone());

    // Local pane routes via Runtime::RexApi -> MockRex (zero CLI spawn).
    let rt = crate::runtime::for_id("block:ship");
    assert!(matches!(rt, crate::runtime::Runtime::RexApi(_)));
    assert_eq!(rt.records("session:wh", "block:ship").await.unwrap()[0].state, "idle");
    assert_eq!(rt.capture("session:wh", "block:ship", 2).await.unwrap(), "line 2\n> ");
    rt.keys("session:wh", "block:ship", &["y", "n"]).await.unwrap();
    rt.focus("session:wh", "block:ship", Some("window:ship")).await.unwrap();
    rt.rename("session:wh", "block:ship", "ship-renamed").await.unwrap();
    rt.submit("session:wh", "block:ship", "Hello via API").await.unwrap();
    rt.paste("session:wh", "block:ship", "Raw paste").await.unwrap();

    // Open a new local pane via Runtime::open -> MockRex (not CLI).
    let opened = rt.open(Some("session:wh"), "wheelhouse", "Opened-1", "/w", &argv(), crate::runtime::Place::Tab, None).await.unwrap();
    assert_eq!(opened.session_id, "session:wh");
    assert!(m.blocks().contains(&opened.block_id));

    // Close the opened pane via Runtime::close -> MockRex.
    rt.close(&opened.session_id, &opened.block_id).await.unwrap();
    assert!(!m.blocks().contains(&opened.block_id));

    // A rex -S remote host stays on CLI (`Runtime::Rex`), NOT `Runtime::RexApi`.
    crate::runtime::rex::remember("block:remote-s166", Some("studio"));
    let remote_rt = crate::runtime::for_id("block:remote-s166");
    crate::runtime::rex::remember("block:remote-s166", None);
    assert!(matches!(remote_rt, crate::runtime::Runtime::Rex(_)), "rex -S host must stay on CLI");
}

/// On a real scratch Rex server:
/// - Refcounted `session.attach` / `session.detach` with two concurrent
///   `LiveTerminalStream`s on one session (`session.list_clients` verified).
/// - Live `rex.data.terminal.v1` sub-second output + `Terminal::write` round-trip
///   + `ChildExited` event.
/// - Live `set_setting` toggling between `cli` and `api` waking `until_switched_from`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a scratch Rex server at REX_SCRATCH_SERVER"]
async fn on_a_scratch_rex_terminal_stream_write_and_live_switching() {
    let Ok(at) = std::env::var("REX_SCRATCH_SERVER") else { return };
    let a = RexAdapter::with_endpoint(RexSetting::Api, ::rex::Endpoint::parse(&at).unwrap());
    a.choose().await;
    assert_eq!(a.in_use(), InUse { backend: "api", why: "api".into() });

    let script = "stty -echo 2>/dev/null || true; printf 'STREAM_READY\\n'; while IFS= read -r line; do printf 'GOT:%s\\n' \"$line\"; [ \"$line\" = 'quit' ] && exit 7; done";
    let argv = vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()];
    let o1 = a.create(&req("wh-scratch-stream", "S-1", &argv, &Place::Tab, None, None)).await;
    let (session, _, block1) = made(&o1).map(|(s, w, b)| (s.to_string(), w.map(str::to_string), b.to_string())).unwrap_or_else(|| panic!("{o1:?}"));
    let o2 = a.create(&req("wh-scratch-stream", "S-2", &argv, &Place::Tab, None, None)).await;
    let (s2_id, _, block2) = made(&o2).map(|(s, w, b)| (s.to_string(), w.map(str::to_string), b.to_string())).unwrap_or_else(|| panic!("{o2:?}"));
    assert_eq!(s2_id, session);
    let c = a.api_client().await.unwrap().unwrap();

    let has_worker_client = |v: &Value| v["clients"].as_array().is_some_and(|arr| arr.iter().any(|cl| cl["info"]["name"] == "wheelhouse-worker"));
    let has_terminal_client = |v: &Value| v["clients"].as_array().is_some_and(|arr| arr.iter().any(|cl| cl["info"]["name"] == "wheelhouse-terminal"));
    let has_any_wh_client = |v: &Value| has_worker_client(v) || has_terminal_client(v);

    // Before opening any stream, `session.list_clients` does not list us.
    let clients_before = api_call(&c, "session.list_clients", json!({ "session_id": session })).await.unwrap();
    assert!(!has_any_wh_client(&clients_before), "must not be attached before terminal_stream: {clients_before}");

    // Open two concurrent live streams on DIFFERENT blocks in the SAME session (shares one session.attach)
    // PLUS a second concurrent viewer on block1 (uses dedicated ephemeral client so Rex's per-client
    // `AlreadyConnected` limit never drops multi-viewer sessions to polling).
    let mut s1 = a.terminal_stream(&session, &block1).await.unwrap().expect("live stream 1");
    let mut s2 = a.terminal_stream(&session, &block2).await.unwrap().expect("live stream 2");
    let mut s1_dup = a.terminal_stream(&session, &block1).await.unwrap().expect("live stream 1 second viewer");
    let clients_attached = api_call(&c, "session.list_clients", json!({ "session_id": session })).await.unwrap();
    assert!(has_worker_client(&clients_attached), "shared worker client must be attached: {clients_attached}");
    assert!(has_terminal_client(&clients_attached), "dedicated terminal client must be attached for second viewer: {clients_attached}");

    // Wait briefly for shell to print STREAM_READY, then write via Terminal::write.
    async fn wait_text(stream: &mut LiveTerminalStream, needle: &str) -> String {
        let mut buf = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !buf.contains(needle) {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for {needle:?}; saw {buf:?}");
            match tokio::time::timeout(rem, stream.next()).await.expect("chunk timeout").expect("stream err") {
                Some(::rex::data::TerminalChunk::Output(bytes)) => buf.push_str(&String::from_utf8_lossy(&bytes)),
                Some(_) => {}
                None => panic!("stream ended before {needle:?}; saw {buf:?}"),
            }
        }
        buf
    }
    wait_text(&mut s1, "STREAM_READY").await;
    wait_text(&mut s2, "STREAM_READY").await;
    let written = a.terminal_write(&session, &block1, "hello-s166\n").await.unwrap().expect("terminal_write in API mode");
    assert_eq!(written, "hello-s166\n".len() as u64);
    wait_text(&mut s1, "GOT:hello-s166").await;
    wait_text(&mut s1_dup, "GOT:hello-s166").await;

    // Close second viewer on block1: dedicated client detaches while shared attach stays live.
    s1_dup.close().await.unwrap();
    let clients_after_dup = api_call(&c, "session.list_clients", json!({ "session_id": session })).await.unwrap();
    assert!(has_worker_client(&clients_after_dup), "shared worker client stays attached: {clients_after_dup}");

    // Close stream 2 (block2): shared attach MUST stay live while stream 1 (block1) is open.
    s2.close().await.unwrap();
    let clients_one_left = api_call(&c, "session.list_clients", json!({ "session_id": session })).await.unwrap();
    assert!(has_worker_client(&clients_one_left), "session must stay attached while stream 1 is open: {clients_one_left}");

    // Trigger ChildExited (code 7) via Terminal::write and observe it on stream 1.
    a.terminal_write(&session, &block1, "quit\n").await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut saw_exit = None;
    while saw_exit.is_none() {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for ChildExited");
        match tokio::time::timeout(rem, s1.next()).await.expect("exit timeout").expect("stream err") {
            Some(::rex::data::TerminalChunk::ChildExited { exit_code }) => saw_exit = Some(exit_code),
            Some(_) => {}
            None => break,
        }
    }
    assert_eq!(saw_exit, Some(7), "expected ChildExited(7)");

    // Close last stream: session must detach cleanly (zero Wheelhouse clients left).
    s1.close().await.unwrap();
    let clients_after = api_call(&c, "session.list_clients", json!({ "session_id": session })).await.unwrap();
    assert!(!has_any_wh_client(&clients_after), "session must detach after last stream closes: {clients_after}");

    // Live toggle api -> cli -> api on the scratch server.
    let seen = a.switch_count();
    let w_cli = {
        let a = a.clone();
        tokio::spawn(async move { a.until_switched_from(seen, std::future::pending::<Result<()>>()).await })
    };
    a.set_setting(RexSetting::Cli);
    assert!(tokio::time::timeout(Duration::from_secs(2), w_cli).await.unwrap().unwrap().is_err());
    assert_eq!(a.in_use(), InUse { backend: "cli", why: "cli: execution.rex is cli".into() });

    let seen = a.switch_count();
    let w_api = {
        let a = a.clone();
        tokio::spawn(async move { a.until_switched_from(seen, std::future::pending::<Result<()>>()).await })
    };
    a.set_setting(RexSetting::Api);
    assert!(tokio::time::timeout(Duration::from_secs(2), w_api).await.unwrap().unwrap().is_err());
    assert_eq!(a.in_use(), InUse { backend: "api", why: "api".into() });

    let c2 = a.api_client().await.unwrap().unwrap();
    api_call(&c2, "session.destroy", json!({ "session_id": session })).await.unwrap();
}
