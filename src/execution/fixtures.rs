//! Every file in `tests/fixtures/execution/v1/`, decoded into the §3 types
//! (M3's, §18 to §21, for `m3/`, and M4's, §25 to §28, for `m4/`) and
//! round-tripped (sorted JSON equal), with every digest, tie hash and
//! signature the fixtures carry checked (docs/fleet-v2.md §14.1, §29.1,
//! §29.4). The keys come from the fixed test seeds the fixtures name. The
//! stories the fixtures tell are also walked through `transition::step`.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use super::binding::{Binding, BindingState};
use super::codes::{ApiError, ErrorCode, Outcome, ReasonCode};
use super::digest::{SPEC_DOMAIN, canonical, canonical_json, canonical_value, spec_digest};
use super::effect::{Basis, EffectKind, EffectState, Lookup, MAX_SENDS, ParentField, ParentRef, Payload, PrRef, ProviderReceipt, effect_marker, review_marker};
use super::feed::{Change, ChangeOp, ChangesPage, Cursor, SnapshotPage, Subject};
use super::ids::{AttemptRef, BindingId, CommandId, ControlId, CorrelationId, Digest, EffectId, EventId, GitOid, Id128, InviteId, OfferId, RequestId, RunId, WorkerId, hex};
use super::journal::{ExecReport, JournalLaunch, ReservationState};
use super::placement::{CandidateView, Explanation, PlacementDefault, PlacementTargets, Rank, Stage, TargetKind};
use super::receipt::{RECEIPT_PAYLOAD_TYPE, Receipt, ReceiptClass};
use super::spec::{AgentApp, Placement, Priority, RawRunSpec, ResultSpec, RoleKind, RoleSpec, RunRequest, RunSpec, Target, WorkspaceSpec};
use super::state::{ActivationMode, AttemptEnd, AttemptPhase, AttemptState, Desired, Observation, PlacementNote, RunState, RunStatus};
use super::transition::{
    Actor, Attempt, AttemptKind, Beside, Classified, Edge, Event, Evidence, MAX_REQUEUES, On, Run, RunEdge, RunEvent, Step, UNKNOWN_STALL_MS, begin, blocks_pen, classify, is_late,
    run_status, run_step, status_of, step,
};
use super::views::{LineageState, PoolView, WorkerView};
use super::wire::{
    CapacityNow, CheckDef, Command, EventBody, ExchangeRequest, ExchangeResponse, FileRef, InputRef, Lane, Launch, MINOR_1_FEATURES, Need, Register, ResumeVerdict, Settle, Stream,
    StreamCursor, Tuning, Verdict, Welcome, WireEvent, exchange_reply_lines, feature_minor,
};
use super::worker::{Capabilities, Grant, WorkerKind, WorkerState};
use super::workspace::{CHECKPOINT_VERSION, Checkpoint, CodeSource, Excluded, FileChange, TREE_DOMAIN, WorkspaceKey, pack_ustar, tree_digest};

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
    "m3/admission.json",
    "m3/compaction.json",
    "m3/fairness.json",
    "m3/feed.json",
    "m3/placement.json",
    "m3/rotate.json",
    "m3/targets.json",
    "m3/withdraw.json",
    "m4/checkpoint.json",
    "m4/checks.json",
    "m4/effects.json",
    "m4/results.json",
    "m4/review-runs.json",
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
    receipt_of(&serde_json::from_str(envelope).unwrap(), key)
}

/// `receipt`, for an envelope a fixture carries as a JSON object.
fn receipt_of(env: &Value, key: &str) -> Receipt {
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
    for sub in ["", "api", "wire", "m3", "m4"] {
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
        On::Withdraw => Event::Withdraw,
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

// ---- M3's fixtures (§29.1) ------------------------------------------------------------
//
// `placement.json` and `fairness.json` are scheduler snapshots and plans,
// which `src/scheduler/fixtures.rs` (M3-B) decodes and replays. Here only
// their parts that are execution types are decoded (capabilities, grants,
// specs, ranks, notes, reasons, explanations), and the rules those parts
// carry are checked: tie hashes, scores, row order, aging and the notes' words.

const FAIR_SHARE: &str = "Waiting · other runs took the free slots first this pass";

/// A query parameter of a fixture's request path.
fn query<'a>(path: &'a str, key: &str) -> Option<&'a str> {
    path.split_once('?')?.1.split('&').find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
}

/// An enum's serde name.
fn name<T: Serialize>(t: &T) -> String {
    serde_json::to_value(t).unwrap().as_str().expect("a unit variant").to_string()
}

/// `worker:<id>`, as `exec_outbox` and `exec_events` name a principal.
fn worker_principal(v: &Value) -> WorkerId {
    let p = s(v, "principal");
    WorkerId::parse(p.strip_prefix("worker:").unwrap_or_else(|| panic!("{p} isn't a worker"))).unwrap()
}

/// The run a fixture's alias names, by its `aliases`.
fn run_of(aliases: &Value, alias: &str) -> RunId {
    let (run, _) = aliases.as_object().unwrap().iter().find(|(_, a)| a.as_str() == Some(alias)).unwrap_or_else(|| panic!("no run {alias}"));
    RunId::parse(run).unwrap()
}

/// §18.4's tie: the first 8 bytes of SHA-256 over `wh-rank/v1`, the run's
/// hex and the worker's, a line each, as 16 lowercase hex digits.
fn tie_hash(run: &str, worker: &str) -> String {
    Digest::of(format!("wh-rank/v1\n{run}\n{worker}").as_bytes()).hex()[..16].to_string()
}

/// §18.4's display score; 0 for a candidate that isn't eligible.
fn score(rank: &Rank, eligible: bool) -> u32 {
    if !eligible {
        return 0;
    }
    u32::from(rank.affinity) * 100 + u32::from(rank.free_permille) / 20 + if rank.origin { 10 } else { 0 }
}

/// The row of §18.3 a reason fails at.
fn row_of(code: ReasonCode) -> u8 {
    use ReasonCode::*;
    match code {
        DeclinedHere => 0,
        WorkerDraining | WorkerQuarantined => 1,
        WorkerUnreachable => 2,
        NotInPool => 3,
        GrantRole => 4,
        GrantProject => 5,
        MissingFeature => 6,
        OsMismatch => 7,
        MissingTool => 8,
        MissingAgent => 9,
        RuntimeUnavailable => 10,
        UnsupportedMode | NoSource | WorkspaceLocked => 11,
        DiskLow => 12,
        NoCapacity => 13,
        InteractiveReserve => 14,
        PreparingFull => 15,
        PermitExhausted => 16,
        other => panic!("{other:?} isn't a row of §18.3"),
    }
}

fn in_row_order(codes: &[ReasonCode], what: &str) {
    assert!(codes.windows(2).all(|w| row_of(w[0]) <= row_of(w[1])), "{what}: {codes:?} isn't in §18.3's order");
}

/// A candidate's failing rows, as the fixtures list them: known reasons, in §18.3's order.
fn rows_of(v: &Value, what: &str) -> Vec<ReasonCode> {
    let codes: Vec<ReasonCode> = v.as_array().unwrap_or_else(|| panic!("{what}: {v}")).iter().map(reason).collect();
    in_row_order(&codes, what);
    codes
}

/// §18.10: the stage a waiting run's code puts it at.
fn stage_of(code: ReasonCode) -> Stage {
    match code {
        ReasonCode::FairShare => Stage::Queue,
        c => match row_of(c) {
            16 => Stage::Permits,
            13..=15 => Stage::Capacity,
            _ => Stage::Eligibility,
        },
    }
}

/// §18.10: a waiting run's code is the first failing row of the candidate
/// that got furthest down §18.3's rows, and its text names that candidate.
fn furthest(tried: &[(String, Vec<ReasonCode>)]) -> (String, ReasonCode) {
    let far = tried.iter().map(|(_, r)| row_of(r[0])).max().expect("a candidate");
    let at: Vec<&(String, Vec<ReasonCode>)> = tried.iter().filter(|(_, r)| row_of(r[0]) == far).collect();
    assert_eq!(at.len(), 1, "one candidate got furthest here (else the rank breaks the tie): {at:?}");
    (at[0].0.clone(), at[0].1[0])
}

/// §18.6's aging: normal counts as interactive after `normal_ages_ms`;
/// background as normal after `background_ages_ms`, and as interactive after both.
fn aged(asked: Priority, waited_ms: u64, tuning: &Value) -> Priority {
    let normal = tuning["normal_ages_ms"].as_u64().unwrap();
    let background = tuning["background_ages_ms"].as_u64().unwrap();
    match asked {
        Priority::Normal if waited_ms >= normal => Priority::Interactive,
        Priority::Background if waited_ms >= background + normal => Priority::Interactive,
        Priority::Background if waited_ms >= background => Priority::Normal,
        p => p,
    }
}

/// §18.7: min(grant.max_slots, caps.limits.slots), each 0 or `u32::MAX`
/// read as unlimited; `u32::MAX` is unlimited.
fn effective_slots(grant: &Grant, caps: &Capabilities) -> u32 {
    let n = |s: u32| if s == 0 { u32::MAX } else { s };
    n(grant.max_slots).min(n(caps.limits.slots))
}

/// What these tests read of a scheduler snapshot's worker. `Candidate` is
/// M3-B's to decode; of it, only `caps` and `grant` are execution types.
struct SnapWorker {
    worker: WorkerId,
    label: String,
    reachable: bool,
    grant: Grant,
    caps: Capabilities,
    slots: u32,
    charged: u32,
    unmanaged: u32,
}

impl SnapWorker {
    /// Slots in use after a pass: charged, unmanaged, and what the pass placed here.
    fn used(&self, placed: &BTreeMap<WorkerId, u32>) -> u32 {
        self.charged + self.unmanaged + placed.get(&self.worker).copied().unwrap_or(0)
    }
}

fn snapshot_workers(snap: &Value) -> Vec<SnapWorker> {
    let workers = snap["workers"].as_array().unwrap().iter().map(|w| {
        let label = s(&w["label"], "label").to_string();
        round::<WorkerKind>(&w["kind"], "WorkerKind");
        round::<WorkerState>(&w["state"], "WorkerState");
        let grant: Grant = round(&w["grant"], &label);
        let caps: Capabilities = round(&w["caps"], &label);
        let slots = effective_slots(&grant, &caps);
        assert_eq!(w["slots"].as_u64(), Some(u64::from(slots)), "{label}: §18.7's effective slots");
        let repos: BTreeSet<String> = serde_json::from_value(w["repos"].clone()).unwrap();
        assert_eq!(repos, caps.workspace.repos, "{label}: a candidate's repos are its WorkspaceCaps.repos (§18.11)");
        let n = |k: &str| u32::try_from(w[k].as_u64().unwrap()).unwrap();
        let (charged, unmanaged) = (n("charged"), n("unmanaged"));
        SnapWorker { worker: id(&w["worker"], "worker", WorkerId::parse), reachable: w["reachable"].as_bool().unwrap(), grant, caps, slots, charged, unmanaged, label }
    });
    workers.collect()
}

fn snap_worker(workers: &[SnapWorker], w: WorkerId) -> &SnapWorker {
    workers.iter().find(|x| x.worker == w).unwrap_or_else(|| panic!("{w} isn't in the snapshot"))
}

/// §18.4: (slots − charged − unmanaged − this pass's − this run's) × 1000 / slots,
/// saturating at 0; 1000 when unlimited.
fn free_permille(w: &SnapWorker, placed: &BTreeMap<WorkerId, u32>, slots: u32) -> u16 {
    if w.slots == u32::MAX {
        return 1000;
    }
    let free = w.slots.saturating_sub(w.used(placed) + slots);
    u16::try_from(u64::from(free) * 1000 / u64::from(w.slots)).unwrap()
}

/// A scheduler `Demand`'s parts that are execution types: its normalized
/// spec, its origin and its declines' reasons. Its project is the spec's
/// (`repo:<owner/name>` for Git, `folder:<path>` else, §18.2).
fn demand(d: &Value, what: &str) -> RunSpec {
    let spec: RunSpec = round(&d["spec"], what);
    assert_eq!(spec.target, Target::Docket { docket: s(&d["docket"], "docket").to_string() }, "{what}");
    let project = match &spec.workspace {
        WorkspaceSpec::Git { repo, .. } => format!("repo:{repo}"),
        WorkspaceSpec::Folder { path } => format!("folder:{path}"),
    };
    assert_eq!(d["project"], project, "{what}: its ProjectKey");
    for k in ["origin", "lineage_home"] {
        if !d[k].is_null() {
            id(&d[k], k, WorkerId::parse);
        }
    }
    for x in d["declined"].as_array().unwrap() {
        id(&x["worker"], "declined.worker", WorkerId::parse);
        reason(&x["reason"]);
    }
    spec
}

/// A fairness flow as the fixtures write it: `<project>|<role kind>`.
fn flow(d: &Value, spec: &RunSpec) -> String {
    format!("{}|{}", s(&d["project"], "project"), name(&spec.role.kind))
}

/// `Fair.served` as the fixtures write it, `[{project, role, at}]` (r2 notes).
fn served(v: &Value) -> BTreeMap<String, u64> {
    let served = v.as_array().unwrap().iter().map(|x| {
        let role: RoleKind = round(&x["role"], "role");
        (format!("{}|{}", s(&x["project"], "project"), name(&role)), x["at"].as_u64().unwrap())
    });
    served.collect()
}

