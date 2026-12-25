//! The worker transport on the control plane: signed requests taken once and only in their window,
//! sessions, negotiation, the signed replies, a duplicate Rex, the
//! register limit, events past a hole, lanes and limits, inventory
//! deltas, freshness and blobs. T07 and T08 on the control plane's side.

use super::*;
use crate::control::enroll::{InviteRequest, invite};
use crate::execution::ids::{EventId, RunId};
use crate::execution::wire::{CapacityNow, Cursors, EventBody, Need, RuntimeInventory};
use crate::record::keys::Key;
use axum::body::Body;
use serde_json::Value;
use std::time::Instant;
use tower::ServiceExt;

/// The laptop's key in the fixtures: bytes 32 to 63.
pub(crate) fn laptop_key() -> Key {
    Key::from_seed("worker", &(32u8..64).collect::<Vec<_>>()).unwrap()
}

pub(crate) fn hub() -> Shared {
    Shared::new(crate::hub::test_core())
}

/// A host worker enrolled with `key` as `label`: its ID, enrollment and the
/// control plane's ID.
pub(crate) fn enrolled(shared: &Shared, label: &str, key: &Key) -> (WorkerId, EnrollmentGen, ControlId) {
    let req: InviteRequest = serde_json::from_value(json!({ "label": label, "grant": { "roles": ["agent"], "max_slots": 4 } })).unwrap();
    let code = invite(shared, req).unwrap().code;
    let e = enroll::enroll(shared, &Enroll { v: 1, code, kind: enroll::EnrollKind::Host, key: key.keyid(), label: label.into(), capabilities: None, prior: None }).unwrap();
    (e.worker, e.enrollment, e.control)
}

/// A worker's signed request, through the hub's own router; `skew_ms` moves
/// its clock.
pub(crate) struct Caller {
    pub key: Key,
    pub worker: WorkerId,
    pub enrollment: EnrollmentGen,
    pub control: ControlId,
    pub skew_ms: i64,
}

impl Caller {
    pub(crate) fn new(shared: &Shared, label: &str, key: Key) -> Caller {
        let (worker, enrollment, control) = enrolled(shared, label, &key);
        Caller { key, worker, enrollment, control, skew_ms: 0 }
    }

    pub(crate) fn request(&self, method: &str, path: &str, body: &[u8]) -> axum::http::Request<Body> {
        let now = crate::fleet::link::now_ms() + self.skew_ms;
        let mut r = axum::http::Request::builder().method(method).uri(path).header("host", "127.0.0.1:7500").header("content-type", "application/json");
        for (k, v) in sign_request(&self.key, self.control, self.worker, self.enrollment, method, path, body, now) {
            r = r.header(k, v);
        }
        r.body(Body::from(body.to_vec())).unwrap()
    }

    pub(crate) fn principal(&self) -> Principal {
        Principal::Worker { worker: self.worker, enrollment: self.enrollment }
    }

    pub(crate) fn register_body(&self, boot: BootId, instance: &str) -> Register {
        let mut caps: crate::execution::worker::Capabilities = serde_json::from_value(fixture("wire/register-welcome.json")["register"]["capabilities"].clone()).unwrap();
        caps.runtimes[0].instance = instance.into();
        Register {
            v: 1,
            minor_min: 0,
            minor_max: 0,
            control: self.control,
            principal: self.principal(),
            boot,
            capabilities: Some(caps),
            pools: vec![],
            inventory: inventory(1, None, instance),
            cursors: Cursors { commands_acked: 0, written: vec![] },
            config_report: None,
        }
    }
}

pub(crate) fn inventory(revision: u64, base: Option<u64>, instance: &str) -> Inventory {
    Inventory {
        revision,
        base,
        runtimes: vec![RuntimeInventory {
            instance: instance.into(),
            boot: "rex-boot-1".into(),
            coverage: Coverage::Complete,
            panes: vec![],
            unmanaged: 0,
            unmanaged_panes: vec![],
        }],
        reservations: vec![],
        launches: vec![],
        capacity: CapacityNow { slots_free: 4, slots_total: 4, unmanaged_agents: 0, disk_free_mb: 100_000, draining: false },
        subagents: vec![],
    }
}

pub(crate) async fn send(shared: &Shared, req: axum::http::Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let res = crate::server::router(shared.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = axum::body::to_bytes(res.into_body(), 8 << 20).await.unwrap().to_vec();
    (status, headers, body)
}

/// A contract fixture, by its path under `tests/fixtures/execution/v1/`.
pub(crate) fn fixture(name: &str) -> Value {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1").join(name);
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

fn error_of(body: &[u8]) -> Value {
    serde_json::from_slice::<Value>(body).unwrap()["error"].clone()
}

/// Register over HTTP: the Welcome.
pub(crate) async fn register_http(shared: &Shared, c: &Caller, boot: BootId, instance: &str) -> Welcome {
    let body = serde_json::to_vec(&c.register_body(boot, instance)).unwrap();
    let (status, _, bytes) = send(shared, c.request("POST", "/worker/v1/register", &body)).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).unwrap()
}

pub(crate) fn exchange_body(header: &Header, ack: u64, events: Vec<WireEvent>, wait_ms: u32) -> Vec<u8> {
    serde_json::to_vec(&ExchangeRequest {
        header: header.clone(),
        ack_commands: ack,
        events,
        inventory: None,
        wait_ms,
        rpc_replies: vec![],
        config_report: None,
        capabilities: None,
    })
    .unwrap()
}

/// An event on the worker's principal stream: admitted beside the table.
pub(crate) fn principal_event(seq: u64) -> WireEvent {
    let bytes = serde_json::to_string(&EventBody::Drained { active: vec![] }).unwrap();
    WireEvent { stream: Stream::Principal, seq, event: EventId(cs::new_id()), lane: Lane::Control, digest: Digest::of(bytes.as_bytes()), bytes }
}

fn acked(r: &ExchangeResponse) -> u64 {
    r.acks.iter().find(|a| a.stream == Stream::Principal).map_or(0, |a| a.seq)
}

/// T07's replay: a request is taken once, by the worker's own
/// key at its enrollment, within 5 minutes of this clock. Anything else
/// is 401: unsigned, another key, another enrollment, the same request
/// again, a clock 7 minutes off (said in words), a revoked worker.
#[tokio::test]
async fn a_request_is_signed_taken_once_and_within_its_window() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let body = serde_json::to_vec(&c.register_body(BootId(cs::new_id()), "host-mbp")).unwrap();
    let req = c.request("POST", "/worker/v1/register", &body);
    let (h, b) = (req.headers().clone(), body.clone());
    let again = || {
        let mut r = axum::http::Request::builder().method("POST").uri("/worker/v1/register");
        for (k, v) in h.iter() {
            r = r.header(k, v);
        }
        r.body(Body::from(b.clone())).unwrap()
    };
    assert_eq!(send(&shared, req).await.0, StatusCode::OK);
    let (status, _, bytes) = send(&shared, again()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(error_of(&bytes)["message"].as_str().unwrap().contains("sent before"), "replayed");
    // Unsigned.
    let unsigned = axum::http::Request::builder().method("POST").uri("/worker/v1/register").header("host", "127.0.0.1:7500").body(Body::from(body.clone())).unwrap();
    assert_eq!(send(&shared, unsigned).await.0, StatusCode::UNAUTHORIZED);
    // Another key, another enrollment.
    let stranger = Caller { key: Key::from_seed("worker", &[9u8; 32]).unwrap(), ..Caller { key: laptop_key(), ..c_clone(&c) } };
    assert_eq!(send(&shared, stranger.request("POST", "/worker/v1/register", &body)).await.0, StatusCode::UNAUTHORIZED);
    let later = Caller { enrollment: 2, ..c_clone(&c) };
    assert_eq!(send(&shared, later.request("POST", "/worker/v1/register", &body)).await.0, StatusCode::UNAUTHORIZED);
    // A clock 7 minutes off: refused, and said.
    let off = Caller { skew_ms: 7 * 60_000, ..c_clone(&c) };
    let (status, _, bytes) = send(&shared, off.request("POST", "/worker/v1/register", &body)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let e = error_of(&bytes);
    assert!(e["message"].as_str().unwrap().contains("7 min ahead"), "{e}");
    assert!(e["retry_after_ms"].is_number(), "a clock is set, then it connects again: it waits, it isn't revoked");
    // A clock 4 minutes off is within the window.
    let near = Caller { skew_ms: -4 * 60_000, ..c_clone(&c) };
    assert_eq!(send(&shared, near.request("POST", "/worker/v1/register", &body)).await.0, StatusCode::OK);
    // Revoked.
    shared.lock().store.conn().execute("UPDATE exec_workers SET state = 'revoked' WHERE worker_id = ?1", [c.worker.hex()]).unwrap();
    assert_eq!(send(&shared, c.request("POST", "/worker/v1/register", &body)).await.0, StatusCode::UNAUTHORIZED);
}

fn c_clone(c: &Caller) -> Caller {
    Caller { key: c.key.clone(), worker: c.worker, enrollment: c.enrollment, control: c.control, skew_ms: c.skew_ms }
}

/// The minor is the overlap's top; no overlap, or another major,
/// is 400 `unsupported_version`. Minor-0 peers negotiate minor 0 and keep
/// working; minor-1 peers negotiate minor 1 and intersect minor-1 features.
#[tokio::test]
async fn negotiation_takes_the_overlap_and_an_incompatible_version_is_400() {
    assert_eq!(negotiate(1, (0, 3)), Some(1));
    assert_eq!(negotiate(1, (0, 1)), Some(1));
    assert_eq!(negotiate(1, (1, 2)), Some(1));
    assert_eq!(negotiate(1, (0, 0)), Some(0));
    assert_eq!(negotiate(1, (2, 3)), None);
    assert_eq!(negotiate(2, (0, 0)), None);
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let mut r = c.register_body(BootId(cs::new_id()), "host-mbp");
    r.minor_min = 2;
    r.minor_max = 3;
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &serde_json::to_vec(&r).unwrap())).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_of(&bytes)["code"], "unsupported_version");
    // Minor-0 peer: features intersect only minor-0 features even if it sends a minor-1 one.
    let mut r = c.register_body(BootId(cs::new_id()), "host-mbp");
    r.minor_min = 0;
    r.minor_max = 0;
    let mut caps: crate::execution::worker::Capabilities = serde_json::from_value(fixture("wire/register-welcome.json")["register"]["capabilities"].clone()).unwrap();
    caps.features.insert("from.the.future".into());
    caps.features.insert("inputs.v1".into());
    r.capabilities = Some(caps.clone());
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &serde_json::to_vec(&r).unwrap())).await;
    assert_eq!(status, StatusCode::OK);
    let w: Welcome = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(w.header.minor, 0);
    assert_eq!(w.features.into_iter().collect::<Vec<_>>(), ["activation.exec_gate"]);

    // Minor-1 peer: negotiates minor 1 and intersects minor-1 features.
    r.minor_min = 0;
    r.minor_max = 1;
    caps.features.insert("results.v1".into());
    r.capabilities = Some(caps);
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &serde_json::to_vec(&r).unwrap())).await;
    assert_eq!(status, StatusCode::OK);
    let w: Welcome = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(w.header.minor, 1);
    assert_eq!(w.features.into_iter().collect::<Vec<_>>(), ["activation.exec_gate", "inputs.v1", "results.v1"]);
}

