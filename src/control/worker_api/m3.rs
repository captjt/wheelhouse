//! M3-E on the control plane's side of the link (docs/fleet-v2.md §18.14,
//! §20.1, §23.2): `Links` on the hub's clock, `LinkSource`, the worker's
//! observation written on its transitions, and the register limit's wait.

use super::tests::{Caller, exchange_body, fixture, hub, laptop_key, register_http, send};
use super::*;
use crate::clock::FakeClock;
use crate::control::views::{self, LinkSource};

/// A hub whose links read `clock` (as `Core.clock` would be).
fn hub_on(clock: Arc<FakeClock>) -> Shared {
    let shared = hub();
    {
        let mut core = shared.lock();
        core.workers = Links::with_clock(clock.clone());
        core.clock = clock;
    }
    shared
}

fn worker_obs(shared: &Shared, w: WorkerId) -> (String, i64) {
    shared.lock().store.conn().query_row("SELECT obs_quality, revision FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
}

fn changes(shared: &Shared, subject: &str) -> i64 {
    shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_changes WHERE subject = ?1", [subject], |r| r.get(0)).unwrap()
}

/// §18.14: a link's last exchange is on the hub's clock, so a fake one
/// moved 31 s makes the worker unreachable with no wait; the sweep writes
/// the worker's `obs_quality` on that transition only (one change row),
/// and its next exchange makes it current again (§18.12).
#[tokio::test]
async fn links_read_the_hubs_clock_and_write_the_workers_observation_on_its_transitions() {
    let clock = Arc::new(FakeClock::at("2026-12-13T10:00:00.000Z"));
    let shared = hub_on(clock.clone());
    let c = Caller::new(&shared, "mbp", laptop_key());
    let subject = cs::worker_principal(c.worker);
    assert_eq!(worker_obs(&shared, c.worker).0, "unknown", "nothing heard yet");
    let w = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    let (q, rev) = worker_obs(&shared, c.worker);
    assert_eq!(q, "current", "current from its Register");
    let links = shared.lock().workers.clone();
    assert_eq!(links.since(c.worker), Duration::ZERO, "the fake clock hasn't moved");
    clock.advance(29_000);
    assert!(sweep(&shared).unwrap().is_empty(), "29 s: still reachable");
    clock.advance(2_000);
    assert_eq!(links.since(c.worker), Duration::from_secs(31));
    let before = changes(&shared, &subject);
    assert_eq!(sweep(&shared).unwrap(), [c.worker], "31 s on the hub's clock, no real wait");
    let (q, rev2) = worker_obs(&shared, c.worker);
    assert_eq!((q.as_str(), rev2), ("unreachable", rev + 1));
    assert_eq!(changes(&shared, &subject), before + 1, "one change row for the transition");
    sweep(&shared).unwrap();
    assert_eq!(worker_obs(&shared, c.worker).1, rev2, "a second sweep writes nothing");
    let view = views::worker_view(shared.lock().store.conn(), c.worker, &links, &clock.wall()).unwrap().unwrap();
    assert!(matches!(view.observation, crate::execution::state::Observation::Unreachable { .. }), "{:?}", view.observation);
    let (status, _, _) = send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![], 0))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(worker_obs(&shared, c.worker), ("current".into(), rev2 + 1), "current again on its next exchange");
    assert_eq!(links.since(c.worker), Duration::ZERO);
}

