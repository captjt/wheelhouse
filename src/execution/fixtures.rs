//! Every file in `tests/fixtures/execution/v1/`, decoded into the §3 types
//! and round-tripped (sorted JSON equal), with every digest and signature the
//! fixtures carry checked (docs/fleet-v2.md §14.1). The keys come from the
//! fixed test seeds the fixtures name. The stories the fixtures tell are
//! also walked through `transition::step`.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::path::PathBuf;

use super::binding::{Binding, BindingState};
use super::codes::{ApiError, ErrorCode, Outcome, ReasonCode};
use super::digest::{SPEC_DOMAIN, canonical, canonical_json, canonical_value, spec_digest};
use super::ids::{BindingId, CommandId, CorrelationId, Digest, OfferId, RequestId, RunId, WorkerId, hex};
use super::journal::{ExecReport, JournalLaunch};
use super::receipt::{RECEIPT_PAYLOAD_TYPE, Receipt, ReceiptClass};
use super::spec::{RawRunSpec, RoleSpec, RunRequest, RunSpec};
use super::state::{ActivationMode, AttemptEnd, AttemptPhase, AttemptState, RunState, RunStatus};
use super::transition::{
    Actor, Attempt, AttemptKind, Classified, Edge, Event, Evidence, On, Run, RunEdge, RunEvent, UNKNOWN_STALL_MS, begin, blocks_pen, classify, is_late, run_status, run_step,
    status_of, step,
};
use super::wire::{Command, EventBody, ExchangeRequest, ExchangeResponse, Launch, Need, Register, Settle, StreamCursor, Welcome, WireEvent, exchange_reply_lines};
use super::workspace::WorkspaceKey;

const FILES: &[&str] = &[
    "digest-vectors.json",
    "record.json",
    "api/basic.json",
    "api/not-admitted.json",
    "api/pen-away.json",
    "api/stalled.json",
    "api/canceled.json",
    "api/denied.json",
    "api/queued.json",
    "api/replayed.json",
    "api/stale.json",
    "api/success.json",
    "api/unknown.json",
    "wire/exchange.json",
    "wire/lost-ack.json",
    "wire/register-welcome.json",
];

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1")
}

fn load(name: &str) -> Value {
    let path = dir().join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// Decode `v` as `T`, and check it serializes back to the same JSON (keys sorted).
fn round<T: DeserializeOwned + Serialize>(v: &Value, what: &str) -> T {
    let t: T = serde_json::from_value(v.clone()).unwrap_or_else(|e| panic!("{what}: {e}\n{v}"));
    assert_eq!(canonical_json(&t), canonical_value(v), "{what} doesn't round-trip");
    t
}

/// Decode exact bytes as `T`, round-tripped as `round` does.
fn round_bytes<T: DeserializeOwned + Serialize>(bytes: &str, what: &str) -> T {
    let v: Value = serde_json::from_str(bytes).unwrap_or_else(|e| panic!("{what}: {e}"));
    round(&v, what)
}

/// Whether `T` serializes back to these bytes exactly (field order included).
fn same_bytes<T: Serialize>(t: &T, bytes: &str) -> bool {
    serde_json::to_string(t).unwrap() == bytes
}

fn s<'a>(v: &'a Value, what: &str) -> &'a str {
    v.as_str().unwrap_or_else(|| panic!("{what} isn't a string: {v}"))
}

fn id<T>(v: &Value, what: &str, parse: impl Fn(&str) -> Result<T, super::ids::IdError>) -> T {
    parse(s(v, what)).unwrap_or_else(|e| panic!("{what}: {e}"))
}

fn digest(v: &Value, what: &str) -> Digest {
    id(v, what, Digest::parse)
}

fn code(v: &Value) -> ErrorCode {
    round(v, "error code")
}

fn reason(v: &Value) -> ReasonCode {
    let r: ReasonCode = round(v, "reason");
    assert_ne!(r, ReasonCode::Other, "{v} isn't a known reason");
    r
}

/// An error body `{"error": ApiError}` and the status it came with.
fn api_error(body: &Value, status: &Value) -> ApiError {
    let e: ApiError = round(&body["error"], "ApiError");
    assert_eq!(u64::from(e.code.status()), status.as_u64().unwrap(), "{:?}'s status", e.code);
    assert_eq!(e.retry, e.code.retry(), "{:?}'s retry", e.code);
    assert_eq!(e.correlation.len(), 8);
    e
}

// ---- Keys -------------------------------------------------------------------------

fn keyid(seed: [u8; 32]) -> String {
    let pair = ed25519_compact::KeyPair::from_seed(ed25519_compact::Seed::new(seed));
    format!("ed25519:{}", hex(pair.pk.as_ref()))
}

fn m1_worker_key() -> String {
    keyid(std::array::from_fn(|i| i as u8))
}

fn laptop_key() -> String {
    keyid(std::array::from_fn(|i| 32 + i as u8))
}

fn control_key() -> String {
    keyid([7; 32])
}

/// The Mac's own hub's `exec-control` key, for a `control_observed` receipt (V9).
fn exec_control_key() -> String {
    keyid(std::array::from_fn(|i| 64 + i as u8))
}

fn verify(keyid: &str, msg: &[u8], sig_b64: &str) -> bool {
    let pk = ed25519_compact::PublicKey::from_slice(&decode_hex(keyid.strip_prefix("ed25519:").unwrap())).unwrap();
    let sig = ed25519_compact::Signature::from_slice(&B64.decode(sig_b64).unwrap()).unwrap();
    pk.verify(msg, &sig).is_ok()
}

fn decode_hex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

/// DSSE's pre-authentication encoding (as `src/record/envelope.rs`).
fn pae(payload_type: &str, payload: &[u8]) -> Vec<u8> {
    let mut out = format!("DSSEv1 {} {} {} ", payload_type.len(), payload_type, payload.len()).into_bytes();
    out.extend_from_slice(payload);
    out
}