/// A minor-0 worker is never sent a minor-1 command during
/// exchange, while minor-0 commands still travel; once it registers at minor 1,
/// the minor-1 command travels. `outbox_push` gates commands by negotiated feature
/// (refusing unsupported ones with `OutboxError::UnsupportedFeature`), Register
/// rewrites pending unsupported commands in place as minor-0 no-op
/// `ReleaseOffer` rows so `ack_commands` never stalls on a hole, `exchange`
/// never filters, and a minor-0 worker is ineligible for roles requiring minor-1
/// features (`missing_feature`).
#[tokio::test]
async fn minor_0_worker_gets_no_minor_1_commands_and_is_ineligible_for_minor_1_roles() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let boot = BootId(cs::new_id());
    let principal = cs::worker_principal(c.worker);

    // 1. Register at minor 0.
    let mut r = c.register_body(boot, "host-mbp");
    r.minor_min = 0;
    r.minor_max = 0;
    let mut caps: crate::execution::worker::Capabilities = serde_json::from_value(fixture("wire/register-welcome.json")["register"]["capabilities"].clone()).unwrap();
    r.capabilities = Some(caps.clone());
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &serde_json::to_vec(&r).unwrap())).await;
    assert_eq!(status, StatusCode::OK);
    let w0: Welcome = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(w0.header.minor, 0);

    // outbox_push refuses ReleaseLineage for a worker without `lineages.v1`.
    let at = crate::time::now_ms();
    {
        let core = shared.lock();
        let conn = core.store.conn();
        let err = cs::outbox_push(conn, &principal, Lane::Control, None, None, Command::ReleaseLineage(wire::ReleaseLineage { lineage: "build:D-40".into(), generation: 1 }), &at)
            .unwrap_err();
        assert!(matches!(err, cs::OutboxError::UnsupportedFeature { feature: "lineages.v1", .. }), "expected UnsupportedFeature, got {err:?}");
        // Minor-0 Inspect queues cleanly as seq 1.
        let c1 = cs::outbox_push(conn, &principal, Lane::Control, None, None, Command::Inspect(wire::Inspect { attempt: None }), &at).unwrap();
        assert_eq!(c1.cmd_seq, 1);
    }

    // Exchange on minor 0: Inspect (seq 1) arrives and is acked on the next exchange.
    let ex0 =
        ExchangeRequest { header: w0.header.clone(), ack_commands: 0, events: vec![], inventory: None, wait_ms: 0, rpc_replies: vec![], config_report: None, capabilities: None };
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/exchange", &serde_json::to_vec(&ex0).unwrap())).await;
    assert_eq!(status, StatusCode::OK);
    let resp0: ExchangeResponse = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(resp0.commands.len(), 1);
    assert!(matches!(resp0.commands[0].body, Command::Inspect(_)));

    // Scheduler eligibility check: a role needing `inputs.v1` rejects the minor-0 worker with `missing_feature`.
    let spec: crate::execution::spec::RunSpec = serde_json::from_value(serde_json::json!({
        "v": 1,
        "target": {"kind": "docket", "docket": "D-42"},
        "role": {"kind": "reviewer", "instance": "review:acme/api#61/r1/claude"},
        "agent": {"app": "claude-code"},
        "workspace": {"kind": "git", "repo": "acme/api", "head": "1111111111111111111111111111111111111111", "mode": "isolated"},
        "placement": {"mode": "auto"},
        "resources": {"slots": 1},
        "priority": "normal"
    }))
    .unwrap();
    let cand0 = crate::scheduler::Candidate {
        worker: c.worker,
        label: "mbp".into(),
        kind: crate::execution::worker::WorkerKind::Host,
        state: crate::execution::worker::WorkerState::Active,
        enrollment: 1,
        revision: 1,
        reachable: true,
        slots: 4,
        charged: 0,
        unmanaged: 0,
        preparing: 0,
        disk_free_mb: Some(10_000),
        repos: ["acme/api".to_string()].into(),
        minor: 0,
        features: ["activation.exec_gate".to_string()].into(),
        grant: crate::execution::worker::Grant {
            revision: 1,
            roles: [crate::execution::spec::RoleKind::Reviewer].into(),
            projects: ["*".to_string()].into(),
            pools: Default::default(),
            labels: Default::default(),
            max_slots: 4,
            trust: crate::execution::worker::TrustClass::Owner,
        },
        caps: Some(caps.clone()),
    };
    let demand = crate::scheduler::Demand {
        run: RunId(cs::new_id()),
        revision: 1,
        docket: "D-42".into(),
        spec,
        project: crate::scheduler::ProjectKey("repo:acme/api".into()),
        queue_seq: 1,
        waited_ms: 0,
        origin: None,
        lineage_home: None,
        lineage_exclude: None,
        lineage_parked: None,
        lineage_moving: false,
        needs: ["inputs.v1".to_string(), "results.v1".to_string()].into(),
        declined: Vec::new(),
        writer_key: None,
    };
    let snap = crate::scheduler::Snapshot { workers: vec![cand0], ..Default::default() };
    let planned = crate::scheduler::plan(&snap, std::slice::from_ref(&demand), &crate::scheduler::Fair::default());
    assert!(planned.offers.is_empty(), "minor-0 worker must not be offered a minor-1 role");
    assert_eq!(planned.waits.len(), 1);
    assert_eq!(planned.waits[0].code, ReasonCode::MissingFeature);

    // 2. Register at minor 1 with `inputs.v1` only (NO `lineages.v1`):
    // `ReleaseLineage` is still refused because gating is by feature, not minor.
    r.minor_min = 0;
    r.minor_max = 1;
    r.cursors.commands_acked = 1;
    caps.features.insert("inputs.v1".into());
    r.capabilities = Some(caps.clone());
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &serde_json::to_vec(&r).unwrap())).await;
    assert_eq!(status, StatusCode::OK);
    let w1_partial: Welcome = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(w1_partial.header.minor, 1);
    assert!(!w1_partial.features.contains("lineages.v1"));
    {
        let core = shared.lock();
        let err = cs::outbox_push(
            core.store.conn(),
            &principal,
            Lane::Control,
            None,
            None,
            Command::ReleaseLineage(wire::ReleaseLineage { lineage: "build:D-40".into(), generation: 1 }),
            &at,
        )
        .unwrap_err();
        assert!(matches!(err, cs::OutboxError::UnsupportedFeature { feature: "lineages.v1", .. }));
    }

    // 3. Register at minor 1 with all minor-1 features: ReleaseLineage (seq 2) and Inspect (seq 3) queue.
    for f in wire::MINOR_1_FEATURES {
        caps.features.insert(f.into());
    }
    r.capabilities = Some(caps.clone());
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &serde_json::to_vec(&r).unwrap())).await;
    assert_eq!(status, StatusCode::OK);
    let w1: Welcome = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(w1.header.minor, 1);
    let rel_cmd = {
        let core = shared.lock();
        let conn = core.store.conn();
        let rel = cs::outbox_push(conn, &principal, Lane::Control, None, None, Command::ReleaseLineage(wire::ReleaseLineage { lineage: "build:D-40".into(), generation: 1 }), &at)
            .unwrap();
        let ins = cs::outbox_push(conn, &principal, Lane::Control, None, None, Command::Inspect(wire::Inspect { attempt: None }), &at).unwrap();
        assert_eq!((rel.cmd_seq, ins.cmd_seq), (2, 3));
        rel
    };

    // 4. Before acking seq 2 or 3, the worker rolls back to minor 0 and re-registers.
    // Register rewrites seq 2 in place as minor-0 ReleaseOffer (same cmd_seq and command_id, still pending),
    // marks it superseded = "feature" with original body queryable, and exchange sends BOTH seq 2 and seq 3.
    r.minor_max = 0;
    caps.features = ["activation.exec_gate".to_string()].into();
    r.capabilities = Some(caps.clone());
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &serde_json::to_vec(&r).unwrap())).await;
    assert_eq!(status, StatusCode::OK);
    let w_back: Welcome = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(w_back.header.minor, 0);

    // Producer helper sees the superseded ReleaseLineage.
    {
        let core = shared.lock();
        let sup = cs::outbox_superseded(core.store.conn(), &principal, cs::SUPERSEDED_FEATURE).unwrap();
        assert_eq!(sup.len(), 1);
        assert_eq!((sup[0].cmd_seq, sup[0].command), (2, rel_cmd.command));
        assert!(matches!(sup[0].original.body, Command::ReleaseLineage(ref x) if x.lineage == "build:D-40" && x.generation == 1));
    }

    // Exchange on minor 0 delivers both seq 2 (ReleaseOffer no-op) and seq 3 (Inspect) with no hole.
    let ex_back = ExchangeRequest {
        header: w_back.header.clone(),
        ack_commands: 1,
        events: vec![],
        inventory: None,
        wait_ms: 0,
        rpc_replies: vec![],
        config_report: None,
        capabilities: None,
    };
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/exchange", &serde_json::to_vec(&ex_back).unwrap())).await;
    assert_eq!(status, StatusCode::OK);
    let resp_back: ExchangeResponse = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(resp_back.commands.len(), 2);
    assert_eq!((resp_back.commands[0].cmd_seq, resp_back.commands[0].command), (2, rel_cmd.command));
    assert!(matches!(resp_back.commands[0].body, Command::ReleaseOffer(_)));
    assert_eq!(resp_back.commands[1].cmd_seq, 3);
    assert!(matches!(resp_back.commands[1].body, Command::Inspect(_)));

    // P4 proof: a worker journal applying seq 1, 2 (rewritten ReleaseOffer), 3 advances ack_commands to 3 (no hole!).
    let jdir = crate::worker::journal::temp_dir("v19-p4");
    let (mut j, _) = crate::worker::journal::Journal::open(&jdir.0).unwrap();
    j.tx(|t| {
        t.put_command(w_back.header.control, &resp0.commands[0], "accepted")?;
        t.put_command(w_back.header.control, &resp_back.commands[0], "accepted")?;
        t.put_command(w_back.header.control, &resp_back.commands[1], "accepted")
    })
    .unwrap();
    assert_eq!(j.commands_acked(w_back.header.control).unwrap(), 3, "worker acks past rewritten row and later commands");

    // Exchange with ack_commands = 3 clears exec_outbox pending rows.
    let ex_ack = ExchangeRequest {
        header: w_back.header.clone(),
        ack_commands: 3,
        events: vec![],
        inventory: None,
        wait_ms: 0,
        rpc_replies: vec![],
        config_report: None,
        capabilities: None,
    };
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/exchange", &serde_json::to_vec(&ex_ack).unwrap())).await;
    assert_eq!(status, StatusCode::OK);
    let resp_ack: ExchangeResponse = serde_json::from_slice(&bytes).unwrap();
    assert!(resp_ack.commands.is_empty());
    {
        let core = shared.lock();
        assert!(cs::outbox_pending(core.store.conn(), &principal).unwrap().is_empty());
        assert!(cs::clear_superseded_outbox(core.store.conn(), &principal, 2).unwrap());
        assert!(cs::outbox_superseded(core.store.conn(), &principal, cs::SUPERSEDED_FEATURE).unwrap().is_empty());
    }
}

