//! The laptop's worker (docs/fleet-v2.md §11, S9; M2-B): one worker, two
//! links. These tests drive one journal from two control planes at once:
//! slots and workspace locks are counted across both, and nothing one
//! control plane sends touches the other's rows.

use super::*;
use crate::execution::ids::{CommandId, Digest, RunId};
use crate::execution::spec::{AgentApp, AgentProfile, Resources, RoleKind, RoleSpec};
use crate::execution::wire::{Command, Offer, WireCommand};
use journal::random_id;
use serde_json::Value;

fn worker(tag: &str, slots: u32) -> (crate::hub::TestDir, Worker) {
    let dir = journal::temp_dir(tag);
    let mut settings = Settings::new("/bin/wh".into(), dir.0.join("w.sock"));
    settings.slots = slots;
    let w = Worker::open(&dir.0.join("worker"), settings, Arc::new(observe::Later::default()), rex::RexAdapter::open(Default::default())).unwrap();
    (dir, w)
}

fn cmd(seq: u64, attempt: AttemptRef, body: Command) -> WireCommand {
    WireCommand { cmd_seq: seq, command: CommandId(random_id()), lane: Lane::Run, attempt: Some(attempt), expected_revision: None, body }
}

fn offer(seq: u64, attempt: AttemptRef, key: &str) -> (OfferId, WireCommand) {
    let id = OfferId(random_id());
    let body = Command::Offer(Offer {
        offer: id,
        attempt,
        spec_digest: Digest::of(b"spec"),
        docket: "D-1".into(),
        role: RoleSpec { kind: RoleKind::Agent, instance: None, label: None, round: None },
        agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
        workspace: WorkspaceSpec::Folder { path: "/tmp".into() },
        workspace_key: crate::execution::workspace::WorkspaceKey(key.into()),
        resources: Resources { slots: 1 },
        ttl_ms: 30_000,
    });
    (id, cmd(seq, attempt, body))
}

/// The events journaled for `control`, as `(stream, type, reason)`.
fn said(w: &Worker, control: ControlId) -> Vec<(String, String, Option<String>)> {
    w.journal(|j| j.unacked(control))
        .unwrap()
        .iter()
        .map(|e| {
            let v: Value = serde_json::from_str(&e.bytes).unwrap();
            (journal::stream_name(&e.stream), v["type"].as_str().unwrap_or_default().to_string(), v["reason"].as_str().map(str::to_string))
        })
        .collect()
}

fn attempt() -> AttemptRef {
    AttemptRef { run: RunId(random_id()), n: 1 }
}

/// S9 (§11): two control planes offer this Mac's last slot at once, from
/// their own links' tasks. Exactly one is reserved; the other is declined
/// `no_capacity` on its own stream, and each link's commands, events and
/// cursors stay its own. Run many times, on threads that really race.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_control_planes_offering_the_last_slot_reserve_it_once() {
    for round in 0..25 {
        let (_d, w) = worker(&format!("last-slot-{round}"), 2);
        let (studio, laptop) = (ControlId(random_id()), ControlId(random_id()));
        // The laptop's own run holds one of the two slots already.
        let (_, first) = offer(1, attempt(), "folder:x:/a");
        w.apply(laptop, &first).await.unwrap();
        assert_eq!(w.read(|t| t.slots_held()).unwrap(), 1);
        let (sa, la) = (attempt(), attempt());
        let (_, to_studio) = offer(1, sa, "folder:x:/b");
        let (_, to_laptop) = offer(2, la, "folder:x:/c");
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        let (w1, w2, g1, g2) = (w.clone(), w.clone(), gate.clone(), gate.clone());
        let a = tokio::spawn(async move {
            g1.wait().await;
            w1.apply(studio, &to_studio).await.unwrap();
        });
        let b = tokio::spawn(async move {
            g2.wait().await;
            w2.apply(laptop, &to_laptop).await.unwrap();
        });
        a.await.unwrap();
        b.await.unwrap();
        assert_eq!(w.read(|t| t.slots_held()).unwrap(), 2, "round {round}: never over-booked");
        let studio_said = said(&w, studio);
        let laptop_said = said(&w, laptop);
        let reserved = |s: &[(String, String, Option<String>)], a: AttemptRef| s.iter().any(|(st, t, _)| *st == format!("attempt:{a}") && t == "reserved");
        let declined = |s: &[(String, String, Option<String>)], a: AttemptRef| {
            s.iter().any(|(st, t, r)| *st == format!("attempt:{a}") && t == "declined" && r.as_deref() == Some("no_capacity"))
        };
        let wins = [reserved(&studio_said, sa), reserved(&laptop_said, la)];
        assert_eq!(wins.iter().filter(|x| **x).count(), 1, "round {round}: exactly one reserved: {studio_said:?} {laptop_said:?}");
        assert!(if wins[0] { declined(&laptop_said, la) } else { declined(&studio_said, sa) }, "round {round}: the other declined no_capacity");
        // Nothing crosses: each control plane's streams are its own attempts'.
        assert!(studio_said.iter().all(|(st, ..)| *st == format!("attempt:{sa}")), "{studio_said:?}");
        assert!(laptop_said.iter().all(|(st, ..)| st.starts_with("attempt:") && *st != format!("attempt:{sa}")), "{laptop_said:?}");
        assert_eq!((w.journal(|j| j.commands_acked(studio)).unwrap(), w.journal(|j| j.commands_acked(laptop)).unwrap()), (1, 2), "cursors per link");
        // The capacity each inventory reports counts both.
        assert_eq!((w.inventory(studio).unwrap().capacity.slots_free, w.inventory(laptop).unwrap().capacity.slots_free), (0, 0));
    }
}