/// `LinkSource` on `Links` (§23.2, r2-N6): nothing before a worker's first
/// Register this boot; then its connection, minor, features, inventory
/// revision and Register time, its capacity, and each runtime of its
/// capabilities with its inventory's coverage. `worker_view` shows them.
/// A revoke forgets its link.
#[tokio::test]
async fn the_link_source_answers_from_the_register_and_its_exchanges() {
    let clock = Arc::new(FakeClock::at("2026-12-13T10:00:00.000Z"));
    let shared = hub_on(clock.clone());
    let c = Caller::new(&shared, "mbp", laptop_key());
    let links = shared.lock().workers.clone();
    assert!(links.link(c.worker).is_none() && links.capacity(c.worker).is_none() && links.runtimes(c.worker).is_none(), "nothing before a Register");
    let w = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    clock.advance(4_000);
    let l = links.link(c.worker).expect("a link once registered");
    assert_eq!((l.connection, l.minor, l.session_age_ms, l.inventory_rev, l.commands_pending, l.events_held, l.streams_stopped), (1, w.header.minor, 4_000, 1, 0, 0, 0));
    assert_eq!(l.features, w.features);
    assert!(l.last_register_at.as_deref().and_then(crate::time::parse).is_some());
    let cap = links.capacity(c.worker).expect("its inventory's capacity");
    assert_eq!((cap.slots_total, cap.disk_free_mb), (4, 100_000));
    let rts = links.runtimes(c.worker).expect("its runtimes");
    assert_eq!(rts.len(), 1);
    assert_eq!(rts[0].cap.instance, "host-mbp");
    assert!(matches!(rts[0].coverage, Coverage::Complete));
    // The minor is written on the worker's row too (§18.12).
    let minor: i64 = shared.lock().store.conn().query_row("SELECT minor FROM exec_workers WHERE worker_id = ?1", [c.worker.hex()], |r| r.get(0)).unwrap();
    assert_eq!(minor, i64::from(w.header.minor));
    // A command queued counts at the next exchange.
    super::tests::pinned(&shared, c.worker);
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![], 0))).await;
    assert_eq!(status, StatusCode::OK);
    let reply: ExchangeResponse = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(links.link(c.worker).unwrap().commands_pending as usize, reply.commands.len());
    assert!(!reply.commands.is_empty());
    // A partial inventory's coverage is what the runtime shows next.
    let mut inv = super::tests::inventory(2, Some(1), "host-mbp");
    inv.runtimes[0].coverage = Coverage::Partial { missing: vec!["s1".into()] };
    let body = serde_json::to_vec(&ExchangeRequest { header: w.header.clone(), ack_commands: 0, events: vec![], inventory: Some(inv), wait_ms: 0 }).unwrap();
    send(&shared, c.request("POST", "/worker/v1/exchange", &body)).await;
    assert!(matches!(links.runtimes(c.worker).unwrap()[0].coverage, Coverage::Partial { .. }));
    assert_eq!(links.link(c.worker).unwrap().inventory_rev, 2);
    let view = views::worker_view(shared.lock().store.conn(), c.worker, &links, &clock.wall()).unwrap().unwrap();
    assert_eq!(view.link.as_ref().map(|l| l.connection), Some(1));
    assert!(view.capacity.is_some());
    assert!(matches!(view.runtimes[0].coverage, Coverage::Partial { .. }));
    assert!(matches!(view.observation, crate::execution::state::Observation::Current { .. }), "{:?}", view.observation);
    // Revoked: its link is forgotten.
    let cmd: crate::control::enroll::WorkerCommand =
        serde_json::from_value(json!({ "command_id": cs::new_id(), "action": "revoke", "expected_enrollment": 1, "reason": "lost" })).unwrap();
    crate::control::enroll::command(&shared, &c.worker.hex(), &cmd).unwrap();
    assert!(links.link(c.worker).is_none());
}

/// §20.1 against `m3/admission.json`'s register case: 5 refused in the
/// last second and 300 ms of jitter wait 2,050 ms (`retry-after: 3`). The
/// window is a second on the hub's clock: past it, the wait starts again.
#[tokio::test]
async fn a_refused_registers_wait_counts_the_refusals_in_the_last_second() {
    let case = fixture("m3/admission.json")["cases"].as_array().unwrap().iter().find(|c| c["name"] == "register").unwrap().clone();
    let refused = case["given"]["refused_last_second"].as_u64().unwrap();
    let jitter = case["given"]["jitter_ms"].as_u64().unwrap();
    let want = case["response"]["body"]["error"]["retry_after_ms"].as_u64().unwrap();
    assert_eq!(register_wait(refused, jitter), want);
    assert_eq!(want.div_ceil(1000).to_string(), case["response"]["headers"]["retry-after"].as_str().unwrap());
    assert_eq!(register_wait(40, 0), 2_000, "at most 6 count");
    let clock = Arc::new(FakeClock::at("2026-12-13T10:00:00.000Z"));
    let links = Links::with_clock(clock.clone());
    assert_eq!((0..5).map(|_| links.refuse_register()).collect::<Vec<_>>(), [0, 1, 2, 3, 4]);
    assert_eq!(links.refuse_register(), refused, "the sixth sees the five before it");
    clock.advance(999);
    assert_eq!(links.refuse_register(), 6);
    clock.advance(1);
    assert_eq!(links.refuse_register(), 1, "the first six are a second old: only the one at 999 ms counts");
    clock.advance(1_000);
    assert_eq!(links.refuse_register(), 0);
    // The message the fixture shows.
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let links = shared.lock().workers.clone();
    let _held: Vec<_> = (0..MAX_REGISTERS).map(|_| links.0.registers.clone().try_acquire_owned().unwrap()).collect();
    let body = serde_json::to_vec(&c.register_body(BootId(cs::new_id()), "host-mbp")).unwrap();
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &body)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let e: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(e["error"]["message"], case["response"]["body"]["error"]["message"]);
}