/// Welcome is signed over its lines and every exchange reply
/// over its exact bytes, by the `exec-control` key; a changed byte fails.
#[tokio::test]
async fn welcome_and_every_exchange_reply_are_signed() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let key = enroll::control_key(&mut shared.lock()).unwrap().keyid();
    let w = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    assert!(enroll::verify_lines(&key, &w.signed_lines(), w.signature.as_deref().unwrap()));
    let mut forged = w.clone();
    forged.header.connection += 1;
    assert!(!enroll::verify_lines(&key, &forged.signed_lines(), w.signature.as_deref().unwrap()));
    let (status, h, bytes) = send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![], 0))).await;
    assert_eq!(status, StatusCode::OK);
    let sig = h.get("x-wh-control-sig").unwrap().to_str().unwrap();
    assert!(enroll::verify_lines(&key, &wire::exchange_reply_lines(c.control, w.header.session, &bytes), sig));
    let mut tampered = bytes.clone();
    tampered.push(b' ');
    assert!(!enroll::verify_lines(&key, &wire::exchange_reply_lines(c.control, w.header.session, &tampered), sig));
}

/// T07's replay of an old session: a new Register makes a new session and
/// connection; the older session's exchanges are 401, and the one it had
/// waiting is answered at once. A newer exchange of one session
/// answers the one waiting, empty but for acks.
#[tokio::test]
async fn an_older_sessions_exchanges_are_401_and_a_newer_exchange_answers_the_waiting_one() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let w1 = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    // A waiting exchange in the first session.
    let waiting = tokio::spawn({
        let (shared, req) = (shared.clone(), c.request("POST", "/worker/v1/exchange", &exchange_body(&w1.header, 0, vec![], 10_000)));
        async move { send(&shared, req).await.0 }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let t = Instant::now();
    let w2 = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    assert_eq!(waiting.await.unwrap(), StatusCode::UNAUTHORIZED, "its session is over: 401, with no command");
    assert!(t.elapsed() < Duration::from_secs(2), "answered at once, not after its wait: {:?}", t.elapsed());
    assert_eq!((w2.header.connection, w1.header.connection), (2, 1));
    assert_ne!(w2.header.session, w1.header.session);
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w1.header, 0, vec![], 0))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{}", String::from_utf8_lossy(&bytes));
    // Within the new session: a newer exchange answers the waiting one.
    let first = tokio::spawn({
        let (shared, req) = (shared.clone(), c.request("POST", "/worker/v1/exchange", &exchange_body(&w2.header, 0, vec![], 10_000)));
        async move {
            let t = Instant::now();
            let r = send(&shared, req).await;
            (r.0, t.elapsed(), r.2)
        }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (status, _, _) = send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w2.header, 0, vec![principal_event(1)], 0))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, took, bytes) = first.await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert!(took < Duration::from_secs(2), "superseded at once: {took:?}");
    let r: ExchangeResponse = serde_json::from_slice(&bytes).unwrap();
    assert!(r.commands.is_empty(), "empty but for acks");
}

/// T07's duplicate runtime: a Rex two live workers say they drive
/// quarantines both (no offers: a pin waits); an owner's revoke of one
/// makes the other active again, and its Rex its own.
#[tokio::test]
async fn a_rex_two_workers_drive_quarantines_both_until_one_is_revoked() {
    let shared = hub();
    let a = Caller::new(&shared, "mbp", laptop_key());
    let b = Caller::new(&shared, "clone", Key::from_seed("worker", &[5u8; 32]).unwrap());
    register_http(&shared, &a, BootId(cs::new_id()), "host-mbp").await;
    let state = |w: WorkerId| -> String { shared.lock().store.conn().query_row("SELECT state FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| r.get(0)).unwrap() };
    assert_eq!(state(a.worker), "active");
    register_http(&shared, &b, BootId(cs::new_id()), "host-mbp").await;
    assert_eq!((state(a.worker), state(b.worker)), ("quarantined".into(), "quarantined".into()));
    let snap = crate::control::dispatch::snapshot(shared.lock().store.conn()).unwrap();
    assert!(snap.workers.iter().filter(|c| [a.worker, b.worker].contains(&c.worker)).all(|c| c.state == crate::execution::worker::WorkerState::Quarantined));
    // Quarantined workers still report (their attempts are Inspected), and still exchange.
    let w = register_http(&shared, &a, BootId(cs::new_id()), "host-mbp").await;
    assert_eq!(send(&shared, a.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![], 0))).await.0, StatusCode::OK);
    // Revoke the clone: mbp is active again.
    let cmd: crate::control::enroll::WorkerCommand =
        serde_json::from_value(json!({ "command_id": cs::new_id(), "action": "revoke", "expected_enrollment": 1, "reason": "a cloned disk" })).unwrap();
    crate::control::enroll::command(&shared, &b.worker.hex(), &cmd).unwrap();
    assert_eq!((state(a.worker), state(b.worker)), ("active".into(), "revoked".into()));
    let holder: String = shared.lock().store.conn().query_row("SELECT worker_id FROM exec_runtimes WHERE instance = 'host-mbp'", [], |r| r.get(0)).unwrap();
    assert_eq!(holder, a.worker.hex());
    let audit: Vec<String> = {
        let core = shared.lock();
        let mut st = core.store.conn().prepare("SELECT action FROM exec_audit ORDER BY at").unwrap();
        st.query_map([], |r| r.get(0)).unwrap().map(|x| x.unwrap()).collect()
    };
    assert!(audit.iter().filter(|a| *a == "quarantine").count() >= 2 && audit.contains(&"revoke".to_string()) && audit.contains(&"resolve".to_string()), "{audit:?}");
}