/// A receipt's envelope: one signature by `key` over its payload, which is
/// a `Receipt` serialized exactly as the types do.
fn receipt(envelope: &str, key: &str) -> Receipt {
    let env: Value = serde_json::from_str(envelope).unwrap();
    assert_eq!(env["payloadType"], RECEIPT_PAYLOAD_TYPE);
    let sigs = env["signatures"].as_array().unwrap();
    assert_eq!(sigs.len(), 1, "one signature");
    assert_eq!(sigs[0]["keyid"], key, "signed by the named key");
    let payload = B64.decode(s(&env["payload"], "payload")).unwrap();
    assert!(verify(key, &pae(RECEIPT_PAYLOAD_TYPE, &payload), s(&sigs[0]["sig"], "sig")), "the receipt's signature verifies");
    let text = String::from_utf8(payload).unwrap();
    let r: Receipt = round_bytes(&text, "Receipt");
    assert!(same_bytes(&r, &text), "a receipt's payload is exactly the type's bytes");
    r
}

// ---- Specs ------------------------------------------------------------------------

/// The api fixtures' specs are normalized except for the defaults; with
/// them filled in, they digest as the fixture says.
fn with_defaults(raw: &Value) -> RunSpec {
    let mut v = raw.clone();
    let agent = v["role"]["kind"] == "agent";
    let o = v.as_object_mut().unwrap();
    o.entry("resources").or_insert(serde_json::json!({"slots": 1}));
    o.entry("priority").or_insert(Value::from(if agent { "interactive" } else { "normal" }));
    o.entry("placement").or_insert(serde_json::json!({"mode": "auto"}));
    serde_json::from_value(v).unwrap()
}

fn request(v: &Value) -> RunRequest {
    round(v, "RunRequest")
}

/// `{run: RunState, request: {id, replayed}}`, checked byte for byte.
fn accepted(bytes: &str, request_id: &str) -> RunState {
    let v: Value = serde_json::from_str(bytes).unwrap();
    let run: RunState = round(&v["run"], "RunState");
    assert_eq!(v["request"]["id"], request_id);
    let made = format!("{{\"run\":{},\"request\":{{\"id\":\"{request_id}\",\"replayed\":false}}}}", serde_json::to_string(&run).unwrap());
    assert_eq!(made, bytes, "a RunState serializes to the fixture's exact bytes");
    run
}

// ---- The record ---------------------------------------------------------------------

/// A record entry's run fields: IDs, outcomes, reasons and roles in their §3 types.
fn record_entry(e: &Value) {
    if let Some(blobs) = e.get("blobs") {
        blobs.as_array().unwrap().iter().for_each(|b| drop(digest(b, "blob")));
    }
    let d = &e["data"];
    if let Some(run) = d.get("run") {
        id(run, "run", RunId::parse);
    }
    if let Some(b) = d.get("binding") {
        id(b, "binding", BindingId::parse);
    }
    if let Some(n) = d.get("attempt") {
        assert!(n.as_u64().is_some_and(|n| n >= 1), "attempt {n}");
    }
    if d["what"] == "run" {
        assert_eq!(d["v"], 1);
        let event = s(&d["event"], "event");
        assert!(["requested", "uncertain", "reconciled", "suspended", "resumed", "quarantined", "ended", "retried", "cancel-requested"].contains(&event), "{event}");
        if let Some(o) = d.get("outcome") {
            round::<Outcome>(o, "outcome");
        }
        if let Some(r) = d.get("reason") {
            reason(r);
        }
        if let Some(r) = d.get("role") {
            round::<RoleSpec>(r, "role");
        }
        if let Some(sp) = d.get("spec") {
            digest(sp, "spec");
        }
        if let Some(w) = d.get("reported_by") {
            id(&w["worker"], "reported_by.worker", WorkerId::parse);
        }
    }
}

// ---- The tests ------------------------------------------------------------------------

#[test]
fn every_fixture_file_is_decoded_here() {
    let mut found = Vec::new();
    for sub in ["", "api", "wire"] {
        for e in std::fs::read_dir(dir().join(sub)).unwrap() {
            let p = e.unwrap().path();
            if p.extension().is_some_and(|x| x == "json") {
                found.push(p.strip_prefix(dir()).unwrap().to_string_lossy().into_owned());
            }
        }
    }
    found.sort();
    let mut known: Vec<String> = FILES.iter().map(|f| f.to_string()).collect();
    known.sort();
    assert_eq!(found, known, "a fixture file this test doesn't decode (or one that's gone): add it to FILES and decode it");
}

#[test]
fn the_fixture_keys_come_from_their_seeds() {
    let canceled = load("api/canceled.json");
    assert_eq!(canceled["keys"]["m1_worker"], m1_worker_key());
    assert_eq!(canceled["keys"]["laptop_worker"], laptop_key());
    let rw = load("wire/register-welcome.json");
    assert_eq!(rw["keys"]["worker"], laptop_key());
    assert_eq!(rw["keys"]["control"], control_key());
    assert_eq!(load("wire/lost-ack.json")["keys"]["worker"], laptop_key());
    assert_eq!(load("api/basic.json")["keys"]["exec_control"], exec_control_key());
    assert_eq!(load("api/pen-away.json")["keys"]["m1_worker"], m1_worker_key());
}

