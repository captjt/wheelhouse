//! Enrollment and the owner's worker commands: codes, invites kept by hash, 403 for a code
//! that can't enroll, the signed `Enrolled`, enrolling again with a new
//! key (T07: the old key dies), drain, undrain and revoke (with their
//! audit, replay and stale enrollment), revoke's edges, and the sandbox
//! credential.

use super::*;
use crate::control::worker_api::tests::{Caller, exchange_body, hub, laptop_key, pinned, register_http, send};
use crate::execution::ids::BootId;
use crate::execution::wire::Principal;

fn invite_req(label: &str) -> InviteRequest {
    serde_json::from_value(json!({ "label": label })).unwrap()
}

fn enroll_req(code: &str, key: &Key) -> Enroll {
    Enroll { v: 1, code: code.into(), kind: EnrollKind::Host, key: key.keyid(), label: "mbp".into(), capabilities: None, prior: None }
}

fn cmd(action: &str, enrollment: EnrollmentGen, reason: Option<&str>) -> WorkerCommand {
    serde_json::from_value(json!({ "command_id": cs::new_id(), "action": action, "expected_enrollment": enrollment, "reason": reason })).unwrap()
}

/// A code is `whinv1_<43 base64url>.<16 hex>`; its fingerprint is the
/// control key's; only its secret's hash is kept.
#[test]
fn a_code_names_its_key_and_is_kept_only_by_hash() {
    let key = Key::from_seed("exec-control", &[7u8; 32]).unwrap();
    let fp = fingerprint(&key.keyid()).unwrap();
    assert_eq!(fp.len(), 32, "128 bits");
    let (code, hash) = new_code(&fp);
    let (secret, f) = parse_code(&code).unwrap();
    assert_eq!(f, fp);
    assert!(secret.starts_with(INVITE_PREFIX) && secret.len() == INVITE_PREFIX.len() + 43);
    assert_eq!(code_hash(secret), hash);
    assert_ne!(new_code(&fp).0, code, "each code new");
    for bad in [
        "",
        "whinv1_short.0123456789abcdef",
        &code.replace('.', "-"),
        &format!("{secret}.XYZ"),
        &format!("{secret}.0123456789ABCDEF0123456789ABCDEF"),
        &format!("{secret}.0123456789abcdef"),
        "whinv2_x.0123456789abcdef0123456789abcdef",
    ] {
        assert!(parse_code(bad).is_none(), "{bad:?}");
    }
    assert_eq!(fingerprint("ed25519:nothex"), None);
}

/// The invite's code is shown once; the store keeps its
/// hash, never the secret; a label a live worker has is 409.
#[tokio::test]
async fn an_invite_shows_its_code_once_and_keeps_only_its_hash() {
    let shared = hub();
    let i = invite(&shared, invite_req("mbp")).unwrap();
    let (secret, fp) = parse_code(&i.code).unwrap();
    assert_eq!(i.control["fingerprint"], fp);
    let dump: Vec<(String, String, String)> = {
        let core = shared.lock();
        let mut st = core.store.conn().prepare("SELECT code_hash, label, grant_json FROM exec_invites").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(|x| x.unwrap()).collect()
    };
    assert_eq!(dump.len(), 1);
    assert_eq!(dump[0].0, code_hash(secret));
    assert!(!format!("{dump:?}").contains(&secret[INVITE_PREFIX.len()..]), "the secret isn't kept");
    let g: Grant = serde_json::from_str(&dump[0].2).unwrap();
    assert_eq!((g.max_slots, g.trust, g.roles.into_iter().collect::<Vec<_>>()), (DEFAULT_SLOTS, TrustClass::Owner, vec![RoleKind::Agent]));
    // Taken by a live worker: 409.
    enroll(&shared, &enroll_req(&i.code, &laptop_key())).unwrap();
    assert_eq!(invite(&shared, invite_req("mbp")).unwrap_err().code, ErrorCode::LabelTaken);
    // A bad label, a provider rotation, a pool there isn't (M3), a TTL out of range: refused.
    assert_eq!(invite(&shared, invite_req("no spaces")).unwrap_err().code, ErrorCode::Malformed);
    assert_eq!(invite(&shared, serde_json::from_value(json!({ "label": "yard", "kind": "provider", "rotate": true })).unwrap()).unwrap_err().code, ErrorCode::InvalidSpec);
    assert_eq!(invite(&shared, serde_json::from_value(json!({ "label": "y", "grant": { "pools": ["yard:x"] } })).unwrap()).unwrap_err().code, ErrorCode::InvalidSpec);
    assert_eq!(invite(&shared, serde_json::from_value(json!({ "label": "y", "ttl_s": 5 })).unwrap()).unwrap_err().code, ErrorCode::Malformed);
    let audit: i64 = shared.lock().store.conn().query_row("SELECT count(*) FROM exec_audit WHERE action IN ('invite', 'enroll')", [], |r| r.get(0)).unwrap();
    assert_eq!(audit, 2);
}

