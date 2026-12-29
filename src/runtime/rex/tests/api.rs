//! The local follower on rex-rs: it gives the CLI follower's mirror on one
//! scripted world, reads the server again in full when its events fall
//! behind, and keeps a live agent through failed reads as M0 does on the
//! CLI (T02 on the Api backend).

use super::*;
use crate::worker::rex::mock::MockRex;
use crate::worker::rex::{RexAdapter, RexSetting};

/// A world in fake-rex's shape: an agent, a shell and a managed wrapper's
/// pane in `wheelhouse`, and another session with an editor in it.
fn world() -> Value {
    json!({
        "host_id": "host-m3c", "instance_id": "boot-1", "home": "/Users/you",
        "sessions": [
            { "session_id": "session:wh", "label": "wheelhouse", "windows": [
                { "window_id": "window:a", "label": "agent", "blocks": [
                    { "block_id": "block:agent", "label": "ship", "cwd": "/w/a", "process": "claude", "pid": 101,
                      "records": [{ "state": "idle", "app": "claude-code", "updated_at": "2026-12-13T00:00:00Z" }] },
                    { "block_id": "block:shell", "label": "zsh", "cwd": "/w", "process": "zsh", "records": [] }
                ] },
                { "window_id": "window:m", "label": "D-1", "blocks": [
                    { "block_id": "block:managed", "label": "D-1", "cwd": "/w/m", "process": "wh", "pid": 202,
                      "records": [{ "id": "wh", "state": "working", "app": "wh", "title": "0123456789abcdef", "updated_at": "2026-12-13T00:00:01Z" }] }
                ] }
            ] },
            { "session_id": "session:notes", "label": "notes", "windows": [
                { "window_id": "window:n", "label": "notes", "blocks": [
                    { "block_id": "block:notes", "label": "vim", "cwd": "/n", "process": "vim", "records": [] }
                ] }
            ] }
        ]
    })
}

/// What a follower put in its hub's mirror for the local server.
fn mirror_of(shared: &Shared) -> Value {
    let core = shared.lock();
    json!({ "sessions": core.mirror.sessions, "panes": core.mirror.panes, "coverage": core.mirror.coverage_on(Kind::Rex, None) })
}

async fn until(what: &str, mut f: impl FnMut() -> bool) {
    let since = std::time::Instant::now();
    while !f() {
        assert!(since.elapsed() < Duration::from_secs(20), "waited too long for: {what}");
        sleep(Duration::from_millis(50)).await;
    }
}

fn state_of(shared: &Shared, block: &str) -> Option<String> {
    shared.lock().mirror.panes.get(block).and_then(|p| p.records.values().next().map(|r| r.state.clone()))
}

/// Both followers on one scripted world, fake-rex for the CLI one and
/// MockServer for the one on rex-rs, give one mirror: after the first
/// read, after an agent's status changes, and after a pane closes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_two_followers_give_one_mirror() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-m3c-parity-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = dir.0.join("world.json");
    std::fs::write(&path, world().to_string()).unwrap();
    let fake = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");
    let _env = crate::settings::EnvGuard::set(&[("WH_REX", Some(&fake)), ("WH_WORLD", Some(&path))]);
    let edit_file = |f: &dyn Fn(&mut Value)| {
        let mut w: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        f(&mut w);
        std::fs::write(&path, w.to_string()).unwrap();
    };

    let cli_hub = Shared::new(crate::hub::test_core());
    let cli = tokio::spawn(follow_on(cli_hub.clone(), None, None));
    let m = MockRex::start(world()).await;
    let a = Arc::new(RexAdapter::with_endpoint(RexSetting::Api, m.server.endpoint()));
    let api_hub = Shared::new(crate::hub::test_core());
    let api = {
        let (a, h) = (a.clone(), api_hub.clone());
        tokio::spawn(async move { follow_on(h, None, Some(&a)).await })
    };
    let read = |h: &Shared| {
        let c = h.lock();
        c.mirror.coverage_on(Kind::Rex, None) == Coverage::Complete && c.mirror.panes.len() == 4 && c.mirror.panes.values().all(|p| p.coverage == Coverage::Complete)
    };
    until("both followers read the world", || read(&cli_hub) && read(&api_hub)).await;
    assert_eq!(mirror_of(&cli_hub), mirror_of(&api_hub));
    assert!(m.server.requests().iter().any(|r| r.method == "session.attach_all" && r.payload["event_scope"] == "all"));

    // The agent goes to work: fake-rex says so when its world changes,
    // Rex in its event.
    let rec = json!({ "state": "working", "app": "claude-code", "updated_at": "2026-12-13T00:00:05Z" });
    let set = |w: &mut Value| w["sessions"][0]["windows"][0]["blocks"][0]["records"] = json!([rec.clone()]);
    edit_file(&set);
    m.edit(set);
    m.emit_block("session:wh", "block:agent", "program_status_changed", json!({ "id": "", "record": rec, "reason": "reported" }));
    until("both see it working", || state_of(&cli_hub, "block:agent").as_deref() == Some("working") && state_of(&api_hub, "block:agent").as_deref() == Some("working")).await;
    until("both settle", || read(&cli_hub) && read(&api_hub)).await;
    assert_eq!(mirror_of(&cli_hub), mirror_of(&api_hub));

    // The shell's pane closes.
    let close = |w: &mut Value| {
        w["sessions"][0]["windows"][0]["blocks"].as_array_mut().unwrap().retain(|b| b["block_id"] != "block:shell");
    };
    edit_file(&close);
    m.edit(close);
    m.emit(json!({ "type": "session_event", "payload": { "session_id": "session:wh", "event": { "type": "block_closed", "payload": { "block_id": "block:shell" } } } }));
    let shut = |h: &Shared| !h.lock().mirror.panes.contains_key("block:shell") && h.lock().mirror.panes.len() == 3;
    until("both see it closed", || shut(&cli_hub) && shut(&api_hub)).await;
    assert_eq!(mirror_of(&cli_hub), mirror_of(&api_hub));
    cli.abort();
    api.abort();
}