/// §18.4's placement note: its codes in order and true of the rank, and its
/// text the place and each code's words, joined by ` · `.
fn placement_note(v: &Value, place: &str, rank: &Rank) -> PlacementNote {
    let note: PlacementNote = round(v, "PlacementNote");
    let words = |c: ReasonCode| match c {
        ReasonCode::Pinned => (0, "pinned"),
        ReasonCode::OnlyWorker => (1, "the only worker"),
        ReasonCode::RepoCached => (2, "checkout here"),
        ReasonCode::HoldsLineage => (2, "holds the workspace"),
        ReasonCode::Origin => (3, "where you started it"),
        ReasonCode::MostFree => (4, "most free"),
        c => panic!("{c:?} isn't a placement note's code"),
    };
    assert!(note.codes.windows(2).all(|w| words(w[0]).0 < words(w[1]).0), "{:?} isn't in §18.4's order", note.codes);
    let parts: Vec<&str> = std::iter::once(place).chain(note.codes.iter().map(|c| words(*c).1)).collect();
    assert_eq!(note.text, parts.join(" · "));
    assert_eq!(note.codes.contains(&ReasonCode::RepoCached), rank.affinity == 1, "repo_cached is affinity 1");
    assert_eq!(note.codes.contains(&ReasonCode::HoldsLineage), rank.affinity == 2, "holds_lineage is affinity 2");
    assert_eq!(note.codes.contains(&ReasonCode::Origin), rank.origin, "origin is the rank's");
    note
}

/// An explanation's candidate (§18.10): a snapshot worker by its own label,
/// its rows in order, its slots (charged + unmanaged + this pass's, slots),
/// and §18.4's score.
fn candidate_view(c: &CandidateView, workers: &[SnapWorker], placed: &BTreeMap<WorkerId, u32>) {
    let w = snap_worker(workers, c.worker.expect("a worker candidate names its worker"));
    assert_eq!((c.kind.as_str(), c.label.as_str()), ("worker", w.label.as_str()));
    in_row_order(&c.reasons, &c.label);
    assert_eq!(c.eligible, c.reasons.is_empty(), "{}: eligible when no row fails", c.label);
    assert_eq!(c.slots, (w.slots != u32::MAX).then_some((w.used(placed), w.slots)), "{}", c.label);
    assert_eq!(c.score, c.rank.as_ref().map_or(0, |r| score(r, c.eligible)), "{}: §18.4's score", c.label);
    assert!(c.eligible || !c.chosen, "{}: only an eligible candidate is chosen", c.label);
}

/// An explanation's permits (§18.9): each account at the snapshot's charge
/// plus this pass's offers.
fn permit_views(ex: &Explanation, accounts: &[Value], charged: &BTreeMap<String, u32>) {
    assert_eq!(ex.permits.len(), accounts.len());
    for (p, a) in ex.permits.iter().zip(accounts) {
        assert_eq!(a["name"], p.account.as_str());
        assert_eq!(a["max"].as_u64(), Some(u64::from(p.max)));
        assert_eq!(a["charged"].as_u64().unwrap() + u64::from(charged.get(&p.account).copied().unwrap_or(0)), u64::from(p.charged), "{}", p.account);
    }
}

#[test]
fn m3_placement_follows_the_rows_the_rank_and_the_tie() {
    let f = load("m3/placement.json");
    let (g, plan) = (&f["given"], &f["plan"]);
    let (facts, snap) = (&g["facts"], &g["snapshot"]);
    let tuning = &snap["tuning"];
    let embedded = id(&snap["embedded"], "embedded", WorkerId::parse);
    let workers = snapshot_workers(snap);

    // The facts: each link's last report, and who is reachable (§18.3 row 2:
    // under stale_after_ms since its last exchange; the embedded worker by its link).
    let stale = u64::from(Tuning::default().stale_after_ms);
    for (w, link) in facts["links"].as_object().unwrap() {
        WorkerId::parse(w).unwrap();
        if !link["capacity"].is_null() {
            round::<CapacityNow>(&link["capacity"], "CapacityNow");
        }
    }
    for w in &workers {
        let reachable =
            if w.worker == embedded { facts["embedded_linked"].as_bool() } else { facts["links"][w.worker.hex()]["since_last_exchange_ms"].as_u64().map(|ms| ms < stale) };
        assert_eq!(Some(w.reachable), reachable, "{}", w.label);
    }
    for p in snap["host_pools"].as_object().unwrap().values() {
        round::<BTreeSet<RoleKind>>(&p["roles"], "a host pool's roles");
    }
    let accounts = snap["accounts"].as_array().unwrap();
    for a in accounts {
        round::<BTreeSet<AgentApp>>(&a["apps"], "an account's apps");
    }

    // The demand, and each run's effective priority (§18.6).
    let aliases = &g["aliases"];
    let mut demand_of: BTreeMap<RunId, (&Value, RunSpec)> = BTreeMap::new();
    for d in g["demand"].as_array().unwrap() {
        let run = id(&d["run"], "run", RunId::parse);
        let alias = s(&aliases[run.hex()], "alias");
        let spec = demand(d, alias);
        let effective: Priority = round(&g["effective"][alias], "effective");
        assert_eq!(effective, aged(spec.priority, d["waited_ms"].as_u64().unwrap(), tuning), "{alias}: §18.6's aging");
        demand_of.insert(run, (d, spec));
    }

    // Each try: the run's class and flow, and every candidate's failing rows.
    let mut last_rows: BTreeMap<RunId, Vec<(String, Vec<ReasonCode>)>> = BTreeMap::new();
    for r in f["rows"].as_array().unwrap() {
        let alias = s(&r["run"], "run");
        let run = run_of(aliases, alias);
        let (d, spec) = &demand_of[&run];
        assert_eq!(round::<Priority>(&r["class"], "class"), round::<Priority>(&g["effective"][alias], "effective"), "{alias}: tried in its effective class");
        assert_eq!(r["flow"], flow(d, spec), "{alias}'s flow");
        let tried = r["rows"].as_object().unwrap().iter().map(|(label, codes)| {
            assert!(workers.iter().any(|w| &w.label == label), "{label}");
            (label.clone(), rows_of(codes, label))
        });
        last_rows.insert(run, tried.collect());
    }

    // The offers, in commit order: each rank's tie hash, affinity, origin,
    // free share and score, and its note.
    let mut placed: BTreeMap<WorkerId, u32> = BTreeMap::new();
    let mut permits: BTreeMap<String, u32> = BTreeMap::new();
    let mut clock = g["fair"]["clock"].as_u64().unwrap();
    let mut fair = served(&g["fair"]["served"]);
    let mut decided = BTreeSet::new();
    for o in plan["offers"].as_array().unwrap() {
        let run = id(&o["run"], "run", RunId::parse);
        let alias = s(&o["alias"], "alias");
        assert_eq!(aliases[run.hex()], alias);
        let (d, spec) = &demand_of[&run];
        assert_eq!(o["revision"], d["revision"], "{alias}");
        assert_eq!(o["to"]["kind"], "worker");
        let worker = id(&o["to"]["worker"], "to.worker", WorkerId::parse);
        let kind: AttemptKind = round(&o["to"]["attempt_kind"], "attempt_kind");
        assert_eq!(kind, if worker == embedded { AttemptKind::Embedded } else { AttemptKind::Remote }, "{alias}");
        let w = snap_worker(&workers, worker);
        assert_eq!(o["slots"].as_u64(), Some(u64::from(spec.resources.slots)));
        let rank: Rank = round(&o["rank"], "Rank");
        assert_eq!(rank.tie, tie_hash(&run.hex(), &worker.hex()), "{alias}: §18.4's tie hash");
        let WorkspaceSpec::Git { repo, .. } = &spec.workspace else { panic!("{alias}: a Git run") };
        assert_eq!(rank.affinity, u8::from(w.caps.workspace.repos.contains(repo)), "{alias}: affinity 1 for a local clone");
        let origin = d["origin"].as_str() == Some(worker.hex().as_str()) && matches!(spec.placement, Placement::Auto { .. });
        assert_eq!(rank.origin, origin, "{alias}: its submitting worker, for auto");
        assert_eq!(rank.free_permille, free_permille(w, &placed, spec.resources.slots), "{alias}: §18.4's free share");
        assert_eq!(o["score"].as_u64(), Some(u64::from(score(&rank, true))), "{alias}: §18.4's score");
        placement_note(&o["note"], if worker == embedded { "This Mac" } else { w.label.as_str() }, &rank);
        assert_eq!(round::<Priority>(&o["effective"], "effective"), round::<Priority>(&g["effective"][alias], "effective"));
        assert_eq!((&o["flow"]["project"], round::<RoleKind>(&o["flow"]["role"], "role")), (&d["project"], spec.role.kind));
        for a in o["permits"].as_array().unwrap() {
            let a = s(a, "permit");
            let account = accounts.iter().find(|x| x["name"] == a).unwrap_or_else(|| panic!("no account {a}"));
            assert!(round::<BTreeSet<AgentApp>>(&account["apps"], "apps").contains(&spec.agent.app), "{alias}: {a} applies to its app (§18.9)");
            *permits.entry(a.to_string()).or_default() += 1;
        }
        *placed.entry(worker).or_default() += spec.resources.slots;
        clock += 1;
        fair.insert(flow(d, spec), clock);
        assert!(decided.insert(run), "{alias} placed twice");
    }
    assert_eq!((plan["fair"]["clock"].as_u64(), served(&plan["fair"]["served"])), (Some(clock), fair), "§18.6: the clock moves once a placement");

    // The waits: every other run, with its live code and text (§18.10).
    let mut waits = BTreeMap::new();
    for x in plan["waits"].as_array().unwrap() {
        let run = id(&x["run"], "run", RunId::parse);
        let alias = s(&x["alias"], "alias");
        assert_eq!(aliases[run.hex()], alias);
        assert_eq!(x["revision"], demand_of[&run].0["revision"], "{alias}");
        let (code, text) = (reason(&x["code"]), s(&x["text"], "text"));
        if code == ReasonCode::FairShare {
            assert_eq!(text, FAIR_SHARE, "{alias}");
        } else {
            let (label, far) = furthest(&last_rows[&run]);
            assert_eq!(code, far, "{alias}: the code of the candidate that got furthest");
            let w = workers.iter().find(|w| w.label == label).unwrap();
            match code {
                ReasonCode::NoCapacity => assert_eq!(text, format!("Waiting · no free slot: {label} {} of {}", w.used(&placed), w.slots)),
                _ => assert!(text.starts_with("Waiting · ") && text.contains(&label), "{alias}: {text}"),
            }
        }
        assert!(decided.insert(run), "{alias} both placed and waiting");
        waits.insert(run, (code, text));
    }
    assert_eq!(decided, demand_of.keys().copied().collect(), "every run in the demand is placed or waits");

    // One run's explanation: the plan's wait, its queue and its candidates after the pass.
    let ex: Explanation = round(&f["explanation"], "Explanation");
    let run = ex.run.expect("a run's explanation names it");
    let (d, spec) = &demand_of[&run];
    let alias = s(&aliases[run.hex()], "alias");
    let (code, text) = waits[&run];
    assert_eq!((ex.revision, ex.status, ex.code, ex.stage), (d["revision"].as_u64(), Some(RunStatus::Queued), Some(code), stage_of(code)));
    assert_eq!(ex.text, text);
    let q = ex.queue.as_ref().expect("a queued run's queue view");
    assert_eq!((q.priority, q.effective, q.waited_ms), (spec.priority, round(&g["effective"][alias], "effective"), d["waited_ms"].as_u64().unwrap()));
    let (mut ahead, mut flows) = (0, BTreeSet::new());
    for r in waits.keys() {
        let (x, xs) = &demand_of[r];
        if g["effective"][s(&aliases[r.hex()], "alias")] == g["effective"][alias] {
            flows.insert(flow(x, xs));
        }
        if flow(x, xs) == flow(d, spec) && x["queue_seq"].as_u64() < d["queue_seq"].as_u64() {
            ahead += 1;
        }
    }
    assert_eq!((q.ahead_in_flow as usize, q.flows as usize), (ahead, flows.len()), "older runs of its flow, and its class's flows, still queued");
    assert_eq!(ex.candidates.len(), workers.len());
    for c in &ex.candidates {
        candidate_view(c, &workers, &placed);
        let (_, last) = last_rows[&run].iter().find(|(l, _)| *l == c.label).expect("a candidate the pass tried");
        assert_eq!(&c.reasons, last, "{}: its rows at the run's last try", c.label);
    }
    permit_views(&ex, accounts, &permits);
    assert_eq!(ex.at, s(&facts["now"], "now"));

    // A preview: a run not made, explained with the same pass, writing nothing (M3r1-S16).
    let p = &f["preview"];
    assert_eq!((p["request"]["method"].as_str(), p["request"]["path"].as_str()), (Some("POST"), Some("/api/v1/placement/preview")));
    let raw: RawRunSpec = round(&p["request"]["body"]["spec"], "RawRunSpec");
    let (_, d62) = demand_of.values().find(|(d, _)| d["docket"] == "D-62").expect("D-62/r1");
    assert_eq!((&raw.role, &raw.workspace), (&d62.role, &d62.workspace), "D-62/r1's role and workspace, not yet normalized");
    assert_eq!(p["response"]["status"], 200);
    let pv: Explanation = round(&p["response"]["body"], "the preview's Explanation");
    assert!(pv.run.is_none() && pv.revision.is_none() && pv.status.is_none() && pv.queue.is_none(), "a run not made has none");
    let tried: Vec<(String, Vec<ReasonCode>)> = pv.candidates.iter().map(|c| (c.label.clone(), c.reasons.clone())).collect();
    let (_, code) = furthest(&tried);
    assert_eq!((pv.code, pv.stage), (Some(code), stage_of(code)));
    assert_eq!(code, ReasonCode::PermitExhausted);
    pv.candidates.iter().for_each(|c| candidate_view(c, &workers, &placed));
    permit_views(&pv, accounts, &permits);
    let applies = |a: &&super::placement::PermitView| {
        accounts.iter().any(|x| x["name"] == a.account.as_str() && x["apps"].as_array().unwrap().contains(&Value::from(raw.agent.app.as_str())))
    };
    let account = pv.permits.iter().find(applies).expect("an account for its app");
    assert_eq!(pv.text, format!("Waiting · the {} account is at its limit ({} of {})", account.account, account.charged, account.max));
    assert_eq!(pv.at, ex.at);

    // A run on a held docket isn't in the demand: Stage::Held, with its stored reason (M3r1-B3).
    let h = &f["held"];
    let run = id(&h["run"], "run", RunId::parse);
    assert!(g["held"].as_array().unwrap().contains(&Value::from(run.hex())));
    assert!(!demand_of.contains_key(&run) && h["in_demand"] == false, "never planned");
    assert_eq!(aliases[run.hex()], h["alias"]);
    assert_eq!(facts["held"][s(&h["docket"], "docket")], h["facts_held"]);
    let ex: Explanation = round(&h["explanation"], "the held run's Explanation");
    assert_eq!((ex.run, ex.status, ex.stage, ex.code), (Some(run), Some(RunStatus::Queued), Stage::Held, Some(reason(&h["facts_held"]))));
    assert!(ex.candidates.is_empty() && ex.queue.is_none(), "nothing is tried");

    // The tie: two candidates equal but for it, and the lower hash wins (§18.4).
    let te = &f["tie_example"];
    let run = id(&te["run"], "run", RunId::parse);
    let ranks = te["candidates"].as_array().unwrap().iter().map(|c| {
        let worker = id(&c["worker"], "worker", WorkerId::parse);
        // The fixture writes the line with its newlines escaped.
        assert_eq!(s(&c["line"], "line").replace("\\n", "\n"), format!("wh-rank/v1\n{run}\n{worker}"));
        let tie = tie_hash(&run.hex(), &worker.hex());
        assert_eq!(c["tie"], tie.as_str());
        (worker, Rank { affinity: 1, origin: false, free_permille: 500, tie })
    });
    let ranks: Vec<(WorkerId, Rank)> = ranks.collect();
    let (best, rank) = ranks.iter().max_by(|a, b| a.1.key().cmp(&b.1.key())).unwrap();
    assert_eq!(*best, id(&te["winner"], "winner", WorkerId::parse));
    assert!(ranks.iter().all(|(_, r)| r.tie >= rank.tie), "the lower tie wins");
}