/// `Enrolled` is signed over its lines with the key the code names;
/// a used, expired, unknown or malformed code is 403 with nothing more
/// said (the same body each time).
#[tokio::test]
async fn a_code_enrolls_once_and_anything_else_is_403_with_nothing_more() {
    let shared = hub();
    let i = invite(&shared, invite_req("mbp")).unwrap();
    let key = laptop_key();
    let e = enroll(&shared, &enroll_req(&i.code, &key)).unwrap();
    let (_, fp) = parse_code(&i.code).unwrap();
    assert_eq!(fingerprint(&e.control_key).unwrap(), fp);
    assert!(verify_lines(&e.control_key, &e.signed_lines(&key.keyid(), &i.code), &e.signature));
    assert!(!verify_lines(&e.control_key, &e.signed_lines(&Key::from_seed("worker", &[1u8; 32]).unwrap().keyid(), &i.code), &e.signature), "it names the worker's key");
    assert!(!verify_lines(&e.control_key, &e.signed_lines(&key.keyid(), &format!("{}x", i.code)), &e.signature), "it names the code it answers");
    assert_eq!((e.enrollment, e.authority), (1, 1));
    // Expired: an invite whose time passed.
    let old = invite(&shared, invite_req("mini")).unwrap();
    shared.lock().store.conn().execute("UPDATE exec_invites SET expires_at = '2000-01-01T00:00:00.000Z' WHERE label = 'mini'", []).unwrap();
    let unknown = format!("{INVITE_PREFIX}{}.{fp}", "A".repeat(43));
    let mut bodies = Vec::new();
    for code in [i.code.as_str(), old.code.as_str(), unknown.as_str(), "nonsense"] {
        let other = Key::from_seed("worker", &[3u8; 32]).unwrap();
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/worker/v1/enroll")
            .header("host", "127.0.0.1:7500")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(serde_json::to_vec(&enroll_req(code, &other)).unwrap()))
            .unwrap();
        let (status, _, body) = send(&shared, req).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{code}");
        let mut v: Value = serde_json::from_slice(&body).unwrap();
        v["error"]["correlation"] = Value::Null;
        bodies.push(v);
    }
    assert!(bodies.windows(2).all(|w| w[0] == w[1]), "nothing more said: {bodies:?}");
    assert_eq!(bodies[0]["error"]["code"], "forbidden");
    // The same key enrolling again as another worker: never two workers.
    let again = invite(&shared, invite_req("mbp2")).unwrap();
    match enroll(&shared, &enroll_req(&again.code, &key)) {
        Err(NotEnrolled::Bad(e)) => assert_eq!(e.code, ErrorCode::LabelTaken),
        other => panic!("{other:?}"),
    }
}

