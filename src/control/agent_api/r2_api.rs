//! Review round 1's regression tests that need round 2's own APIs (the
//! V15 claim, `Rates`, the sweep with no renewal). At 8294ef0 the review's
//! probes show each hole (probe 1's claim after a generation move: 410).

use super::tests::{Pane, bound, driver, token_of};
use super::*;
use crate::worker::remote::tests::{pair, until_phase};

/// S6 (V15): the worker mints the secret and sends its hash. A claim is
/// keyed by (binding, generation): the same hash again (a reply lost on its
/// way) is the same token, renewed, with its scope's `expires_at`; another
/// hash is 410. A generation move gives a new token, the old one refused,
/// and a claim for an older generation is 409.
#[tokio::test]
async fn r2_s6_a_lost_claim_reply_and_a_new_generation() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r2s6").await;
    driver(&b);
    let run = a.submit(pin.worker, &b.work, "First");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let binding = bound(&a, run).binding_id;
    let token = token_of(&b, run).trim().to_string();
    let control = cs::control_id(a.shared.lock().store.conn()).unwrap();
    assert_eq!(token, mint(&b.w.signer.key(), control, binding, 1), "the worker's own mint");
    let activation = cs::activation_of(a.shared.lock().store.conn(), binding).unwrap().unwrap().0;
    let c = || a.shared.lock();
    // A lost reply, then the claim again: one token, renewed.
    c().store.conn().execute("UPDATE exec_tokens SET expires_at = ?1", [crate::time::ms_ago(-60)]).unwrap();
    let again = claim(c().store.conn(), pin.worker, &ClaimReq { activation, generation: 1, hash: hash(&token) }).unwrap().unwrap();
    let rows: i64 = c().store.conn().query_row("SELECT COUNT(*) FROM exec_tokens", [], |r| r.get(0)).unwrap();
    assert_eq!(rows, 1);
    let (exp, scope): (String, String) = c().store.conn().query_row("SELECT expires_at, scope FROM exec_tokens", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert!(exp > crate::time::ms_ago(-11 * 3600) && again.expires_at == exp);
    assert_eq!(serde_json::from_str::<RunScope>(&scope).unwrap().expires_at, exp, "the scope's expires_at follows");
    let other = claim(c().store.conn(), pin.worker, &ClaimReq { activation, generation: 1, hash: hash("whrun1_another") }).unwrap().unwrap_err();
    assert_eq!(other.code, ErrorCode::Gone);
    // A rebound (A29) moves the generation: a new token for it.
    c().store.conn().execute("UPDATE exec_bindings SET generation = 2 WHERE binding_id = ?1", [binding.hex()]).unwrap();
    assert!(check(c().store.conn(), &token, Some(pin.worker)).unwrap().is_err(), "the old generation's token is refused");
    let stale = claim(c().store.conn(), pin.worker, &ClaimReq { activation, generation: 1, hash: hash(&token) }).unwrap().unwrap_err();
    assert_eq!(stale.code, ErrorCode::StaleRevision);
    let new = mint(&b.w.signer.key(), control, binding, 2);
    assert_ne!(new, token);
    claim(c().store.conn(), pin.worker, &ClaimReq { activation, generation: 2, hash: hash(&new) }).unwrap().unwrap();
    let ctx = check(c().store.conn(), &new, Some(pin.worker)).unwrap().unwrap();
    assert_eq!(ctx.scope.generation, 2);
}

/// B2: the sweep revokes a revoked worker's tokens, and renews nothing.
#[tokio::test]
async fn r2_b2_the_sweep_revokes_and_never_renews() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r2sw").await;
    driver(&b);
    let run = a.submit(pin.worker, &b.work, "First");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let c = || a.shared.lock();
    let soon = crate::time::ms_ago(-3600);
    c().store.conn().execute("UPDATE exec_tokens SET expires_at = ?1", [&soon]).unwrap();
    assert_eq!(sweep(c().store.conn()).unwrap(), 0);
    let exp: String = c().store.conn().query_row("SELECT expires_at FROM exec_tokens", [], |r| r.get(0)).unwrap();
    assert_eq!(exp, soon, "the sweep renews nothing");
    c().store.conn().execute("UPDATE exec_workers SET state = 'revoked' WHERE worker_id = ?1", [pin.worker.hex()]).unwrap();
    assert_eq!(sweep(c().store.conn()).unwrap(), 1);
}

/// Nit: `GET /agent/v1/checks/{run}` on the worker is the caller's run's only.
#[tokio::test]
async fn r2_nit_a_check_run_is_its_runs_own() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r2chk").await;
    driver(&b);
    let run = a.submit(pin.worker, &b.work, "First");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let mut p = Pane::of(&b, run);
    let other = format!("{}.1-20261213", cs::new_id());
    let script = format!(
        "curl -s -o /dev/null -w '%{{http_code}}' --unix-socket \"$WH_SOCKET\" -H \"Authorization: Bearer $(cat \"$WH_RUN_TOKEN_FILE\")\" http://localhost/agent/v1/checks/{other}"
    );
    let (_, out, _) = p.sh(&script).await;
    assert_eq!(out.trim(), "404", "{out}");
}

/// Nit: a per-binding rate: a burst, then a wait, per binding.
#[test]
fn r2_nit_a_bindings_rate_is_its_own() {
    let r = Rates::default();
    let (one, two) = (BindingId(cs::new_id()), BindingId(cs::new_id()));
    for _ in 0..3 {
        r.take(one, "note", 1.0, 3.0).unwrap();
    }
    let wait = r.take(one, "note", 1.0, 3.0).unwrap_err();
    assert!(wait > 0 && wait <= 1000, "{wait}");
    r.take(two, "note", 1.0, 3.0).unwrap();
}

/// Nit: a hook over its binding's rate is 429 with `retry_after_ms`.
#[tokio::test]
async fn r2_nit_too_fast_says_when_to_try_again() {
    let r = crate::worker::local::too_fast_for_tests(250);
    assert_eq!(r.status(), axum::http::StatusCode::TOO_MANY_REQUESTS);
    let v: Value = serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!((v["error"]["code"].as_str(), v["error"]["retry_after_ms"].as_u64()), (Some("admission_pressure"), Some(250)));
}