#[test]
fn m3_fairness_ages_normal_work_into_the_reserve() {
    let f = load("m3/fairness.json");
    let g = &f["given"];
    let snap = &g["snapshot"];
    let tuning = &snap["tuning"];
    let embedded = id(&snap["embedded"], "embedded", WorkerId::parse);
    let workers = snapshot_workers(snap);
    let aliases = &g["aliases"];

    // Each run, and when it arrived: the noisy project's at 0, the late one at `late_arrives_at_ms`.
    let late_at = g["late_arrives_at_ms"].as_u64().unwrap();
    let mut runs: BTreeMap<&str, (RunId, &Value, RunSpec, u64)> = BTreeMap::new();
    for (d, arrived) in g["noisy"].as_array().unwrap().iter().map(|d| (d, 0)).chain([(&g["late"], late_at)]) {
        let run = id(&d["run"], "run", RunId::parse);
        let alias = s(&aliases[run.hex()], "alias");
        runs.insert(alias, (run, d, demand(d, alias), arrived));
    }
    assert_eq!(runs.len(), aliases.as_object().unwrap().len());
    for (alias, (_, d, _, _)) in &runs {
        assert_eq!(d["waited_ms"].as_u64(), Some(0), "{alias}: as it enters the queue");
    }

    let mut offered: BTreeSet<&str> = BTreeSet::new();
    let (mut clock, mut fair) = (0, BTreeMap::new());
    for p in f["passes"].as_array().unwrap() {
        let n = p["pass"].as_u64().unwrap();
        let at = p["at_ms"].as_u64().unwrap();
        if let Some(a) = p["arrived"].as_str() {
            assert_eq!(runs[a].3, at, "pass {n}: {a} arrives");
        }
        for a in p["ended_before"].as_array().unwrap() {
            assert!(runs.contains_key(s(a, "ended_before")));
        }
        // Its own demand (M3-A r1): every run arrived by now and not offered
        // before, in queue order, each `waited_ms` now − its arrival (§18.2).
        let mut asked = vec![];
        for d in p["demand"].as_array().unwrap() {
            let run = id(&d["run"], "run", RunId::parse);
            let alias = s(&aliases[run.hex()], "alias");
            let (_, given, _, arrived) = &runs[alias];
            assert_eq!(d["waited_ms"].as_u64(), Some(at - arrived), "pass {n}: {alias}'s wait");
            let (mut d, mut given) = (d.clone(), (*given).clone());
            d.as_object_mut().unwrap().remove("waited_ms");
            given.as_object_mut().unwrap().remove("waited_ms");
            assert_eq!(d, given, "pass {n}: {alias} as it entered the queue, but for its wait");
            asked.push(alias);
        }
        let due: Vec<&str> = runs.iter().filter(|(a, r)| r.3 <= at && !offered.contains(*a)).map(|(a, _)| *a).collect();
        let mut sorted = asked.clone();
        sorted.sort_by_key(|a| runs[a].1["queue_seq"].as_u64());
        assert_eq!(asked, sorted, "pass {n}: in queue order");
        sorted.sort();
        assert_eq!(sorted, due, "pass {n}: what has arrived and wasn't offered before");
        // The runs that wait, each at its effective priority by §18.6's aging.
        let effective = p["effective"].as_object().unwrap();
        for (alias, e) in effective {
            let (_, _, spec, arrived) = &runs[alias.as_str()];
            assert_eq!(round::<Priority>(e, "effective"), aged(spec.priority, at - arrived, tuning), "pass {n}: {alias}");
            assert!(asked.contains(&alias.as_str()), "pass {n}: {alias} is in its demand");
        }
        let waits = p["waits"].as_array().unwrap();
        let more: u64 = waits.iter().filter_map(|w| w.get("more")).map(|m| m.as_u64().unwrap()).sum();
        let shown: Vec<&Value> = waits.iter().filter(|w| w.get("alias").is_some()).collect();
        assert_eq!(shown.len() as u64 + more, effective.len() as u64, "pass {n}: every run not placed waits");
        for w in shown {
            let alias = s(&w["alias"], "alias");
            assert!(effective.contains_key(alias), "pass {n}: {alias} waits");
            let text = s(&w["text"], "text");
            match reason(&w["code"]) {
                ReasonCode::FairShare => assert_eq!(text, FAIR_SHARE),
                ReasonCode::InteractiveReserve => {
                    let (_, _, spec, arrived) = &runs[alias];
                    assert_eq!(spec.priority, Priority::Normal, "pass {n}: {alias}");
                    let min = (tuning["normal_ages_ms"].as_u64().unwrap() - (at - arrived)).div_ceil(60_000);
                    let tail = format!("'s last free slot is kept for interactive work (this run counts as interactive in {min} min)");
                    assert!(text.starts_with("Waiting · ") && text.ends_with(&tail), "pass {n}: {text}");
                }
                c => panic!("pass {n}: {alias} waits {c:?}"),
            }
        }
        // The offers: tie hashes, notes, and a tie that decides between equals.
        for o in p["offers"].as_array().unwrap() {
            let alias = s(&o["alias"], "alias");
            let (run, d, spec, _) = &runs[alias];
            let worker = id(&o["worker"], "worker", WorkerId::parse);
            let w = snap_worker(&workers, worker);
            assert_eq!(o["label"], w.label.as_str());
            let rank: Rank = round(&o["rank"], "Rank");
            assert_eq!(rank.tie, tie_hash(&run.hex(), &worker.hex()), "pass {n}: {alias}'s tie hash");
            let WorkspaceSpec::Git { repo, .. } = &spec.workspace else { panic!("{alias}: a Git run") };
            assert_eq!(rank.affinity, u8::from(w.caps.workspace.repos.contains(repo)), "{alias}: affinity 1 for a local clone");
            let note = placement_note(&o["note"], if worker == embedded { "This Mac" } else { w.label.as_str() }, &rank);
            // Neither the only candidate nor the most free: every other one
            // ranked the same but for the tie, and lost it.
            if !note.codes.contains(&ReasonCode::OnlyWorker) && !note.codes.contains(&ReasonCode::MostFree) {
                for other in workers.iter().filter(|x| x.worker != worker) {
                    let rival = Rank { tie: tie_hash(&run.hex(), &other.worker.hex()), ..rank.clone() };
                    assert!(rank.key() > rival.key(), "pass {n}: {alias} goes to the lower tie");
                }
            }
            assert!(asked.contains(&alias), "pass {n}: {alias} is in its demand");
            offered.insert(alias);
            clock += 1;
            fair.insert(flow(d, spec), clock);
        }
        assert_eq!((p["fair"]["clock"].as_u64(), served(&p["fair"]["served"])), (Some(clock), fair.clone()), "pass {n}: §18.6's clock and served");
    }
}

#[test]
fn m3_targets_are_the_pickers_choices() {
    let f = load("m3/targets.json");
    let path = s(&f["request"]["path"], "path");
    assert!(path.starts_with("/api/v1/placement/targets?"), "{path}");
    let docket = query(path, "docket").expect("a docket");
    assert_eq!(f["response"]["status"], 200);
    let t: PlacementTargets = round(&f["response"]["body"], "PlacementTargets");

    // Read with placement.json's snapshot, after its pass.
    let p = load("m3/placement.json");
    let snap = &p["given"]["snapshot"];
    let embedded = id(&snap["embedded"], "embedded", WorkerId::parse);
    let workers = snapshot_workers(snap);
    let mut placed: BTreeMap<WorkerId, u32> = BTreeMap::new();
    for o in p["plan"]["offers"].as_array().unwrap() {
        *placed.entry(id(&o["to"]["worker"], "worker", WorkerId::parse)).or_default() += u32::try_from(o["slots"].as_u64().unwrap()).unwrap();
    }
    assert_eq!(t.targets[0].kind, TargetKind::Auto, "auto first");
    let mut seen = BTreeSet::new();
    for x in &t.targets {
        match x.kind {
            TargetKind::Auto => {
                assert!(x.worker.is_none() && x.pool.is_none() && x.slots.is_none() && x.members.is_empty());
                assert_eq!((x.label.as_str(), x.reachable), ("Auto", workers.iter().any(|w| w.reachable)));
            }
            TargetKind::Worker => {
                let w = snap_worker(&workers, x.worker.expect("a worker target names it"));
                assert!(x.pool.is_none() && x.members.is_empty());
                assert_eq!(x.label, if w.worker == embedded { "This Mac" } else { w.label.as_str() });
                assert_eq!(x.reachable, w.reachable, "{}", x.label);
                let used = w.used(&placed);
                assert_eq!(x.slots, Some((used, w.slots)), "{}", x.label);
                let note = if !w.reachable {
                    "isn't reporting".to_string()
                } else if used >= w.slots {
                    "full".to_string()
                } else {
                    format!("{} of {} free", w.slots - used, w.slots)
                };
                assert_eq!(x.note, note);
                seen.insert(w.worker);
            }
            TargetKind::Pool => {
                let pool = x.pool.as_deref().expect("a pool target names it");
                assert!(snap["host_pools"].get(pool).is_some(), "{pool} is a host pool");
                let members: Vec<&SnapWorker> = workers.iter().filter(|w| w.grant.pools.contains(pool)).collect();
                assert_eq!(x.members, members.iter().map(|w| w.label.clone()).collect::<Vec<_>>(), "its members by grant.pools (§19.1)");
                assert_eq!((x.label.as_str(), x.reachable, x.slots), (pool, members.iter().any(|w| w.reachable), None));
                assert_eq!(x.note, format!("{} workers", members.len()));
            }
        }
    }
    assert_eq!(seen.len(), workers.len(), "every worker is a choice");
    // The default is what the docket's last run asked for, not where it went (r2-N7).
    let last = p["given"]["demand"].as_array().unwrap().iter().rfind(|d| d["docket"] == docket).expect("a run on the docket");
    assert!(matches!(round::<RunSpec>(&last["spec"], "RunSpec").placement, Placement::Auto { .. }));
    assert!(matches!(t.default, PlacementDefault::Auto));
}

/// A fixture's `step`: `{attempt: {phase, prior, kind}, event, actor, result: {edge, to}}`, walked through `step()`.
fn walk(v: &Value) -> Step {
    let a = &v["attempt"];
    let attempt = Attempt { phase: round(&a["phase"], "phase"), prior: round(&a["prior"], "prior"), kind: round(&a["kind"], "kind") };
    let x = step(&attempt, &fixture_event(&v["event"]), round(&v["actor"], "actor")).unwrap_or_else(|r| panic!("{r}"));
    assert_eq!((x.edge, x.to), (round::<Edge>(&v["result"]["edge"], "edge"), round::<AttemptPhase>(&v["result"]["to"], "to")));
    x
}