/// T07's key replacement (rotation and re-enrollment): revoked,
/// then invited again under its label, the worker enrolls with a new key
/// and keeps its ID, at enrollment 2. Its old key's requests are 401 from
/// then on; its old enrollment's commands died with it; it registers with
/// the new key.
#[tokio::test]
async fn enrolled_again_it_keeps_its_id_and_its_old_key_dies() {
    let shared = hub();
    let old = Caller::new(&shared, "mbp", laptop_key());
    let w = register_http(&shared, &old, BootId(cs::new_id()), "host-mbp").await;
    command(&shared, "mbp", &cmd("drain", 1, Some("one"))).unwrap();
    command(&shared, "mbp", &cmd("revoke", 1, Some("a new disk"))).unwrap();
    let i = invite(&shared, invite_req("mbp")).unwrap();
    let new_key = Key::from_seed("worker", &[4u8; 32]).unwrap();
    let e = enroll(&shared, &enroll_req(&i.code, &new_key)).unwrap();
    assert_eq!((e.worker, e.enrollment), (old.worker, 2));
    let pending: i64 = shared
        .lock()
        .store
        .conn()
        .query_row("SELECT count(*) FROM exec_outbox WHERE principal = ?1 AND state = 'pending'", [cs::worker_principal(old.worker)], |r| r.get(0))
        .unwrap();
    assert_eq!(pending, 0, "the old enrollment's commands died with it");
    // The old key, at either enrollment: 401.
    assert_eq!(send(&shared, old.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![], 0))).await.0, StatusCode::UNAUTHORIZED);
    let old2 = Caller { enrollment: 2, key: laptop_key(), worker: old.worker, control: old.control, skew_ms: 0 };
    assert_eq!(send(&shared, old2.request("POST", "/worker/v1/register", b"{}")).await.0, StatusCode::UNAUTHORIZED);
    // The new key registers, at enrollment 2: one row, one worker.
    let new = Caller { key: new_key, enrollment: 2, worker: old.worker, control: old.control, skew_ms: 0 };
    let w2 = register_http(&shared, &new, BootId(cs::new_id()), "host-mbp").await;
    assert_eq!(w2.header.principal, Principal::Worker { worker: old.worker, enrollment: 2 });
    let rows: i64 = shared.lock().store.conn().query_row("SELECT count(*) FROM exec_workers WHERE label = 'mbp'", [], |r| r.get(0)).unwrap();
    assert_eq!(rows, 1, "no double capacity");
}

/// Drain, undrain and revoke check the enrollment the owner saw,
/// take a command ID once (the same answer again; another command under
/// it is a conflict), queue their command on the control lane, and are
/// audited. Revoke needs a reason; the embedded worker can't be drained.
#[tokio::test]
async fn owner_commands_check_the_enrollment_replay_and_are_audited() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let drain = cmd("drain", 1, Some("maintenance"));
    let first = command(&shared, "mbp", &drain).unwrap();
    let view: Value = serde_json::from_str(&first).unwrap();
    assert_eq!((view["state"].as_str(), view["enrollment"].as_u64()), (Some("draining"), Some(1)));
    assert_eq!(command(&shared, "mbp", &drain).unwrap(), first, "the same answer, byte for byte");
    let reuse = WorkerCommand { action: WorkerAction::Undrain, ..drain.clone() };
    assert_eq!(command(&shared, "mbp", &reuse).unwrap_err().code, ErrorCode::RequestConflict);
    let stale = command(&shared, "mbp", &cmd("undrain", 3, None)).unwrap_err();
    assert_eq!((stale.code, stale.revision), (ErrorCode::StaleRevision, Some(1)));
    assert_eq!(command(&shared, "nobody", &cmd("drain", 1, None)).unwrap_err().code, ErrorCode::NotFound);
    assert_eq!(command(&shared, "mbp", &cmd("revoke", 1, None)).unwrap_err().code, ErrorCode::InvalidSpec);
    command(&shared, "mbp", &cmd("undrain", 1, None)).unwrap();
    let pending = cs::outbox_pending(shared.lock().store.conn(), &cs::worker_principal(c.worker)).unwrap();
    assert_eq!(
        pending.iter().map(|x| (x.lane, matches!(x.body, Command::Drain(_)), matches!(x.body, Command::Undrain))).collect::<Vec<_>>(),
        [(Lane::Control, true, false), (Lane::Control, false, true)]
    );
    command(&shared, "mbp", &cmd("revoke", 1, Some("sold it"))).unwrap();
    assert_eq!(command(&shared, "mbp", &cmd("drain", 1, None)).unwrap_err().code, ErrorCode::InvalidState, "revoked");
    let audit: Vec<(String, String)> = {
        let core = shared.lock();
        let mut st = core.store.conn().prepare("SELECT action, COALESCE(reason, '') FROM exec_audit WHERE principal = 'owner' AND action <> 'invite' ORDER BY rowid").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|x| x.unwrap()).collect()
    };
    assert_eq!(audit, [("drain".into(), "maintenance".into()), ("undrain".into(), String::new()), ("revoke".into(), "sold it".into())]);
    // The embedded worker isn't the owner's to drain here.
    let core = shared.lock();
    cs::enroll_embedded(core.store.conn(), WorkerId(cs::new_id()), "this-mac", &laptop_key().keyid(), &crate::time::now_ms()).ok();
    drop(core);
    assert_eq!(command(&shared, "this-mac", &cmd("drain", 1, None)).unwrap_err().code, ErrorCode::InvalidState);
}