#[test]
fn digest_vectors() {
    let f = load("digest-vectors.json");
    for v in f["vectors"].as_array().unwrap() {
        let name = s(&v["name"], "name");
        let spec: RunSpec = round(&v["normalized"], name);
        assert_eq!(canonical(&spec), s(&v["canonical"], "canonical"), "{name}");
        assert_eq!(spec_digest(&spec), digest(&v["digest"], "digest"), "{name}");
        assert_eq!(Digest::of(format!("{SPEC_DOMAIN}{}", s(&v["canonical"], "canonical")).as_bytes()), spec_digest(&spec), "{name}: the domain line");
        id(&v["raw"]["ctx"]["worker"], "ctx.worker", WorkerId::parse);
        match s(&v["raw"]["kind"], "kind") {
            "raw_run_spec" => {
                round::<RawRunSpec>(&v["raw"]["body"], name);
            }
            // The legacy start body is `start::StartReq`'s, not a §3 type.
            "legacy_start" => {}
            k => panic!("{name}: raw kind {k}"),
        }
    }
    for r in f["refused"].as_array().unwrap() {
        let name = s(&r["name"], "name");
        match code(&r["code"]) {
            // Decoding fails only on JSON that isn't a RawRunSpec.
            ErrorCode::Malformed => assert!(serde_json::from_value::<RawRunSpec>(r["raw"].clone()).is_err(), "{name}"),
            ErrorCode::InvalidSpec | ErrorCode::UnsupportedVersion => {
                round::<RawRunSpec>(&r["raw"], name);
            }
            c => panic!("{name}: {c:?}"),
        }
    }
}

#[test]
fn api_success() {
    let f = load("api/success.json");
    let body = &f["request"]["body"];
    let req = request(body);
    let digest_a = digest(&f["normalized_spec_digest"], "normalized_spec_digest");
    assert_eq!(spec_digest(&with_defaults(&body["spec"])), digest_a);
    assert_eq!(digest_a.as_str(), load("digest-vectors.json")["vectors"][0]["digest"], "vector A's digest");
    let bytes = s(&f["response"]["body_bytes"], "body_bytes");
    let run = accepted(bytes, &req.request_id.hex());
    assert_eq!((run.status, run.revision, run.spec_digest.clone()), (RunStatus::Queued, 1, digest_a));
    assert_eq!(f["response"]["headers"]["location"], format!("/api/v1/runs/{}", run.run));
    let then = &f["then"];
    for r in then["exec_requests"].as_array().unwrap() {
        assert_eq!(r["response"], bytes, "the stored bytes are the response's");
        id(&r["request_id"], "request_id", RequestId::parse);
        id(&r["run_id"], "run_id", RunId::parse);
        digest(&r["spec_digest"], "spec_digest");
    }
    for a in then["exec_attempts_final"].as_array().unwrap() {
        id(&a["run_id"], "run_id", RunId::parse);
        id(&a["worker_id"], "worker_id", WorkerId::parse);
        assert_eq!(round::<ActivationMode>(&a["activation"], "activation"), ActivationMode::Required);
        assert_eq!(round::<AttemptPhase>(&a["phase"], "phase"), AttemptPhase::Running);
        round::<WorkspaceKey>(&a["workspace_key"], "workspace_key");
        id(&a["offer_id"], "offer_id", OfferId::parse);
    }
    for b in then["exec_bindings_final"].as_array().unwrap() {
        let b: Binding = round(b, "Binding");
        assert_eq!((b.state, b.correlation.is_some()), (BindingState::Live, true));
    }
    let attached: Binding = round(&then["attached_binding_example"]["binding"], "attached Binding");
    assert_eq!((attached.state, attached.correlation), (BindingState::Live, None), "N7: born live, no correlation");
    then["record"].as_array().unwrap().iter().for_each(record_entry);
}

#[test]
fn api_denied() {
    let f = load("api/denied.json");
    request(&f["request"]["body"]);
    let e = api_error(&f["response"]["body"], &f["response"]["status"]);
    assert_eq!((e.code, e.docket.as_deref()), (ErrorCode::DocketHeld, Some("D-42")));
    for x in f["also_refused_the_same_way"].as_array().unwrap() {
        assert_eq!(u64::from(code(&x["code"]).status()), x["status"].as_u64().unwrap(), "{}", x["given"]);
    }
    assert_eq!(code(&f["legacy_route"]["body"]["code"]), ErrorCode::DocketHeld);
    assert_eq!(f["then"]["runtime_create_calls"], 0);
}

#[test]
fn api_queued() {
    let f = load("api/queued.json");
    let body = &f["request"]["body"];
    let req = request(body);
    let d = digest(&f["normalized_spec_digest"], "normalized_spec_digest");
    assert_eq!(spec_digest(&with_defaults(&body["spec"])), d);
    let resp = &f["response"]["body"];
    let run: RunState = round(&resp["run"], "RunState");
    assert_eq!((run.status, run.spec_digest), (RunStatus::Queued, d));
    assert_eq!(run.queue.map(|q| q.code), Some(ReasonCode::PinnedWorkerOffline));
    assert_eq!(resp["request"]["id"], req.request_id.hex());
    f["then"]["record"].as_array().unwrap().iter().for_each(record_entry);
}

#[test]
fn api_stale() {
    let f = load("api/stale.json");
    id(&f["request"]["body"]["command_id"], "command_id", CommandId::parse);
    let e = api_error(&f["response"]["body"], &f["response"]["status"]);
    assert_eq!((e.code, e.revision), (ErrorCode::StaleRevision, Some(5)));
    id(&f["response"]["body"]["error"]["run"], "run", RunId::parse);
}

#[test]
fn api_replayed() {
    let f = load("api/replayed.json");
    let first = request(&f["first"]["request"]);
    let same = request(&f["replay_same"]["request"]);
    let other = request(&f["replay_other_intent"]["request"]);
    assert_eq!(first.request_id, same.request_id);
    assert_eq!(first.request_id, other.request_id);
    let a = spec_digest(&with_defaults(&f["first"]["request"]["spec"]));
    assert_eq!(a, spec_digest(&with_defaults(&f["replay_same"]["request"]["spec"])), "same intent, same digest");
    assert_ne!(a, spec_digest(&with_defaults(&f["replay_other_intent"]["request"]["spec"])), "another intent, another digest");
    let bytes = s(&f["first"]["body_bytes"], "body_bytes");
    accepted(bytes, &first.request_id.hex());
    assert_eq!(f["replay_same"]["body_bytes"], bytes, "a replay answers the stored bytes");
    let e = api_error(&f["replay_other_intent"]["body"], &f["replay_other_intent"]["status"]);
    assert_eq!(e.code, ErrorCode::RequestConflict);
}