/// S9: a mutable workspace is locked across both links: the second control
/// plane's offer for it is declined `workspace_locked`, never reserved.
#[tokio::test]
async fn a_workspace_lock_holds_across_both_links() {
    let (_d, w) = worker("lock", u32::MAX);
    let (studio, laptop) = (ControlId(random_id()), ControlId(random_id()));
    let (a1, a2) = (attempt(), attempt());
    let (_, o1) = offer(1, a1, "git:acme/api:main");
    let (_, o2) = offer(1, a2, "git:acme/api:main");
    w.apply(laptop, &o1).await.unwrap();
    w.apply(studio, &o2).await.unwrap();
    assert_eq!(said(&w, laptop), [(format!("attempt:{a1}"), "reserved".into(), None)]);
    assert_eq!(said(&w, studio), [(format!("attempt:{a2}"), "declined".into(), Some("workspace_locked".into()))]);
}

/// S9 (§5.3): every journal row names its control plane, and nothing one
/// sends touches the other's. The Studio names the laptop's offer in a
/// Prepare and a ReleaseOffer, its launch's binding in an Activate and a
/// Bind: the laptop's reservation stays held, no activation is kept, the
/// Bind is rejected on the Studio's own stream, and the launch is the
/// laptop's still.
#[tokio::test]
async fn nothing_one_control_plane_sends_touches_the_others_rows() {
    let (_d, w) = worker("cross", u32::MAX);
    let (studio, laptop) = (ControlId(random_id()), ControlId(random_id()));
    let a = attempt();
    let (offer_id, o) = offer(1, a, "folder:x:/l");
    w.apply(laptop, &o).await.unwrap();
    let binding = crate::execution::ids::BindingId(random_id());
    w.tx(|t| t.put_launch(laptop, a, binding, 1, 1, crate::execution::ids::CorrelationId(random_id()), None)).unwrap();
    let before = said(&w, laptop);
    let mut seq = 0;
    let mut next = |body| {
        seq += 1;
        cmd(seq, a, body)
    };
    let prepare = next(Command::Prepare(crate::execution::wire::Prepare { offer: offer_id, attempt: a, source: None, inputs: vec![], lease_ms: 60_000, checkpoint: None }));
    let release = next(Command::ReleaseOffer(crate::execution::wire::ReleaseOffer { offer: offer_id, attempt: a }));
    let activate = next(Command::Activate(crate::execution::wire::Activate {
        attempt: a,
        activation: crate::execution::ids::ActivationId(random_id()),
        binding,
        generation: 1,
        intent_revision: 1,
        ttl_ms: 60_000,
        launch: crate::execution::wire::Launch { argv: vec!["claude".into()], env: Default::default(), unset: vec![], cwd: "/tmp".into(), then_deliver: None, token: false },
    }));
    let bind = next(Command::Bind(crate::execution::wire::Bind {
        attempt: a,
        binding,
        generation: 1,
        spawn: 2,
        correlation: crate::execution::ids::CorrelationId(random_id()),
        session_label: "wheelhouse".into(),
        label: "S-1".into(),
        place: crate::execution::wire::Place::Tab,
    }));
    for c in [&prepare, &release, &activate] {
        w.apply(studio, c).await.unwrap();
    }
    let r = w.read(|t| t.reservation(offer_id)).unwrap().unwrap();
    assert_eq!((r.control, r.state), (laptop, ReservationState::Held), "the laptop's reservation is untouched");
    assert!(w.read(|t| t.latest_launch(binding)).unwrap().unwrap().activation.is_none(), "no activation kept for the laptop's launch");
    // The Bind is refused before anything's written; the link rejects it.
    let e = w.apply(studio, &bind).await.unwrap_err();
    assert!(format!("{e:#}").contains("another control plane's"), "{e:#}");
    let l = w.read(|t| t.latest_launch(binding)).unwrap().unwrap();
    assert_eq!((l.control, l.spawn, l.void.is_none(), l.activation.is_none()), (laptop, 1, true, true), "its launch is the laptop's, not voided, not activated");
    assert_eq!(said(&w, laptop), before, "nothing said on the laptop's streams");
    let studio_said: Vec<String> = said(&w, studio).into_iter().map(|(_, t, r)| format!("{t}:{}", r.unwrap_or_default())).collect();
    assert_eq!(studio_said, ["prepare_failed:offer_expired", "activation_refused:activation_refused"], "each on the Studio's own stream");
}