/// At most 8 registers at once; the ninth gets 429 with
/// `retry_after_ms` = 500 + 250 × min(6, refused in the last second) + 0 to
/// 500 ms of jitter, and `retry-after` in whole seconds.
#[tokio::test]
async fn the_ninth_register_at_once_gets_429_with_jitter() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let links = shared.lock().workers.clone();
    let held: Vec<_> = (0..MAX_REGISTERS).map(|_| links.0.registers.clone().try_acquire_owned().unwrap()).collect();
    let mut jitters = BTreeSet::new();
    for k in 0..8u64 {
        let body = serde_json::to_vec(&c.register_body(BootId(cs::new_id()), "host-mbp")).unwrap();
        let (status, headers, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &body)).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        let e = error_of(&bytes);
        assert_eq!(e["code"], "admission_pressure");
        let ms = e["retry_after_ms"].as_u64().unwrap();
        let base = 500 + 250 * k.min(6);
        assert!((base..=base + 500).contains(&ms), "refusal {k}: {ms}");
        assert_eq!(headers["retry-after"], ms.div_ceil(1000).to_string().as_str());
        assert!(headers.contains_key("x-wh-control-sig"), "signed");
        jitters.insert(ms - base);
    }
    assert!(jitters.len() > 1, "jittered: {jitters:?}");
    drop(held);
    register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
}

/// T08: shuffled, duplicated and omitted sequences. What comes past a hole
/// is held (at most 64 a stream), and the cursor never moves across the
/// hole; once it's filled, what was held is admitted in order. A second
/// event at a taken place is a conflict and stops the stream.
#[tokio::test]
async fn events_past_a_hole_are_held_and_no_ack_crosses_it() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let w = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    let ev: Vec<WireEvent> = (1..=200).map(principal_event).collect();
    let go = |events: Vec<WireEvent>| {
        let (shared, req) = (shared.clone(), c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, events, 0)));
        async move {
            let (status, _, bytes) = send(&shared, req).await;
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
            serde_json::from_slice::<ExchangeResponse>(&bytes).unwrap()
        }
    };
    let principal = cs::worker_principal(c.worker);
    let links = shared.lock().workers.clone();
    // 3, 2, 2 again: 1 is missing. Nothing is acked across it; 2 and 3 are held.
    let r = go(vec![ev[2].clone(), ev[1].clone(), ev[1].clone()]).await;
    assert_eq!(acked(&r), 0);
    assert_eq!(r.need.iter().map(|n| (n.stream.clone(), n.from_seq)).collect::<Vec<_>>(), [(Stream::Principal, 1)]);
    assert_eq!(links.held_count(&principal), 2);
    // 1 arrives: 1, 2, 3 are admitted in order.
    let r = go(vec![ev[0].clone()]).await;
    assert_eq!(acked(&r), 3, "{:?}", r.acks);
    assert!(r.need.is_empty());
    assert_eq!(links.held_count(&principal), 0);
    // A shuffle with duplicates and a hole at 4: never past 3.
    let r = go(vec![ev[5].clone(), ev[4].clone(), ev[5].clone(), ev[6].clone()]).await;
    assert_eq!(acked(&r), 3);
    assert_eq!(r.need.iter().map(|n: &Need| (n.stream.clone(), n.from_seq)).collect::<Vec<_>>(), [(Stream::Principal, 4)]);
    // A burst past the hole: at most 64 held.
    let r = go(ev[7..200].to_vec()).await;
    assert_eq!(acked(&r), 3);
    assert_eq!(links.held_count(&principal), HOLD_MAX);
    // The hole filled: what's held goes in, up to the next hole the bound left.
    let r = go(vec![ev[3].clone()]).await;
    assert_eq!(acked(&r), 3 + 1 + HOLD_MAX as u64);
    // A replay of what's committed is a duplicate: the same cursor.
    let r = go(vec![ev[0].clone(), ev[1].clone()]).await;
    assert_eq!(acked(&r), 3 + 1 + HOLD_MAX as u64);
    // Another event at a taken place: a conflict, and the stream stops there.
    let mut other = principal_event(2);
    other.bytes = serde_json::to_string(&EventBody::Drained { active: vec![AttemptRef { run: RunId(cs::new_id()), n: 1 }] }).unwrap();
    other.digest = Digest::of(other.bytes.as_bytes());
    let r = go(vec![other]).await;
    assert_eq!(acked(&r), 3 + 1 + HOLD_MAX as u64, "the place is acknowledged as stored: the worker trims it");
    let marker: String =
        shared.lock().store.conn().query_row("SELECT disposition FROM exec_events WHERE principal = ?1 AND stream = 'principal!conflict'", [&principal], |r| r.get(0)).unwrap();
    assert_eq!(marker, "conflict", "stored conflict");
    // The stream stopped: what comes next is refused, kept with no bytes, its place acknowledged.
    let next = ev[3 + 1 + HOLD_MAX].clone();
    let r = go(vec![next.clone()]).await;
    assert_eq!(acked(&r), next.seq);
    let (disp, bytes): (String, String) = shared
        .lock()
        .store
        .conn()
        .query_row("SELECT disposition, bytes FROM exec_events WHERE principal = ?1 AND stream = 'principal' AND seq = ?2", params![principal, next.seq as i64], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!((disp.as_str(), bytes.as_str()), ("refused", ""));
    let committed: i64 =
        shared.lock().store.conn().query_row("SELECT committed FROM exec_cursors WHERE principal = ?1 AND stream = 'principal'", [&principal], |r| r.get(0)).unwrap();
    assert_eq!(committed as u64, next.seq);
}

/// An exchange carries at most 256 events of at most 64 KiB, in a
/// body of at most 1 MiB; more is refused before anything is taken.
#[tokio::test]
async fn an_exchange_over_its_limits_is_refused() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let w = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    let many: Vec<WireEvent> = (1..=257).map(principal_event).collect();
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, many, 0))).await;
    assert_eq!((status, error_of(&bytes)["code"].as_str()), (StatusCode::BAD_REQUEST, Some("malformed")));
    let mut big = principal_event(1);
    big.bytes = format!("{{\"type\":\"resumed\",\"pad\":\"{}\"}}", "x".repeat(70_000));
    big.digest = Digest::of(big.bytes.as_bytes());
    let (status, _, _) = send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![big], 0))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let huge: Vec<WireEvent> = (1..=20)
        .map(|i| {
            let mut e = principal_event(i);
            e.bytes = format!("{{\"type\":\"resumed\",\"pad\":\"{}\"}}", "y".repeat(60_000));
            e.digest = Digest::of(e.bytes.as_bytes());
            e
        })
        .collect();
    let (status, _, _) = send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, huge, 0))).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let committed: Option<i64> =
        shared.lock().store.conn().query_row("SELECT committed FROM exec_cursors WHERE principal = ?1", [cs::worker_principal(c.worker)], |r| r.get(0)).optional().unwrap();
    assert_eq!(committed, None, "nothing taken");
}

/// A reply's commands go in lane order, control first, each lane by
/// `cmd_seq`; every control command goes, the rest while they fit.
#[test]
fn commands_go_control_first_and_never_left_out_for_room() {
    let t = Tuning::default();
    let attempt = AttemptRef { run: RunId(cs::new_id()), n: 1 };
    let cmd = |seq: u64, lane: Lane, body: Command| WireCommand {
        cmd_seq: seq,
        command: crate::execution::ids::CommandId(cs::new_id()),
        lane,
        attempt: Some(attempt),
        expected_revision: None,
        body,
    };
    let mut all = Vec::new();
    // 400 run-lane commands, each a few KiB: more than a body takes.
    for i in 1..=400u64 {
        all.push(cmd(i, Lane::Run, Command::Drain(wire::Drain { reason: "r".repeat(4000) })));
    }
    all.push(cmd(401, Lane::Input, Command::Undrain));
    for i in 402..=405u64 {
        all.push(cmd(i, Lane::Control, Command::Cancel(wire::Cancel { attempt, generation: None, reason: ReasonCode::CanceledByOwner, close_pane: true })));
    }
    let out = fill(all, &t);
    let lanes: Vec<Lane> = out.iter().map(|c| c.lane).collect();
    assert_eq!(&lanes[..4], [Lane::Control; 4], "control first");
    assert_eq!(lanes[4], Lane::Input);
    assert!(out.iter().filter(|c| c.lane == Lane::Run).count() < 400, "the run lane is bounded");
    assert!(serde_json::to_vec(&out).unwrap().len() <= t.max_body_bytes as usize);
    let run: Vec<u64> = out.iter().filter(|c| c.lane == Lane::Run).map(|c| c.cmd_seq).collect();
    assert!(run.windows(2).all(|w| w[0] < w[1]) && run[0] == 1, "each lane by cmd_seq");
}