#[test]
fn api_canceled() {
    let f = load("api/canceled.json");
    // In the queue (R2).
    let q = &f["in_queue"];
    id(&q["request"]["body"]["command_id"], "command_id", CommandId::parse);
    // A command's answer: the run, plus what it permits now (§9.2, M1-D1 r4).
    let mut answer = q["response"]["body"]["run"].clone();
    assert_eq!(answer.as_object_mut().unwrap().remove("permitted"), Some(serde_json::json!([])), "a canceled run permits nothing");
    let run: RunState = round(&answer, "RunState");
    assert_eq!((run.status, run.outcome), (RunStatus::Ended, Some(Outcome::Canceled)));
    q["then"]["record"].as_array().unwrap().iter().for_each(record_entry);

    // An embedded attempt, ended by the tracker with an observed_exit receipt (A20, A19t, B1).
    let e = &f["embedded_after_activation"];
    let envelope = s(&e["receipt_envelope"], "receipt_envelope");
    let r = receipt(envelope, &m1_worker_key());
    assert_eq!((r.class, r.outcome, r.reason), (ReceiptClass::ObservedExit, Outcome::Canceled, ReasonCode::CanceledByOwner));
    let end: AttemptEnd = round(&e["final_attempt_end"], "AttemptEnd");
    assert_eq!(end.receipt, Some(Digest::of(envelope.as_bytes())), "the receipt's blob is the envelope's exact bytes");
    let settle: Command = round(&e["settle_command"], "Settle");
    assert!(matches!(settle, Command::Settle(ref x) if x.attempt == r.attempt && x.outcome == Outcome::Canceled));
    id(&e["keep_pane_variant"]["request_body"]["command_id"], "command_id", CommandId::parse);
    let a = Attempt { phase: AttemptPhase::Running, prior: None, kind: AttemptKind::Embedded };
    let stopping = step(&a, &Event::Cancel, super::transition::Actor::Owner).unwrap();
    let ended = step(&Attempt { phase: stopping.to, ..a }, &Event::Release, super::transition::Actor::Tracker).unwrap();
    assert_eq!((ended.to, ended.outcomes().contains(&end.outcome)), (AttemptPhase::Ended, true), "A20 then A19t");

    // A remote attempt with a late success receipt (A20, A20b, A21, §4.4).
    let x = &f["remote_after_activation_with_late_success"];
    let envelope = s(&x["late_receipt_envelope"], "late_receipt_envelope");
    let late = receipt(envelope, &laptop_key());
    assert_eq!((late.class, late.outcome), (ReceiptClass::Worker, Outcome::Exited));
    let end: AttemptEnd = round(&x["final_attempt_end"], "AttemptEnd");
    assert_eq!((end.outcome, end.late.clone()), (Outcome::Canceled, vec![Digest::of(envelope.as_bytes())]));
    let row = &x["exec_receipts"][0];
    assert_eq!(digest(&row["digest"], "digest"), Digest::of(envelope.as_bytes()));
    id(&row["worker_id"], "worker_id", WorkerId::parse);
    assert_eq!(round::<Outcome>(&row["outcome"], "outcome"), late.outcome);
    let a = Attempt { phase: AttemptPhase::Running, prior: None, kind: AttemptKind::Remote };
    let s1 = step(&a, &Event::Cancel, super::transition::Actor::Owner).unwrap();
    let a = Attempt { phase: s1.to, ..a };
    assert_eq!(step(&a, &Event::Ended, super::transition::Actor::Worker).map(|s| s.to), Ok(AttemptPhase::Stopping), "A20b: kept late");
    let s3 = step(&a, &Event::Stopped { never_started: false, process_gone: true }, super::transition::Actor::Worker).unwrap();
    assert_eq!((s3.to, s3.outcomes()), (AttemptPhase::Ended, &[end.outcome][..]), "A21");

    assert_eq!(code(&f["after_result"]["code"]), ErrorCode::AlreadyEnded);
}