/// B6 (§11): a pane this Mac's worker holds for another control plane is
/// never the legacy hub's. Shown as an agent in the mirror, the tracker
/// makes no docket for it; a hook through `/api/hook` reaches the worker
/// as a `Hook` event on its run's stream, and opens nothing here; join,
/// leave, naming, and acting on it from a docket are refused; `whoami`
/// names no docket. A pane held for this hub's own control plane is the
/// tracker's as before.
#[tokio::test]
async fn a_pane_held_for_another_control_plane_is_never_the_legacy_hubs() {
    use crate::mirror::Record;
    use tower::ServiceExt;
    let (_d, w) = worker("b6", u32::MAX);
    let studio = ControlId(random_id());
    let a = attempt();
    let shared = crate::hub::Shared::new(crate::hub::test_core());
    let block = "block:studio-1";
    {
        let mut core = shared.lock();
        core.runs.worker = Some(w.clone());
        let fg = serde_json::json!({ "foreground": { "name": "claude", "cwd": "/Users/you/git/api" } });
        let recs = vec![Record { state: "working".into(), app: Some("claude-code".into()), ..Default::default() }];
        core.mirror.apply_pane_status("s1", block, recs, Some(&fg), None);
    }
    w.partition.hold(block, partition::Held { control: studio, attempt: a, remote: true });
    let dockets = |shared: &crate::hub::Shared| shared.lock().store.states().unwrap().len();
    // The follower's pass: no docket, nothing tracked.
    crate::agents::reconcile(&mut shared.lock(), [block.to_string()]);
    assert_eq!(dockets(&shared), 0, "the tracker made a docket for the Studio's pane");
    assert!(!shared.lock().agents.by_block.contains_key(block));
    // Its hook, on the legacy socket's route: the worker's, as a Hook event.
    let post = |uri: &str, body: Value| {
        let req = axum::http::Request::builder().method("POST").uri(uri).header("host", "127.0.0.1:7500").header("x-wheelhouse", "1").header("content-type", "application/json");
        let app = crate::server::router(shared.clone());
        let body = axum::body::Body::from(body.to_string());
        async move {
            let res = app.oneshot(req.body(body).unwrap()).await.unwrap();
            let status = res.status().as_u16();
            (status, serde_json::from_slice::<Value>(&axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap_or(Value::Null))
        }
    };
    let hook =
        serde_json::json!({ "event": "UserPromptSubmit", "agent": "claude-code", "block": block, "payload": { "session_id": "s-9", "prompt": "Fix the flaky test", "cwd": "/w" } });
    let (status, v) = post("/api/hook", hook).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["worker"], true, "{v}");
    let events: Vec<Value> = w.journal(|j| j.unacked(studio)).unwrap().iter().map(|e| serde_json::from_str(&e.bytes).unwrap()).collect();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!((events[0]["type"].as_str(), events[0]["event"].as_str(), events[0]["session"].as_str()), (Some("hook"), Some("UserPromptSubmit"), Some("s-9")));
    assert_eq!(events[0]["data"]["payload"]["prompt"], "Fix the flaky test");
    assert_eq!(w.journal(|j| j.unacked(studio)).unwrap()[0].stream, Stream::Attempt { attempt: a }, "on its run's stream");
    assert_eq!(dockets(&shared), 0, "a hook opened a docket");
    // Called directly, the tracker's hook writes nothing either.
    let v = crate::agents::hook(&mut shared.lock(), "SessionStart", "claude-code", block, &serde_json::json!({ "session_id": "s-9" })).unwrap();
    assert_eq!((v["worker"].as_bool(), dockets(&shared)), (Some(true), 0));
    // Join, leave and a name: refused, `binding_managed`.
    let (status, v) = post("/api/join", serde_json::json!({ "block": block, "docket": "D-1" })).await;
    assert_eq!((status, v["code"].as_str()), (409, Some("binding_managed")), "{v}");
    assert!(crate::agents::leave(&mut shared.lock(), block, None).unwrap_err().to_string().contains("for "));
    let (status, v) = post("/api/panes/name", serde_json::json!({ "block": block, "name": "mine" })).await;
    assert_eq!((status, v["code"].as_str()), (409, Some("binding_managed")), "{v}");
    // A docket of this hub's that once named the pane can't reach it.
    {
        let mut core = shared.lock();
        let d = core.open(&crate::hub::Who::Hub, "Old", serde_json::json!({ "protocol": "agent", "agent": { "app": "claude-code", "block": block, "host": "local" } })).unwrap();
        let st = core.store.state(&d).unwrap().unwrap();
        assert!(crate::agents::pane_on(&core, &st, Some(block)).is_err(), "approve, pick and send act on it from a docket here");
        assert!(crate::agents::pane_on(&core, &st, None).is_err());
        assert_eq!(crate::agents::docket_of(&core, block), None, "whoami names a docket");
    }
    // Held for this hub's own control plane, it's the tracker's as before.
    w.partition.hold(block, partition::Held { control: studio, attempt: a, remote: false });
    crate::agents::reconcile(&mut shared.lock(), [block.to_string()]);
    assert!(shared.lock().agents.by_block.contains_key(block), "an embedded hold is the tracker's");
}