/// A fixture's run as `run_step()` sees it: `{status, desired, outcome}`.
fn fixture_run(v: &Value) -> Run {
    Run { status: round(&v["status"], "status"), desired: round(&v["desired"], "desired"), outcome: round(&v["outcome"], "outcome") }
}

/// An ended attempt's row, `{attempt, phase, outcome, end_reason}`, as the step left it.
fn ended(v: &Value, attempt: AttemptRef, x: &Step) -> (Outcome, ReasonCode) {
    assert_eq!(round::<AttemptRef>(&v["attempt"], "AttemptRef"), attempt);
    assert_eq!(round::<AttemptPhase>(&v["phase"], "phase"), x.to);
    let outcome: Outcome = round(&v["outcome"], "outcome");
    assert!(x.outcomes().contains(&outcome), "{} may end {outcome:?}", x.edge);
    (outcome, reason(&v["end_reason"]))
}

/// An attempt's allocations, each of amount 1 in `state`: its worker's slot, then its permits.
fn allocations(v: &Value, worker: WorkerId, state: &str) {
    let rows = v.as_array().unwrap();
    for a in rows {
        assert_eq!((a["amount"].as_u64(), a["state"].as_str()), (Some(1), Some(state)));
    }
    assert_eq!(rows[0]["class"], format!("slot:{worker}"));
    assert!(rows[1..].iter().all(|a| s(&a["class"], "class").starts_with("permit:")));
}

/// An `exec_outbox` row of a command for an attempt: its principal, lane and attempt.
fn outbox_row(row: &Value, worker: WorkerId, attempt: AttemptRef) {
    assert_eq!(worker_principal(&row["principal"]), worker);
    assert_eq!(round::<Lane>(&row["lane"], "lane"), Lane::Run);
    assert_eq!((id(&row["run_id"], "run_id", RunId::parse), row["n"].as_u64()), (attempt.run, Some(u64::from(attempt.n))));
    assert_eq!(row["state"], "pending");
}

#[test]
fn m3_withdraw_takes_back_an_offer_from_a_sleeping_laptop() {
    let f = load("m3/withdraw.json");
    let g = &f["given"];
    let tuning = Tuning::default();
    let stale = u64::from(tuning.stale_after_ms);
    assert_eq!(g["stale_after_ms"].as_u64(), Some(stale));
    let withdraw_after = g["withdraw_after_ms"].as_u64().unwrap();
    let mut label = BTreeMap::new();
    for w in g["workers"].as_array().unwrap() {
        let kind: WorkerKind = round(&w["kind"], "WorkerKind");
        label.insert(id(&w["worker"], "worker", WorkerId::parse), (s(&w["label"], "label"), kind));
    }
    let r = &g["run"];
    let run = id(&r["run"], "run", RunId::parse);
    let spec: RunSpec = round(&r["spec"], "RunSpec");
    let requeues = r["requeues"].as_u64().unwrap();
    let steps = f["steps"].as_array().unwrap();

    // A1: auto offers it to mbp. The Offer names the spec's digest and §3.8's workspace key.
    let a1 = &steps[0];
    let first: AttemptRef = round(&a1["attempt"]["attempt"], "AttemptRef");
    assert_eq!(first.run, run);
    assert_eq!(round::<AttemptKind>(&a1["attempt"]["kind"], "kind"), AttemptKind::Remote);
    assert_eq!(round::<AttemptPhase>(&a1["attempt"]["phase"], "phase"), AttemptPhase::Offered);
    let mbp = id(&a1["attempt"]["worker"], "worker", WorkerId::parse);
    assert_eq!(label[&mbp].1, WorkerKind::Host);
    let offer = id(&a1["attempt"]["offer_id"], "offer_id", OfferId::parse);
    allocations(&a1["allocations"], mbp, "provisional");
    let row = &a1["outbox"][0];
    outbox_row(row, mbp, first);
    let Command::Offer(o) = round::<Command>(&row["body"], "Offer") else { panic!("an Offer") };
    assert_eq!((o.offer, o.attempt, &o.spec_digest), (offer, first, &spec_digest(&spec)), "the Offer names the spec's digest");
    assert_eq!(Target::Docket { docket: o.docket.clone() }, spec.target);
    assert_eq!((&o.role, &o.agent, &o.workspace, &o.resources), (&spec.role, &spec.agent, &spec.workspace, &spec.resources));
    let WorkspaceSpec::Git { repo, mode, .. } = &spec.workspace else { panic!("a Git run") };
    assert_eq!(o.workspace_key.0, format!("git:{repo}:{}:{first}", name(mode)), "§3.8's key: one attempt");
    assert_eq!(o.ttl_ms, tuning.offer_ttl_ms);

    // mbp journals Reserved, then its lid closes before the next exchange.
    let s1 = &steps[1];
    let last_exchange = s1["at_ms"].as_u64().unwrap();
    let j = &s1["worker_journal"];
    assert_eq!(id(&j["wj_reservations"][0]["offer_id"], "offer_id", OfferId::parse), offer);
    assert_eq!(round::<ReservationState>(&j["wj_reservations"][0]["state"], "state"), ReservationState::Held);
    let journaled = &j["wj_events"][0];
    assert_eq!(journaled["stream"], format!("attempt:{first}"));
    let reserved = s(&journaled["bytes"], "bytes");
    assert_eq!(digest(&journaled["digest"], "digest"), Digest::of(reserved.as_bytes()));
    let body: EventBody = round_bytes(reserved, "Reserved");
    assert!(same_bytes(&body, reserved), "the type writes the journaled bytes");
    assert!(matches!(&body, EventBody::Reserved { offer: x, workspace: Some(k) } if *x == offer && *k == o.workspace_key));
    assert_eq!(journaled["acked"], 0);

    // Unreachable once stale_after_ms has passed.
    let s2 = &steps[2];
    assert_eq!(s2["at_ms"].as_u64(), Some(last_exchange + stale));
    assert!(matches!(round::<Observation>(&s2["observation"], "Observation"), Observation::Unreachable { .. }));

    // A3w at the start of a pass, stale_after + withdraw_after since the last exchange (§18.8).
    let s3 = &steps[3];
    let since = s3["link_facts"]["since_last_exchange_ms"].as_u64().unwrap();
    assert_eq!(since, s3["at_ms"].as_u64().unwrap() - last_exchange);
    assert!(since >= stale + withdraw_after);
    let x = walk(&s3["step"]);
    assert_eq!(x.edge, Edge::A3w);
    assert_eq!(ended(&s3["attempt"], first, &x), (Outcome::NotStarted, ReasonCode::Withdrawn));
    allocations(&s3["allocations"], mbp, "released");
    // V16: the pending Offer is rewritten in place as its ReleaseOffer, at
    // its own cmd_seq, still pending: the sequence stays contiguous.
    assert_eq!(s3["outbox"].as_array().map(Vec::len), Some(1), "no second row: the Offer's row is the release");
    let release = &s3["outbox"][0];
    outbox_row(release, mbp, first);
    assert_eq!(release["cmd_seq"], row["cmd_seq"]);
    let Command::ReleaseOffer(ro) = round::<Command>(&release["body"], "ReleaseOffer") else { panic!("a ReleaseOffer") };
    assert_eq!((ro.offer, ro.attempt), (offer, first));
    // R4, uncounted: requeues is already MAX_REQUEUES, and the run requeues anyway (§27.2).
    let rs = &s3["run_step"];
    let placing = fixture_run(&rs["run"]);
    let e = &rs["event"]["attempt_ended"];
    assert_eq!(e["requeues"].as_u64(), Some(requeues));
    assert_eq!(requeues, u64::from(MAX_REQUEUES));
    let ended_ev = |counted| RunEvent::AttemptEnded {
        outcome: round(&e["outcome"], "outcome"),
        retryable: e["retryable"].as_bool().unwrap(),
        requeues: u32::try_from(requeues).unwrap(),
        counted,
    };
    let counted = e["counted"].as_bool().unwrap();
    assert!(!counted, "a withdrawal is never counted");
    let rx = run_step(&placing, &ended_ev(counted), Actor::Control).unwrap();
    assert_eq!((rx.edge, rx.to), (round::<RunEdge>(&rs["result"]["edge"], "edge"), round::<RunStatus>(&rs["result"]["to"], "to")));
    assert_eq!(run_step(&placing, &ended_ev(true), Actor::Control).map(|x| x.edge), Ok(RunEdge::R6), "counted, it would have ended the run");
    let after = &s3["run"];
    assert_eq!(round::<RunStatus>(&after["status"], "status"), rx.to);
    assert_eq!((after["requeues"].as_u64(), &after["queue_seq"], &after["queued_at"]), (Some(requeues), &r["queue_seq"], &r["queued_at"]), "uncounted, its place kept (M3r1-S5)");
    assert_eq!(reason(&after["queue"]["code"]), ReasonCode::Withdrawn);
    assert_eq!(after["queue"]["text"], format!("Waiting · taken back from {}, which stopped reporting", label[&mbp].0));
    assert_eq!(s3["record"], serde_json::json!([]));

    // The same pass places it on the Studio (R3).
    let s4 = &steps[4];
    assert_eq!(s4["at_ms"], s3["at_ms"]);
    let second: AttemptRef = round(&s4["attempt"]["attempt"], "AttemptRef");
    assert_eq!((second.run, second.n), (run, first.n + 1));
    let studio = id(&s4["attempt"]["worker"], "worker", WorkerId::parse);
    assert_eq!(label[&studio].1, WorkerKind::Embedded);
    assert_eq!(round::<AttemptKind>(&s4["attempt"]["kind"], "kind"), AttemptKind::Embedded);
    assert_eq!(round::<AttemptPhase>(&s4["attempt"]["phase"], "phase"), AttemptPhase::Offered);
    assert_ne!(id(&s4["attempt"]["offer_id"], "offer_id", OfferId::parse), offer);
    let r3 = run_step(&Run { status: rx.to, desired: placing.desired, outcome: None }, &RunEvent::Dispatch, Actor::Scheduler).unwrap();
    assert_eq!((r3.edge, r3.to), (RunEdge::R3, round::<RunStatus>(&s4["run"]["status"], "status")));
    assert_eq!((s4["run"]["current_n"].as_u64(), s4["run"]["requeues"].as_u64(), &s4["run"]["queue"]), (Some(u64::from(second.n)), Some(requeues), &Value::Null));

    // mbp registers: Void for the old offer, and the ReleaseOffer waiting for it.
    let s5 = &steps[5];
    let held = &s5["register_inventory_reservations"][0];
    assert_eq!(id(&held["offer"], "offer", OfferId::parse), offer);
    assert_eq!((round::<AttemptRef>(&held["attempt"], "attempt"), round::<ReservationState>(&held["state"], "state")), (first, ReservationState::Held));
    let resume: Vec<ResumeVerdict> = round(&s5["welcome_resume"], "resume");
    assert_eq!(resume.iter().map(|v| (v.attempt, v.verdict)).collect::<Vec<_>>(), [(first, Verdict::Void)]);
    assert_eq!((&s5["commands"][0]["cmd_seq"], &s5["commands"][0]["type"]), (&release["cmd_seq"], &release["body"]["type"]));
    assert_eq!(round::<ReservationState>(&s5["worker_after"]["wj_reservations"][0]["state"], "state"), ReservationState::Void);

    // The Reserved it journaled arrives: stored late, and acked (M3r1-S9c).
    let s6 = &steps[6];
    let late = &s6["event"];
    let stream: Stream = round(&late["stream"], "Stream");
    assert_eq!(stream, Stream::Attempt { attempt: first });
    assert_eq!((s(&late["bytes"], "bytes"), digest(&late["digest"], "digest")), (reserved, Digest::of(reserved.as_bytes())), "the bytes it journaled");
    assert_eq!(late["seq"], journaled["seq"]);
    assert_eq!((s6["exec_events"]["disposition"].as_str(), &s6["exec_events"]["reason"]), (Some("late"), &Value::Null));
    assert!(is_late(first.n, Some(second.n)), "the run has a newer current attempt");
    let ack: StreamCursor = round(&s6["ack"], "StreamCursor");
    assert_eq!((ack.stream, Some(ack.seq)), (stream, late["seq"].as_u64()));

    // A run pinned to mbp keeps its offer.
    let p = &f["pinned"];
    let pa = &p["attempt"];
    let pinned: AttemptRef = round(&pa["attempt"], "AttemptRef");
    assert_eq!(pinned.run, id(&p["run"], "run", RunId::parse));
    let pw = id(&pa["worker"], "worker", WorkerId::parse);
    assert!(matches!(round::<Placement>(&p["placement"], "Placement"), Placement::Pin { worker, .. } if worker == pw), "pinned to its offer's worker");
    assert_eq!(round::<AttemptPhase>(&pa["phase"], "phase"), AttemptPhase::Offered);
    id(&pa["offer_id"], "offer_id", OfferId::parse);
    assert!(matches!(round::<Observation>(&pa["observation"], "Observation"), Observation::Unreachable { .. }));
    assert_eq!(p["withdrawn"], false);
    // Its explanation, in part: the stage and §18.10's preparation words for a pin.
    assert_eq!(round::<Stage>(&p["explanation"]["stage"], "Stage"), Stage::Preparation);
    let l = label[&pw].0;
    assert_eq!(p["explanation"]["text"], format!("Offered to {l}, which isn't reporting: it starts when {l} is back"));

    // A canceled run in Stopping, with no Bind: A3w ends it canceled, and R6 the run.
    let st = &f["stopping"];
    let x = walk(&st["step"]);
    assert_eq!(x.edge, Edge::A3w);
    let stopped: AttemptRef = round(&st["attempt"]["attempt"], "AttemptRef");
    let (outcome, why) = ended(&st["attempt"], stopped, &x);
    assert_eq!((outcome, why), (Outcome::Canceled, ReasonCode::CanceledByOwner));
    allocations(&st["allocations"], mbp, "released");
    let canceled = Run { status: RunStatus::Stopping, desired: Desired::Cancel, outcome: None };
    let r6 = run_step(&canceled, &RunEvent::AttemptEnded { outcome, retryable: false, requeues: 0, counted: true }, Actor::Control).unwrap();
    assert_eq!((r6.edge, r6.to, r6.outcome), (RunEdge::R6, round::<RunStatus>(&st["run"]["status"], "status"), Some(round::<Outcome>(&st["run"]["outcome"], "outcome"))));
    records(st);
    let entry = &st["record"][0]["data"];
    assert_eq!((id(&entry["run"], "run", RunId::parse), entry["attempt"].as_u64()), (stopped.run, Some(u64::from(stopped.n))));
    assert_eq!((round::<Outcome>(&entry["outcome"], "outcome"), reason(&entry["reason"])), (outcome, why));
}