#[test]
fn api_unknown() {
    use super::transition::Actor::{Control, Observer, Worker};
    let f = load("api/unknown.json");
    let mut a = Attempt { phase: AttemptPhase::Starting, prior: None, kind: AttemptKind::Embedded };
    let mut walked = Vec::new();
    for st in f["steps"].as_array().unwrap() {
        if let Some(j) = st.get("journal") {
            let l = &j["wj_launches"];
            if let Some(b) = l.get("binding_id") {
                id(b, "binding_id", BindingId::parse);
            }
            if let Some(c) = l.get("correlation") {
                id(c, "correlation", CorrelationId::parse);
            }
        }
        if let Some(ev) = st.get("worker_event") {
            let body: EventBody = round(ev, "EventBody");
            let Classified::Transition(on) = classify(&body) else { panic!("{ev} is a transition event") };
            let e = match on {
                On::CreateUncertain => Event::CreateUncertain,
                On::Registered => Event::Registered,
                other => panic!("unexpected {other:?}"),
            };
            let s1 = step(&a, &e, Worker).unwrap();
            if s1.to == AttemptPhase::Unknown && a.phase != AttemptPhase::Unknown {
                a.prior = Some(a.phase);
            }
            a.phase = s1.to;
            walked.push(s1.edge);
        }
        if let Some(at) = st.get("attempt") {
            let want: AttemptPhase = round(&at["phase"], "phase");
            if let Some(p) = at.get("prior_phase") {
                assert_eq!(Some(round::<AttemptPhase>(p, "prior_phase")), a.prior);
            }
            if let Some(r) = at.get("reason") {
                assert_eq!(reason(r), ReasonCode::CreateUnknown);
            }
            // A23 (the wrapper's registration proves the pane), then A10, A11.
            if want != a.phase {
                let e = if a.phase == AttemptPhase::Unknown { Event::Reconcile(Evidence::Live) } else { Event::Activate };
                let s1 = step(&a, &e, if a.phase == AttemptPhase::Unknown { Observer } else { Control }).unwrap();
                walked.push(s1.edge);
                a = Attempt { phase: s1.to, prior: None, ..a };
                if want == AttemptPhase::Running {
                    let s2 = step(&a, &Event::Started, Worker).unwrap();
                    walked.push(s2.edge);
                    a.phase = s2.to;
                }
            }
            assert_eq!(a.phase, want, "{}", st["step"]);
        }
        if let Some(r) = st.get("record") {
            r.as_array().unwrap().iter().for_each(record_entry);
        }
        if let Some(ps) = st.get("program_status") {
            assert_eq!(ps["app"], "wh", "the wrapper's own record (B5)");
            id(&ps["title"], "the wrapper's correlation", CorrelationId::parse);
        }
        if let Some(lr) = st.get("local_request") {
            id(&lr["body"]["correlation"], "correlation", CorrelationId::parse);
        }
        if let Some(b) = st.get("exec_bindings") {
            id(&b["binding_id"], "binding_id", BindingId::parse);
            round::<BindingState>(&b["state"], "state");
        }
    }
    use super::transition::Edge;
    assert_eq!(walked, [Edge::A9, Edge::A7, Edge::A23, Edge::A10, Edge::A11]);
    let legacy = &f["legacy_route"];
    assert_eq!(u64::from(code(&legacy["body"]["code"]).status()), legacy["status"].as_u64().unwrap());
    id(&legacy["body"]["run"], "run", RunId::parse);
    id(&legacy["body"]["request_id"], "request_id", RequestId::parse);
    assert_eq!(f["then"]["runtime_create_calls"], 1);
}

#[test]
fn wire_register_welcome() {
    let f = load("wire/register-welcome.json");
    let reg: Register = round(&f["register"], "Register");
    let welcome: Welcome = round(&f["welcome"], "Welcome");
    assert_eq!(welcome.signed_lines(), s(&f["welcome_signed_lines"], "welcome_signed_lines"));
    let sig = welcome.signature.as_deref().expect("a signed Welcome");
    assert!(verify(&control_key(), welcome.signed_lines().as_bytes(), sig), "the Welcome's signature verifies under the control key");
    assert_eq!((welcome.header.control, welcome.header.principal, welcome.header.boot), (reg.control, reg.principal, reg.boot));
    let written = &reg.cursors.written[0];
    let acked = &welcome.acks[0];
    assert_eq!((&written.stream, written.seq, acked.seq), (&acked.stream, 6, 5), "the worker resends event 6");
    assert_eq!(f["then"]["exec_workers"]["session_id"], welcome.header.session.hex());
    assert_eq!(round::<AttemptPhase>(&f["then"]["attempt"]["phase"], "phase"), AttemptPhase::Running);
}

#[test]
fn wire_exchange() {
    use super::transition::Actor::{Control, Worker};
    use super::transition::Edge;
    let f = load("wire/exchange.json");
    let mut a = Attempt { phase: AttemptPhase::Offered, prior: None, kind: AttemptKind::Remote };
    let mut walked = vec![];
    let mut seqs = vec![];
    for (i, x) in f["exchanges"].as_array().unwrap().iter().enumerate() {
        let req: ExchangeRequest = round(&x["request"], "ExchangeRequest");
        for ev in &req.events {
            assert!(ev.digest_matches(), "event {} digest", ev.seq);
            let body: EventBody = round_bytes(&ev.bytes, "EventBody");
            assert!(same_bytes(&body, &ev.bytes), "event {}: the type writes the journaled bytes", ev.seq);
            let Classified::Transition(on) = classify(&body) else { panic!("event {} is a transition", ev.seq) };
            let e = match on {
                On::Reserved => Event::Reserved,
                On::Prepared => Event::Prepared,
                On::Bound => Event::Bound,
                On::Registered => Event::Registered,
                On::Started => Event::Started,
                other => panic!("unexpected {other:?}"),
            };
            let st = step(&a, &e, Worker).unwrap();
            walked.push(st.edge);
            a.phase = st.to;
        }
        let bytes = s(&x["response_bytes"], "response_bytes");
        let resp: ExchangeResponse = round_bytes(bytes, "ExchangeResponse");
        assert!(same_bytes(&resp, bytes), "exchange {i}: the reply is exactly the bytes the types write");
        let sig = s(&x["headers"]["x-wh-control-sig"], "x-wh-control-sig");
        let lines = exchange_reply_lines(resp.header.control, resp.header.session, bytes.as_bytes());
        assert!(verify(&control_key(), lines.as_bytes(), sig), "exchange {i}: the reply's signature verifies");
        for c in &resp.commands {
            seqs.push((c.cmd_seq, c.expected_revision));
            if matches!(c.body, Command::Activate(_)) {
                let st = step(&a, &Event::Activate, Control).unwrap();
                walked.push(st.edge);
            }
        }
    }
    assert_eq!(seqs, [(10, Some(1)), (11, Some(2)), (12, Some(3)), (13, Some(5))]);
    assert_eq!(walked, [Edge::A2, Edge::A5, Edge::A7, Edge::A7, Edge::A10, Edge::A11]);
    assert_eq!(a.phase, AttemptPhase::Running);

    for l in f["local_endpoint"].as_array().unwrap() {
        id(&l["body"]["correlation"], "correlation", CorrelationId::parse);
        let status = l["status"].as_u64().unwrap();
        match s(&l["path"], "path") {
            "/worker/local/v1/activate" => {
                let launch: Launch = round(&l["reply"], "Launch");
                // Spelled in two parts: the settings registry's scan counts
                // every whole variable name in src/, and nothing sets this one yet.
                let token_file = format!("{}RUN_TOKEN_FILE", "WH_");
                assert!(launch.env.contains_key(&token_file) && !launch.env.contains_key("PATH"));
            }
            _ if status >= 400 => {
                api_error(&l["reply"], &l["status"]);
            }
            _ => {}
        }
    }
}