/// §11, S10: the Studio doesn't follow an enrolled worker's Rex as a basic
/// host. Followed while it's only in `rex hosts`, it's let go at once when
/// a worker that drives it enrolls, and a basic start on it is refused;
/// revoked, the worker's Rex is a basic host again.
#[tokio::test]
async fn an_enrolled_workers_rex_isnt_followed_as_a_basic_host() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let world = serde_json::json!({ "hosts": { "mac": { "this_machine": true, "sessions": [] }, "mini": { "home": "/srv", "sessions": [], "host_id": "host-mini" } } });
    let h = crate::control::dispatch::tests::Scratch::new("m2b-hosts", world).await;
    let followed = |h: &crate::control::dispatch::tests::Scratch| h.shared.lock().mirror.host_links.get("mini").is_some_and(|l| l.connected);
    h.until("mini is followed as a basic host", || followed(&h)).await;
    let worker = "a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3";
    {
        let mut core = h.shared.lock();
        core.store
            .write(|tx| {
                let at = crate::time::now_ms();
                tx.conn().execute(
                    "INSERT INTO exec_workers (worker_id, kind, label, enrollment, state, grant_json, created_at, updated_at) VALUES (?1, 'host', 'mini', 1, 'active', '{}', ?2, ?2)",
                    [worker, &at],
                )?;
                tx.conn().execute("INSERT INTO exec_runtimes (runtime, instance, worker_id, seen_at) VALUES ('rex', 'host-mini', ?1, ?2)", [worker, &at])?;
                Ok(())
            })
            .unwrap();
        core.link.foreign_changed.notify_one();
    }
    h.until("mini is let go: its worker drives it", || !h.shared.lock().mirror.host_links.contains_key("mini")).await;
    let (status, v) = h.post_start(serde_json::json!({ "app": "claude", "host": "rex:mini", "cwd": "/srv/app", "prompt": "One driver" }), None).await;
    assert_eq!((status, v["code"].as_str()), (409, Some("runtime_enrolled")), "{v}");
    // Revoked, it's a basic host again.
    {
        let mut core = h.shared.lock();
        core.store.write(|tx| tx.conn().execute("UPDATE exec_workers SET state = 'revoked' WHERE worker_id = ?1", [worker]).map(|_| ()).map_err(Into::into)).unwrap();
        core.link.foreign_changed.notify_one();
    }
    h.until("mini is followed again", || followed(&h)).await;
}

mod r2;
mod two_hubs;
