use super::*;
use crate::control::admit::tests::{core, entries, kinds, spec_a, submission};
use crate::execution::spec::{RoleKind, RoleSpec};

const REQ: &str = "d799ea38df6c4621924c0e6580551bf0";

fn fixture(name: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/execution/v1/api/{name}.json"))).unwrap()).unwrap()
}

fn rows(core: &Core, table: &str) -> i64 {
    core.store.conn().query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0)).unwrap()
}

/// R1 (§5.4 #1): the run, queued at revision 1 with the docket's first
/// ordinal; its request with the 202's bytes, which are success.json's but
/// for the run's own ID, docket and times; and on the record, the docket's
/// open (yours, titled by the prompt) and `run requested`.
#[test]
fn a_submission_becomes_a_run_with_success_jsons_answer() {
    let mut core = core();
    let acc = submit_in(&mut core, &submission(spec_a(), REQ)).unwrap();
    assert!(!acc.replayed && acc.made_docket);
    assert_eq!(acc.alias, format!("{}/r1", acc.docket));
    let run = cs::run(core.store.conn(), acc.run).unwrap().unwrap();
    assert_eq!((run.status, run.desired, run.revision, run.ordinal, run.principal.as_str(), run.origin.as_str()), (RunStatus::Queued, Desired::Run, 1, 1, "owner", "api"));
    assert_eq!(run.spec_digest.as_str(), "sha256:a4b08cf76bb7ac6416ee804bd00fe495fb8f5f01e58cab76627b818a7361949d", "vector A's digest");
    let f = fixture("success");
    let want = f["response"]["body_bytes"]
        .as_str()
        .unwrap()
        .replace("7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c", &acc.run.hex())
        .replace("D-57", &acc.docket)
        .replace("2026-12-12T18:04:11.120Z", &run.created_at)
        // M3 adds RunState's project and priority (docs/fleet-v2.md §28.2), which success.json predates.
        .replace(",\"created_at\"", ",\"project\":\"folder:/Users/you/git/api\",\"priority\":\"interactive\",\"created_at\"");
    assert_eq!(acc.body, want, "the 202's bytes");
    let kept: String = core.store.conn().query_row("SELECT response FROM exec_requests WHERE request_id = ?1", [REQ], |r| r.get(0)).unwrap();
    assert_eq!(kept, acc.body);
    let e = entries(&core, &acc.docket);
    assert_eq!(kinds(&core, &acc.docket), ["open", "observed"]);
    assert_eq!((e[0].actor.typ.as_str(), e[0].body.as_deref()), ("person", Some("Fix the flaky retry test")));
    assert_eq!(e[0].data, json!({ "protocol": "agent", "title_source": "prompt", "started": true, "run": acc.run.hex() }));
    let mut req = f["then"]["record"][1]["data"].clone();
    req["run"] = Value::String(acc.run.hex());
    req["alias"] = Value::String(acc.alias.clone());
    req["origin"] = Value::String("api".into());
    assert_eq!(e[1].data, req, "run requested, as success.json has it");
    assert_eq!(e[1].actor.typ, "hub");
}

/// T04, I05 (replayed.json): the same request ID and intent answers the
/// first bytes again, marked replayed, and writes nothing; another intent
/// under it is a conflict that names the run.
#[test]
fn the_same_request_replays_and_another_intent_conflicts() {
    let mut core = core();
    let first = submit_in(&mut core, &submission(spec_a(), REQ)).unwrap();
    let (runs, n) = (rows(&core, "exec_runs"), core.store.entries(&first.docket).unwrap().len());
    let again = submit_in(&mut core, &submission(spec_a(), REQ)).unwrap();
    assert!(again.replayed);
    assert_eq!((again.run, again.body.as_str()), (first.run, first.body.as_str()), "the same bytes");
    assert_eq!((rows(&core, "exec_runs"), core.store.entries(&first.docket).unwrap().len()), (runs, n), "nothing new");
    let mut other = spec_a();
    other.prompt.as_mut().unwrap().text = "Fix the other test".into();
    let e = submit_in(&mut core, &submission(other, REQ)).unwrap_err();
    assert_eq!((e.code, e.code.status(), e.run), (ErrorCode::RequestConflict, 409, Some(first.run)));
    assert_eq!(e.message, format!("Request d799ea38 was already used for another run ({}). Use a new request ID for a new run.", first.alias));
    assert_eq!(rows(&core, "exec_runs"), runs);
    // Another principal's same ID is its own request.
    let mut theirs = submission(spec_a(), REQ);
    theirs.principal = "controller:build".into();
    assert!(!submit_in(&mut core, &theirs).unwrap().replayed);
}

/// T04: two threads racing one request ID make one run, and both answers
/// name it.
#[test]
fn two_threads_racing_one_request_make_one_run() {
    let shared = crate::hub::Shared::new(core());
    let go = std::sync::Arc::new(std::sync::Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let (shared, go) = (shared.clone(), go.clone());
            std::thread::spawn(move || {
                go.wait();
                submit(&shared, &submission(spec_a(), REQ)).unwrap()
            })
        })
        .collect();
    let got: Vec<Accepted> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert!(got.iter().all(|a| a.run == got[0].run && a.body == got[0].body));
    assert_eq!(got.iter().filter(|a| !a.replayed).count(), 1);
    let core = shared.lock();
    assert_eq!(rows(&core, "exec_runs"), 1);
    assert_eq!(rows(&core, "exec_requests"), 1);
    assert_eq!(kinds(&core, &got[0].docket), ["open", "observed"]);
}