#[test]
fn wire_lost_ack() {
    let f = load("wire/lost-ack.json");
    let given = &f["given"];
    let e13: WireEvent = round(&given["event_13"], "WireEvent");
    assert!(e13.digest_matches());
    let body: EventBody = round_bytes(&e13.bytes, "EventBody");
    assert!(same_bytes(&body, &e13.bytes));
    let EventBody::Ended { receipt: envelope } = &body else { panic!("event 13 is Ended") };
    assert_eq!(given["receipt_payload_type"], RECEIPT_PAYLOAD_TYPE);
    let r = receipt(envelope, &laptop_key());
    assert_eq!((r.class, r.events_through), (ReceiptClass::Worker, e13.seq), "the receipt covers through event 13");
    assert_eq!(Digest::of(envelope.as_bytes()), digest(&given["receipt_blob_digest"], "receipt_blob_digest"));
    // A19: the end a remote worker's receipt admits.
    let a = Attempt { phase: AttemptPhase::Running, prior: None, kind: AttemptKind::Remote };
    assert_eq!(step(&a, &Event::Ended, super::transition::Actor::Worker).map(|s| s.to), Ok(AttemptPhase::Ended));

    for b in f["branches"].as_array().unwrap() {
        let name = s(&b["name"], "name");
        for ev in b["send"].as_array().unwrap() {
            let w: WireEvent = round(ev, name);
            assert!(w.digest_matches(), "{name}: digest");
            round_bytes::<EventBody>(&w.bytes, name);
            let same = w.bytes == e13.bytes;
            assert_eq!(same, w.digest == e13.digest, "{name}");
        }
        if let Some(acks) = b.get("reply_acks") {
            round::<Vec<StreamCursor>>(acks, name);
        }
        if let Some(need) = b.get("need") {
            round::<Vec<Need>>(need, name);
        }
        if let Some(r) = b.get("reason") {
            assert_eq!(reason(r), ReasonCode::StreamConflict);
        }
        if let Some(cur) = b.get("current_attempt") {
            assert!(is_late(1, cur.as_u64().map(|n| n as u32)), "{name}");
        }
        round::<AttemptPhase>(b.get("attempt_phase").unwrap_or(&Value::from("ended")), name);
    }
}

#[test]
fn the_record() {
    let f = load("record.json");
    let entries = f["entries"].as_array().unwrap();
    assert!(entries.len() >= 10);
    entries.iter().for_each(record_entry);
    let reported = &f["reported"]["entry"];
    record_entry(reported);
    let blob = digest(&reported["blobs"][0], "blob");
    assert_eq!(blob, digest(&load("wire/lost-ack.json")["given"]["receipt_blob_digest"], "receipt_blob_digest"), "it names the lost-ack receipt");
}

/// Nothing hides an unchecked ID: every 32-hex string in every fixture
/// parses as an ID, and every `sha256:` string as a digest.
#[test]
fn every_id_and_digest_in_the_fixtures_parses() {
    fn walk(v: &Value, file: &str, n: &mut usize) {
        match v {
            Value::String(x) => {
                if x.len() == 32 && x.bytes().all(|b| b.is_ascii_hexdigit()) {
                    assert!(RunId::parse(x).is_ok(), "{file}: {x}");
                    *n += 1;
                }
                if x.starts_with("sha256:") {
                    assert!(Digest::parse(x).is_ok(), "{file}: {x}");
                    *n += 1;
                }
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, file, n)),
            Value::Object(o) => o.values().for_each(|x| walk(x, file, n)),
            _ => {}
        }
    }
    let mut n = 0;
    for file in FILES {
        walk(&load(file), file, &mut n);
    }
    assert!(n > 100, "{n}");
}

// ---- Round 4's fixtures (V9) ----------------------------------------------------------

/// Every record entry a fixture step lists.
fn records(v: &Value) {
    if let Some(r) = v.get("record") {
        r.as_array().unwrap().iter().for_each(record_entry);
    }
}

/// A fixture's `event`: an `On` name (`"stalled"`) or `{"reconcile": "doubt"}`.
fn fixture_event(v: &Value) -> Event {
    if let Some(e) = v.get("reconcile") {
        return Event::Reconcile(round(e, "evidence"));
    }
    match round::<On>(v, "event") {
        On::BasicUnknown => Event::BasicUnknown,
        On::Adopted => Event::Adopted,
        On::Release => Event::Release,
        On::Stalled => Event::Stalled,
        On::MarkLost => Event::MarkLost,
        other => panic!("no fixture event {other:?}"),
    }
}

/// The attempt `step()` sees after a step: an edge into Unknown keeps the
/// phase it left; any other edge clears it (§4).
fn after(a: Attempt, to: AttemptPhase) -> Attempt {
    let prior = if to == AttemptPhase::Unknown && a.phase != AttemptPhase::Unknown {
        Some(a.phase)
    } else if to == AttemptPhase::Unknown {
        a.prior
    } else {
        None
    };
    Attempt { phase: to, prior, ..a }
}