/// rex-rs's subscriber fell behind (`EventsLost`): the server is read in
/// part at once, then read in full again from a fresh `attach_all`, so a
/// change no event delivered still reaches the mirror.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missed_events_read_the_server_again() {
    let m = MockRex::start(world()).await;
    let client = ::rex::Client::builder().endpoint(m.server.endpoint()).keepalive(None).event_capacity(2).connect().await.unwrap();
    let shared = Shared::new(crate::hub::test_core());
    let f = {
        let s = shared.clone();
        tokio::spawn(async move { follow_api_once(&s, client).await })
    };
    until("followed", || shared.lock().mirror.coverage_on(Kind::Rex, None) == Coverage::Complete && shared.lock().mirror.panes.len() == 4).await;
    let attaches = m.calls("session.attach_all").len();
    {
        // The follower waits on the hub's lock while its events pile up
        // past its subscriber's room.
        let _held = shared.lock();
        m.edit(|w| {
            w["sessions"][0]["windows"][0]["blocks"][0]["records"] =
                json!([{ "state": "blocked", "kind": "permission", "app": "claude-code", "updated_at": "2026-12-13T00:01:00Z" }])
        });
        for i in 0..20 {
            let rec = json!({ "state": "working", "app": "claude-code", "updated_at": format!("2026-12-13T00:00:{i:02}Z") });
            m.emit_block("session:wh", "block:agent", "program_status_changed", json!({ "id": "", "record": rec, "reason": "reported" }));
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    until("read in full again", || state_of(&shared, "block:agent").as_deref() == Some("blocked") && shared.lock().mirror.coverage_on(Kind::Rex, None) == Coverage::Complete).await;
    assert!(m.calls("session.attach_all").len() > attaches, "a fresh attach_all snapshot");
    assert!(!f.is_finished(), "still following");
    f.abort();
}

/// What missed events leave: the server and every pane on it read in part
/// until the full read lands, so nothing the events would have said is
/// taken for current.
#[test]
fn missed_events_leave_the_server_read_in_part() {
    let mut core = crate::hub::test_core();
    core.mirror.set_link(Kind::Rex, true, None, true);
    core.mirror.apply_pane_status("session:wh", "block:a", vec![], None, None);
    assert_eq!(core.mirror.panes["block:a"].coverage, Coverage::Complete);
    missed_events(&mut core, None);
    assert_eq!(core.mirror.coverage_on(Kind::Rex, None), Coverage::Partial);
    assert_eq!(core.mirror.panes["block:a"].coverage, Coverage::Partial);
    assert!(core.mirror.link(Kind::Rex).error.is_some_and(|e| e.contains("fell behind")));
}

/// An event too large to send comes as `event_dropped`: what it would have
/// changed is read again, its pane's status included.
#[test]
fn a_dropped_event_reads_again_what_it_would_have_changed() {
    let mut m = Mirror::default();
    m.apply_pane_status("session:wh", "block:a", vec![], None, None);
    let c =
        apply_event(&mut m, &json!({ "type": "event_dropped", "payload": { "event_type": "block_event", "session_id": "session:wh", "block_id": "block:a", "size": 9000000 } }));
    assert_eq!(c.resync, BTreeSet::from(["session:wh".to_string()]));
    assert_eq!(m.panes["block:a"].coverage, Coverage::Partial);
    let c = apply_event(&mut m, &json!({ "type": "event_dropped", "payload": { "event_type": "hosts_changed", "size": 9000000 } }));
    assert!(c.resync_all);
}

/// A local agent the record has, as after a hub restart.
fn restarted_local(block: &str) -> (Shared, String) {
    let mut core = crate::hub::test_core();
    let agent = json!({ "app": "claude-code", "host": "local", "block": block, "rex_session": "wheelhouse", "pane": "ship" });
    let d = core.open(&crate::hub::Who::Hub, "Ship it", json!({ "protocol": "agent", "title_source": "pane", "agent": agent })).unwrap();
    core.append(&d, "note", &crate::hub::Who::Owner, Some("Ship it".into()), json!({ "via": "prompt" })).unwrap();
    core.agents.by_block.clear();
    agents::load(&mut core).unwrap();
    assert_eq!(agents::docket_of(&core, block).as_deref(), Some(d.as_str()));
    (Shared::new(core), d)
}

/// T02 on the Api backend: around a known live agent, only `session.view`
/// fails, then only `program_status`, then the whole server is unread for
/// longer than the grace. The agent is kept, stale where its status
/// wasn't read, its docket open. Complete evidence brings it back on the
/// same docket with no second one, and its true exit is handled once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t02_failed_reads_on_the_api_keep_a_live_agent() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let block = "block:agent";
    let m = MockRex::start(world()).await;
    let a = RexAdapter::with_endpoint(RexSetting::Api, m.server.endpoint());
    let src = Src::Api(a.api_client().await.unwrap().expect("on its API"));
    let (shared, d) = restarted_local(block);
    let dockets = shared.lock().store.states().unwrap().len();

    // 1. Its session's view fails: the server is read in part, and the
    // agent's pane, missing from it, isn't gone.
    m.edit(|w| w["fail_view"] = json!(["session:wh"]));
    let snap = snapshot(&src, None).await.unwrap();
    assert_eq!(install(&mut shared.lock(), snap, None), Coverage::Partial);
    assert_eq!(shared.lock().mirror.seen(block), crate::mirror::Seen::Unknown);
    wait_out_grace(&shared);
    assert_eq!(after(&shared, &d, block), ("in_progress".into(), dockets, 0), "the docket stays open");

    // 2. Its pane's status fails: kept, stale.
    m.edit(|w| {
        w["fail_view"] = json!(false);
        w["fail_status"] = json!([block]);
    });
    resync(&shared, &src, Fetch::Missing).await.unwrap();
    {
        let core = shared.lock();
        assert_eq!(core.mirror.panes[block].coverage, Coverage::Failed);
        assert!(agents::live(&core, block).is_some_and(|l| l.stale), "kept as stale");
    }
    wait_out_grace(&shared);
    assert_eq!(after(&shared, &d, block), ("in_progress".into(), dockets, 0));

    // 3. The connection is lost: nothing on the server is read, past the grace.
    lost(&mut shared.lock(), None, "lost".into(), true);
    wait_out_grace(&shared);
    assert_eq!(after(&shared, &d, block), ("in_progress".into(), dockets, 0), "unread is never gone");

    // 4. Complete evidence: followed again on its docket, no second one.
    m.edit(|w| w["fail_status"] = json!(false));
    let snap = snapshot(&src, None).await.unwrap();
    assert_eq!(install(&mut shared.lock(), snap, None), Coverage::Complete);
    {
        let core = shared.lock();
        let l = agents::live(&core, block).expect("followed again");
        assert!(!l.stale && l.state == "idle", "{l:?}");
        assert_eq!(agents::docket_of(&core, block).as_deref(), Some(d.as_str()));
    }
    wait_out_grace(&shared);
    assert_eq!(after(&shared, &d, block), ("in_progress".into(), dockets, 0), "no second docket for the pane");

    // 5. It exits for real: its pane closes. Done once.
    m.edit(|w| w["sessions"][0]["windows"][0]["blocks"].as_array_mut().unwrap().retain(|b| b["block_id"] != block));
    resync(&shared, &src, Fetch::Sessions(BTreeSet::from(["session:wh".to_string()]))).await.unwrap();
    agents::tick(&mut shared.lock());
    assert_eq!(after(&shared, &d, block).0, "in_progress", "a closed pane waits out the grace");
    wait_out_grace(&shared);
    assert_eq!(after(&shared, &d, block), ("done".into(), dockets, 1), "a true exit finishes the docket once");
    resync(&shared, &src, Fetch::All).await.unwrap();
    wait_out_grace(&shared);
    assert_eq!(after(&shared, &d, block), ("done".into(), dockets, 1), "and only once");
}