/// T01, I04 (denied.json): held, closed, missing, a pen away, a shared
/// docket and a busy role are refused with their codes, and leave no row
/// and no entry.
#[test]
fn a_refused_submission_leaves_nothing() {
    let mut core = core();
    let d = core.open(&Who::Owner, "Busy one", json!({ "protocol": "agent" })).unwrap();
    let on = |docket: &str| {
        let mut s = spec_a();
        s.target = Target::Docket { docket: docket.into() };
        s
    };
    let check = |core: &mut Core, spec: RunSpec, code: ErrorCode, says: &str| {
        let (runs, reqs, n) = (rows(core, "exec_runs"), rows(core, "exec_requests"), core.store.entries(&d).unwrap().len());
        let e = submit_in(core, &submission(spec, "6b1f0e2d3c4a59687a6b5c4d3e2f1a0b")).unwrap_err();
        assert_eq!(e.code, code, "{}", e.message);
        assert!(e.message.contains(says), "{}", e.message);
        assert_eq!((rows(core, "exec_runs"), rows(core, "exec_requests"), core.store.entries(&d).unwrap().len()), (runs, reqs, n), "{code:?} left something");
    };
    core.append(&d, "set", &Who::Owner, None, json!({ "hold": "waiting on the design review" })).unwrap();
    check(&mut core, on(&d), ErrorCode::DocketHeld, &format!("{d} is on hold (waiting on the design review): resume it first."));
    core.append(&d, "set", &Who::Owner, None, json!({ "hold": null })).unwrap();
    check(&mut core, on("D-999"), ErrorCode::NotFound, "There's no docket D-999.");
    // A busy role instance.
    let role = RoleSpec { kind: RoleKind::Builder, instance: Some(format!("build:{d}/builder")), label: Some("Build builder".into()), round: None };
    let mut b = on(&d);
    b.role = role.clone();
    let first = submit_in(&mut core, &submission(b.clone(), "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")).unwrap();
    check(&mut core, b.clone(), ErrorCode::RoleBusy, &format!("is {}'s while it runs", first.alias));
    core.append(&d, "set", &Who::Owner, None, json!({ "status": "done" })).unwrap();
    check(&mut core, on(&d), ErrorCode::DocketClosed, &format!("{d} is done: reopen it first."));
}

/// A docket whose pen is another Mac's is refused (`docket_not_writable`),
/// as `start::admits` words it, and leaves nothing.
#[test]
fn a_docket_whose_pen_is_away_is_refused() {
    let dir = std::env::temp_dir().join(format!("wh-test-accept-pen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let _gone = crate::hub::TestDir(dir.clone());
    let (mut core, _) = crate::hub::fleet_tests::mbp_with_studio(&dir);
    crate::control::admit::tests::enroll(&mut core);
    let d = core.open(&Who::Owner, "Lent", json!({ "protocol": "agent" })).unwrap();
    crate::hub::fleet_tests::pen_to_studio(&mut core, &d);
    let mut s = spec_a();
    s.target = Target::Docket { docket: d.clone() };
    let n = core.store.entries(&d).unwrap().len();
    let e = submit_in(&mut core, &submission(s, REQ)).unwrap_err();
    assert_eq!((e.code, e.docket.as_deref()), (ErrorCode::DocketNotWritable, Some(d.as_str())));
    assert!(e.message.starts_with(&format!("{d} is written on studio now")), "{}", e.message);
    assert_eq!((rows(&core, "exec_runs"), core.store.entries(&d).unwrap().len()), (0, n));
}

/// A submission that supersedes the live run of its role instance: that
/// run gives up the role and stops in the same commit; queued, with no
/// attempt, it ends canceled (R2), with both entries.
#[test]
fn a_superseding_submission_takes_the_role_in_one_commit() {
    let mut core = core();
    let d = core.open(&Who::Owner, "Build it", json!({ "protocol": "agent" })).unwrap();
    let mut b = spec_a();
    b.target = Target::Docket { docket: d.clone() };
    b.role = RoleSpec { kind: RoleKind::Builder, instance: Some(format!("build:{d}/builder")), label: None, round: None };
    let mut sub = submission(b.clone(), "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    sub.principal = "controller:build".into();
    let old = submit_in(&mut core, &sub).unwrap();
    let mut next = submission(b, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    next.principal = "controller:build".into();
    next.supersede = Some(old.run);
    let new = submit_in(&mut core, &next).unwrap();
    let c = core.store.conn();
    let (o, n) = (cs::run(c, old.run).unwrap().unwrap(), cs::run(c, new.run).unwrap().unwrap());
    assert_eq!((o.status, o.desired, o.outcome, o.holds_role), (RunStatus::Ended, Desired::Cancel, Some(crate::execution::codes::Outcome::Canceled), false));
    assert_eq!((n.status, n.holds_role, n.parent_run, n.ordinal), (RunStatus::Queued, true, Some(old.run), 2));
    let ev: Vec<String> = entries(&core, &d).iter().filter(|e| e.kind == "observed").map(|e| e.data["event"].as_str().unwrap().to_string()).collect();
    assert_eq!(ev, ["requested", "cancel-requested", "ended", "requested"]);
}