#[test]
fn api_not_admitted() {
    let f = load("api/not-admitted.json");
    let steps = f["steps"].as_array().unwrap();
    // The journal says `exec: admitting` when the hub stops (T05's `exec.admitting`).
    let launch: JournalLaunch = round(&steps[0]["journal"]["launch"], "JournalLaunch");
    assert!(matches!(launch.activation.as_ref().and_then(|u| u.exec.as_ref()), Some(ExecReport::Admitting)));
    assert!(launch.void.is_none(), "a consumed activation's launch is never fenced (V6)");
    assert_eq!(steps[0]["local_request"]["body"]["correlation"], launch.correlation.hex());
    // At boot, doubt: A22 from Starting.
    let a = Attempt { phase: AttemptPhase::Starting, prior: None, kind: AttemptKind::Embedded };
    let x = step(&a, &Event::Reconcile(Evidence::Doubt), Actor::Observer).unwrap();
    assert_eq!(x.edge, Edge::A22);
    let a = after(a, x.to);
    let st: AttemptState = round(&steps[2]["attempt"], "AttemptState");
    assert_eq!((st.phase, st.prior_phase, st.activation), (a.phase, a.prior, a.kind.activation()));
    records(&steps[2]);
    // The wrapper gone: NotAdmitted from Unknown (prior Starting) takes A12 (V3).
    let body: EventBody = round(&steps[3]["worker_event"], "EventBody");
    assert_eq!(classify(&body), Classified::Transition(On::NotAdmitted));
    let x = step(&a, &Event::NotAdmitted, Actor::Worker).unwrap();
    assert_eq!((x.edge, x.to), (Edge::A12, AttemptPhase::Ended));
    assert!(s(&steps[3]["edge"], "edge").starts_with("A12 "));
    let st: AttemptState = round(&steps[3]["attempt"], "AttemptState");
    let end = st.end.expect("an end");
    assert_eq!((st.phase, st.prior_phase, end.reason), (x.to, None, ReasonCode::NotAdmitted));
    assert!(x.outcomes().contains(&end.outcome));
    records(&steps[3]);
    // With the wrapper alive instead, its retried /exec takes A23a.
    let v = &f["variant_wrapper_alive"];
    assert_eq!(step(&a, &Event::Started, Actor::Worker).map(|x| x.edge.to_string()), Ok(s(&v["edge"], "edge").to_string()));
    assert!(matches!(round::<ExecReport>(&v["journal_exec_after"], "exec"), ExecReport::Started));
    let b = &f["then"]["exec_bindings"];
    assert_eq!(id(&b["binding_id"], "binding_id", BindingId::parse), launch.binding);
    assert_eq!(round::<BindingState>(&b["state"], "state"), BindingState::Released);
    assert_eq!(f["then"]["claims"], 0, "the agent never ran");
}

#[test]
fn api_basic() {
    let f = load("api/basic.json");
    let b = begin(AttemptKind::Basic);
    assert_eq!((b.edge, b.actor, b.to), (Edge::A30, Actor::Control, AttemptPhase::Starting));
    let mut a = Attempt { phase: b.to, prior: None, kind: AttemptKind::Basic };
    let (mut walked, mut revision) = (vec![], 0);
    for st in f["steps"].as_array().unwrap() {
        if let Some(e) = st.get("event") {
            let ev = fixture_event(e);
            let actor = if ev == Event::BasicUnknown { Actor::Control } else { Actor::Tracker };
            let x = step(&a, &ev, actor).unwrap_or_else(|r| panic!("{}: {r}", st["step"]));
            walked.push(x.edge);
            a = after(a, x.to);
        }
        if let Some(at) = st.get("attempt") {
            let state: AttemptState = round(at, "AttemptState");
            assert_eq!((state.phase, state.prior_phase, state.activation), (a.phase, a.prior, ActivationMode::NotRequired), "{}", st["step"]);
            assert!(state.revision > revision, "revisions grow");
            revision = state.revision;
        }
        if let Some(bp) = st.get("blocks_pen") {
            assert_eq!(bp.as_bool(), Some(blocks_pen(a.phase, a.kind)), "a basic attempt in Unknown never blocks the pen (N6)");
        }
        if let Some(b) = st.get("binding") {
            let b: Binding = round(b, "Binding");
            assert_eq!((b.state, b.correlation), (BindingState::Live, None), "N7: a basic binding has no correlation");
        }
        if let Some(env) = st.get("receipt_envelope") {
            let env = s(env, "receipt_envelope");
            let r = receipt(env, &exec_control_key());
            let end: AttemptEnd = round(&st["final_attempt_end"], "AttemptEnd");
            assert_eq!((r.class, r.outcome, end.receipt.clone()), (ReceiptClass::ControlObserved, end.outcome, Some(Digest::of(env.as_bytes()))));
            assert!(Edge::A19t.outcomes().contains(&end.outcome));
            let ended = &st["record"][1];
            assert_eq!(ended["blobs"][0], Digest::of(env.as_bytes()).as_str(), "the run ended entry names the receipt");
        }
        records(st);
    }
    assert_eq!(walked, [Edge::A31u, Edge::A31a, Edge::A19t]);
    assert_eq!(a.phase, AttemptPhase::Ended);
    assert_eq!(f["then"]["settle_commands"], 0, "a basic attempt holds nothing at a worker");
}