/// The follower switches with the adapter: under `auto`, once three
/// reconnects fail it follows by the CLI, and the hub's link says the
/// server is lost meanwhile rather than showing a stale mirror as current.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_follower_says_rex_is_lost_while_its_api_is_gone() {
    let m = MockRex::start(world()).await;
    let a = Arc::new(RexAdapter::with_endpoint(RexSetting::Api, m.server.endpoint()));
    let shared = Shared::new(crate::hub::test_core());
    let f = {
        let (a, h) = (a.clone(), shared.clone());
        tokio::spawn(async move { follow_on(h, None, Some(&a)).await })
    };
    until("followed", || shared.lock().mirror.link(Kind::Rex).connected).await;
    m.server.drop_controls();
    drop(m);
    until("lost", || !shared.lock().mirror.link(Kind::Rex).connected).await;
    {
        let core = shared.lock();
        assert_eq!(core.mirror.seen("block:agent"), crate::mirror::Seen::Agent, "an agent's pane isn't gone for a lost link");
        assert!(!core.mirror.current("block:agent"), "but not current");
    }
    f.abort();
}

/// Both followers on one real Rex: a scratch server of the test's own,
/// read by rex-rs at `REX_SCRATCH_SERVER` and by the CLI through `WH_REX`, a
/// command that names the same server (`rex -S <its socket>`). Run by
/// hand, as `worker::rex::tests::on_a_scratch_rex_server` says, with
/// `WH_REX` set too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a scratch Rex server at REX_SCRATCH_SERVER, and WH_REX naming it"]
async fn the_two_followers_give_one_mirror_on_a_scratch_rex() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (Ok(at), Some(_)) = (std::env::var("REX_SCRATCH_SERVER"), std::env::var_os("WH_REX")) else { return };
    let a = Arc::new(RexAdapter::with_endpoint(RexSetting::Api, ::rex::Endpoint::parse(&at).unwrap()));
    let c = a.api_client().await.unwrap().expect("on its API");
    let argv = ["/bin/sleep".to_string(), "600".to_string()];
    let place = crate::execution::wire::Place::Tab;
    let mut made = vec![];
    for label in ["P-1", "P-2"] {
        let req = crate::worker::rex::CreateReq {
            session_label: "wh-scratch-follow",
            session: None,
            label,
            cwd: "/tmp",
            argv: &argv,
            place: &place,
            anchor: None,
            idempotency_key: None,
        };
        match a.create(&req).await {
            crate::execution::journal::CreateOutcome::Created { session, block, .. } => made.push((session, block)),
            o => panic!("{o:?}"),
        }
    }
    let cli_hub = Shared::new(crate::hub::test_core());
    let cli = tokio::spawn(follow_on(cli_hub.clone(), None, None));
    let api_hub = Shared::new(crate::hub::test_core());
    let api = {
        let (a, h) = (a.clone(), api_hub.clone());
        tokio::spawn(async move { follow_on(h, None, Some(&a)).await })
    };
    let read = |h: &Shared| {
        let c = h.lock();
        c.mirror.coverage_on(Kind::Rex, None) == Coverage::Complete
            && made.iter().all(|(_, b)| c.mirror.panes.get(b).is_some_and(|p| p.coverage == Coverage::Complete && p.process.as_deref() == Some("sleep")))
    };
    until("both followers read the scratch server", || read(&cli_hub) && read(&api_hub)).await;
    sleep(Duration::from_millis(500)).await;
    assert_eq!(mirror_of(&cli_hub), mirror_of(&api_hub));
    for (s, b) in &made {
        let _ = api_call(&c, "block.close", json!({ "session_id": s, "block_id": b })).await;
    }
    let gone = |h: &Shared| made.iter().all(|(_, b)| !h.lock().mirror.panes.contains_key(b));
    until("both see the panes close", || gone(&cli_hub) && gone(&api_hub)).await;
    assert_eq!(mirror_of(&cli_hub), mirror_of(&api_hub));
    let _ = api_call(&c, "session.destroy", json!({ "session_id": made[0].0 })).await;
    cli.abort();
    api.abort();
}