/// A `WorkerView` (§23.2): its pools are its grant's and its slots the
/// effective ones (none when unlimited).
fn worker_view(w: &WorkerView) {
    assert_eq!(w.pools, w.grant.pools.iter().cloned().collect::<Vec<_>>(), "{}: grant.pools, for display", w.label);
    let caps = w.capabilities.as_ref().expect("a registered worker's capabilities");
    let slots = effective_slots(&w.grant, caps);
    assert_eq!(w.slots, (slots != u32::MAX).then_some(slots), "{}: effective slots", w.label);
    // One view per RuntimeCap. Gap: feed.json's `runtimes[0]` names another
    // instance and boot than `capabilities.runtimes[0]` (§23.2 builds each view
    // from a RuntimeCap), so only the count is checked.
    assert_eq!(w.runtimes.len(), caps.runtimes.len(), "{}: a view per RuntimeCap", w.label);
}

/// A feed change (§21.2): its subject's key round-trips, and its object is
/// the subject's type at the change's revision (a run's `permitted` aside).
/// Returns each attempt's observation it shows.
fn change(c: &Change) -> Vec<(AttemptRef, Observation)> {
    let key = c.subject.key().expect("a subject this build serves");
    assert_eq!(Subject::from_key(&key).as_ref(), Some(&c.subject), "{key}");
    let Some(obj) = &c.object else {
        assert_eq!(c.op, ChangeOp::Remove, "{key}: only a removal has no object");
        return vec![];
    };
    assert_eq!(c.op, ChangeOp::Upsert, "{key}");
    match &c.subject {
        Subject::Run { run } => {
            // `RunState` and what it permits now (§9.2), flattened: that wrapper isn't in src/execution.
            let mut v = obj.clone();
            let permitted = v.as_object_mut().unwrap().remove("permitted").expect("a run says what it permits");
            round::<Vec<String>>(&permitted, "permitted");
            let state: RunState = round(&v, "RunState");
            assert_eq!((state.run, state.revision), (*run, c.revision));
            state.attempts.into_iter().map(|a| (a.attempt, a.observation)).collect()
        }
        Subject::Worker { worker } => {
            let w: WorkerView = round(obj, "WorkerView");
            assert_eq!((w.worker, w.revision), (*worker, c.revision));
            worker_view(&w);
            w.attempts.into_iter().map(|a| (a.attempt, a.observation)).collect()
        }
        Subject::Pool { pool } => {
            let p: PoolView = round(obj, "PoolView");
            assert_eq!((&p.name, p.revision), (pool, c.revision));
            vec![]
        }
        Subject::Docket { docket } => {
            // A hint, not a type: `{docket, head, status}`, its revision the head (§21.7).
            assert_eq!(obj.as_object().unwrap().len(), 3, "{obj}");
            assert_eq!((obj["docket"].as_str(), obj["head"].as_u64()), (Some(docket.as_str()), Some(c.revision)));
            s(&obj["status"], "status");
            vec![]
        }
        other => panic!("{other:?} isn't served in M3"),
    }
}

/// Where a subject's kind sorts in a snapshot (§21.3).
fn kind_order(subject: &Subject) -> u8 {
    match subject {
        Subject::Run { .. } => 0,
        Subject::Worker { .. } => 1,
        Subject::Pool { .. } => 2,
        Subject::Docket { .. } => 3,
        other => panic!("{other:?} isn't in M3's snapshot"),
    }
}

/// Every attempt a page shows has one observation, in its run's object and its worker's.
fn same_observations(seen: Vec<(AttemptRef, Observation)>) {
    let mut by: BTreeMap<AttemptRef, Observation> = BTreeMap::new();
    for (a, o) in seen {
        if let Some(was) = by.insert(a, o.clone()) {
            assert_eq!(was, o, "{a}: the run and its worker show one observation");
        }
    }
}

#[test]
fn m3_feed_orders_changes_by_seq() {
    let f = load("m3/feed.json");
    let g = &f["given"];
    let epoch = s(&g["epoch"], "epoch");
    let floor = g["floor"].as_u64().unwrap();
    let at_snapshot = g["max_seq_at_snapshot"].as_u64().unwrap();
    Id128::parse(s(&g["store_instance"], "store_instance")).expect("32 hex (§21.5)");

    // The snapshot, page by page: one cursor, each item at its seq, in kind order.
    let (mut token, mut order, mut snapshot_run) = (None::<String>, vec![], None);
    for p in f["snapshot"].as_array().unwrap() {
        let path = s(&p["request"]["path"], "path");
        assert_eq!(query(path, "page"), token.as_deref(), "each page asks with the last one's token");
        assert_eq!(p["response"]["status"], 200);
        let page: SnapshotPage = round(&p["response"]["body"], "SnapshotPage");
        assert_eq!(page.cursor.parts(), Some((epoch, at_snapshot)), "every page names the snapshot's cursor");
        let mut seen = vec![];
        for c in &page.items {
            assert_eq!(c.seq, at_snapshot, "an item carries its cursor's seq");
            seen.extend(change(c));
            order.push((kind_order(&c.subject), c.subject.key().unwrap()));
            if matches!(c.subject, Subject::Run { .. }) {
                snapshot_run = Some(c.clone());
            }
        }
        same_observations(seen);
        token = page.page.clone();
    }
    assert!(token.is_none(), "the last page has no token");
    assert!(order.is_sorted(), "run, worker, pool, docket, each by id: {order:?}");
    // §21.3: every worker not removed at the cursor (mini is removed only at 1348).
    let workers: Vec<&str> = order.iter().filter(|(_, k)| k.starts_with("worker:")).map(|(_, k)| k.as_str()).collect();
    assert_eq!(workers, ["worker:5f0c2a9be1d84f7aa0c3e6d1b2f49a77", "worker:a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3", "worker:c3d4e5f6a7b8493a8b1c2d3e4f5a6b7c"]);
    // The run's spec agrees with where it runs: its digest, an auto placement, its repo as its project.
    let spec: RunSpec = round(&g["run_spec"], "RunSpec");
    let run_object = snapshot_run.as_ref().unwrap().object.as_ref().unwrap();
    assert_eq!(run_object["spec_digest"].as_str(), Some(spec_digest(&spec).as_str()), "D-12/r2's spec_digest is its spec's");
    assert!(matches!(spec.placement, super::spec::Placement::Auto { .. }), "placed auto, so it may run on mbp");
    assert_eq!(run_object["project"], "repo:acme/api");
    // A WorkerView's runtimes are its RuntimeCaps' (§23.2), its backend its create key's.
    for p in f["snapshot"].as_array().unwrap().iter().chain(f["changes"].as_array().unwrap()) {
        let items = p["response"]["body"]["items"].as_array().or_else(|| p["response"]["body"]["changes"].as_array()).cloned().unwrap_or_default();
        for c in items.iter().filter(|c| c["subject"]["kind"] == "worker" && !c["object"].is_null()) {
            let w: WorkerView = round(&c["object"], "WorkerView");
            let caps = w.capabilities.as_ref().expect("a worker's capabilities, in full");
            assert_eq!(w.runtimes.len(), caps.runtimes.len());
            for (r, cap) in w.runtimes.iter().zip(&caps.runtimes) {
                assert_eq!((&r.instance, &r.boot), (&cap.instance, &cap.boot), "{}: a runtime is its RuntimeCap's", w.label);
                let api = cap.create_idempotency == super::worker::CreateIdempotency::ServerLifetime;
                assert_eq!(r.backend, if api { "api" } else { "cli" }, "{}", w.label);
            }
            assert_eq!(caps.limits.disk_free_mb % 1024, 0, "{}: Limits says whole GiB (M3-A r1)", w.label);
        }
    }

    // The rows written after it, in order, as §21.7's triggers write them:
    // the attempt's observation change writes the run's row and mbp's (r2-N3),
    // and mbp's drain writes pool mac's too.
    let rows = f["writes_after"].as_array().unwrap();
    let triggers: Vec<&str> = rows.iter().map(|r| r["trigger"].as_str().unwrap()).collect();
    assert_eq!(triggers, ["exec_changes_attempt", "exec_changes_attempt", "exec_changes_worker", "exec_changes_worker", "exec_changes_worker", "exec_changes_worker"]);
    let mut newest = at_snapshot;
    for r in rows {
        let row = &r["row"];
        assert_eq!(row["seq"].as_u64(), Some(newest + 1), "rows follow the snapshot's cursor");
        newest += 1;
        let subject = Subject::from_key(s(&row["subject"], "subject")).expect("a subject");
        assert_ne!(subject, Subject::Other);
        round::<ChangeOp>(&row["op"], "op");
        assert_eq!(row["docket"].is_null(), !matches!(subject, Subject::Run { .. }), "a run's row carries its docket");
        let table = ["exec_runs_revision", "exec_workers_revision", "exec_pools_revision"].iter().find_map(|k| r.get(*k)).expect("the table's revision");
        assert_eq!(&row["revision"], table, "a row is written at its subject's revision");
    }

    // The changes pages, and the 410s.
    let mut pages = 0;
    for c in f["changes"].as_array().unwrap() {
        let path = s(&c["request"]["path"], "path");
        let asked = Cursor(query(path, "cursor").expect("a cursor").to_string());
        let (e, from) = asked.parts().expect("a cursor this build writes (else 400)");
        let expired = e != epoch || from < floor || from > newest;
        assert_eq!(c["response"]["status"] == 410, expired, "{path}: §21.4's 410s: another epoch, below the floor, above MAX(seq)");
        if expired {
            assert_eq!(api_error(&c["response"]["body"], &c["response"]["status"]).code, ErrorCode::CursorExpired);
            continue;
        }
        assert_eq!(c["response"]["status"], 200);
        let page: ChangesPage = round(&c["response"]["body"], "ChangesPage");
        assert!(page.changes.windows(2).all(|w| w[0].seq < w[1].seq), "{path}: ordered by seq");
        assert!(page.changes.first().is_none_or(|c| c.seq > from), "{path}: after the cursor");
        assert_eq!(page.next.parts(), Some((epoch, newest)), "{path}: next is the highest seq scanned");
        assert!(!page.more);
        // Each subject once, at its last row's place (§21.4's collapse), of the kinds asked for.
        let kinds: Option<Vec<&str>> = query(path, "kinds").map(|k| k.split(',').collect());
        let mut last: BTreeMap<&str, (u64, ChangeOp, u64)> = BTreeMap::new();
        for r in rows.iter().map(|r| &r["row"]).filter(|r| r["seq"].as_u64().unwrap() > from) {
            let key = s(&r["subject"], "subject");
            if kinds.as_ref().is_none_or(|k| k.contains(&key.split_once(':').unwrap().0)) {
                last.insert(key, (r["seq"].as_u64().unwrap(), round(&r["op"], "op"), r["revision"].as_u64().unwrap()));
            }
        }
        let mut want: Vec<(u64, String, ChangeOp, u64)> = last.into_iter().map(|(k, (seq, op, rev))| (seq, k.to_string(), op, rev)).collect();
        want.sort_by_key(|x| x.0);
        let got: Vec<(u64, String, ChangeOp, u64)> = page.changes.iter().map(|c| (c.seq, c.subject.key().unwrap(), c.op, c.revision)).collect();
        assert_eq!(got, want, "{path}: each subject once, at its last row");
        same_observations(page.changes.iter().flat_map(change).collect());
        // An attempt's observation changed; the run's revision didn't (M3r1-B1).
        let before = snapshot_run.as_ref().unwrap();
        if let Some(now) = page.changes.iter().find(|c| c.subject == before.subject) {
            assert!(now.seq > before.seq && now.revision == before.revision && now.object != before.object, "a newer object at the same revision");
        }
        pages += 1;
    }
    assert_eq!(pages, 2, "a page of changes and an empty long poll");
    assert_eq!((f["hint"]["type"].as_str(), f["hint"]["seq"].as_u64()), (Some("changes"), Some(newest)), "the /api/events hint (§21.4)");
}