/// Revoke: an attempt not yet bound ends `not_started` (A3,
/// `worker_revoked`) and its run is queued again; a live one goes Unknown
/// (A22) with that reason; the Revoke command waits on the control lane
/// for the exchange that's waiting, and the worker's next request is 401.
#[tokio::test]
async fn revoke_ends_what_isnt_bound_and_makes_live_attempts_unknown() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let w = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    let offered = pinned(&shared, c.worker);
    let live = pinned(&shared, c.worker);
    // `live` goes Starting: its Reserved and Prepared, as the worker sends them.
    let offer = cs::attempt(shared.lock().store.conn(), live).unwrap().unwrap().offer_id.unwrap();
    let evs = |seq: u64, body: crate::execution::wire::EventBody| {
        let bytes = serde_json::to_string(&body).unwrap();
        crate::execution::wire::WireEvent {
            stream: crate::execution::wire::Stream::Attempt { attempt: live },
            seq,
            event: crate::execution::ids::EventId(cs::new_id()),
            lane: Lane::Run,
            digest: crate::execution::ids::Digest::of(bytes.as_bytes()),
            bytes,
        }
    };
    let events = vec![
        evs(1, crate::execution::wire::EventBody::Reserved { offer, workspace: None }),
        evs(2, crate::execution::wire::EventBody::Prepared { cwd: "/Users/you/git/api".into(), head: None, tree: None }),
    ];
    let (status, _, b) = send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, events, 0))).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(cs::attempt(shared.lock().store.conn(), live).unwrap().unwrap().phase, AttemptPhase::Starting);
    command(&shared, "mbp", &cmd("revoke", 1, Some("lost it"))).unwrap();
    let core = shared.lock();
    let conn = core.store.conn();
    let (o, l) = (cs::attempt(conn, offered).unwrap().unwrap(), cs::attempt(conn, live).unwrap().unwrap());
    assert_eq!((o.phase, o.outcome, o.end_reason), (AttemptPhase::Ended, Some(Outcome::NotStarted), Some(ReasonCode::WorkerRevoked)));
    assert_eq!(cs::run(conn, offered.run).unwrap().unwrap().status, crate::execution::state::RunStatus::Queued, "queued again");
    assert_eq!((l.phase, l.prior_phase, l.reason), (AttemptPhase::Unknown, Some(AttemptPhase::Starting), Some(ReasonCode::WorkerRevoked)));
    let pending = cs::outbox_pending(conn, &cs::worker_principal(c.worker)).unwrap();
    assert_eq!(pending.len(), 1, "only the Revoke: the rest died");
    assert!(matches!(pending[0].body, Command::Revoke(_)) && pending[0].lane == Lane::Control);
    drop(core);
    assert_eq!(send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![], 0))).await.0, StatusCode::UNAUTHORIZED);
}