/// While events were missed, no pane on that server reads
/// gone for want of a read: one created in the window and absent from the
/// mirror is unknown until the full re-read lands.
#[test]
fn missed_events_never_show_an_unread_pane_gone() {
    let mut core = crate::hub::test_core();
    core.mirror.set_link(Kind::Rex, true, None, true);
    let session =
        crate::mirror::Session { runtime: Kind::Rex, session_id: "session:wh".into(), label: "wheelhouse".into(), windows: vec![], host: None, coverage: Coverage::Complete };
    let _ = core.mirror.apply_session(crate::mirror::SessionSnapshot { session, blocks: vec![("block:a".into(), "a".into(), TERMINAL.into(), None)] });
    core.mirror.apply_pane_status("session:wh", "block:a", vec![], None, None);
    assert_eq!(core.mirror.seen("block:new"), crate::mirror::Seen::Gone, "read in full: a pane it doesn't have is gone");
    missed_events(&mut core, None);
    assert_eq!(core.mirror.seen("block:new"), crate::mirror::Seen::Unknown, "events were missed: unknown until read again");
}

/// `missed_events` on a server with no sessions in
/// the mirror yet still makes `layout_read_on` false and `seen` Unknown until
/// the full re-read lands.
#[test]
fn r5_s1_missed_events_with_no_session_in_mirror_makes_layout_unread() {
    let mut core = crate::hub::test_core();
    core.mirror.set_link(Kind::Rex, true, None, true);
    assert!(core.mirror.sessions.is_empty());
    assert!(core.mirror.layout_read_on(Kind::Rex, None));
    missed_events(&mut core, None);
    assert_eq!(core.mirror.coverage_on(Kind::Rex, None), Coverage::Partial);
    assert!(!core.mirror.layout_read_on(Kind::Rex, None), "missed events must make layout_read_on false even with no sessions");
    assert_eq!(core.mirror.seen("block:p5"), crate::mirror::Seen::Unknown, "absent pane is Unknown until full re-read");
    // Once a full list is read (`settle_coverage(..., true)`), layout_read_on recovers.
    core.mirror.settle_coverage(Kind::Rex, None, true);
    assert!(core.mirror.layout_read_on(Kind::Rex, None));
}