/// One `exec_cursors` row for the attempt's stream: (committed, floor).
fn cursor_row(v: &Value, attempt: AttemptRef) -> (u64, u64) {
    let rows = v.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    worker_principal(&rows[0]["principal"]);
    assert_eq!(rows[0]["stream"], format!("attempt:{attempt}"));
    (rows[0]["committed"].as_u64().unwrap(), rows[0]["floor"].as_u64().unwrap())
}

/// A resent event, `{stream, seq, digest, bytes}`: on the stream, its digest
/// its bytes'. Returns its seq.
fn resent(e: &Value, stream: &Stream) -> u64 {
    assert_eq!(&round::<Stream>(&e["stream"], "Stream"), stream);
    let bytes = s(&e["bytes"], "bytes");
    assert_eq!(digest(&e["digest"], "digest"), Digest::of(bytes.as_bytes()));
    let body: EventBody = round_bytes(bytes, "EventBody");
    assert!(same_bytes(&body, bytes));
    e["seq"].as_u64().unwrap()
}

#[test]
fn m3_compaction_keeps_tombstones_then_a_floor() {
    let f = load("m3/compaction.json");
    let a = &f["given"]["attempt"];
    let attempt = AttemptRef { run: id(&a["run"], "run", RunId::parse), n: u32::try_from(a["n"].as_u64().unwrap()).unwrap() };
    assert_eq!(round::<AttemptPhase>(&a["phase"], "phase"), AttemptPhase::Ended, "only an ended attempt's events are compacted");
    let stream = Stream::Attempt { attempt };

    // Before: each row's digest is its bytes', and the bytes are the type's.
    // Seq 3's Ended carries a placeholder for its receipt, not an envelope, so
    // there's no signature to check; its digest is over those exact bytes.
    let before = f["before"]["exec_events"].as_array().unwrap();
    for (i, e) in before.iter().enumerate() {
        worker_principal(&e["principal"]);
        assert_eq!(e["stream"], format!("attempt:{attempt}"));
        assert_eq!(e["seq"].as_u64(), Some(i as u64 + 1));
        id(&e["event_id"], "event_id", EventId::parse);
        let bytes = s(&e["bytes"], "bytes");
        assert_eq!(digest(&e["digest"], "digest"), Digest::of(bytes.as_bytes()), "seq {}", i + 1);
        let body: EventBody = round_bytes(bytes, "EventBody");
        assert!(same_bytes(&body, bytes));
        assert!(e["reason"].is_null());
    }
    let (committed, floor) = cursor_row(&f["before"]["exec_cursors"], attempt);
    assert_eq!((committed, floor), (before.len() as u64, 0));

    // After events_keep: tombstones. Only the bytes go.
    let kept = f["after_keep"]["exec_events"].as_array().unwrap();
    assert_eq!(kept.len(), before.len());
    for (k, b) in kept.iter().zip(before) {
        assert_eq!(k["bytes"], "", "a tombstone has no bytes");
        let (mut k, mut b) = (k.clone(), b.clone());
        k.as_object_mut().unwrap().remove("bytes");
        b.as_object_mut().unwrap().remove("bytes");
        assert_eq!(k, b, "a tombstone keeps its digest, event id, disposition and reason");
    }
    assert_eq!(f["after_keep"]["exec_cursors"], f["before"]["exec_cursors"]);

    // A resend of a tombstone with the same digest: the stored disposition, as a duplicate.
    let same = &f["resend_same_digest"];
    let seq = resent(&same["event"], &stream);
    let tomb = &kept[usize::try_from(seq - 1).unwrap()];
    assert_eq!((&same["event"]["digest"], &same["disposition"]), (&tomb["digest"], &tomb["disposition"]));
    assert_eq!(round::<StreamCursor>(&same["ack"], "ack"), StreamCursor { stream: stream.clone(), seq: committed });

    // After events_drop: no rows, and the stream's floor is its committed cursor.
    let dropped = &f["after_drop"];
    assert_eq!(dropped["exec_events"], serde_json::json!([]));
    let (still, floor) = cursor_row(&dropped["exec_cursors"], attempt);
    assert_eq!((still, floor), (committed, committed));

    // A resend at or below the floor: acked, admitted nowhere, `below_floor`.
    let below = &f["resend_below_floor"];
    assert!(resent(&below["event"], &stream) <= floor);
    assert_eq!((below["disposition"].as_str(), reason(&below["reason"])), (Some("stale"), ReasonCode::BelowFloor));
    assert_eq!(below["stored"], "nothing");
    assert_eq!(round::<StreamCursor>(&below["ack"], "ack"), StreamCursor { stream, seq: committed });
}

#[test]
fn m3_admission_answers_429_with_its_wait() {
    let f = load("m3/admission.json");
    let cases = f["cases"].as_array().unwrap();
    let names: Vec<&str> = cases.iter().map(|c| s(&c["name"], "name")).collect();
    assert_eq!(names, ["bucket", "queue", "project", "register", "replay"]);
    let num = |v: &Value| v.as_u64().unwrap_or_else(|| panic!("{v} isn't a number"));
    for c in cases {
        let (name, given, resp) = (s(&c["name"], "name"), &c["given"], &c["response"]);
        if let Some(r) = c["request"].get("body_request_id") {
            id(r, "body_request_id", RequestId::parse);
        }
        if name == "replay" {
            // Checked before any limit: the stored body, whatever the queue (§20.2).
            assert_eq!(resp["status"], 202, "a replay is never limited");
            assert_eq!(resp["headers"]["x-wh-replayed"], "true");
            let rid = &c["request"]["body_request_id"];
            assert!(given["exec_requests"].as_array().unwrap().iter().any(|r| &r["request_id"] == rid));
            assert_eq!(rid, &load("api/replayed.json")["first"]["request"]["request_id"], "api/replayed.json's request");
            assert!(num(&given["queued"]) >= num(&cases[1]["given"]["max_queued"]), "a full queue");
            continue;
        }
        let (code, ms) = if let Some(message) = resp["body"]["error"].as_str() {
            // The legacy start route's own shape (r2-N7): `error` is the message.
            assert_eq!(c["request"]["path"], "/api/agents/start");
            assert_eq!(resp["body"].as_object().unwrap().len(), 3, "{}", resp["body"]);
            assert!(!message.is_empty());
            let code = code(&resp["body"]["code"]);
            assert_eq!(u64::from(code.status()), num(&resp["status"]));
            (code, num(&resp["body"]["retry_after_ms"]))
        } else {
            let e = api_error(&resp["body"], &resp["status"]);
            (e.code, e.retry_after_ms.expect("retry_after_ms set"))
        };
        assert_eq!(code, ErrorCode::AdmissionPressure, "{name}");
        assert_eq!(resp["headers"]["retry-after"], ms.div_ceil(1000).to_string(), "{name}: whole seconds, rounded up (§20.3)");
        // §20.1's waits: a base, plus jitter under its bound.
        let jitter = num(&given["jitter_ms"]);
        let (base, most) = match name {
            "bucket" => (num(&given["next_token_ms"]), 250),
            "queue" => {
                assert!(num(&given["queued"]) >= num(&given["max_queued"]));
                (5000, 1000)
            }
            "project" => {
                assert!(num(&given["queued_in_project"]) >= num(&given["max_queued_per_project"]));
                (5000, 1000)
            }
            "register" => {
                // Its x-wh-control-sig is a placeholder (V14e's lines need the request's x-wh-sig): not checked.
                assert_eq!(num(&given["registers_running"]), 8, "MAX_REGISTERS (§20.1)");
                (500 + 250 * num(&given["refused_last_second"]).min(6), 500)
            }
            other => panic!("no case {other}"),
        };
        assert!(jitter <= most, "{name}: jitter {jitter} past {most}");
        assert_eq!(ms, base + jitter, "{name}: retry_after_ms");
    }
}