/// The sandbox credential: the provider's signature, its
/// control plane and provider, the derived worker, at most 15 minutes from
/// issue, not expired (with the 5-minute allowance), a sandbox not gone.
#[test]
fn a_sandbox_credential_checks_as_the_contract_says() {
    let provider_key = Key::from_seed("provider", &[11u8; 32]).unwrap();
    let control = ControlId(cs::new_id());
    let provider = ProviderId(cs::new_id());
    let now_ms = 1_800_000_000_000i64;
    let rk = receipt_key_fingerprint(&Key::from_seed("sbx-rk", &[22u8; 32]).unwrap().keyid());
    let claim = |sandbox: &str, exp: i64| SandboxClaim {
        v: 1,
        control,
        provider,
        sandbox: sandbox.into(),
        worker: sandbox_worker(provider, sandbox),
        boot: crate::execution::ids::BootId(cs::new_id()),
        rk: rk.clone(),
        exp,
    };
    let key = provider_key.keyid();
    let check = SandboxCheck { control, provider, provider_key: &key, gone: false, now_ms };
    let good = claim("sb-d12", now_ms / 1000 + 600);
    let cred = sandbox_credential(&provider_key, &good);
    assert!(cred.starts_with(SANDBOX_PREFIX));
    assert_eq!(verify_sandbox(&cred, &check).unwrap(), good);
    // The derived worker ID: stable across pods, never another sandbox's.
    assert_eq!(sandbox_worker(provider, "sb-d12"), sandbox_worker(provider, "sb-d12"));
    assert_ne!(sandbox_worker(provider, "sb-d12"), sandbox_worker(provider, "sb-d13"));
    let err = |c: &str, k: &SandboxCheck<'_>| verify_sandbox(c, k).unwrap_err().to_string();
    // Another key signed it; a byte of its payload changed.
    assert!(err(&sandbox_credential(&Key::from_seed("x", &[12u8; 32]).unwrap(), &good), &check).contains("didn't sign"));
    let (p, s) = cred[SANDBOX_PREFIX.len()..].split_once('.').unwrap();
    let mut payload = B64URL.decode(p).unwrap();
    payload[5] ^= 1;
    assert!(verify_sandbox(&format!("{SANDBOX_PREFIX}{}.{s}", B64URL.encode(&payload)), &check).is_err());
    // Expired past the allowance; within it, taken.
    assert!(err(&sandbox_credential(&provider_key, &claim("sb", now_ms / 1000 - 301)), &check).contains("expired"));
    assert!(verify_sandbox(&sandbox_credential(&provider_key, &claim("sb", now_ms / 1000 - 299)), &check).is_ok());
    // Longer than 10 minutes from now (total accepted life at most 15 minutes with the 5-min allowance).
    assert!(err(&sandbox_credential(&provider_key, &claim("sb", now_ms / 1000 + 10 * 60 + 1)), &check).contains("longer than 10"));
    // Another worker than its sandbox's; another control plane or provider; a gone sandbox.
    let mut wrong = good.clone();
    wrong.worker = WorkerId(cs::new_id());
    assert!(err(&sandbox_credential(&provider_key, &wrong), &check).contains("isn't its sandbox's"));
    assert!(err(&cred, &SandboxCheck { control: ControlId(cs::new_id()), ..check_clone(&check) }).contains("another control plane"));
    assert!(err(&cred, &SandboxCheck { provider: ProviderId(cs::new_id()), ..check_clone(&check) }).contains("another provider"));
    assert!(err(&cred, &SandboxCheck { gone: true, ..check_clone(&check) }).contains("gone"));
    assert!(err("Bearer something", &check).contains("not a sandbox credential"));
    assert!(err(&format!("{SANDBOX_PREFIX}abc"), &check).contains("payload and a signature"));
    // A malformed `rk` fingerprint is refused.
    let mut bad_rk = good.clone();
    bad_rk.rk = "not-hex".into();
    assert!(err(&sandbox_credential(&provider_key, &bad_rk), &check).contains("receipt key fingerprint"));
}

fn check_clone<'a>(c: &SandboxCheck<'a>) -> SandboxCheck<'a> {
    SandboxCheck { control: c.control, provider: c.provider, provider_key: c.provider_key, gone: c.gone, now_ms: c.now_ms }
}