/// Dropping a Rex host releases tracked panes on that host
/// (including panes never yet shown in the mirror) with the deliberate let-go
/// reason and no receipt, rather than forgetting their host first and letting
/// the local follower release them as "pane closed" with a receipt.
#[test]
fn r5_n1_dropping_a_host_releases_unseen_tracked_pane_with_no_receipt() {
    use crate::control::admit::tests as at;
    use crate::control::store as cs;
    use crate::execution::codes::ReasonCode;
    use crate::execution::state::AttemptPhase;
    let mut core = crate::hub::test_core();
    at::enroll(&mut core);
    let (acc, me, _) = at::running(&mut core, "f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1", "block:n1-unseen");
    let d = acc.docket.clone();
    // Mark the attempt basic (as a Rex host run is) so `control_observed` would
    // be signed if receipt signing were not suppressed.
    core.store
        .conn()
        .execute("UPDATE exec_attempts SET kind = 'basic', activation = 'not_required', offer_id = NULL, workspace_key = NULL WHERE run_id = ?1", [acc.run.hex()])
        .unwrap();
    remember("block:n1-unseen", Some("mini-n1"));
    core.mirror.set_host_link("mini-n1", true, None);
    // Adopt into the tracker while the pane has never appeared in `core.mirror.panes`.
    let aref = crate::record::fold::AgentRef {
        app: "claude-code".into(),
        host: "mini-n1".into(),
        block: "block:n1-unseen".into(),
        rex_session: "session:1".into(),
        pane: "n1".into(),
        cwd: None,
    };
    crate::agents::adopt(&mut core, &d, &aref, None);
    assert!(!core.mirror.panes.contains_key("block:n1-unseen"));
    assert_eq!(crate::agents::docket_of(&core, "block:n1-unseen").as_deref(), Some(d.as_str()));

    drop_host(&mut core, "mini-n1", "it's no longer in rex hosts");

    assert_eq!(crate::agents::docket_of(&core, "block:n1-unseen"), None, "tracked pane on dropped host is released before forget_host");
    assert_eq!(host_of("block:n1-unseen"), None);
    let entries: Vec<_> = core.store.entries(&d).unwrap().iter().map(|s| s.entry().unwrap()).collect();
    let rel = entries.iter().find(|e| e.kind == "release" && e.data["block"] == "block:n1-unseen").expect("release entry written");
    assert_eq!(rel.data["reason"], "stopped following Rex on mini-n1: it's no longer in rex hosts");
    let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
    assert_eq!(a.phase, AttemptPhase::Ended);
    assert_eq!(a.end_reason, Some(ReasonCode::Left));
    assert!(a.receipt.is_none(), "deliberate host let-go must not sign a receipt: {:?}", a.receipt);
}