/// A delta on the control plane's last revision is taken; one
/// on another base asks for a snapshot; the snapshot is taken.
#[tokio::test]
async fn an_inventory_delta_on_another_base_asks_for_a_snapshot() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let w = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    let ex = |inv: Inventory| {
        let body = serde_json::to_vec(&ExchangeRequest {
            header: w.header.clone(),
            ack_commands: 0,
            events: vec![],
            inventory: Some(inv),
            wait_ms: 0,
            rpc_replies: vec![],
            config_report: None,
            capabilities: None,
        })
        .unwrap();
        let (shared, req) = (shared.clone(), c.request("POST", "/worker/v1/exchange", &body));
        async move { serde_json::from_slice::<ExchangeResponse>(&send(&shared, req).await.2).unwrap() }
    };
    let rev = || -> i64 { shared.lock().store.conn().query_row("SELECT inventory_rev FROM exec_workers WHERE worker_id = ?1", [c.worker.hex()], |r| r.get(0)).unwrap() };
    assert_eq!(rev(), 1, "Register's");
    assert!(!ex(inventory(2, Some(1), "host-mbp")).await.snapshot_wanted);
    assert_eq!(rev(), 2);
    assert!(ex(inventory(4, Some(3), "host-mbp")).await.snapshot_wanted, "a gap");
    assert_eq!(rev(), 2);
    assert!(!ex(inventory(5, None, "host-mbp")).await.snapshot_wanted);
    assert_eq!(rev(), 5);
}

/// A remote run pinned to the caller's worker, offered (A1).
pub(crate) fn pinned(shared: &Shared, worker: WorkerId) -> AttemptRef {
    let spec = json!({
        "v": 1, "target": { "kind": "new_docket" }, "role": { "kind": "agent" }, "agent": { "app": "claude-code" },
        "workspace": { "kind": "folder", "path": "/Users/you/git/api" }, "placement": { "mode": "pin", "worker": worker },
    });
    let req: crate::execution::spec::RunRequest = serde_json::from_value(json!({ "v": 1, "request_id": cs::new_id(), "spec": spec })).unwrap();
    let acc = crate::control::dispatch::submit(
        shared,
        &crate::control::dispatch::Submitter::Owner,
        req,
        crate::control::dispatch::Origin::Api,
        crate::control::dispatch::PolicyInput::start(),
    )
    .unwrap();
    AttemptRef { run: acc.run, n: 1 }
}

/// Freshness: a worker quiet for `stale_after` has its live
/// attempts `unreachable` (they keep their phase); its next exchange
/// makes them current.
#[tokio::test]
async fn a_quiet_workers_attempts_are_unreachable_until_it_exchanges() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let w = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    let me = pinned(&shared, c.worker);
    let obs = || {
        let core = shared.lock();
        let c = core.store.conn();
        let (r, a) = (cs::run(c, me.run).unwrap().unwrap(), cs::attempt(c, me).unwrap().unwrap());
        cs::attempt_state(c, &r, &a).unwrap().observation
    };
    assert!(sweep_after(&shared, Duration::from_secs(60)).unwrap().is_empty());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sweep_after(&shared, Duration::from_millis(10)).unwrap(), [c.worker]);
    assert!(matches!(obs(), crate::execution::state::Observation::Unreachable { .. }), "{:?}", obs());
    assert_eq!(cs::attempt(shared.lock().store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Offered, "its phase is kept");
    send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![], 0))).await;
    assert!(matches!(obs(), crate::execution::state::Observation::Current { .. }), "{:?}", obs());
}

/// Blobs: GET only an input its attempt's Prepare named, to its
/// own worker; PUT only bytes that hash to the digest, for its own attempt.
#[tokio::test]
async fn blobs_are_only_what_its_prepare_named() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let other = Caller::new(&shared, "mini", Key::from_seed("worker", &[6u8; 32]).unwrap());
    let me = pinned(&shared, c.worker);
    let bytes = b"an image".to_vec();
    let d = Digest::of(&bytes);
    let q = format!("/worker/v1/blobs/{}?attempt={}.{}", d.as_str(), me.run, me.n);
    // Put: its own attempt, the right bytes.
    let put = |who: &Caller, body: &[u8], purpose: &str| who.request("PUT", &format!("{q}&purpose={purpose}"), body);
    assert_eq!(send(&shared, put(&c, b"other bytes", "artifact")).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(send(&shared, put(&c, &bytes, "nonsense")).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(send(&shared, put(&other, &bytes, "artifact")).await.0, StatusCode::NOT_FOUND);
    assert_eq!(send(&shared, put(&c, &bytes, "artifact")).await.0, StatusCode::CREATED);
    // Get: not named by a Prepare yet.
    assert_eq!(send(&shared, c.request("GET", &q, b"")).await.0, StatusCode::NOT_FOUND);
    {
        let core = shared.lock();
        let input = wire::InputRef { digest: d.clone(), bytes: bytes.len() as u64, name: "a.png".into(), purpose: "image".into() };
        let offer = cs::attempt(core.store.conn(), me).unwrap().unwrap().offer_id.unwrap();
        let body = Command::Prepare(wire::Prepare { offer, attempt: me, source: None, inputs: vec![input], lease_ms: 1000, checkpoint: None, lineage_generation: None });
        cs::outbox_push(core.store.conn(), &cs::worker_principal(c.worker), Lane::Run, Some(me), None, body, &crate::time::now_ms()).unwrap();
    }
    let (status, _, got) = send(&shared, c.request("GET", &q, b"")).await;
    assert_eq!((status, got), (StatusCode::OK, bytes));
    assert_eq!(send(&shared, other.request("GET", &q, b"")).await.0, StatusCode::NOT_FOUND, "another worker's attempt");
}

/// The tailnet listener: `/worker/v1` takes no Tailscale login (a tagged
/// node or a sandbox has none) and no site check, but its host name is
/// still checked; every other route there still needs the owner.
#[tokio::test]
async fn the_tailnet_listener_takes_a_worker_without_a_login_but_checks_its_host() {
    let shared = hub();
    shared.lock().tailnet_owner = Some("you@example.com".into());
    let c = Caller::new(&shared, "mbp", laptop_key());
    let tailnet = crate::server::router(shared.clone()).layer(axum::middleware::from_fn_with_state(shared.clone(), crate::server::owner_only));
    let body = serde_json::to_vec(&c.register_body(BootId(cs::new_id()), "host-mbp")).unwrap();
    let mut req = c.request("POST", "/worker/v1/register", &body);
    req.headers_mut().insert("host", HeaderValue::from_static("studio.tail1.ts.net:7500"));
    let res = tailnet.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK, "no login, no x-wheelhouse, a tailnet name");
    let mut req = c.request("POST", "/worker/v1/register", &body);
    req.headers_mut().insert("host", HeaderValue::from_static("evil.example.com"));
    assert_eq!(tailnet.clone().oneshot(req).await.unwrap().status(), StatusCode::MISDIRECTED_REQUEST, "the host check stays");
    let owner = axum::http::Request::builder().uri("/api/v1/workers").header("host", "studio.tail1.ts.net:7500").body(Body::empty()).unwrap();
    assert_eq!(tailnet.oneshot(owner).await.unwrap().status(), StatusCode::FORBIDDEN, "the owner's routes still need the owner");
}

