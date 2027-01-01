//! P03 on stand-ins, **simulated**:
//! 50 in-process stand-in workers, each with its own key and enrollment,
//! reconnect at once to a control plane serving `/worker/v1` on loopback
//! HTTP; then 10 go quiet. Again with a slow inventory (each worker waits
//! up to 2 s before its Register, as a slow read of its Rex would), and
//! with clock offsets (each within ±4 minutes; one at 6 minutes is refused
//! and says so). Measured: from handshake availability (the listener up)
//! to each worker's healthy inventory (a complete one taken), p95 under
//! 5 s; and an unrelated assignment (a run pinned to a healthy worker)
//! reaching its worker in well under 30 s while 10 others are quiet.
//! These are stand-ins on one Mac, not 50 hosts.

use super::tests::{fixture, hub, inventory};
use super::*;
use crate::control::enroll::{EnrollKind, InviteRequest, invite};
use crate::record::keys::Key;
use std::time::Instant;

/// One stand-in worker: a key, an enrollment, a clock offset.
struct Sim {
    key: Key,
    worker: WorkerId,
    enrollment: EnrollmentGen,
    control: ControlId,
    offset_ms: i64,
    base: String,
    client: reqwest::Client,
}

impl Sim {
    async fn post(&self, path: &str, body: Vec<u8>) -> (u16, Vec<u8>) {
        let now = crate::time::unix_ms() + self.offset_ms;
        let mut rb = self.client.post(format!("{}{path}", self.base)).header("content-type", "application/json").body(body.clone());
        for (k, v) in sign_request(&self.key, self.control, self.worker, self.enrollment, "POST", path, &body, now) {
            rb = rb.header(k, v);
        }
        let res = rb.send().await.unwrap();
        (res.status().as_u16(), res.bytes().await.unwrap().to_vec())
    }

    /// Register, waiting out 429s as told: the Welcome, or the refusal.
    async fn register(&self, instance: &str) -> std::result::Result<Welcome, (u16, String)> {
        let mut caps: crate::execution::worker::Capabilities = serde_json::from_value(fixture("wire/register-welcome.json")["register"]["capabilities"].clone()).unwrap();
        caps.runtimes[0].instance = instance.into();
        let r = Register {
            v: 1,
            minor_min: 0,
            minor_max: 0,
            control: self.control,
            principal: Principal::Worker { worker: self.worker, enrollment: self.enrollment },
            boot: BootId(cs::new_id()),
            capabilities: Some(caps),
            pools: vec![],
            inventory: inventory(1, None, instance),
            cursors: wire::Cursors { commands_acked: 0, written: vec![] },
            config_report: None,
        };
        let body = serde_json::to_vec(&r).unwrap();
        loop {
            let (status, bytes) = self.post("/worker/v1/register", body.clone()).await;
            match status {
                200 => return Ok(serde_json::from_slice(&bytes).unwrap()),
                429 => {
                    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                    tokio::time::sleep(Duration::from_millis(v["error"]["retry_after_ms"].as_u64().unwrap_or(500))).await;
                }
                s => return Err((s, String::from_utf8_lossy(&bytes).into_owned())),
            }
        }
    }
}

struct Report {
    p50: Duration,
    p95: Duration,
    max: Duration,
    retried: usize,
    assignment: Duration,
    unreachable: usize,
}