/// A sandbox credential with `exp > now + 600 s` is
/// refused, and an accepted credential works until `exp + 300 s`, so its
/// total accepted life after the control plane first sees it is at most
/// 15 minutes (900 s), whatever the provider's clock.
#[test]
fn sandbox_credential_total_life_is_at_most_15_minutes() {
    let provider_key = Key::from_seed("provider", &[15u8; 32]).unwrap();
    let control = ControlId(cs::new_id());
    let provider = ProviderId(cs::new_id());
    let t0_s = 1_800_000_000i64;
    let key = provider_key.keyid();
    let check_at = |s: i64| SandboxCheck { control, provider, provider_key: &key, gone: false, now_ms: s * 1000 };
    let rk = receipt_key_fingerprint(&Key::from_seed("sbx-bound-rk", &[23u8; 32]).unwrap().keyid());
    let mint = |exp: i64| {
        sandbox_credential(
            &provider_key,
            &SandboxClaim {
                v: 1,
                control,
                provider,
                sandbox: "sb-bound".into(),
                worker: sandbox_worker(provider, "sb-bound"),
                boot: crate::execution::ids::BootId(cs::new_id()),
                rk: rk.clone(),
                exp,
            },
        )
    };
    // Upper bound: exp <= now + 600 s (10 minutes).
    let max_cred = mint(t0_s + 600);
    assert!(verify_sandbox(&max_cred, &check_at(t0_s)).is_ok(), "exp = now + 600 s accepted");
    assert!(verify_sandbox(&mint(t0_s + 601), &check_at(t0_s)).is_err(), "exp = now + 601 s must be refused");
    assert!(verify_sandbox(&mint(t0_s + 900), &check_at(t0_s)).is_err(), "exp = now + 900 s must be refused");
    // Total accepted life from t0: valid through exp + 300 s = t0 + 900 s, refused at t0 + 901 s.
    assert!(verify_sandbox(&max_cred, &check_at(t0_s + 900)).is_ok(), "accepted at exactly 15 minutes (exp + 300 s)");
    assert!(verify_sandbox(&max_cred, &check_at(t0_s + 901)).is_err(), "refused 1 s past 15 minutes");
    // Lower bound: 300 s allowance past exp kept.
    assert!(verify_sandbox(&mint(t0_s - 300), &check_at(t0_s)).is_ok(), "300 s past exp accepted");
    assert!(verify_sandbox(&mint(t0_s - 301), &check_at(t0_s)).is_err(), "301 s past exp refused");
}