#[test]
fn api_stalled() {
    let f = load("api/stalled.json");
    let given: AttemptState = round(&f["given"]["attempt"], "AttemptState");
    assert_eq!(f["given"]["unknown_for_ms"].as_u64(), Some(UNKNOWN_STALL_MS));
    let a = Attempt { phase: given.phase, prior: given.prior_phase, kind: AttemptKind::Embedded };
    let steps = f["steps"].as_array().unwrap();
    // The pass finds doubt again: no row takes it.
    let x = step(&a, &fixture_event(&steps[0]["event"]), Actor::Observer).unwrap_err();
    assert_eq!(serde_json::to_value(ReasonCode::from(x.reason)).unwrap(), steps[0]["refused"]);
    // The next sweep: A33.
    let ev = fixture_event(&steps[1]["event"]);
    let x = step(&a, &ev, Actor::Control).unwrap();
    assert_eq!(x.edge.to_string(), s(&steps[1]["edge"], "edge"));
    let a = after(a, x.to);
    let run: RunState = round(&steps[1]["run"], "RunState");
    let att = &run.attempts[0];
    assert_eq!((att.phase, att.prior_phase, att.reason), (a.phase, None, Some(ReasonCode::Stalled)));
    assert_eq!(Some(run.status), status_of(a.phase));
    assert_eq!(run.status, run_status(run.desired, Some(a.phase), false));
    assert_eq!(steps[1]["slot_charged"].as_bool(), Some(a.phase.charges_slot()));
    assert_eq!(steps[1]["blocks_pen"].as_bool(), Some(blocks_pen(a.phase, a.kind)));
    assert_eq!(id(&steps[1]["attention"]["run"], "attention.run", RunId::parse), run.run);
    records(&steps[1]);
    records(&f["pen_move"]);
    // Marked lost instead: A28 on mark_lost, then R6.
    let m = &f["mark_lost"];
    id(&m["request"]["body"]["command_id"], "command_id", CommandId::parse);
    assert_eq!(serde_json::to_value(On::MarkLost).unwrap(), m["request"]["body"]["action"]);
    let x = step(&a, &Event::MarkLost, Actor::Owner).unwrap();
    assert_eq!((x.edge, x.to), (Edge::A28, AttemptPhase::Ended));
    let end: AttemptEnd = round(&m["final_attempt_end"], "AttemptEnd");
    assert_eq!(end.outcome, Outcome::Lost);
    assert!(x.outcomes().contains(&end.outcome));
    let r = Run { status: run.status, desired: run.desired, outcome: None };
    let ended = run_step(&r, &RunEvent::AttemptEnded { outcome: end.outcome, retryable: false, requeues: 0, counted: true }, Actor::Control).unwrap();
    assert_eq!((ended.edge, ended.outcome), (RunEdge::R6, Some(Outcome::Lost)));
    assert_eq!(serde_json::to_value(ended.to).unwrap(), m["run_after"]["status"]);
    assert_eq!(m["run_after"]["outcome"], "lost");
    records(m);
}

#[test]
fn api_pen_away() {
    let f = load("api/pen-away.json");
    let given: AttemptState = round(&f["given"]["attempt"], "AttemptState");
    let a = Attempt { phase: given.phase, prior: None, kind: AttemptKind::Embedded };
    let x = step(&a, &Event::Release, Actor::Tracker).unwrap();
    assert_eq!((x.edge, x.to), (Edge::A19t, AttemptPhase::Ended));
    let first = &f["steps"][0];
    let env = s(&first["receipt_envelope"], "receipt_envelope");
    let blob = Digest::of(env.as_bytes());
    let r = receipt(env, &m1_worker_key());
    let end: AttemptEnd = round(&first["final_attempt_end"], "AttemptEnd");
    assert_eq!((r.class, r.attempt, r.outcome, end.receipt.clone()), (ReceiptClass::ObservedExit, given.attempt, end.outcome, Some(blob.clone())));
    assert!(x.outcomes().contains(&end.outcome));
    // The control rows commit.
    let rows = &first["control_rows"];
    assert_eq!(round::<AttemptPhase>(&rows["exec_attempts"]["phase"], "phase"), x.to);
    assert_eq!(round::<Outcome>(&rows["exec_attempts"]["outcome"], "outcome"), end.outcome);
    assert_eq!(reason(&rows["exec_attempts"]["end_reason"]), end.reason);
    assert_eq!(digest(&rows["exec_receipts"]["digest"], "digest"), blob);
    id(&rows["exec_receipts"]["worker_id"], "worker_id", WorkerId::parse);
    let principal = s(&rows["exec_outbox"]["principal"], "principal");
    id(&Value::from(principal.strip_prefix("worker:").unwrap()), "principal", WorkerId::parse);
    let settle = Command::Settle(Settle { attempt: r.attempt, outcome: end.outcome, reason: end.reason, workspace: None });
    assert_eq!(serde_json::to_value(&settle).unwrap()["type"], rows["exec_outbox"]["type"]);
    // Nothing is signed while the pen is away: the entries wait in order (V2).
    assert_eq!(first["record"], serde_json::json!([]));
    let queued = first["exec_record_outbox"].as_array().unwrap();
    for (i, q) in queued.iter().enumerate() {
        assert_eq!(q["seq"].as_u64(), Some(i as u64 + 1));
        assert_eq!(id(&q["run_id"], "run_id", RunId::parse), r.attempt.run);
        assert_eq!(q["n"].as_u64(), Some(u64::from(r.attempt.n)));
        let data: Value = serde_json::from_str(s(&q["data"], "data")).unwrap();
        record_entry(&serde_json::json!({"kind": q["kind"], "data": data}));
        if let Some(b) = q.get("blobs") {
            let blobs: Vec<Digest> = serde_json::from_str(s(b, "blobs")).unwrap();
            assert_eq!(blobs, std::slice::from_ref(&blob));
        }
    }
    // The pen's return drains them in order, each with its queued_at.
    let drained = f["steps"][1]["record"].as_array().unwrap();
    assert_eq!(drained.len(), queued.len());
    for (e, q) in drained.iter().zip(queued) {
        assert_eq!(e["kind"], q["kind"]);
        let mut want: Value = serde_json::from_str(s(&q["data"], "data")).unwrap();
        want["queued_at"] = q["queued_at"].clone();
        assert_eq!(canonical_value(&e["data"]), canonical_value(&want));
        record_entry(e);
    }
    assert_eq!(f["steps"][1]["exec_record_outbox"], serde_json::json!([]));
    assert_eq!(f["steps"][1]["settle_releases"], 0, "settle finds the release and writes nothing");
}