/// Live `set_setting()` switching moves both `follow_on` (hub follower) and
/// `follow_mirror` (thin worker follower) between CLI and API without restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_set_setting_switches_active_followers_between_cli_and_api() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-s166-live-switch-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = dir.0.join("world.json");
    let mut cli_world = world();
    cli_world["sessions"][0]["windows"][0]["blocks"][0]["label"] = json!("from-cli");
    std::fs::write(&path, cli_world.to_string()).unwrap();
    let fake = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");
    let _env = crate::settings::EnvGuard::set(&[("WH_REX", Some(&fake)), ("WH_WORLD", Some(&path))]);

    let mut api_world = world();
    api_world["sessions"][0]["windows"][0]["blocks"][0]["label"] = json!("from-api");
    let m = MockRex::start(api_world).await;

    // Start in CLI mode; follower reads `from-cli`.
    let adapter = RexAdapter::with_endpoint(RexSetting::Cli, m.server.endpoint());
    let shared = Shared::new(crate::hub::test_core());
    let follower = {
        let (a, h) = (adapter.clone(), shared.clone());
        tokio::spawn(async move { follow_on(h, None, Some(&a)).await })
    };
    until("hub follower starts on CLI", || shared.lock().mirror.panes.get("block:agent").is_some_and(|p| p.label == "from-cli")).await;

    // Live switch Cli -> Api: hub follower switches immediately to MockRex and reads `from-api`.
    adapter.set_setting(RexSetting::Api);
    until("hub follower switches live to API", || shared.lock().mirror.panes.get("block:agent").is_some_and(|p| p.label == "from-api")).await;

    // Live switch Api -> Cli: hub follower switches immediately back to fake-rex and reads `from-cli`.
    adapter.set_setting(RexSetting::Cli);
    until("hub follower switches live back to CLI", || shared.lock().mirror.panes.get("block:agent").is_some_and(|p| p.label == "from-cli")).await;
    follower.abort();

    // Also verify standalone `follow_mirror` (thin worker daemon).
    let mirror = Arc::new(std::sync::Mutex::new(Mirror::default()));
    let w_dir = dir.0.join("worker");
    let cfg = crate::worker::Settings::new(std::path::PathBuf::from("/bin/true"), dir.0.join("wh.sock"));
    let worker = crate::worker::Worker::open(&w_dir, cfg, Arc::new(crate::worker::observe::Later::default()), adapter.clone()).unwrap();
    let mirror_task = {
        let (m_arc, w) = (mirror.clone(), worker.clone());
        tokio::spawn(async move { follow_mirror(m_arc, Some(w)).await })
    };
    until("mirror follower starts on CLI", || mirror.lock().unwrap().panes.get("block:agent").is_some_and(|p| p.label == "from-cli")).await;
    worker.rex.set_setting(RexSetting::Api);
    until("mirror follower switches live to API", || mirror.lock().unwrap().panes.get("block:agent").is_some_and(|p| p.label == "from-api")).await;
    worker.rex.set_setting(RexSetting::Cli);
    until("mirror follower switches live back to CLI", || mirror.lock().unwrap().panes.get("block:agent").is_some_and(|p| p.label == "from-cli")).await;
    mirror_task.abort();
}