/// When Register supersedes a pending `Prepare`
/// (with `checkpoint`) because `checkpoints.v1` was lost, the rewritten
/// `ReleaseOffer` names `p.offer` (not nil) so the worker releases its
/// reservation and sends `Declined`, ending the attempt (A3) and requeuing the
/// run; a superseded command with no offer (`ReleaseLineage`) still uses nil.
#[tokio::test]
async fn r2_sf1_superseded_prepare_names_real_offer_releases_reservation_and_requeues() {
    use crate::execution::journal::ReservationState;
    use crate::worker::journal::Reservation;

    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let principal = cs::worker_principal(c.worker);
    let boot = BootId(cs::new_id());

    // Register at minor 1 with all minor-1 features.
    let mut r = c.register_body(boot, "host-mbp");
    r.minor_max = 1;
    let mut caps: crate::execution::worker::Capabilities = serde_json::from_value(fixture("wire/register-welcome.json")["register"]["capabilities"].clone()).unwrap();
    for f in wire::MINOR_1_FEATURES {
        caps.features.insert(f.into());
    }
    r.capabilities = Some(caps.clone());
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &serde_json::to_vec(&r).unwrap())).await;
    assert_eq!(status, StatusCode::OK);
    let w1: Welcome = serde_json::from_slice(&bytes).unwrap();

    // Place a pinned run and advance it to Reserved via Reserved event.
    let me = pinned(&shared, c.worker);
    let offer = cs::attempt(shared.lock().store.conn(), me).unwrap().unwrap().offer_id.unwrap();
    let offer_seq = cs::outbox_pending(shared.lock().store.conn(), &principal).unwrap()[0].cmd_seq;
    let reserved_bytes = serde_json::to_string(&EventBody::Reserved { offer, workspace: None }).unwrap();
    let reserved_ev = WireEvent {
        stream: Stream::Attempt { attempt: me },
        seq: 1,
        event: EventId(cs::new_id()),
        lane: Lane::Run,
        digest: Digest::of(reserved_bytes.as_bytes()),
        bytes: reserved_bytes,
    };
    let ex_res = ExchangeRequest {
        header: w1.header.clone(),
        ack_commands: offer_seq,
        events: vec![reserved_ev],
        inventory: None,
        wait_ms: 0,
        rpc_replies: vec![],
        config_report: None,
        capabilities: None,
    };
    let (status, _, _) = send(&shared, c.request("POST", "/worker/v1/exchange", &serde_json::to_vec(&ex_res).unwrap())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cs::attempt(shared.lock().store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Reserved);

    // Real worker holds the reservation for `offer`.
    let wdir = crate::worker::journal::temp_dir("r2-sf1");
    let settings = crate::worker::Settings::new("/bin/wh".into(), wdir.0.join("w.sock"));
    let worker = crate::worker::Worker::open(
        &wdir.0.join("worker"),
        settings,
        std::sync::Arc::new(crate::worker::observe::Later::default()),
        crate::worker::rex::RexAdapter::open(Default::default()),
    )
    .unwrap();
    worker
        .tx(|t| {
            t.reserve(&Reservation { offer, control: c.control, attempt: me, slots: 1, workspace: None, boot, lease_until_mono_ms: u64::MAX / 2, state: ReservationState::Held })?
                .unwrap();
            Ok(())
        })
        .unwrap();

    // Queue a Prepare { checkpoint: Some(..) } (needs checkpoints.v1) and a ReleaseLineage (needs lineages.v1).
    let at = crate::time::now_ms();
    let (prep_seq, rel_seq) = {
        let core = shared.lock();
        let conn = core.store.conn();
        let p = cs::outbox_push(
            conn,
            &principal,
            Lane::Run,
            Some(me),
            Some(2),
            Command::Prepare(wire::Prepare { offer, attempt: me, source: None, inputs: vec![], lease_ms: 1000, checkpoint: Some(Digest::of(b"cp")), lineage_generation: None }),
            &at,
        )
        .unwrap();
        let rl = cs::outbox_push(conn, &principal, Lane::Control, None, None, Command::ReleaseLineage(wire::ReleaseLineage { lineage: "build:D-40".into(), generation: 1 }), &at)
            .unwrap();
        (p.cmd_seq, rl.cmd_seq)
    };

    // Rollback to minor 0 and re-register with the worker's live reservation in inventory.
    r.minor_max = 0;
    caps.features = ["activation.exec_gate".to_string()].into();
    r.capabilities = Some(caps);
    r.cursors.commands_acked = prep_seq - 1;
    r.inventory.reservations = worker.inventory(c.control).unwrap().reservations;
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &serde_json::to_vec(&r).unwrap())).await;
    assert_eq!(status, StatusCode::OK);
    let w0: Welcome = serde_json::from_slice(&bytes).unwrap();

    // Fetch the rewritten commands via exchange.
    let ex0 = ExchangeRequest {
        header: w0.header.clone(),
        ack_commands: prep_seq - 1,
        events: vec![],
        inventory: None,
        wait_ms: 0,
        rpc_replies: vec![],
        config_report: None,
        capabilities: None,
    };
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/exchange", &serde_json::to_vec(&ex0).unwrap())).await;
    assert_eq!(status, StatusCode::OK);
    let resp: ExchangeResponse = serde_json::from_slice(&bytes).unwrap();
    let prep_cmd = resp.commands.iter().find(|cmd| cmd.cmd_seq == prep_seq).expect("rewritten Prepare");
    let rel_cmd = resp.commands.iter().find(|cmd| cmd.cmd_seq == rel_seq).expect("rewritten ReleaseLineage");

    // Superseded Prepare carries the REAL offer; superseded ReleaseLineage carries nil.
    let Command::ReleaseOffer(ro_prep) = &prep_cmd.body else { panic!("expected ReleaseOffer for Prepare, got {:?}", prep_cmd.body) };
    assert_eq!(ro_prep.offer, offer, "superseded Prepare must name its real offer");
    assert_eq!(ro_prep.attempt, me);
    let Command::ReleaseOffer(ro_rel) = &rel_cmd.body else { panic!("expected ReleaseOffer for ReleaseLineage, got {:?}", rel_cmd.body) };
    assert_eq!(ro_rel.offer, crate::execution::ids::OfferId(crate::execution::ids::Id128::from_bytes([0; 16])), "command with no offer still uses nil");

    // Apply both rewritten commands on the worker: reservation is released and Declined is journaled.
    worker.apply(c.control, prep_cmd).await.unwrap();
    worker.apply(c.control, rel_cmd).await.unwrap();
    let res_after = worker.read(|t| t.reservation(offer)).unwrap().unwrap();
    assert_eq!(res_after.state, ReservationState::Released, "worker must release the reservation");
    let mut declined = worker.journal(|j| j.unacked(c.control)).unwrap();
    assert_eq!(declined.len(), 1, "worker must emit Declined for the released reservation");
    // Bump stream seq to 2 (seq 1 was Reserved above).
    declined[0].seq = 2;

    // Send Declined to the control plane: A3 ends the attempt NotStarted and R4 requeues the run.
    let ex_dec = ExchangeRequest {
        header: w0.header.clone(),
        ack_commands: rel_seq,
        events: declined,
        inventory: None,
        wait_ms: 0,
        rpc_replies: vec![],
        config_report: None,
        capabilities: None,
    };
    let (status, _, _) = send(&shared, c.request("POST", "/worker/v1/exchange", &serde_json::to_vec(&ex_dec).unwrap())).await;
    assert_eq!(status, StatusCode::OK);
    let core = shared.lock();
    let conn = core.store.conn();
    let att = cs::attempt(conn, me).unwrap().unwrap();
    let run = cs::run(conn, me.run).unwrap().unwrap();
    assert_eq!(att.phase, AttemptPhase::Ended);
    assert_eq!(att.outcome, Some(crate::execution::codes::Outcome::NotStarted));
    assert_eq!(run.status, crate::execution::state::RunStatus::Queued, "attempt ended via A3 and run requeued");
    assert_eq!(run.requeues, 1);
}

/// `principal_features` fallback filters by the control plane's
/// `FEATURES`, and `worker_api::register` keeps `features` when `capabilities`
/// is `None` (just as `capabilities` is kept), without superseding pending rows.
#[tokio::test]
async fn r2_nit2_principal_features_fallback_and_register_none_capabilities() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let principal = cs::worker_principal(c.worker);
    let base_caps: crate::execution::worker::Capabilities = serde_json::from_value(fixture("wire/register-welcome.json")["register"]["capabilities"].clone()).unwrap();

    // Fallback when exec_workers.features IS NULL must intersect with FEATURES.
    {
        let core = shared.lock();
        let conn = core.store.conn();
        let mut raw_caps = base_caps.clone();
        raw_caps.features = ["activation.exec_gate", "lineages.v1", "bogus.v1"].into_iter().map(String::from).collect();
        conn.execute(
            "UPDATE exec_workers SET minor = 1, features = NULL, capabilities = ?2 WHERE worker_id = ?1",
            rusqlite::params![c.worker.hex(), serde_json::to_string(&raw_caps).unwrap()],
        )
        .unwrap();
        let pf = cs::principal_features(conn, &principal).unwrap();
        assert!(pf.contains("activation.exec_gate"));
        assert!(pf.contains("lineages.v1"));
        assert!(!pf.contains("bogus.v1"), "fallback must filter by control plane FEATURES");
    }

    // Register at minor 1 with capabilities: Some(..), then push ReleaseLineage.
    let boot = BootId(cs::new_id());
    let mut r1 = c.register_body(boot, "host-mbp");
    r1.minor_max = wire::PROTOCOL_MINOR;
    let mut caps = base_caps;
    caps.features = FEATURES.iter().map(|s| (*s).to_string()).collect();
    r1.capabilities = Some(caps);
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &serde_json::to_vec(&r1).unwrap())).await;
    assert_eq!(status, StatusCode::OK);
    let w1: Welcome = serde_json::from_slice(&bytes).unwrap();
    assert!(w1.features.contains("lineages.v1"));
    {
        let core = shared.lock();
        cs::outbox_push(
            core.store.conn(),
            &principal,
            Lane::Control,
            None,
            None,
            Command::ReleaseLineage(wire::ReleaseLineage { lineage: "build:D-40".into(), generation: 1 }),
            &crate::time::now_ms(),
        )
        .unwrap();
    }

    // Re-register at minor 1 with capabilities: None -> features kept, outbox NOT superseded.
    let mut r_none = c.register_body(boot, "host-mbp");
    r_none.minor_max = wire::PROTOCOL_MINOR;
    r_none.capabilities = None;
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &serde_json::to_vec(&r_none).unwrap())).await;
    assert_eq!(status, StatusCode::OK);
    let w_none: Welcome = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(w_none.features, w1.features, "Register with capabilities: None must preserve negotiated features");
    let core = shared.lock();
    let conn = core.store.conn();
    assert_eq!(cs::principal_features(conn, &principal).unwrap(), w1.features);
    assert!(
        cs::outbox_superseded(conn, &principal, cs::SUPERSEDED_FEATURE).unwrap().is_empty(),
        "capabilities: None must not supersede pending commands for already-negotiated features"
    );
}