/// One P03 pass: `n` workers reconnect at once, then `quiet` stop.
async fn pass(n: usize, quiet: usize, slow_inventory: bool, offsets: bool) -> Report {
    let shared = hub();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = crate::server::router(shared.clone());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let dispatcher = tokio::spawn(crate::control::dispatch::run(shared.clone()));
    let client = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().unwrap();
    let mut sims = Vec::new();
    for i in 0..n {
        let key = Key::from_seed("worker", &crate::record::keys::random32()).unwrap();
        let req: InviteRequest = serde_json::from_value(json!({ "label": format!("sim-{i}") })).unwrap();
        let code = invite(&shared, req).unwrap().code;
        let e = enroll::enroll(
            &shared,
            &Enroll { v: 1, code, kind: EnrollKind::Host, key: key.keyid(), pubkey: key.pubkey_base64(), label: format!("sim-{i}"), capabilities: None, prior: None },
        )
        .unwrap();
        let offset_ms = if offsets { (i as i64 * 9_973) % 480_001 - 240_000 } else { 0 };
        sims.push(Arc::new(Sim { key, worker: e.worker, enrollment: e.enrollment, control: e.control, offset_ms, base: base.clone(), client: client.clone() }));
    }
    let links = shared.lock().workers.clone();
    // Handshake availability: the listener is up, every worker tries now
    // (on the hub's clock, as the links read it).
    let ready = links.now();
    let retried = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stop: Vec<Arc<std::sync::atomic::AtomicBool>> = (0..n).map(|_| Arc::default()).collect();
    let (offers_tx, mut offers) = tokio::sync::mpsc::unbounded_channel::<(WorkerId, Instant)>();
    let mut tasks = Vec::new();
    for (i, s) in sims.iter().enumerate() {
        let (s, stop, retried, offers_tx) = (s.clone(), stop[i].clone(), retried.clone(), offers_tx.clone());
        tasks.push(tokio::spawn(async move {
            if slow_inventory {
                tokio::time::sleep(Duration::from_millis(crate::record::keys::random32()[0] as u64 * 2000 / 255)).await;
            }
            let w = s.register(&format!("host-sim-{i}")).await.unwrap_or_else(|e| panic!("sim-{i}: {e:?}"));
            let mut acked = 0u64;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                let body = serde_json::to_vec(&ExchangeRequest {
                    header: w.header.clone(),
                    ack_commands: acked,
                    events: vec![],
                    inventory: None,
                    wait_ms: 2_000,
                    rpc_replies: vec![],
                    config_report: None,
                    capabilities: None,
                    provider_health: None,
                })
                .unwrap();
                let (status, bytes) = s.post("/worker/v1/exchange", body).await;
                if status != 200 {
                    retried.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
                let r: ExchangeResponse = serde_json::from_slice(&bytes).unwrap();
                for c in &r.commands {
                    acked = acked.max(c.cmd_seq);
                    if matches!(c.body, Command::Offer(_)) {
                        let _ = offers_tx.send((s.worker, Instant::now()));
                    }
                }
            }
        }));
    }
    // Every worker's healthy inventory.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut took: Vec<Duration> = loop {
        let t: Vec<Option<u64>> = sims.iter().map(|s| links.healthy_at(s.worker)).collect();
        if t.iter().all(Option::is_some) {
            break t.into_iter().map(|x| Duration::from_millis(x.unwrap().saturating_sub(ready))).collect();
        }
        assert!(Instant::now() < deadline, "not every worker's inventory was taken in 30 s");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    took.sort();
    let at = |q: f64| took[((took.len() as f64 * q).ceil() as usize).saturating_sub(1).min(took.len() - 1)];
    // 10 go quiet (their last exchange returns, then nothing); the
    // freshness sweep finds exactly them.
    for s in stop.iter().take(quiet) {
        s.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    for t in tasks.drain(..quiet) {
        let _ = t.await;
    }
    tokio::time::sleep(Duration::from_millis(2_600)).await;
    let unreachable = sweep_after(&shared, Duration::from_millis(2_500)).unwrap();
    let quiet_ids: BTreeSet<WorkerId> = sims.iter().take(quiet).map(|s| s.worker).collect();
    assert_eq!(unreachable.iter().copied().collect::<BTreeSet<_>>(), quiet_ids, "the quiet ones, and only they, are unreachable");
    // An unrelated assignment, to a healthy worker, while they're quiet.
    let healthy = sims[n - 1].worker;
    let t = Instant::now();
    super::tests::pinned(&shared, healthy);
    let (to, when) = tokio::time::timeout(Duration::from_secs(30), offers.recv()).await.expect("the offer stalled 30 s").unwrap();
    assert_eq!(to, healthy);
    let assignment = when.saturating_duration_since(t);
    for s in &stop {
        s.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    for t in tasks {
        t.abort();
    }
    server.abort();
    dispatcher.abort();
    Report { p50: at(0.5), p95: at(0.95), max: at(1.0), retried: retried.load(std::sync::atomic::Ordering::SeqCst), assignment, unreachable: unreachable.len() }
}

fn say(name: &str, r: &Report) {
    eprintln!(
        "P03 (simulated, {name}): 50 reconnect: healthy inventory p50 {} ms, p95 {} ms, max {} ms; exchanges retried {}; 10 quiet → {} unreachable; unrelated assignment reached its worker in {} ms",
        r.p50.as_millis(),
        r.p95.as_millis(),
        r.max.as_millis(),
        r.retried,
        r.unreachable,
        r.assignment.as_millis()
    );
}

/// P03, simulated: 50 reconnect at once, then 10 go quiet; again with a
/// slow inventory and with clock offsets. p95 healthy inventory under 5 s
/// each time; an unrelated assignment never waits 30 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p03_fifty_reconnect_at_once_then_ten_go_quiet() {
    for (name, slow, offsets) in [("plain", false, false), ("slow inventory", true, false), ("clock offsets", false, true)] {
        let r = pass(50, 10, slow, offsets).await;
        say(name, &r);
        assert!(r.p95 < Duration::from_secs(5), "{name}: p95 {:?}", r.p95);
        assert!(r.assignment < Duration::from_secs(30), "{name}: an unrelated assignment stalled {:?}", r.assignment);
        assert_eq!(r.unreachable, 10);
    }
}

/// P03's clock offsets past the window: a worker 6 minutes off is refused,
/// and the refusal says how far off it is; it isn't taken as revoked.
#[tokio::test]
async fn a_worker_six_minutes_off_is_refused_and_told_why() {
    let shared = hub();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = crate::server::router(shared.clone());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let key = Key::from_seed("worker", &[21u8; 32]).unwrap();
    let req: InviteRequest = serde_json::from_value(json!({ "label": "late" })).unwrap();
    let code = invite(&shared, req).unwrap().code;
    let e = enroll::enroll(
        &shared,
        &Enroll { v: 1, code, kind: EnrollKind::Host, key: key.keyid(), pubkey: key.pubkey_base64(), label: "late".into(), capabilities: None, prior: None },
    )
    .unwrap();
    let s = Sim { key, worker: e.worker, enrollment: e.enrollment, control: e.control, offset_ms: -6 * 60_000, base, client: reqwest::Client::new() };
    let (status, body) = s.register("host-late").await.unwrap_err();
    assert_eq!(status, 401);
    assert!(body.contains("6 min behind"), "{body}");
    server.abort();
}

/// Helper for the real-HTTP tests of an unacked Offer's withdrawal: register a worker advertising `acme/api`
/// with `slots` capacity so `auto` Git runs can be offered to it.
async fn register_auto_worker(s: &Sim, instance: &str, slots: u32) -> Welcome {
    let mut caps: crate::execution::worker::Capabilities = serde_json::from_value(fixture("wire/register-welcome.json")["register"]["capabilities"].clone()).unwrap();
    caps.runtimes[0].instance = instance.into();
    caps.limits.slots = slots;
    caps.workspace.repos.insert("acme/api".into());
    let mut inv = inventory(1, None, instance);
    inv.capacity.slots_total = slots;
    inv.capacity.slots_free = slots;
    let r = Register {
        v: 1,
        minor_min: 0,
        minor_max: 0,
        control: s.control,
        principal: Principal::Worker { worker: s.worker, enrollment: s.enrollment },
        boot: BootId(cs::new_id()),
        capabilities: Some(caps),
        pools: vec![],
        inventory: inv,
        cursors: wire::Cursors { commands_acked: 0, written: vec![] },
        config_report: None,
    };
    let body = serde_json::to_vec(&r).unwrap();
    let (status, bytes) = s.post("/worker/v1/register", body).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).unwrap()
}