/// Centralized per-worker configuration: `GET`/`PATCH /api/v1/workers/{w}/config`,
/// CAS (`expected_revision`), `command_id` idempotency, validation bounds, `null`
/// override clearing, `WorkerView` + change-feed propagation, and agent `403` guard.
#[tokio::test]
async fn worker_config_get_patch_cas_validation_null_clear_and_agent_guard() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());

    // Initial GET returns revision 0 and system defaults as effective.
    let v0 = get_config(&shared, "mbp").unwrap();
    assert_eq!(v0.worker, c.worker);
    assert_eq!(v0.revision, 0);
    assert!(v0.desired.is_empty());
    assert_eq!(v0.effective.min_disk_mb, Some(2048));
    assert_eq!(v0.effective.register_deadline_s, Some(60));
    assert_eq!(v0.effective.rex.as_deref(), Some("auto"));

    // PATCH with command_id updates desired config, bumps revision to 1, and audits.
    let cmd_id = crate::execution::ids::CommandId(cs::new_id());
    let req1: PatchWorkerConfig = serde_json::from_value(json!({
        "expected_revision": 0,
        "command_id": cmd_id,
        "patch": {
            "slots": 6,
            "min_disk_mb": 4096,
            "register_deadline_s": 90,
            "rex": "api",
            "power_keep_awake": true,
            "power_on_battery": true,
            "checkouts": { "Acme/API": "~/git/api" },
            "allowed_folders": ["~/git"],
            "path_dirs": ["/opt/homebrew/bin"]
        }
    }))
    .unwrap();
    let raw1 = patch_config(&shared, "mbp", &req1).unwrap();
    let v1: WorkerConfigView = serde_json::from_str(&raw1).unwrap();
    assert_eq!(v1.revision, 1);
    assert_eq!(v1.desired.slots, Some(6));
    assert_eq!(v1.desired.min_disk_mb, Some(4096));
    assert_eq!(v1.desired.register_deadline_s, Some(90));
    assert_eq!(v1.desired.rex.as_deref(), Some("api"));
    assert_eq!(v1.desired.power_keep_awake, Some(true));
    assert_eq!(v1.desired.power_on_battery, Some(true));
    assert_eq!(v1.desired.checkouts.as_ref().and_then(|m| m.get("acme/api")).map(String::as_str), Some("~/git/api"));
    assert_eq!(v1.effective.slots, Some(6));

    // Idempotent replay with same command_id returns identical bytes.
    assert_eq!(patch_config(&shared, "mbp", &req1).unwrap(), raw1);
    // Reusing command_id with different body returns 409 request_conflict.
    let conflict: PatchWorkerConfig = serde_json::from_value(json!({
        "expected_revision": 0,
        "command_id": cmd_id,
        "patch": { "slots": 3 }
    }))
    .unwrap();
    assert_eq!(patch_config(&shared, "mbp", &conflict).unwrap_err().code, ErrorCode::RequestConflict);

    // Stale expected_revision returns 409 stale_revision with current revision.
    let stale: PatchWorkerConfig = serde_json::from_value(json!({
        "expected_revision": 0,
        "patch": { "slots": 3 }
    }))
    .unwrap();
    let stale_err = patch_config(&shared, "mbp", &stale).unwrap_err();
    assert_eq!((stale_err.code, stale_err.revision), (ErrorCode::StaleRevision, Some(1)));

    // Validation rejects unknown keys, out-of-range bounds, bad rex, bad checkout slug, relative paths.
    for bad in [
        json!({ "expected_revision": 1, "patch": { "unknown_key": 1 } }),
        json!({ "expected_revision": 1, "patch": { "slots": 10001 } }),
        json!({ "expected_revision": 1, "patch": { "min_disk_mb": 2000000 } }),
        json!({ "expected_revision": 1, "patch": { "register_deadline_s": 5 } }),
        json!({ "expected_revision": 1, "patch": { "register_deadline_s": 601 } }),
        json!({ "expected_revision": 1, "patch": { "rex": "herdr" } }),
        json!({ "expected_revision": 1, "patch": { "checkouts": { "not-a-slug": "/tmp/a" } } }),
        json!({ "expected_revision": 1, "patch": { "checkouts": { "acme/api": "relative/path" } } }),
        json!({ "expected_revision": 1, "patch": { "allowed_folders": ["relative"] } }),
    ] {
        let req: PatchWorkerConfig = serde_json::from_value(bad).unwrap();
        assert_eq!(patch_config(&shared, "mbp", &req).unwrap_err().code, ErrorCode::InvalidSpec);
    }

    // Sending null clears control-plane override back to local/default and bumps revision to 2.
    let clear: PatchWorkerConfig = serde_json::from_value(json!({
        "expected_revision": 1,
        "patch": { "slots": null, "checkouts": null, "rex": null }
    }))
    .unwrap();
    let v2: WorkerConfigView = serde_json::from_str(&patch_config(&shared, "mbp", &clear).unwrap()).unwrap();
    assert_eq!(v2.revision, 2);
    assert_eq!(v2.desired.slots, None);
    assert_eq!(v2.desired.checkouts, None);
    assert_eq!(v2.desired.rex, None);
    assert_eq!(v2.effective.rex.as_deref(), Some("auto"));

    // WorkerView exposes config and exec_audit recorded config updates.
    {
        let core = shared.lock();
        let view = crate::control::views::worker_view(core.store.conn(), c.worker, &crate::control::views::NoLinks, &core.clock.wall()).unwrap().unwrap();
        assert_eq!(view.config.as_ref().map(|cfg| cfg.revision), Some(2));
        let audit_n: i64 = core.store.conn().query_row("SELECT COUNT(*) FROM exec_audit WHERE action = 'config'", [], |r| r.get(0)).unwrap();
        assert_eq!(audit_n, 2);
    }

    // Agent caller guard: PATCH /api/v1/workers/{w}/config is owner-gated (403 for agent processes).
    assert!(crate::peer::acts_on_owner_gate(&axum::http::Method::PATCH, &format!("/api/v1/workers/{}/config", c.worker.hex())));
    assert_eq!(crate::peer::guarded(&axum::http::Method::PATCH, &format!("/api/v1/workers/{}/config", c.worker.hex())), Some(crate::peer::Guarded::OwnerGate));
    // Socket request without peer credentials fails closed with 403 on PATCH /api/v1/workers/{w}/config.
    let req = axum::http::Request::builder()
        .method("PATCH")
        .uri(format!("/api/v1/workers/{}/config", c.worker.hex()))
        .header("host", "127.0.0.1:7500")
        .header("x-wheelhouse", "cli")
        .header("content-type", "application/json")
        .extension(crate::peer::OnSocket)
        .body(axum::body::Body::from(r#"{"expected_revision":2,"patch":{"slots":2}}"#))
        .unwrap();
    let (status, _, _) = send(&shared, req).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[test]
fn premerge_adopt_pane_rejects_closed_held_protocol_dockets_and_preserves_pending_adopt() {
    use crate::execution::wire::{CapacityNow, Coverage, Inventory, RuntimeInventory};

    let mut core = crate::hub::test_core();
    let open_docket = core.open(&crate::hub::Who::Owner, "Open work", json!({})).unwrap();
    let closed_docket = core.open(&crate::hub::Who::Owner, "Closed work", json!({})).unwrap();
    core.append(&closed_docket, "set", &crate::hub::Who::Owner, None, json!({ "status": "done" })).unwrap();
    let held_docket = core.open(&crate::hub::Who::Owner, "Held work", json!({})).unwrap();
    core.append(&held_docket, "set", &crate::hub::Who::Owner, None, json!({ "hold": "paused" })).unwrap();
    let review_docket = core.open(&crate::hub::Who::Owner, "Review PR", json!({ "protocol": "review" })).unwrap();
    let build_docket = core.open(&crate::hub::Who::Owner, "Build PR", json!({ "protocol": "build" })).unwrap();

    let worker = WorkerId(cs::new_id());
    let now = crate::time::now_ms();
    let grant = serde_json::to_string(&Grant {
        revision: 1,
        projects: Default::default(),
        roles: Default::default(),
        pools: Default::default(),
        max_slots: 0,
        trust: crate::execution::worker::TrustClass::Owner,
        labels: Default::default(),
    })
    .unwrap();
    core.store
        .conn_for_tests()
        .execute(
            "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, features, created_at, updated_at)
             VALUES (?1, 'host', 'mbp', 'k1', 1, 'active', ?2, '[\"unmanaged.v1\"]', ?3, ?3)",
            rusqlite::params![worker.hex(), grant, now],
        )
        .unwrap();
    let shared = Shared::new(core);

    for target in [&closed_docket, &held_docket, &review_docket, &build_docket] {
        let req = AdoptPaneRequest { block: "block:hand-1".into(), docket: target.clone(), app: Some("claude-code".into()), label: None };
        let err = adopt_pane(&shared, "mbp", &req).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidState, "adopt_pane must refuse {target}");
    }

    // Adopting onto open docket succeeds and queues Command::AdoptPane in exec_outbox.
    let ok_req = AdoptPaneRequest { block: "block:hand-1".into(), docket: open_docket.clone(), app: Some("claude-code".into()), label: Some("hand".into()) };
    let adopted = adopt_pane(&shared, "mbp", &ok_req).unwrap();
    let bid_s = adopted["binding"].as_str().unwrap().to_string();

    // A Complete inventory arriving before the worker applies Command::AdoptPane
    // (when report_unmanaged=false, so block:hand-1 is not in unmanaged_panes yet)
    // must NOT prematurely mark exec_adopted_panes ended!
    let empty_complete = Inventory {
        revision: 1,
        base: None,
        runtimes: vec![RuntimeInventory { instance: "rex".into(), boot: "b1".into(), coverage: Coverage::Complete, panes: Vec::new(), unmanaged: 0, unmanaged_panes: Vec::new() }],
        reservations: Vec::new(),
        launches: Vec::new(),
        subagents: Vec::new(),
        capacity: CapacityNow { slots_free: 4, slots_total: 4, unmanaged_agents: 0, disk_free_mb: 1000, draining: false },
    };
    {
        let mut core = shared.lock();
        crate::control::worker_api::apply_inventory_live(&mut core, worker, &empty_complete);
        let ended: Option<String> = core.store.conn().query_row("SELECT ended_at FROM exec_adopted_panes WHERE binding_id = ?1", [&bid_s], |r| r.get(0)).unwrap();
        assert!(ended.is_none(), "pending AdoptPane in exec_outbox must prevent premature expiration");

        // Once Command::AdoptPane is acked and block is still absent from Complete inventory, it expires cleanly.
        core.store.conn_for_tests().execute("UPDATE exec_outbox SET state = 'acked' WHERE principal = ?1", [cs::worker_principal(worker)]).unwrap();
        crate::control::worker_api::apply_inventory_live(&mut core, worker, &empty_complete);
        let ended_after: Option<String> = core.store.conn().query_row("SELECT ended_at FROM exec_adopted_panes WHERE binding_id = ?1", [&bid_s], |r| r.get(0)).unwrap();
        assert!(ended_after.is_some(), "after AdoptPane is acked, missing pane must expire");
    }
}