#[tokio::test]
async fn subagents_v1_negotiation_live_inventory_durable_finish_outbox_and_wrong_worker() {
    use crate::execution::binding::{Binding, BindingState};
    use crate::execution::ids::{ActivationId, BindingId, CorrelationId};
    use crate::execution::wire::{AttemptSubagents, PaneSeen};
    use crate::execution::worker::RuntimeKind;
    use axum::body::Body;
    use tower::ServiceExt;

    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-subagents-v1-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let (mut core, studio_key) = crate::hub::fleet_tests::mbp_with_studio(&dir);
    core.ready_control_key().unwrap();
    let shared = Shared::new(core);
    let c = Caller::new(&shared, "mbp", laptop_key());
    let other_worker = WorkerId(cs::new_id());
    let base_caps: crate::execution::worker::Capabilities = serde_json::from_value(fixture("wire/register-welcome.json")["register"]["capabilities"].clone()).unwrap();
    let boot = BootId(cs::new_id());

    // 1. Empty Inventory.subagents omits the JSON key for backwards compatibility with older peers.
    let empty_inv = inventory(1, None, "host-mbp");
    let inv_json = serde_json::to_string(&empty_inv).unwrap();
    assert!(!inv_json.contains("\"subagents\""), "empty subagents must not appear on wire: {inv_json}");

    // 2. Minor-0 registration does not negotiate `subagents.v1`.
    let mut r0 = c.register_body(boot, "host-mbp");
    r0.minor_max = 0;
    let (st, _, b0) = send(&shared, c.request("POST", "/worker/v1/register", &serde_json::to_vec(&r0).unwrap())).await;
    assert_eq!(st, StatusCode::OK);
    let w0: Welcome = serde_json::from_slice(&b0).unwrap();
    assert!(!w0.features.contains("subagents.v1"));

    // Worker-side gating: without `subagents.v1`, worker emits 0 durable subagent events.
    let wdir = crate::worker::journal::temp_dir("subagents-v1");
    let settings = crate::worker::Settings::new("/bin/wh".into(), wdir.0.join("w.sock"));
    let worker = crate::worker::Worker::open(
        &wdir.0.join("worker"),
        settings,
        std::sync::Arc::new(crate::worker::observe::Later::default()),
        crate::worker::rex::RexAdapter::open(Default::default()),
    )
    .unwrap();
    assert!(worker.capabilities().features.contains("subagents.v1"));
    assert_eq!(crate::worker::subagents::infer_app_from_argv(&["env".into(), "-u".into(), "FOO".into(), "A=1".into(), "/usr/local/bin/claude".into()]), Some("claude"));
    assert_eq!(crate::worker::subagents::infer_app_from_argv(&["codex".into(), "-C".into(), "/w".into()]), Some("codex"));
    assert_eq!(crate::worker::subagents::infer_app_from_argv(&["pi".into(), "--no-mcp".into()]), Some("pi"));
    let scan_sample = crate::subagents::AttemptScan {
        app: "claude".into(),
        session: Some("sess-mbp".into()),
        cwd: "~/acme".into(),
        tracking: None,
        tracking_note: None,
        subagents: vec![json!({ "id": "s1", "state": "done", "tokens": 100, "words": "Done.", "depth": 1, "parent": "sess-mbp" })],
    };
    let fake_attempt = AttemptRef { run: RunId(cs::new_id()), n: 1 };
    assert_eq!(worker.emit_finished_from_scan(w0.header.control, fake_attempt, &scan_sample), 0, "worker must not emit EventBody::Subagents before subagents.v1 is negotiated");

    // 3. Minor-1 registration with `subagents.v1` negotiates it cleanly.
    let mut r1 = c.register_body(boot, "host-mbp");
    r1.minor_max = wire::PROTOCOL_MINOR;
    let mut caps = base_caps;
    for f in wire::MINOR_1_FEATURES {
        caps.features.insert(f.into());
    }
    r1.capabilities = Some(caps);
    let (st, _, b1) = send(&shared, c.request("POST", "/worker/v1/register", &serde_json::to_vec(&r1).unwrap())).await;
    assert_eq!(st, StatusCode::OK);
    let w1: Welcome = serde_json::from_slice(&b1).unwrap();
    assert!(w1.features.contains("subagents.v1"));

    // Place a pinned remote run on `mbp` and advance it to Running with a live binding.
    let me = pinned(&shared, c.worker);
    let docket = cs::run(shared.lock().store.conn(), me.run).unwrap().unwrap().docket;
    let binding_id = BindingId(cs::new_id());
    let activation_id = ActivationId(cs::new_id());
    let correlation_id = CorrelationId(cs::new_id());
    {
        let core = shared.lock();
        let at = crate::time::now_ms();
        let conn = core.store.conn();
        conn.execute("UPDATE exec_attempts SET phase = 'running', updated_at = ?3 WHERE run_id = ?1 AND n = ?2", rusqlite::params![me.run.hex(), me.n, at]).unwrap();
        conn.execute(
            "INSERT INTO exec_bindings (binding_id, run_id, n, generation, worker_id, runtime, instance, session, block, label, agent_session, activation, correlation, state, created_at, updated_at)
             VALUES (?1, ?2, ?3, 1, ?4, 'rex', 'host-mbp', 'session:wh', 'block:mbp-1', 'mbp-lead', 'sess-mbp', 'required', ?5, 'live', ?6, ?6)",
            rusqlite::params![binding_id.hex(), me.run.hex(), me.n, c.worker.hex(), correlation_id.hex(), at],
        )
        .unwrap();
        let _ = (
            Binding {
                binding: binding_id,
                attempt: me,
                generation: 1,
                worker: c.worker,
                runtime: RuntimeKind::Rex,
                instance: "host-mbp".into(),
                session: "session:wh".into(),
                window: None,
                block: "block:mbp-1".into(),
                label: "mbp-lead".into(),
                agent_session: Some("sess-mbp".into()),
                correlation: Some(correlation_id),
                state: BindingState::Live,
            },
            activation_id,
        );
        core.live_changed();
    }

    // 4. Live sync: Inventory.subagents updates Core.live and appears in GET /api/dockets/{id}/subagents with worker: "mbp".
    let mut inv_live = inventory(2, Some(1), "host-mbp");
    inv_live.runtimes[0].panes.push(PaneSeen {
        block: "block:mbp-1".into(),
        session: "session:wh".into(),
        label: "mbp-lead".into(),
        binding: Some((binding_id, 1)),
        correlation: Some(correlation_id),
        state: Some("working".into()),
        input: None,
        prompt: None,
    });
    inv_live.subagents = vec![AttemptSubagents {
        attempt: me,
        app: "claude".into(),
        session: Some("sess-mbp".into()),
        cwd: Some("~/acme".into()),
        tracking: None,
        tracking_note: None,
        subagents: vec![json!({
            "id": "sub-live",
            "name": "research",
            "task": "Audit remote worker",
            "model": "Opus 5.5",
            "state": "running",
            "tokens": 300,
            "started_at": "2026-12-20T10:00:05Z",
            "words": "Scanning repo on mbp...",
            "depth": 1,
            "parent": "sess-mbp"
        })],
    }];
    let ex_live = ExchangeRequest {
        header: w1.header.clone(),
        ack_commands: 0,
        events: vec![],
        inventory: Some(inv_live),
        wait_ms: 0,
        rpc_replies: vec![],
        config_report: None,
        capabilities: None,
    };
    let (st, _, _) = send(&shared, c.request("POST", "/worker/v1/exchange", &serde_json::to_vec(&ex_live).unwrap())).await;
    assert_eq!(st, StatusCode::OK);

    let get_subagents = |sh: &Shared, d: &str| {
        let app = crate::server::router(sh.clone());
        let uri = format!("/api/dockets/{d}/subagents");
        async move {
            let r = app.oneshot(axum::http::Request::builder().uri(uri).header("host", "127.0.0.1:7500").body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(r.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        }
    };
    let v_live = get_subagents(&shared, &docket).await;
    assert_eq!((v_live["running"].as_u64(), v_live["total"].as_u64(), v_live["tokens"].as_i64()), (Some(1), Some(1), Some(300)));
    assert_eq!(v_live["agents"][0]["worker"], json!("mbp"));
    assert_eq!(v_live["agents"][0]["subagents"][0]["id"], json!("sub-live"));
    assert_eq!(v_live["agents"][0]["subagents"][0]["state"], json!("running"));

    // 5. Durable finish via EventBody::Subagents writes `kind: "subagents"` with `reported_by` (mark "said") and merges cleanly without duplicates.
    let ev_body = EventBody::Subagents {
        app: "claude".into(),
        session: "sess-mbp".into(),
        cwd: Some("~/acme".into()),
        subagents: vec![
            json!({
                "id": "sub-live",
                "name": "research",
                "task": "Audit remote worker",
                "model": "Opus 5.5",
                "state": "done",
                "tokens": 550,
                "started_at": "2026-12-20T10:00:05Z",
                "last_at": "2026-12-20T10:00:40Z",
                "words": "Found 2 bugs on mbp.",
                "depth": 1,
                "parent": "sess-mbp"
            }),
            json!({
                "id": "sub-two",
                "name": "Explore",
                "task": "Check logs",
                "model": "Sonnet 4.5",
                "state": "stopped",
                "tokens": 120,
                "started_at": "2026-12-20T10:00:10Z",
                "last_at": "2026-12-20T10:00:20Z",
                "words": "Stopped early.",
                "depth": 2,
                "parent": "sub-live"
            }),
        ],
    };
    let mk_ev = |seq: u64, stream: Stream, body: &EventBody| {
        let bytes = serde_json::to_string(body).unwrap();
        WireEvent { stream, seq, event: EventId(cs::new_id()), lane: Lane::Telemetry, digest: Digest::of(bytes.as_bytes()), bytes }
    };
    let ev1 = mk_ev(1, Stream::Attempt { attempt: me }, &ev_body);
    let ex_done = ExchangeRequest {
        header: w1.header.clone(),
        ack_commands: 0,
        events: vec![ev1],
        inventory: None,
        wait_ms: 0,
        rpc_replies: vec![],
        config_report: None,
        capabilities: None,
    };
    let (st, _, b_done) = send(&shared, c.request("POST", "/worker/v1/exchange", &serde_json::to_vec(&ex_done).unwrap())).await;
    assert_eq!(st, StatusCode::OK);
    let resp_done: ExchangeResponse = serde_json::from_slice(&b_done).unwrap();
    assert!(resp_done.acks.iter().any(|a| a.stream == Stream::Attempt { attempt: me } && a.seq == 1));

    // Check signed record entry: reported_by present, mark == "said", wh verify passes.
    {
        let mut core = shared.lock();
        let report = core.verify(&docket).unwrap();
        assert!(report.ok, "verify failed: {:?}", report.problems);
        let stored = core.store.entries(&docket).unwrap();
        let sub_entries: Vec<_> = stored.iter().filter_map(|s| s.entry().ok()).filter(|e| e.kind == "subagents").collect();
        assert_eq!(sub_entries.len(), 1);
        assert_eq!(crate::record::mark(&sub_entries[0]), "said");
        assert_eq!(sub_entries[0].data["reported_by"]["label"], json!("mbp"));
        assert_eq!(sub_entries[0].body.as_deref(), Some("2 subagents finished"));
    }

    // Resending the exact same finished items on seq 2 dedupes and writes 0 new record entries.
    let ev2 = mk_ev(2, Stream::Attempt { attempt: me }, &ev_body);
    let ex_dup = ExchangeRequest {
        header: w1.header.clone(),
        ack_commands: 0,
        events: vec![ev2],
        inventory: None,
        wait_ms: 0,
        rpc_replies: vec![],
        config_report: None,
        capabilities: None,
    };
    let (st, _, _) = send(&shared, c.request("POST", "/worker/v1/exchange", &serde_json::to_vec(&ex_dup).unwrap())).await;
    assert_eq!(st, StatusCode::OK);
    {
        let core = shared.lock();
        let count = core.store.entries(&docket).unwrap().iter().filter_map(|s| s.entry().ok()).filter(|e| e.kind == "subagents").count();
        assert_eq!(count, 1, "identical finished subagents must not append a duplicate record entry");
    }

    // Live + persisted both present: GET /api/dockets/{id}/subagents merges with zero double-counting.
    let v_both = get_subagents(&shared, &docket).await;
    assert_eq!((v_both["running"].as_u64(), v_both["total"].as_u64(), v_both["tokens"].as_i64()), (Some(0), Some(2), Some(670)));

    // 6. Survives worker disconnect / sleep (`clear_worker` clears Core.live): persisted record still serves both subagents.
    {
        let core = shared.lock();
        let cleared = core.live.clear_worker(c.worker);
        assert!(cleared.contains(&docket));
        assert!(core.live.subagents_for_docket(&docket).is_empty());
    }
    let v_after = get_subagents(&shared, &docket).await;
    assert_eq!((v_after["running"].as_u64(), v_after["total"].as_u64(), v_after["tokens"].as_i64()), (Some(0), Some(2), Some(670)));
    assert_eq!(v_after["agents"][0]["worker"], json!("mbp"));
    assert_eq!(v_after["agents"][0]["subagents"][0]["words"], json!("Found 2 bugs on mbp."));
    assert_eq!(v_after["agents"][0]["subagents"][1]["parent"], json!("sub-live"));
    assert_eq!(v_after["agents"][0]["subagents"][1]["depth"], json!(2));

    // 7. Pen away: EventBody::Subagents queues in `exec_record_outbox`, dedupes while queued, and drains cleanly on pen return.
    {
        let mut core = shared.lock();
        crate::hub::fleet_tests::pen_to_studio(&mut core, &docket);
    }
    let ev_body_pen = EventBody::Subagents {
        app: "claude".into(),
        session: "sess-mbp".into(),
        cwd: Some("~/acme".into()),
        subagents: vec![json!({
            "id": "sub-three",
            "name": "research",
            "task": "Check pen outbox",
            "model": "Opus 5.5",
            "state": "done",
            "tokens": 90,
            "started_at": "2026-12-20T10:01:00Z",
            "last_at": "2026-12-20T10:01:10Z",
            "words": "Queued while pen away.",
            "depth": 1,
            "parent": "sess-mbp"
        })],
    };
    let ev3 = mk_ev(3, Stream::Attempt { attempt: me }, &ev_body_pen);
    let ev4 = mk_ev(4, Stream::Attempt { attempt: me }, &ev_body_pen);
    let ex_pen = ExchangeRequest {
        header: w1.header.clone(),
        ack_commands: 0,
        events: vec![ev3, ev4],
        inventory: None,
        wait_ms: 0,
        rpc_replies: vec![],
        config_report: None,
        capabilities: None,
    };
    let (st, _, _) = send(&shared, c.request("POST", "/worker/v1/exchange", &serde_json::to_vec(&ex_pen).unwrap())).await;
    assert_eq!(st, StatusCode::OK);
    let back = {
        let core = shared.lock();
        let queued = crate::control::record_outbox::queued(core.store.conn(), &docket).unwrap();
        assert_eq!(queued.len(), 1, "pen away queues once and dedupes repeat while queued: {queued:?}");
        assert_eq!(queued[0].kind, "subagents");
        assert_eq!(queued[0].data["reported_by"]["label"], json!("mbp"));
        let head = core.store.state(&docket).unwrap().unwrap();
        let mut e = crate::record::Entry::new(&docket, "pen", "2026-12-20T10:02:00.000Z", crate::record::entry::Actor::new("hub", "hub@studio"));
        e.data = json!({ "to": "mbp", "request": { "by": "you", "on": "studio", "how": "give" } });
        let env = crate::record::Envelope::sign(&e.to_bytes(), &studio_key).to_string_compact();
        let chain =
            crate::record::hex::encode(&crate::record::chain::next(&crate::record::chain::parse_chain(&head.head).unwrap(), &crate::record::chain::entry_id(env.as_bytes())));
        crate::fleet::store::Wire { journal: 1, docket: docket.clone(), node: "studio".into(), seq: head.entries + 1, chain, envelope: env }
    };
    crate::fleet::follow::take(&shared, "studio", vec![back]).await.unwrap();
    {
        let mut core = shared.lock();
        assert!(crate::control::record_outbox::queued(core.store.conn(), &docket).unwrap().is_empty(), "pen return drained record_outbox");
        let report = core.verify(&docket).unwrap();
        assert!(report.ok, "verify failed after pen return drain: {:?}", report.problems);
        let sub_entries: Vec<_> = core.store.entries(&docket).unwrap().iter().filter_map(|s| s.entry().ok()).filter(|e| e.kind == "subagents").collect();
        assert_eq!(sub_entries.len(), 2);
        assert_eq!(crate::record::mark(&sub_entries[1]), "said");
        assert_eq!(sub_entries[1].data["subagents"][0]["id"], json!("sub-three"));
    }

    // 8. Wrong-worker EventBody::Subagents is refused with IdentityConflict, and Stream::Principal is refused with NoEdge.
    {
        let mut core = shared.lock();
        let live = core.live.clone();
        let at = crate::time::now_ms();
        let bad_ev = mk_ev(5, Stream::Attempt { attempt: me }, &ev_body_pen);
        let (res, _) = core.commit(&[Who::Hub, Who::Owner], |tx, s| crate::control::admit::admit_one_for_test(tx, s, &live, other_worker, &bad_ev, &at)).unwrap();
        assert_eq!((res.0, res.1), (crate::control::admit::Disposition::Refused, Some(ReasonCode::IdentityConflict)));

        let principal_ev = mk_ev(1, Stream::Principal, &ev_body_pen);
        let b_prin = crate::control::admit::batch(&mut core, &Principal::Worker { worker: c.worker, enrollment: 1 }, &[principal_ev]).unwrap();
        assert_eq!((b_prin.taken[0].disposition, b_prin.taken[0].reason), (crate::control::admit::Disposition::Refused, Some(ReasonCode::NoEdge)));

        // Wrong worker on admit::batch is dropped before touching the docket.
        let b_wrong = crate::control::admit::batch(&mut core, &Principal::Worker { worker: other_worker, enrollment: 1 }, &[bad_ev]).unwrap();
        assert_eq!(b_wrong.dropped.len(), 1);
    }
}