/// Submit an `auto` Git run for `acme/api` on the test hub.
fn submit_auto_git(shared: &Shared) -> crate::execution::ids::RunId {
    let spec = json!({
        "v": 1,
        "target": { "kind": "new_docket" },
        "role": { "kind": "agent" },
        "agent": { "app": "claude-code" },
        "workspace": { "kind": "git", "repo": "acme/api", "head": "1111111111111111111111111111111111111111", "mode": "isolated" },
        "placement": { "mode": "auto" },
    });
    let req: crate::execution::spec::RunRequest = serde_json::from_value(json!({ "v": 1, "request_id": cs::new_id(), "spec": spec })).unwrap();
    crate::control::dispatch::submit(
        shared,
        &crate::control::dispatch::Submitter::Owner,
        req,
        crate::control::dispatch::Origin::Api,
        crate::control::dispatch::PolicyInput::start(),
    )
    .unwrap()
    .run
}

/// Regression: a worker goes dark *while its long poll is held*
/// (real HTTP, real router, real `dispatch::run`, `wait_ms = 10_000`). The
/// Offer wakes the held exchange and writes its reply into the dead
/// connection; the worker never sees or acks it. Because the withdrawal counts
/// only request arrivals (`seen_now`), not reply completions, it still withdraws
/// the unacked Offer after `offer_unacked_after` (~10 s), rewrites its
/// outbox row in place as `ReleaseOffer`, and places attempt 2 onto a
/// healthy worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v18_withdraws_offer_when_worker_goes_dark_mid_long_poll() {
    let shared = hub();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = crate::server::router(shared.clone());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let dispatcher = tokio::spawn(crate::control::dispatch::run(shared.clone()));
    let client = reqwest::Client::builder().timeout(Duration::from_secs(60)).build().unwrap();

    let enroll_auto = |label: &str, seed_byte: u8| {
        let key = Key::from_seed("worker", &[seed_byte; 32]).unwrap();
        let req: InviteRequest = serde_json::from_value(json!({
            "label": label,
            "grant": { "roles": ["agent"], "projects": ["*"], "max_slots": 4 }
        }))
        .unwrap();
        let code = invite(&shared, req).unwrap().code;
        let e = enroll::enroll(
            &shared,
            &Enroll { v: 1, code, kind: EnrollKind::Host, key: key.keyid(), pubkey: key.pubkey_base64(), label: label.into(), capabilities: None, prior: None },
        )
        .unwrap();
        Arc::new(Sim { key, worker: e.worker, enrollment: e.enrollment, control: e.control, offset_ms: 0, base: base.clone(), client: client.clone() })
    };

    let dark = enroll_auto("dark", 41);
    let healthy = enroll_auto("healthy", 42);
    let w_dark = register_auto_worker(&dark, "host-dark", 4).await;

    // One short healthy poll before going dark.
    let body = serde_json::to_vec(&ExchangeRequest {
        header: w_dark.header.clone(),
        ack_commands: 0,
        events: vec![],
        inventory: None,
        wait_ms: 100,
        rpc_replies: vec![],
        config_report: None,
        capabilities: None,
        provider_health: None,
    })
    .unwrap();
    let (st, _) = dark.post("/worker/v1/exchange", body).await;
    assert_eq!(st, 200);

    let seq_before_hold = shared.lock().workers.exchange_seq(dark.worker);
    // Worker starts a 10 s held long poll and then goes dark (never reads reply or sends another request).
    let dark_bg = dark.clone();
    let hdr_dark = w_dark.header.clone();
    let held = tokio::spawn(async move {
        let body = serde_json::to_vec(&ExchangeRequest {
            header: hdr_dark,
            ack_commands: 0,
            events: vec![],
            inventory: None,
            wait_ms: 10_000,
            rpc_replies: vec![],
            config_report: None,
            capabilities: None,
            provider_health: None,
        })
        .unwrap();
        let (st, bytes) = dark_bg.post("/worker/v1/exchange", body).await;
        assert_eq!(st, 200);
        let r: ExchangeResponse = serde_json::from_slice(&bytes).unwrap();
        r.commands.len()
    });
    // Wait until the held exchange has arrived on the hub and parked.
    let wait_hold = Instant::now();
    while shared.lock().workers.exchange_seq(dark.worker) <= seq_before_hold {
        assert!(wait_hold.elapsed() < Duration::from_secs(5), "held exchange never arrived");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Submit an auto run while only `dark` is registered: Offer wakes `dark`'s held exchange.
    let run = submit_auto_git(&shared);
    let delivered_cmds = held.await.unwrap();
    assert_eq!(delivered_cmds, 1, "held exchange received the Offer into the dead connection");

    // Register `healthy` so the requeue has somewhere to place attempt 2.
    let _w_healthy = register_auto_worker(&healthy, "host-healthy", 4).await;

    // Wait up to 16 s for the withdrawal (default 10 s + dispatcher loop tick) to withdraw attempt 1 and re-offer on `healthy`.
    let t0 = Instant::now();
    let mut withdrawn = false;
    while t0.elapsed() < Duration::from_secs(16) {
        let done = {
            let core = shared.lock();
            let c = core.store.conn();
            let a1 = cs::attempt(c, AttemptRef { run, n: 1 }).unwrap();
            let a2 = cs::attempt(c, AttemptRef { run, n: 2 }).unwrap();
            matches!(a1, Some(ref a) if a.phase == AttemptPhase::Ended && a.end_reason == Some(ReasonCode::Withdrawn))
                && matches!(a2, Some(ref a) if a.worker_id == Some(healthy.worker))
        };
        if done {
            withdrawn = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(withdrawn, "the mid-hold Offer was not withdrawn from dark worker within 16 s");

    {
        let core = shared.lock();
        let c = core.store.conn();
        let a1 = cs::attempt(c, AttemptRef { run, n: 1 }).unwrap().unwrap();
        assert_eq!((a1.phase, a1.outcome, a1.end_reason), (AttemptPhase::Ended, Some(Outcome::NotStarted), Some(ReasonCode::Withdrawn)));
        let rows = cs::outbox_of(c, AttemptRef { run, n: 1 }).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(matches!(rows[0].body, Command::ReleaseOffer(_)), "pending Offer rewritten in place as ReleaseOffer");
        let a2 = cs::attempt(c, AttemptRef { run, n: 2 }).unwrap().unwrap();
        assert_eq!(a2.worker_id, Some(healthy.worker));
    }

    server.abort();
    dispatcher.abort();
}

/// Healthy control: 6 healthy long-polling workers (`wait_ms = 10_000`)
/// ack Offers only on their next exchange while 24 `auto` offers arrive at
/// seeded points across their holds. No Offer is ever withdrawn from them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v18_never_fires_on_healthy_long_polling_workers() {
    let shared = hub();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = crate::server::router(shared.clone());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let dispatcher = tokio::spawn(crate::control::dispatch::run(shared.clone()));
    let client = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().unwrap();

    let n = 6usize;
    let mut sims = Vec::with_capacity(n);
    for i in 0..n {
        let key = Key::from_seed("worker", &[50 + i as u8; 32]).unwrap();
        let req: InviteRequest = serde_json::from_value(json!({
            "label": format!("lp-{i}"),
            "grant": { "roles": ["agent"], "projects": ["*"], "max_slots": 16 }
        }))
        .unwrap();
        let code = invite(&shared, req).unwrap().code;
        let e = enroll::enroll(
            &shared,
            &Enroll { v: 1, code, kind: EnrollKind::Host, key: key.keyid(), pubkey: key.pubkey_base64(), label: format!("lp-{i}"), capabilities: None, prior: None },
        )
        .unwrap();
        sims.push(Arc::new(Sim { key, worker: e.worker, enrollment: e.enrollment, control: e.control, offset_ms: 0, base: base.clone(), client: client.clone() }));
    }

    let offers_got = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut tasks = Vec::with_capacity(n);
    for (i, s) in sims.iter().enumerate() {
        let (s, offers_got) = (s.clone(), offers_got.clone());
        tasks.push(tokio::spawn(async move {
            let w = register_auto_worker(&s, &format!("host-lp-{i}"), 16).await;
            let mut acked = 0u64;
            loop {
                let body = serde_json::to_vec(&ExchangeRequest {
                    header: w.header.clone(),
                    ack_commands: acked,
                    events: vec![],
                    inventory: None,
                    wait_ms: 10_000,
                    rpc_replies: vec![],
                    config_report: None,
                    capabilities: None,
                    provider_health: None,
                })
                .unwrap();
                let (status, bytes) = s.post("/worker/v1/exchange", body).await;
                if status != 200 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                let r: ExchangeResponse = serde_json::from_slice(&bytes).unwrap();
                for c in &r.commands {
                    acked = acked.max(c.cmd_seq);
                    if matches!(c.body, Command::Offer(_)) {
                        offers_got.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            }
        }));
    }

    let links = shared.lock().workers.clone();
    let t0 = Instant::now();
    while sims.iter().any(|s| links.healthy_at(s.worker).is_none()) {
        assert!(t0.elapsed() < Duration::from_secs(20));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Let every worker park inside its 10 s held exchange.
    tokio::time::sleep(Duration::from_millis(400)).await;

    // Submit 24 auto runs at seeded intervals across the workers' holds (~9 s spread).
    let mut rng = 0xB1_0000_0024u64;
    let mut runs = Vec::with_capacity(24);
    for _ in 0..24 {
        runs.push(submit_auto_git(&shared));
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        let delay_ms = 150 + ((rng >> 33) % 500);
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    }

    // Wait for all 24 offers to be delivered and acked, then one full withdrawal window + pass.
    let wait_deliv = Instant::now();
    while offers_got.load(std::sync::atomic::Ordering::SeqCst) < 24 {
        assert!(wait_deliv.elapsed() < Duration::from_secs(10), "only {} of 24 offers delivered", offers_got.load(std::sync::atomic::Ordering::SeqCst));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_secs(12)).await;

    {
        let core = shared.lock();
        let c = core.store.conn();
        let facts = crate::control::dispatch::facts(&core);
        for s in &sims {
            assert!(!facts.links.get(&s.worker).is_some_and(|l| l.offer_silent), "healthy worker {} wrongly marked offer_silent", s.worker.short());
        }
        let mut withdrawn = 0usize;
        for &r in &runs {
            for a in cs::attempts(c, r).unwrap() {
                if a.end_reason == Some(ReasonCode::Withdrawn) {
                    withdrawn += 1;
                }
            }
        }
        assert_eq!(withdrawn, 0, "no Offer is withdrawn from healthy long-polling workers");
    }

    for t in tasks {
        t.abort();
    }
    server.abort();
    dispatcher.abort();
}