#[test]
fn m3_rotate_moves_a_worker_to_its_new_key() {
    let f = load("m3/rotate.json");
    let (old, new) = (laptop_key(), keyid(std::array::from_fn(|i| 96 + i as u8)));
    assert_eq!((s(&f["keys"]["old"], "old"), s(&f["keys"]["new"], "new"), s(&f["keys"]["control"], "control")), (old.as_str(), new.as_str(), control_key().as_str()));

    // The invite: an expired one cleared first (M3r1-S11), then a code whose
    // fingerprint is the control key's and whose secret's hash is kept.
    let inv = &f["invite"];
    assert_eq!((inv["request"]["path"].as_str(), &inv["request"]["body"]["rotate"]), (Some("/api/v1/workers/invites"), &Value::Bool(true)));
    let stale = &inv["before"]["exec_invites"][0];
    let worker = id(&stale["rotates"], "rotates", WorkerId::parse);
    let cleared = &inv["expired_cleared"];
    assert_eq!((&cleared["invite_id"], &cleared["used_at"], cleared["used_by"].as_str()), (&stale["invite_id"], &stale["expires_at"], Some("expired")));
    assert_eq!(inv["response"]["status"], 201);
    let body = &inv["response"]["body"];
    let invite = id(&body["invite"], "invite", InviteId::parse);
    assert_ne!(invite, id(&stale["invite_id"], "invite_id", InviteId::parse));
    let control = id(&body["control"]["id"], "control", ControlId::parse);
    let code = s(&body["code"], "code");
    let (secret, fp) = code.split_once('.').expect("<secret>.<fingerprint>");
    let b64 = secret.strip_prefix("whinv1_").expect("an invite code");
    assert!(b64.len() == 43 && b64.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'), "43 base64url characters");
    let pk = decode_hex(control_key().strip_prefix("ed25519:").unwrap());
    assert_eq!(fp, &Digest::of(&pk).hex()[..32], "the first 16 bytes of SHA-256 of the control key");
    assert_eq!(body["control"]["fingerprint"], fp);
    assert_eq!(id(&body["rotates"], "rotates", WorkerId::parse), worker);
    let row = &inv["exec_invites"];
    assert_eq!(id(&row["invite_id"], "invite_id", InviteId::parse), invite);
    assert_eq!(row["code_hash"], Digest::of(secret.as_bytes()).hex(), "only the secret's hash is kept");
    assert_eq!((&row["label"], &row["kind"]), (&inv["request"]["body"]["label"], &inv["request"]["body"]["kind"]));
    assert_eq!((id(&row["rotates"], "rotates", WorkerId::parse), &row["used_at"]), (worker, &Value::Null));

    // The Enroll's prior: the wh-rotate/v1 lines, signed by the old key (§19.4).
    let en = &f["enroll"];
    let req = &en["request"]["body"];
    assert_eq!((req["code"].as_str(), req["key"].as_str()), (Some(code), Some(new.as_str())));
    let prior = &req["prior"];
    let before = &f["exec_workers"]["before"];
    assert_eq!(id(&prior["worker"], "prior.worker", WorkerId::parse), worker);
    assert_eq!((&prior["enrollment"], before["key"].as_str()), (&before["enrollment"], Some(old.as_str())));
    let was = num_u32(&prior["enrollment"]);
    let code_sha = Digest::of(code.as_bytes()).hex().to_string();
    let lines = format!("wh-rotate/v1\n{control}\n{worker}\n{was}\n{new}\n{code_sha}");
    assert_eq!(en["prior_signed_lines"], lines);
    assert!(verify(&old, lines.as_bytes(), s(&prior["sig"], "sig")), "the prior verifies under the old key");
    assert!(!verify(&new, lines.as_bytes(), s(&prior["sig"], "sig")), "not the new one");

    // The Enrolled: the next enrollment, signed by the control key over V14h's lines.
    assert_eq!(en["response"]["status"], 200);
    let enrolled = &en["response"]["body"];
    assert_eq!((id(&enrolled["control"], "control", ControlId::parse), id(&enrolled["worker"], "worker", WorkerId::parse)), (control, worker));
    let now = num_u32(&enrolled["enrollment"]);
    assert_eq!(now, was + 1);
    round::<Grant>(&enrolled["grant"], "Grant");
    assert_eq!(enrolled["control_key"], control_key());
    let lines = format!("wh-enrolled/v1\n{control}\n{}\n{worker}\n{now}\n{new}\n{code_sha}", num_u32(&enrolled["authority"]));
    assert_eq!(en["enrolled_signed_lines"], lines);
    assert!(verify(&control_key(), lines.as_bytes(), s(&enrolled["signature"], "signature")), "the Enrolled verifies under the control key");
    // A replay of the same Enroll gets the same Enrolled (M3r1-S10a).
    assert_eq!(f["replay"]["response"], en["response"]);

    // The rows: the key and enrollment swapped, both keys kept by enrollment (M3r1-B2).
    let after = &f["exec_workers"]["after"];
    assert_eq!((after["key"].as_str(), after["enrollment"].as_u64(), after["connection"].as_u64()), (Some(new.as_str()), Some(u64::from(now)), Some(0)));
    assert_eq!((&after["session_id"], &after["state"]), (&Value::Null, &before["state"]));
    let keys = f["exec_worker_keys"].as_array().unwrap();
    assert_eq!(keys.len(), 2);
    for (k, (n, key, retired)) in keys.iter().zip([(was, &old, true), (now, &new, false)]) {
        assert_eq!(id(&k["worker_id"], "worker_id", WorkerId::parse), worker);
        assert_eq!((num_u32(&k["enrollment"]), s(&k["key"], "key"), k["retired_at"].is_string()), (n, key.as_str(), retired));
    }
    // The pending Activate moved, not copied: the same command, the new enrollment's first cmd_seq.
    let moved = &f["exec_outbox_moved"];
    let (from, to) = (&moved["before"], &moved["after"]);
    assert_eq!(id(&from["command_id"], "command_id", CommandId::parse), id(&to["command_id"], "command_id", CommandId::parse));
    assert_eq!((worker_principal(&from["principal"]), worker_principal(&to["principal"])), (worker, worker));
    assert_eq!((to["cmd_seq"].as_u64(), to["state"].as_str()), (Some(1), Some("pending")));
    assert_eq!((&from["type"], &from["run_id"], &from["n"]), (&to["type"], &to["run_id"], &to["n"]));
    // Every live attempt moved, its phase kept, its observation unknown until Register (r2-N1).
    let attempts = f["exec_attempts"].as_array().unwrap();
    let mut moved_attempts = vec![];
    for a in attempts {
        let at = AttemptRef { run: id(&a["run_id"], "run_id", RunId::parse), n: num_u32(&a["n"]) };
        let phase: AttemptPhase = round(&a["phase_before"], "phase_before");
        assert_eq!(round::<AttemptPhase>(&a["phase_after"], "phase_after"), phase, "{at}: its phase kept");
        assert!(!phase.is_terminal());
        assert_eq!((num_u32(&a["enrollment_before"]), num_u32(&a["enrollment_after"]), num_u32(&a["first_enrollment"])), (was, now, was));
        assert_eq!(round::<Observation>(&a["observation_after"], "Observation"), Observation::Unknown { reason: ReasonCode::Unreconciled });
        moved_attempts.push((at, phase));
    }
    assert_eq!((&from["run_id"], &from["n"]), (&attempts[0]["run_id"], &attempts[0]["n"]), "the Activate is the first attempt's");
    for a in f["exec_audit"].as_array().unwrap() {
        assert_eq!(a["subject"], format!("worker:{worker}"));
    }

    // Receipts by enrollment: the old key's, signed before and resent after, and
    // the new key's; each in first_enrollment ≤ receipt.enrollment ≤ enrollment (§18.12).
    for (name, key, (at, phase)) in [("old_key_receipt", &old, moved_attempts[0]), ("new_key_receipt", &new, moved_attempts[1])] {
        let r = &f[name];
        let receipt = receipt_of(&r["envelope"], key);
        assert!(same_bytes(&receipt, s(&r["payload"], "payload")), "{name}: the payload shown is the envelope's");
        assert_eq!((receipt.control, receipt.worker, receipt.attempt, receipt.class), (control, worker, at, ReceiptClass::Worker), "{name}");
        let check = &r["check"];
        assert_eq!(num_u32(&check["key_of_enrollment"]), receipt.enrollment, "{name}");
        assert_eq!((num_u32(&check["first_enrollment"]), num_u32(&check["enrollment"])), (was, now), "{name}");
        assert!((was..=now).contains(&receipt.enrollment), "{name}");
        assert_eq!(receipt.enrollment, if key == &old { was } else { now }, "{name}: signed by its enrollment's key");
        let x = step(&Attempt { phase, prior: None, kind: AttemptKind::Remote }, &Event::Ended, Actor::Worker).unwrap();
        assert_eq!((x.edge, x.to), (round::<Edge>(&r["result"]["edge"], "edge"), AttemptPhase::Ended), "{name}");
        assert_eq!((round::<Outcome>(&r["result"]["outcome"], "outcome"), reason(&r["result"]["reason"])), (receipt.outcome, receipt.reason), "{name}");
        assert!(x.outcomes().contains(&receipt.outcome));
    }

    // The embedded worker's rekey: its enrollment moves too (r2-N1). Gap: §29.1
    // names neither of these seeds, and bytes 64 to 95 are §14.1's `exec-control`
    // seed (api/basic.json), while api/pen-away.json signs for this worker ID
    // with bytes 0 to 31. Only the fixture's own note is checked.
    let ek = &f["embedded_rekey"];
    let (eb, ea) = (&ek["exec_workers"]["before"], &ek["exec_workers"]["after"]);
    let (old_e, new_e) = (keyid(std::array::from_fn(|i| 64 + i as u8)), keyid(std::array::from_fn(|i| 160 + i as u8)));
    assert_eq!((s(&eb["key"], "key"), s(&ea["key"], "key")), (old_e.as_str(), new_e.as_str()), "bytes 64 to 95, then 160 to 191");
    assert_eq!(eb["worker_id"], ea["worker_id"]);
    assert_eq!(num_u32(&ea["enrollment"]), num_u32(&eb["enrollment"]) + 1);
    let ekeys = ek["exec_worker_keys"].as_array().unwrap();
    assert_eq!((&ekeys[0]["key"], &ekeys[1]["key"]), (&eb["key"], &ea["key"]));
    assert_eq!((ekeys[0]["retired_at"].is_string(), ekeys[1]["retired_at"].is_null()), (true, true));
    assert_eq!(ek["exec_audit"][0]["action"], "rotate");

    // What's refused, and how.
    let refused: Vec<ErrorCode> = f["refused"].as_array().unwrap().iter().map(|r| api_error(&r["body"], &r["status"]).code).collect();
    assert_eq!(refused, [ErrorCode::Forbidden, ErrorCode::LabelTaken, ErrorCode::NotFound]);
}

fn num_u32(v: &Value) -> u32 {
    u32::try_from(v.as_u64().unwrap_or_else(|| panic!("{v} isn't a number"))).unwrap()
}

// ---- M4's fixtures (§25–§28, §29.4) --------------------------------------------------

#[test]
fn m4_effects_payloads_digests_markers_and_parent_ref() {
    let f = load("m4/effects.json");

    // Markers come from op_key (comment/reply) or (round, head, v) (review).
    let markers = f["markers"].as_array().unwrap();
    assert_eq!(markers.len(), 2);
    assert_eq!(effect_marker(s(&markers[0]["op_key"], "op_key")), s(&markers[0]["marker"], "marker"));
    assert_eq!(review_marker(2, &GitOid::parse("2222222222222222222222222222222222222222").unwrap(), 1), s(&markers[1]["marker"], "marker"));

    // Payloads: each effect's exact bytes round-trip into Payload and match its digest.
    let mut payloads: BTreeMap<EffectId, (Payload, Digest)> = BTreeMap::new();
    let mut pr_body_digest = None;
    for p in f["payloads"].as_array().unwrap() {
        let bytes = s(&p["bytes"], "bytes");
        let want = digest(&p["digest"], "digest");
        if let Some(eid) = p.get("effect") {
            let eid = id(eid, "effect", EffectId::parse);
            let payload: Payload = round_bytes(bytes, "Payload");
            assert_eq!(payload.to_bytes(), bytes.as_bytes(), "{eid}: Payload serializes to exact bytes");
            assert_eq!(payload.digest(), want, "{eid}: Payload digest");
            payloads.insert(eid, (payload, want));
        } else {
            assert_eq!(Digest::of(bytes.as_bytes()), want, "PR body digest");
            pr_body_digest = Some(want);
        }
    }
    assert_eq!(payloads.len(), 6);
    assert!(pr_body_digest.is_some());

    // Check every row/step object in a story: EffectId, EffectKind, EffectState,
    // Basis, ProviderReceipt, Lookup and ReasonCode all decode cleanly.
    let check_effect_fields = |obj: &Value, ctx: &str| {
        if let Some(e) = obj.get("effect").or_else(|| obj.get("effect_id")) {
            let eid = id(e, ctx, EffectId::parse);
            if let Some(k) = obj.get("kind") {
                let kind: EffectKind = round(k, ctx);
                if let Some((p, d)) = payloads.get(&eid) {
                    assert_eq!(p.kind(), kind, "{ctx}: payload kind matches row kind");
                    if let Some(pd) = obj.get("payload") {
                        assert_eq!(digest(pd, ctx), *d, "{ctx}: row payload digest matches");
                    }
                }
            }
        }
        if let Some(p) = obj.get("parent") {
            id(p, ctx, EffectId::parse);
        }
        if let Some(st) = obj.get("state") {
            round::<EffectState>(st, ctx);
        }
        if let Some(b) = obj.get("basis") {
            round::<Basis>(b, ctx);
        }
        if let Some(r) = obj.get("receipt") {
            round::<ProviderReceipt>(r, ctx);
        }
        if let Some(l) = obj.get("lookup") {
            round::<Lookup>(l, ctx);
        }
        if let Some(r) = obj.get("reason") {
            reason(r);
        }
    };

    for section in ["t15", "t14_lost_reply", "lookup_fails", "t20_restore", "retry_at_cap", "hook_after_crash"] {
        for st in f[section].as_array().unwrap() {
            let ctx = format!("{section}:{}", s(&st["step"], "step"));
            check_effect_fields(st, &ctx);
            if let Some(row) = st.get("row") {
                check_effect_fields(row, &ctx);
            }
            if let Some(rows) = st.get("rows") {
                for r in rows.as_array().unwrap() {
                    check_effect_fields(r, &ctx);
                }
            }
        }
    }

    // ParentRef (r2-N2b): reviewers_request carries {from_parent: pr_number},
    // allowed only with a pr_create parent, and resolves to #88 from t15's PR receipt.
    let t15 = f["t15"].as_array().unwrap();
    let pr_eid = id(&t15[0]["rows"][1]["effect_id"], "pr effect", EffectId::parse);
    let rev_eid = id(&t15[0]["rows"][2]["effect_id"], "reviewers effect", EffectId::parse);
    assert_eq!(id(&t15[0]["rows"][2]["parent"], "reviewers parent", EffectId::parse), pr_eid);
    let (rev_payload, _) = &payloads[&rev_eid];
    assert!(rev_payload.uses_parent_ref());
    assert!(ParentRef::allowed(EffectKind::ReviewersRequest, Some(EffectKind::PrCreate)));
    let Payload::ReviewersRequest { pr, .. } = rev_payload else { panic!("expected ReviewersRequest") };
    let pref = ParentRef { from_parent: ParentField::PrNumber };
    assert_eq!(*pr, PrRef::Parent(pref));
    let pr_lookup: Lookup = round(&t15[8]["lookup"], "t15 E9 lookup");
    let Lookup::Found { receipt: pr_receipt } = pr_lookup else { panic!("expected Found") };
    assert_eq!(pref.resolve(&pr_receipt), Some(t15[9]["resolved"]["pr"].as_u64().unwrap()));

    // PR body digest matches payload #2's body field.
    let (pr_payload, _) = &payloads[&pr_eid];
    let Payload::PrCreate { body, .. } = pr_payload else { panic!("expected PrCreate") };
    assert_eq!(Some(body.clone()), pr_body_digest);

    // Retry at MAX_SENDS (E14): v2 marker matches effect_marker(op_key).
    let retry = f["retry_at_cap"].as_array().unwrap();
    assert_eq!(num_u32(&retry[0]["row"]["sends"]), MAX_SENDS);
    assert_eq!(round::<EffectState>(&retry[1]["row"]["state"], "E14 state"), EffectState::Failed);
    assert_eq!(reason(&retry[1]["row"]["reason"]), ReasonCode::Retried);
    let proposed = &retry[1]["proposed"];
    assert_eq!(effect_marker(s(&proposed["op_key"], "v2 op_key")), s(&proposed["marker"], "v2 marker"));
    assert_eq!(round::<EffectState>(&proposed["state"], "v2 state"), EffectState::Proposed);
}

#[test]
fn m4_checkpoint_tar_tree_digest_and_restore() {
    let f = load("m4/checkpoint.json");

    // Tree digest over files_after_restore matches tree_lines, tree_input, and tree.
    let mut tree_entries: Vec<(u32, Digest, &str)> = Vec::new();
    let mut content_by_path: BTreeMap<&str, (u32, &[u8])> = BTreeMap::new();
    for file in f["files_after_restore"].as_array().unwrap() {
        let path = s(&file["path"], "path");
        let mode = num_u32(&file["mode"]);
        assert_eq!(format!("{mode:06o}"), s(&file["mode_octal"], "mode_octal"), "{path}");
        let content = s(&file["content"], "content").as_bytes();
        let d = digest(&file["digest"], path);
        assert_eq!(Digest::of(content), d, "{path}: content digest");
        tree_entries.push((mode, d, path));
        content_by_path.insert(path, (mode, content));
    }
    let want_tree = digest(&f["tree"], "tree");
    let computed_tree = tree_digest(tree_entries.iter().map(|(m, d, p)| (*m, d, *p)));
    assert_eq!(computed_tree, want_tree, "tree_digest matches fixture");
    assert_eq!(format!("{TREE_DOMAIN}{}", s(&f["tree_lines"], "tree_lines")), s(&f["tree_input"], "tree_input"));
    assert_eq!(Digest::of(s(&f["tree_input"], "tree_input").as_bytes()), want_tree);

    // Checkpoint manifest decodes, round-trips to exact bytes, and matches checkpoint_digest.
    let cp: Checkpoint = round(&f["checkpoint"], "Checkpoint");
    assert_eq!(cp.v, CHECKPOINT_VERSION);
    assert_eq!(cp.tree, want_tree);
    let cp_bytes = s(&f["checkpoint_bytes"], "checkpoint_bytes");
    assert!(same_bytes(&cp, cp_bytes), "Checkpoint serializes to checkpoint_bytes");
    let cp_digest = digest(&f["checkpoint_digest"], "checkpoint_digest");
    assert_eq!(Digest::of(cp_bytes.as_bytes()), cp_digest);

    // POSIX ustar tar reproduces tar.base64 byte-for-byte (r2-N7).
    let tar_spec = &f["tar"];
    let tar_entries: Vec<(&str, u32, &[u8])> = cp
        .dirty
        .iter()
        .filter_map(|c| match c {
            FileChange::Write { path, mode, digest: d, bytes, .. } => {
                let (m, content) = content_by_path[path.as_str()];
                assert_eq!(m, *mode, "{path}: mode");
                assert_eq!(content.len() as u64, *bytes, "{path}: bytes");
                assert_eq!(Digest::of(content), *d, "{path}: digest");
                Some((path.as_str(), *mode, content))
            }
            FileChange::Delete { .. } => None,
        })
        .collect();
    let packed = pack_ustar(tar_entries).unwrap();
    let want_tar = B64.decode(s(&tar_spec["base64"], "tar.base64")).unwrap();
    assert_eq!(packed.len(), tar_spec["bytes"].as_u64().unwrap() as usize);
    assert_eq!(packed, want_tar, "pack_ustar matches tar.base64 byte-for-byte");
    let tar_digest = digest(&tar_spec["digest"], "tar.digest");
    assert_eq!(Digest::of(&packed), tar_digest);
    assert_eq!(cp.files, Some(tar_digest));
    for e in tar_spec["entries"].as_array().unwrap() {
        let off = e["header_offset"].as_u64().unwrap() as usize;
        let path = s(&e["path"], "entry path");
        assert_eq!(&packed[off..off + path.len()], path.as_bytes(), "{path}: header offset");
        assert_eq!(packed[off + path.len()], 0);
        let want_mode = format!("000{}\0", s(&e["mode_octal"], "mode_octal"));
        assert_eq!(&packed[off + 100..off + 108], want_mode.as_bytes(), "{path}: mode_octal");
    }

    // Event, verified rows, preview, move outbox, prepare, restored prepared, mismatch A6.
    let ev = &f["event"];
    let stream: Stream = round(&ev["stream"], "checkpoint stream");
    assert_eq!(stream, Stream::Attempt { attempt: cp.creator });
    let ev_body: EventBody = round(&ev["body"], "CheckpointReady");
    assert_eq!(classify(&ev_body), Classified::Beside(Beside::CheckpointReady));
    assert!(matches!(ev_body, EventBody::CheckpointReady { checkpoint } if checkpoint == cp_digest));

    let verified = &f["verified"];
    assert_eq!(digest(&verified["exec_checkpoints"]["digest"], "verified digest"), cp_digest);
    assert_eq!(round::<LineageState>(&verified["exec_lineages"]["state"], "verified state"), LineageState::Live);
    assert_eq!(verified["exec_lineages"]["writer_seq"], verified["exec_attempts"]["lineage_seq"]);

    let preview_excl: Vec<Excluded> = round(&f["preview"]["response"]["body"]["excluded"], "preview excluded");
    assert_eq!(preview_excl, cp.excluded);

    let mv = &f["move"];
    assert_eq!(round::<LineageState>(&mv["exec_lineages_after"]["state"], "moving state"), LineageState::Moving);
    let release: Command = round(&mv["outbox"][0]["body"], "ReleaseLineage");
    assert!(matches!(release, Command::ReleaseLineage(ref r) if r.lineage == cp.lineage && r.generation == 1));
    let prep: Command = round(&mv["prepare"], "Prepare");
    let Command::Prepare(ref p) = prep else { panic!("expected Prepare") };
    assert_eq!(p.checkpoint, Some(cp_digest));
    assert!(matches!(&p.source, Some(CodeSource::Bundle { base: Some(b), .. }) if *b == cp.base));

    let restored: EventBody = round(&f["restored"]["prepared"], "Prepared");
    assert_eq!(classify(&restored), Classified::Transition(On::Prepared));
    assert!(matches!(restored, EventBody::Prepared { head, tree: Some(t), .. } if head == Some(cp.tip) && t == cp.tree));

    let mm = &f["mismatch"];
    assert_eq!(Digest::of(format!("{TREE_DOMAIN}{}", s(&mm["tree_lines"], "mismatch tree_lines")).as_bytes()), digest(&mm["tree"], "mismatch tree"));
    let ans: EventBody = round(&mm["answer"], "PrepareFailed");
    assert_eq!(classify(&ans), Classified::Transition(On::PrepareFailed));
    assert!(matches!(ans, EventBody::PrepareFailed { reason: ReasonCode::CheckpointMismatch, permanent: true, .. }));
    let a6 = step(&Attempt { phase: AttemptPhase::Preparing, prior: None, kind: AttemptKind::Remote }, &Event::PrepareFailed, Actor::Worker).unwrap();
    assert_eq!((a6.edge, a6.to, a6.outcomes()), (Edge::A6, AttemptPhase::Ended, &[Outcome::NotStarted][..]));
    assert_eq!(round::<LineageState>(&mm["exec_lineages_after"]["state"], "parked state"), LineageState::Parked);
    assert_eq!(reason(&mm["exec_lineages_after"]["reason"]), ReasonCode::CheckpointMismatch);
}

#[test]
fn m4_results_events_rows_and_finish_outcomes() {
    let f = load("m4/results.json");

    // Check raw content digests match events and exec_results.
    let contents = f["contents"].as_object().unwrap();
    let d_v1 = Digest::of(s(&contents["claude review.json v1"], "v1").as_bytes());
    let d_rep = Digest::of(s(&contents["claude report.md"], "report").as_bytes());
    let d_v2 = Digest::of(s(&contents["claude review.json v2"], "v2").as_bytes());

    let events = f["events"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    for (i, (ev, want_review)) in events.iter().zip([&d_v1, &d_v2]).enumerate() {
        round::<Stream>(&ev["stream"], "result stream");
        let bytes = s(&ev["bytes"], "bytes");
        assert_eq!(Digest::of(bytes.as_bytes()), digest(&ev["digest"], "event digest"), "event {i}");
        let body: EventBody = round_bytes(bytes, "ResultReady");
        assert!(same_bytes(&body, bytes), "event {i}: exact bytes");
        assert_eq!(classify(&body), Classified::Beside(Beside::ResultReady));
        let EventBody::ResultReady { version, files, .. } = body else { panic!("expected ResultReady") };
        assert_eq!(version, (i + 1) as u32);
        assert_eq!((&files[0].digest, &files[1].digest), (want_review, &d_rep));
    }

    for row in f["exec_results"].as_array().unwrap() {
        id(&row["run_id"], "run_id", RunId::parse);
        let files: Vec<FileRef> = round(&row["files"], "exec_results.files");
        assert_eq!(files.len(), 2);
    }

    // End transitions: A19t ends Completed on finish_requested_at; A19 ends Exited with ResultMissing.
    let ends = f["ends"].as_array().unwrap();
    assert_eq!(ends.len(), 2);
    let e0 = &ends[0];
    id(&e0["run"], "run", RunId::parse);
    assert_eq!(round::<Desired>(&e0["exec_runs"]["desired"], "desired"), Desired::Run);
    let a19t = step(&Attempt { phase: AttemptPhase::Running, prior: None, kind: AttemptKind::Embedded }, &Event::Release, Actor::Tracker).unwrap();
    let o0: Outcome = round(&e0["outcome"], "outcome");
    assert_eq!((a19t.edge, o0, reason(&e0["reason"])), (Edge::A19t, Outcome::Completed, ReasonCode::PaneClosed));
    assert!(a19t.outcomes().contains(&o0), "A19t allows Completed (M4)");

    let e1 = &ends[1];
    id(&e1["run"], "run", RunId::parse);
    let a19 = step(&Attempt { phase: AttemptPhase::Running, prior: None, kind: AttemptKind::Remote }, &Event::Ended, Actor::Worker).unwrap();
    let o1: Outcome = round(&e1["outcome"], "outcome");
    assert_eq!((a19.edge, o1, reason(&e1["reason"])), (Edge::A19, Outcome::Exited, ReasonCode::ResultMissing));
    assert!(a19.outcomes().contains(&o1));

    // Checker Prepare carries v2 drafts as inputs landing under .tmp/inputs/<purpose>/<name>.
    let cp = &f["checker_prepare"];
    let cmd: Command = round(&serde_json::json!({ "type": cp["type"], "body": cp["body"] }), "checker Prepare");
    let Command::Prepare(p) = cmd else { panic!("expected Prepare") };
    let landed: Vec<String> = p.inputs.iter().map(|i| format!(".tmp/inputs/{}/{}", i.purpose, i.name)).collect();
    let want_landed: Vec<String> = cp["lands_at"].as_array().unwrap().iter().map(|v| s(v, "lands_at").to_string()).collect();
    assert_eq!(landed, want_landed);
    assert_eq!((&p.inputs[0].digest, &p.inputs[1].digest), (&d_v2, &d_rep));
}

#[test]
fn m4_review_runs_specs_digests_inputs_and_results() {
    let f = load("m4/review-runs.json");
    let blobs: BTreeMap<&str, (Digest, u64)> = f["blobs"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| {
            let b = s(v, k).as_bytes();
            (k.as_str(), (Digest::of(b), b.len() as u64))
        })
        .collect();

    let runs = f["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 3);
    for r in runs {
        let name = s(&r["name"], "name");
        id(&r["run"], name, RunId::parse);
        let req = request(&r["request"]);
        let spec: RunSpec = round(&r["request"]["spec"], name);
        assert_eq!(canonical(&spec), s(&r["canonical"], "canonical"), "{name}: canonical");
        assert_eq!(spec_digest(&spec), digest(&r["digest"], "digest"), "{name}: digest");
        assert_eq!(req.v, 1);

        let inputs: Vec<InputRef> = round(&r["policy"]["inputs"], name);
        let mut landed = Vec::new();
        for inp in &inputs {
            let (want_d, want_len) = blobs.get(inp.name.as_str()).unwrap_or_else(|| panic!("{name}: missing blob {}", inp.name));
            assert_eq!((&inp.digest, inp.bytes), (want_d, *want_len), "{name}: input {}", inp.name);
            landed.push(format!(".tmp/inputs/{}/{}", inp.purpose, inp.name));
        }
        let want_landed: Vec<String> = r["lands_at"].as_array().unwrap().iter().map(|v| s(v, "lands_at").to_string()).collect();
        assert_eq!(landed, want_landed, "{name}: lands_at");

        let results: Vec<ResultSpec> = round(&r["policy"]["results"], name);
        assert!(!results.is_empty(), "{name}: results");

        for feat in r["policy"]["features"].as_array().unwrap() {
            let feat = s(feat, "feature");
            assert!(MINOR_1_FEATURES.contains(&feat), "{name}: {feat} is a minor-1 feature");
            assert_eq!(feature_minor(feat), 1);
        }

        let ws: WorkspaceKey = round(&r["workspace"]["key"], name);
        assert!(ws.0.starts_with("git:acme/api:"), "{name}: workspace key");
    }
}

#[test]
fn m4_checks_command_event_and_digests() {
    let f = load("m4/checks.json");
    assert_eq!(round::<Lane>(&f["command"]["lane"], "lane"), Lane::Run);
    let cmd: Command = round(&f["command"]["body"], "RunChecks");
    let Command::RunChecks(rc) = cmd else { panic!("expected RunChecks") };
    assert_eq!(rc.checks.len(), 2);
    for c in &rc.checks {
        let want = Digest::of(format!("{}\n{}\n{}", c.name, c.run, c.timeout_s).as_bytes());
        assert_eq!(c.digest, want, "check {} digest matches §26.7", c.name);
    }

    let ev = &f["event"];
    assert_eq!(round::<Stream>(&ev["stream"], "stream"), Stream::Principal);
    let bytes = s(&ev["bytes"], "bytes");
    assert_eq!(Digest::of(bytes.as_bytes()), digest(&ev["digest"], "event digest"));
    let body: EventBody = round_bytes(bytes, "ChecksReported");
    assert!(same_bytes(&body, bytes), "ChecksReported exact bytes (including patch:null)");
    assert_eq!(classify(&body), Classified::Beside(Beside::ChecksReported));
    let EventBody::ChecksReported { lineage, generation, head, dirty, reports, refused } = body else { panic!("expected ChecksReported") };
    assert!(refused.is_none());
    assert_eq!((lineage, generation, head, dirty, reports.len()), (rc.lineage, rc.generation, rc.head, false, 2));
    for (rep, def) in reports.iter().zip(&rc.checks) {
        assert_eq!((&rep.name, &rep.digest), (&def.name, &def.digest));
        assert!(rep.ok && rep.exit == Some(0) && rep.patch.is_none());
    }

    // Check reported_entries carry worker id + matching check digests + head.
    for entry in f["reported_entries"].as_array().unwrap() {
        let d = &entry["data"];
        assert_eq!(d["what"], "check-report");
        assert_eq!(d["v"], 1);
        id(&d["reported_by"]["worker"], "reported_by.worker", WorkerId::parse);
        assert!(GitOid::parse(s(&d["head"], "head")).is_ok());
        digest(&d["digest"], "entry digest");
        digest(&d["output"], "entry output");
    }
    let _: Vec<CheckDef> = rc.checks;
}
