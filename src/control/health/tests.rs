//! `wh doctor`'s fleet checks, each in a scratch world: what makes
//! it `ok`, `note`, `warn` or `bad`, and the fix it prints; the route; the
//! attention items.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::json;

use super::*;
use crate::control::admit::tests::{core, running, spec_a, submission, worker};
use crate::control::worker_api::tests::Caller;
use crate::hub::Core;

const NOW: &str = "2026-12-13T12:00:00.000Z";

/// Facts with nothing in memory: no worker of this hub's, no refusals.
fn facts(core: &Core) -> Facts {
    Facts {
        now: NOW.into(),
        links: core.workers.clone(),
        worker: None,
        linked: false,
        settings: crate::settings::registry::execution_settings_from(&Value::Null),
        unknown_stall: Duration::from_secs(1800),
        wh_rex: true,
        skew: BTreeMap::new(),
        unreadable: Vec::new(),
        below_floor: 0,
        publisher_alerts: Vec::new(),
        hub_require_owner_token: false,
        control_repos: BTreeMap::new(),
        state_dir: std::path::PathBuf::new(),
        control_key_algorithm: None,
    }
}

fn run(core: &Core, f: &Facts) -> Vec<Check> {
    checks(core.store.conn(), f).unwrap()
}

fn of<'a>(cs: &'a [Check], check: &str) -> Vec<&'a Check> {
    cs.iter().filter(|c| c.check == check).collect()
}

fn sql(core: &Core, q: &str, p: impl rusqlite::Params) {
    core.store.conn().execute(q, p).unwrap();
}

/// A host worker enrolled here, as `label`.
fn host(shared: &Shared, label: &str, seed: u8) -> WorkerId {
    Caller::new(shared, label, crate::record::keys::Key::from_seed("worker", &[seed; 32]).unwrap()).worker
}

/// Control plane: bad without its ID, or without its own worker enrolled
/// and linked; ok with both.
#[test]
fn the_control_plane_needs_its_id_and_its_linked_worker() {
    let c = core();
    let f = facts(&c);
    let found = run(&c, &f);
    let cp = of(&found, "control_plane");
    assert_eq!((cp[0].level, cp[0].text.as_str()), (Level::Bad, "this hub has no control plane ID yet"));
    assert!(cp[0].fix.as_deref().unwrap().starts_with("restart the hub"));
    sql(&c, "INSERT OR REPLACE INTO meta (k, v) VALUES (?1, 'c9f0f895fb98ab9159f51fd0297e236d')", [cs::META_CONTROL]);
    let found = run(&c, &f);
    assert_eq!(of(&found, "control_plane")[0].text, "this hub's own worker isn't enrolled, so runs take the old path");
}

/// Workers reporting: quiet 10 min is warn, 24 h bad, each with its fix;
/// all reporting is one ok line.
#[test]
fn a_quiet_worker_is_warned_then_bad() {
    let shared = crate::control::worker_api::tests::hub();
    let mbp = host(&shared, "mbp", 9);
    let mini = host(&shared, "mini", 10);
    let core = shared.lock();
    sql(&core, "UPDATE exec_workers SET last_seen_at = '2026-12-13T11:59:00.000Z'", []);
    let found = run(&core, &facts(&core));
    assert_eq!(of(&found, "workers_reporting").iter().map(|c| (c.level, c.text.as_str())).collect::<Vec<_>>(), [(Level::Ok, "2 workers reporting")]);
    sql(&core, "UPDATE exec_workers SET last_seen_at = '2026-12-13T11:48:00.000Z' WHERE worker_id = ?1", [mbp.hex()]);
    sql(&core, "UPDATE exec_workers SET last_seen_at = '2026-12-12T11:00:00.000Z' WHERE worker_id = ?1", [mini.hex()]);
    let found = run(&core, &facts(&core));
    let r: Vec<(Level, &str, &str)> = of(&found, "workers_reporting").iter().map(|c| (c.level, c.text.as_str(), c.fix.as_deref().unwrap())).collect();
    assert_eq!(
        r,
        [(Level::Warn, "mbp hasn't reported for 12 min", "wake it, or wh workers drain mbp"), (Level::Bad, "mini hasn't reported for 25 h", "wake it, or wh workers drain mini")]
    );
    // A drained one is still watched; a revoked one isn't.
    sql(&core, "UPDATE exec_workers SET state = 'revoked' WHERE worker_id = ?1", [mini.hex()]);
    assert_eq!(of(&run(&core, &facts(&core)), "workers_reporting").len(), 1);
}

/// Quarantined workers: bad, with why, and the clone's remedy.
#[test]
fn a_quarantined_worker_is_bad_with_why() {
    let shared = crate::control::worker_api::tests::hub();
    let mbp = host(&shared, "mbp", 9);
    let core = shared.lock();
    sql(&core, "UPDATE exec_workers SET state = 'quarantined' WHERE worker_id = ?1", [mbp.hex()]);
    sql(&core, "INSERT INTO exec_audit (at, principal, action, subject, reason) VALUES (?1, 'hub', 'quarantine', ?2, 'cloned key')", [NOW.to_string(), cs::worker_principal(mbp)]);
    let found = run(&core, &facts(&core));
    let q = of(&found, "quarantined_worker");
    assert_eq!((q[0].level, q[0].text.as_str()), (Level::Bad, "mbp is quarantined: cloned key"));
    assert!(q[0].fix.as_deref().unwrap().contains("wh worker leave --new-key"));
    assert_eq!(q[0].subject.as_deref(), Some(format!("worker:{}", mbp.hex()).as_str()));
}

/// Duplicate Rex: one runtime instance two workers report is bad.
#[test]
fn two_workers_on_one_rex_is_bad() {
    let shared = crate::control::worker_api::tests::hub();
    let (a, b) = (host(&shared, "mbp", 9), host(&shared, "mini", 10));
    let core = shared.lock();
    let caps = json!({ "runtimes": [{ "kind": "rex", "instance": "3f1c2b7a-5d4e-4c3b-9a8f-7e6d5c4b3a21" }] }).to_string();
    for w in [a, b] {
        sql(&core, "UPDATE exec_workers SET capabilities = ?2 WHERE worker_id = ?1", [w.hex(), caps.clone()]);
    }
    let found = run(&core, &facts(&core));
    let d = of(&found, "duplicate_rex");
    assert_eq!((d[0].level, d[0].text.as_str()), (Level::Bad, "mbp and mini report the same Rex (host 3f1c2b7a-5d4): one driver per Rex"));
    // The attention list carries it, under the hub lock.
    let items = attention(&core);
    assert!(items.iter().any(|i| i["kind"] == "fleet" && i["check"] == "duplicate_rex"), "{items:?}");
}

/// Rex backend: the backend in use and why, ok; `cli` under `auto`
/// with no `WH_REX` a note.
#[test]
fn the_rex_backend_says_what_it_uses_and_why() {
    let c = core();
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-health-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let open = |setting| {
        crate::worker::Worker::open(
            &dir.0.join(format!("w-{setting:?}")),
            crate::worker::Settings::new("/bin/wh".into(), dir.0.join("w.sock")),
            std::sync::Arc::new(crate::worker::observe::Later::default()),
            crate::worker::rex::RexAdapter::open(setting),
        )
        .unwrap()
    };
    let mut f = facts(&c);
    f.worker = Some(open(crate::worker::rex::RexSetting::Cli));
    let found = run(&c, &f);
    let r = of(&found, "rex_backend");
    assert_eq!(r[0].level, Level::Ok);
    assert!(r[0].text.starts_with("Rex: cli"), "{}", r[0].text);
    f.worker = Some(open(crate::worker::rex::RexSetting::Auto));
    f.wh_rex = false;
    let found = run(&c, &f);
    let r = of(&found, "rex_backend");
    assert_eq!(r[0].level, Level::Note, "{}", r[0].text);
    assert!(r[0].text.ends_with("(execution.rex is auto)"), "{}", r[0].text);
}

/// Clock skew: a worker refused for its clock in the last hour is warn.
#[test]
fn a_skewed_clock_is_warned() {
    let shared = crate::control::worker_api::tests::hub();
    let mbp = host(&shared, "mbp", 9);
    skew_refused(mbp, 400_000);
    let core = shared.lock();
    let mut f = facts(&core);
    f.skew = skew_lately();
    let found = run(&core, &f);
    let s = of(&found, "clock_skew");
    let mine = s.iter().find(|c| c.subject.as_deref() == Some(format!("worker:{}", mbp.hex()).as_str())).expect("mbp's refusal");
    assert_eq!(mine.level, Level::Warn);
    assert!(mine.text.starts_with("mbp's clock is ") && mine.text.contains("ahead"), "{}", mine.text);
    assert!(mine.fix.as_deref().unwrap().starts_with("fix its clock"));
}

/// Stalled attempts: a quarantined one is warn; an uncertain one only past
/// `unknown_stall`.
#[test]
fn stalled_attempts_are_warned() {
    let mut c = core();
    let (acc, _) = crate::control::api::tests::quarantined(&mut c, "d799ea38df6c4621924c0e6580551bf0", "block:9");
    let (other, me, _) = running(&mut c, "a7000000000000000000000000000001", "block:10");
    sql(&c, "UPDATE exec_attempts SET phase = 'unknown', prior_phase = 'running', updated_at = '2026-12-13T11:50:00.000Z' WHERE run_id = ?1", [me.run.hex()]);
    let found = run(&c, &facts(&c));
    let s: Vec<(Level, &str)> = of(&found, "stalled_attempts").iter().map(|c| (c.level, c.text.as_str())).collect();
    assert_eq!(s, [(Level::Warn, format!("{}.1 is quarantined", acc.alias).as_str())]);
    sql(&c, "UPDATE exec_attempts SET updated_at = '2026-12-13T11:00:00.000Z' WHERE run_id = ?1", [me.run.hex()]);
    let found = run(&c, &facts(&c));
    assert!(of(&found, "stalled_attempts").iter().any(|c| c.text == format!("{}.1 has been uncertain for 60 min", other.alias)));
}

/// Queued with no eligible worker: over 10 min at stage eligibility is
/// warn, with `wh run why`. Accounts at their limit, 30 min: a note.
#[test]
fn a_run_waiting_for_any_worker_or_an_account_is_said() {
    let mut c = core();
    let acc = crate::control::accept::submit_in(&mut c, &submission(spec_a(), "d799ea38df6c4621924c0e6580551bf0")).unwrap();
    sql(&c, "UPDATE exec_runs SET queue_stage = 'eligibility', queued_at = '2026-12-13T11:45:00.000Z' WHERE run_id = ?1", [acc.run.hex()]);
    let found = run(&c, &facts(&c));
    let q = of(&found, "queued_nowhere");
    assert_eq!((q[0].level, q[0].text.as_str()), (Level::Warn, format!("{} has waited 15 min with no worker it can go to", acc.alias).as_str()));
    assert_eq!(q[0].fix.as_deref(), Some(format!("wh run why {}", acc.alias).as_str()));

    sql(&c, "UPDATE exec_runs SET queue_stage = 'permits', queued_at = '2026-12-13T11:20:00.000Z' WHERE run_id = ?1", [acc.run.hex()]);
    let (_, me, _) = running(&mut c, "a7000000000000000000000000000001", "block:10");
    cs::allocate(c.store.conn(), me, &cs::permit_class("claude"), 1, "claimed", NOW).unwrap();
    let mut f = facts(&c);
    f.settings =
        crate::settings::registry::execution_settings_from(&json!({ "execution": { "accounts": [{ "name": "claude", "apps": ["claude-code"], "workers": ["*"], "max": 1 }] } }));
    let found = run(&c, &f);
    let a = of(&found, "accounts");
    assert_eq!((a[0].level, a[0].text.as_str()), (Level::Note, "the claude account is at its limit (1 of 1), and runs have waited on it 40 min"));
    assert!(of(&found, "queued_nowhere").is_empty());
}

/// Command backlog: over 1,000 commands pending is warn. Stopped streams:
/// a conflict's marker is bad. Disk under `min_disk` is warn. Expired
/// unused invites are a note.
#[test]
fn backlog_stopped_streams_disk_and_invites() {
    let shared = crate::control::worker_api::tests::hub();
    let mbp = host(&shared, "mbp", 9);
    let core = shared.lock();
    let p = cs::worker_principal(mbp);
    {
        let c = core.store.conn();
        let tx = c.unchecked_transaction().unwrap();
        for i in 0..1001 {
            tx.execute(
                "INSERT INTO exec_outbox (principal, cmd_seq, command_id, lane, body, state, created_at) VALUES (?1, ?2, ?3, 'run', '{}', 'pending', ?4)",
                rusqlite::params![p, 1000 + i, cs::new_id().hex(), NOW],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    // A conflict marker for a nonexistent attempt is ignored; one for a live
    // attempt is `bad` in both `checks()` and `attention()`, and clears once
    // that attempt ends.
    sql(
        &core,
        "INSERT INTO exec_events (principal, stream, seq, event_id, digest, bytes, disposition, reason, received_at) VALUES (?1, ?2, 0, ?3, 'sha256:0', '', 'conflict', 'stream_conflict', ?4)",
        [p.clone(), format!("attempt:{}.1!conflict", "8a0c2e4a6c8e0a2c4e6a8c0e2a4c6e8b"), cs::new_id().hex(), NOW.to_string()],
    );
    sql(&core, "UPDATE exec_workers SET capabilities = ?2 WHERE worker_id = ?1", [mbp.hex(), json!({ "limits": { "disk_free_mb": 1024 } }).to_string()]);
    sql(
        &core,
        "INSERT INTO exec_invites (invite_id, code_hash, kind, label, grant_json, expires_at, created_at) VALUES (?1, ?2, 'host', 'mini', '{}', '2026-12-13T11:00:00.000Z', ?3)",
        [cs::new_id().hex(), cs::new_id().hex(), NOW.to_string()],
    );
    let found = run(&core, &facts(&core));
    let b = of(&found, "command_backlog");
    assert_eq!((b[0].level, b[0].text.as_str()), (Level::Warn, "mbp has 1001 commands waiting to be taken: it's unreachable or stuck"));
    assert!(of(&found, "stopped_streams").is_empty(), "nonexistent attempt marker stays clear");
    let d = of(&found, "disk");
    assert_eq!((d[0].level, d[0].text.as_str()), (Level::Warn, "mbp has 1024 MB free, under execution.min_disk (2048 MB)"));
    let i = of(&found, "invites");
    assert_eq!((i[0].level, i[0].text.as_str()), (Level::Note, "1 invite expired unused (mini)"));

    // Now add a real quarantined attempt on mbp with a conflict marker.
    let run_id = crate::execution::ids::RunId(cs::new_id());
    let mut spec = spec_a();
    spec.placement = crate::execution::spec::Placement::Pin { worker: mbp, requires: Default::default() };
    let bytes = serde_json::to_string(&spec).unwrap();
    let digest = crate::execution::ids::Digest::of(bytes.as_bytes());
    let conflict_at = "2026-12-13T11:15:00.000Z";
    let alias = {
        let c = core.store.conn();
        let n = cs::NewRun {
            run_id,
            docket: "D-7",
            spec: &spec,
            spec_bytes: &bytes,
            spec_digest: &digest,
            policy: "{}",
            principal: "owner",
            origin: "api",
            made_docket: false,
            parent_run: None,
            at: NOW,
            project: None,
            origin_worker: None,
        };
        let ord = cs::insert_run(c, &n).unwrap();
        cs::insert_attempt(
            c,
            &cs::NewAttempt {
                run_id,
                n: 1,
                worker_id: mbp,
                kind: crate::execution::transition::AttemptKind::Remote,
                phase: crate::execution::state::AttemptPhase::Quarantined,
                offer_id: Some(crate::execution::ids::OfferId(cs::new_id())),
                workspace_key: Some("folder:/Users/you/git/api"),
                placement: None,
                at: NOW,
            },
        )
        .unwrap();
        format!("D-7/r{ord}")
    };
    sql(
        &core,
        "INSERT INTO exec_events (principal, stream, seq, event_id, digest, bytes, disposition, reason, received_at) VALUES (?1, ?2, 0, ?3, 'sha256:1', '', 'conflict', 'stream_conflict', ?4)",
        [p.clone(), format!("attempt:{}.1!conflict", run_id.hex()), cs::new_id().hex(), conflict_at.to_string()],
    );
    let found = run(&core, &facts(&core));
    let s = of(&found, "stopped_streams");
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].level, Level::Bad);
    assert!(s[0].text.starts_with(&format!("mbp's events for {alias}.1 stopped at a conflict")), "{}", s[0].text);
    let att = attention(&core);
    let item = att.iter().find(|x| x["check"] == "stopped_streams").unwrap_or_else(|| panic!("{att:?}"));
    assert_eq!(item["at"].as_str(), Some(conflict_at), "at is when the conflict happened, not now");

    // Once resolved (attempt ended), both doctor and attention clear.
    sql(&core, "UPDATE exec_attempts SET phase = 'ended' WHERE run_id = ?1 AND n = 1", [run_id.hex()]);
    assert!(of(&run(&core, &facts(&core)), "stopped_streams").is_empty(), "cleared from doctor once ended");
    assert!(attention(&core).iter().all(|x| x["check"] != "stopped_streams"), "cleared from attention once ended");
}

/// A duplicate Rex that already quarantined one worker shows
/// one attention item (the quarantined worker), not a second duplicate_rex item.
#[test]
fn a_quarantined_duplicate_rex_makes_one_attention_item() {
    let shared = crate::control::worker_api::tests::hub();
    let (a, b) = (host(&shared, "mbp", 9), host(&shared, "mini", 10));
    let core = shared.lock();
    let caps = json!({ "runtimes": [{ "kind": "rex", "instance": "3f1c2b7a-5d4e-4c3b-9a8f-7e6d5c4b3a21" }] }).to_string();
    for w in [a, b] {
        sql(&core, "UPDATE exec_workers SET capabilities = ?2 WHERE worker_id = ?1", [w.hex(), caps.clone()]);
    }
    sql(&core, "UPDATE exec_workers SET state = 'quarantined' WHERE worker_id = ?1", [b.hex()]);
    sql(&core, "INSERT INTO exec_audit (at, principal, action, subject, reason) VALUES (?1, 'hub', 'quarantine', ?2, 'duplicate Rex')", [NOW.to_string(), cs::worker_principal(b)]);
    assert!(of(&run(&core, &facts(&core)), "duplicate_rex").is_empty(), "quarantined_worker covers it");
    assert_eq!(of(&run(&core, &facts(&core)), "quarantined_worker").len(), 1);
    let states = core.store.states().unwrap();
    let all = crate::evidence::attention(&core, &states);
    let mine: Vec<&Value> = all.iter().filter(|i| i["kind"] == "worker" || i["check"] == "duplicate_rex").collect();
    assert_eq!(mine.len(), 1, "one item, not two: {mine:?}");
    assert_eq!(mine[0]["kind"], "worker");
}

/// Fleet attention items stamp `at` with when the condition
/// began, not "now", so `at` does not drift as the clock advances.
#[test]
fn fleet_attention_at_is_when_the_condition_began() {
    let clock = std::sync::Arc::new(crate::clock::FakeClock::at(NOW));
    let shared = crate::control::worker_api::tests::hub();
    shared.lock().clock = clock.clone();
    let (a, b) = (host(&shared, "mbp", 9), host(&shared, "mini", 10));
    let core = shared.lock();
    let quiet_since = "2026-12-12T08:00:00.000Z";
    let dup_at = "2026-12-13T10:30:00.000Z";
    let caps = json!({ "runtimes": [{ "kind": "rex", "instance": "3f1c2b7a-5d4e-4c3b-9a8f-7e6d5c4b3a21" }] }).to_string();
    sql(
        &core,
        "UPDATE exec_workers SET last_seen_at = ?2, updated_at = '2026-12-13T10:00:00.000Z', capabilities = ?3 WHERE worker_id = ?1",
        [a.hex(), quiet_since.into(), caps.clone()],
    );
    sql(&core, "UPDATE exec_workers SET last_seen_at = ?2, updated_at = ?3, capabilities = ?4 WHERE worker_id = ?1", [b.hex(), NOW.into(), dup_at.into(), caps]);
    let first = attention(&core);
    clock.advance(600_000);
    let second = attention(&core);
    let at_of = |items: &[Value], check: &str| items.iter().find(|i| i["check"] == check).and_then(|i| i["at"].as_str()).map(str::to_string);
    assert_eq!(at_of(&first, "workers_reporting").as_deref(), Some(quiet_since));
    assert_eq!(at_of(&second, "workers_reporting").as_deref(), Some(quiet_since));
    assert_eq!(at_of(&first, "duplicate_rex").as_deref(), Some(dup_at));
    assert_eq!(at_of(&second, "duplicate_rex").as_deref(), Some(dup_at));
}

/// `Facts::of` loads settings once, off the hub lock.
#[test]
fn facts_of_reads_settings_once_off_the_hub_lock() {
    let shared = Shared::new(core());
    let (tx, rx) = std::sync::mpsc::channel();
    let f = Facts::of_with(&shared, || {
        let s = shared.clone();
        std::thread::spawn(move || {
            let _g = s.lock();
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(1)).expect("hub lock must not be held while reading settings");
        json!({ "execution": { "min_disk": 4096, "unknown_stall": 900 } })
    });
    assert_eq!(f.settings.min_disk_mb, 4096);
    assert_eq!(f.unknown_stall, Duration::from_secs(900));
}

/// Change feed: its line always; subjects it couldn't read lately a
/// warning; resends below a floor a note. The event store over 1 GB warns
/// (not built here: SQLite's blobs stop at 1 GB).
#[test]
fn the_feed_says_its_epoch_and_what_it_couldnt_read() {
    let c = core();
    let mut f = facts(&c);
    let found = run(&c, &f);
    let feed = of(&found, "change_feed");
    assert_eq!(feed[0].level, Level::Ok);
    assert!(feed[0].text.starts_with("change feed: epoch "), "{}", feed[0].text);
    assert!(of(&found, "unreadable_subjects").is_empty() && of(&found, "below_floor").is_empty() && of(&found, "event_store").is_empty());
    f.unreadable = vec!["worker:mbp can't be read, sent as a removal (5b1e09c2): a grant that isn't JSON".into()];
    f.below_floor = 3;
    let found = run(&c, &f);
    assert_eq!(of(&found, "unreadable_subjects")[0].level, Level::Warn);
    assert!(of(&found, "unreadable_subjects")[0].text.ends_with("the last: worker:mbp can't be read, sent as a removal (5b1e09c2): a grant that isn't JSON"));
    let b = of(&found, "below_floor");
    assert_eq!((b[0].level, b[0].text.as_str()), (Level::Note, "3 events resent at or below a compacted floor since the hub started: acknowledged, nothing admitted"));
}

/// `GET /api/v1/doctor` answers every check, and `wh doctor` reads them.
#[tokio::test]
async fn the_route_answers_the_checks() {
    use tower::ServiceExt;
    let shared = Shared::new(core());
    let req = axum::http::Request::builder().uri("/api/v1/doctor").header("host", "127.0.0.1:7500").body(axum::body::Body::empty()).unwrap();
    let res = crate::server::router(shared).oneshot(req).await.unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let v: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap();
    let names: Vec<&str> = v["checks"].as_array().unwrap().iter().map(|c| c["check"].as_str().unwrap()).collect();
    assert!(names.contains(&"control_plane") && names.contains(&"change_feed"), "{names:?}");
    assert_eq!(v["checks"][0]["level"], "bad", "no control plane ID in this store");
    let _ = worker();
}

/// `wh doctor`'s effect and lineage lines cover publisher
/// alerts, kill switch hold, stuck sending rows, unknown effects over 10 min
/// (measuring from `sent_at` even when lookups bump `updated_at`), parked
/// lineages, and moving lineages stuck over 10 min.
#[test]
fn effects_and_lineages_doctor_checks() {
    use crate::control::publisher::{AlertKind, PublisherAlert};
    let c = core();
    let payload = "sha256:fec2b2151c6e1d02eb51d310fcd29a0f6ffa209a7bbb1cf0b454c0c9c0099986";
    // Unknown 15 min ago (updated_at bumped 1 min ago by failed lookup): must still fire Bad.
    sql(
        &c,
        "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, sends, revision, created_at, updated_at, sent_at)
         VALUES ('5ff69b3ad5bb7e468bc7b922752f60d2', 'build:D-40:open:pr:wh/D-40:v1', 'build', 'pr_create', 'D-40', 'acme/api', 'acme/api (wh/D-40)', ?1, 'unknown', 1, 3, '2026-12-13T11:44:00.000Z', '2026-12-13T11:59:00.000Z', '2026-12-13T11:45:00.000Z')",
        [payload],
    );
    // Unknown 5 min ago: under 10 min, not bad yet.
    sql(
        &c,
        "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, sends, revision, created_at, updated_at, sent_at)
         VALUES ('6ff69b3ad5bb7e468bc7b922752f60d2', 'build:D-41:open:pr:wh/D-41:v1', 'build', 'pr_create', 'D-41', 'acme/api', 'acme/api (wh/D-41)', ?1, 'unknown', 1, 2, '2026-12-13T11:55:00.000Z', '2026-12-13T11:55:00.000Z', '2026-12-13T11:55:00.000Z')",
        [payload],
    );
    // Sending stuck for 4 min (past 60 s deadline).
    sql(
        &c,
        "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, sends, revision, created_at, updated_at, sent_at)
         VALUES ('7ff69b3ad5bb7e468bc7b922752f60d2', 'build:D-42:open:push:wh/D-42:v1', 'build', 'push', 'D-42', 'acme/api', 'acme/api refs/heads/wh/D-42', ?1, 'sending', 1, 2, '2026-12-13T11:56:00.000Z', '2026-12-13T11:56:00.000Z', '2026-12-13T11:56:00.000Z')",
        [payload],
    );
    // Parked lineage + stuck moving lineage (15 min) + fresh moving lineage (2 min).
    sql(
        &c,
        "INSERT INTO exec_lineages (lineage, repo, docket, generation, state, reason, revision, created_at, updated_at)
         VALUES ('build:D-40', 'acme/api', 'D-40', 2, 'parked', 'checkpoint_mismatch', 3, '2026-12-13T11:00:00.000Z', '2026-12-13T11:50:00.000Z')",
        [],
    );
    sql(
        &c,
        "INSERT INTO exec_lineages (lineage, repo, docket, generation, state, revision, created_at, updated_at)
         VALUES ('build:D-41', 'acme/api', 'D-41', 2, 'moving', 2, '2026-12-13T11:00:00.000Z', '2026-12-13T11:45:00.000Z')",
        [],
    );
    sql(
        &c,
        "INSERT INTO exec_lineages (lineage, repo, docket, generation, state, revision, created_at, updated_at)
         VALUES ('build:D-42', 'acme/api', 'D-42', 2, 'moving', 2, '2026-12-13T11:00:00.000Z', '2026-12-13T11:58:00.000Z')",
        [],
    );

    let mut f = facts(&c);
    f.settings.publisher_on = false;
    f.publisher_alerts = vec![
        PublisherAlert { kind: AlertKind::AuthExpired, text: "GitHub's sign-in on studio expired: run `gh auth login` there".into(), since: NOW.into() },
        PublisherAlert { kind: AlertKind::RateLimit, text: "GitHub rate-limited publishing until 12:10".into(), since: NOW.into() },
        PublisherAlert { kind: AlertKind::GhSocket, text: "gh is set to route requests through a socket".into(), since: NOW.into() },
    ];
    let found = run(&c, &f);
    let fx = of(&found, "effects");
    assert_eq!(fx.len(), 6, "3 alerts + kill switch + 1 unknown >10m + 1 stuck sending: {fx:?}");
    assert!(fx.iter().any(|x| x.level == Level::Bad && x.text.contains("sign-in") && x.fix.as_deref() == Some("gh auth login")));
    assert!(fx.iter().any(|x| x.level == Level::Warn && x.text.contains("rate-limited")));
    assert!(fx.iter().any(|x| {
        let fix = x.fix.as_deref().unwrap_or("");
        x.level == Level::Bad && x.text.contains("socket") && fix.contains("wh up") && fix.contains("publisher/gh") && !fix.contains("gh config set")
    }));
    assert!(fx.iter().any(|x| x.level == Level::Note && x.text.contains("execution.publisher = hold")));
    assert!(
        fx.iter().any(|x| x.level == Level::Bad && x.text.contains("5ff69b3a") && x.text.contains("unknown for 15 min") && x.fix.as_deref().unwrap().contains("wh effect resolve"))
    );
    assert!(fx.iter().any(|x| x.level == Level::Bad && x.text.contains("7ff69b3a") && x.text.contains("sending for 4 min")));
    assert!(!fx.iter().any(|x| x.text.contains("6ff69b3a")), "5 min unknown must not fire");

    let lin = of(&found, "lineages");
    assert_eq!(lin.len(), 2, "parked + moving >10m only: {lin:?}");
    assert!(lin.iter().any(|x| x.level == Level::Warn && x.text.contains("build:D-40") && x.text.contains("parked")));
    assert!(lin.iter().any(|x| x.level == Level::Warn && x.text.contains("build:D-41") && x.text.contains("moving for 15 min")));
    assert!(!lin.iter().any(|x| x.text.contains("build:D-42")), "2 min moving must not fire");
}

/// `LocalFailure` mentioning `"socket"` must NOT be misclassified
/// as a gh-socket refusal, and the real gh-socket refusal advises restarting
/// the hub or inspecting `<state>/publisher/gh`, never `gh config set`.
#[test]
fn r1_n3_gh_socket_advice_matches_alert_kind_not_substring() {
    use crate::control::publisher::{AlertKind, PublisherAlert};

    let c = core();
    let mut f = facts(&c);
    f.publisher_alerts = vec![PublisherAlert { kind: AlertKind::LocalFailure, text: "Publisher local failure for over 10 min: unix socket error".into(), since: NOW.into() }];
    let found = run(&c, &f);
    let fx = of(&found, "effects");
    assert_eq!(fx.len(), 1);
    let fix = fx[0].fix.as_deref().unwrap_or("");
    assert!(
        !fix.contains("gh config set") && !fix.contains("http_unix_socket") && !fix.contains("publisher/gh"),
        "LocalFailure mentioning 'socket' must not get gh-socket advice: {fix}"
    );
    assert!(fix.contains("wh logs"), "LocalFailure should point to wh logs: {fix}");

    f.publisher_alerts = vec![PublisherAlert { kind: AlertKind::GhSocket, text: "gh is set to route requests through a socket".into(), since: NOW.into() }];
    let found = run(&c, &f);
    let fx = of(&found, "effects");
    assert_eq!(fx.len(), 1);
    let fix = fx[0].fix.as_deref().unwrap_or("");
    assert!(fix.contains("wh up") && fix.contains("publisher/gh") && !fix.contains("gh config set"), "GhSocket must advise hub restart or publisher/gh dir: {fix}");
}

/// `wh doctor` providers check flags draining, unreachable, and quarantined providers,
/// and reports `ok` when all enrolled providers are reporting.
#[test]
fn providers_doctor_checks() {
    let shared = crate::control::worker_api::tests::hub();
    let core = shared.lock();
    let pid = |hex: &str| hex.to_string();
    sql(
        &core,
        "INSERT INTO exec_providers (provider_id, kind, label, key, enrollment, state, grant_json, obs_quality, last_seen_at, created_at, updated_at)
         VALUES (?1, 'yard', 'yard-ok', 'ed25519:11', 1, 'active', '{}', 'current', '2026-12-13T11:59:30.000Z', ?2, ?2)",
        [pid("11111111111111111111111111111111"), NOW.to_string()],
    );
    let found = run(&core, &facts(&core));
    let p = of(&found, "providers");
    assert_eq!(p.len(), 1);
    assert_eq!((p[0].level, p[0].text.as_str()), (Level::Ok, "1 provider reporting"));

    // Add draining, unreachable, and quarantined providers.
    sql(
        &core,
        "INSERT INTO exec_providers (provider_id, kind, label, key, enrollment, state, grant_json, obs_quality, last_seen_at, created_at, updated_at)
         VALUES (?1, 'yard', 'yard-drain', 'ed25519:22', 1, 'draining', '{}', 'current', '2026-12-13T11:59:00.000Z', ?2, ?2)",
        [pid("22222222222222222222222222222222"), NOW.to_string()],
    );
    sql(
        &core,
        "INSERT INTO exec_providers (provider_id, kind, label, key, enrollment, state, grant_json, obs_quality, last_seen_at, created_at, updated_at)
         VALUES (?1, 'yard', 'yard-down', 'ed25519:33', 1, 'active', '{}', 'unreachable', '2026-12-13T11:40:00.000Z', ?2, ?2)",
        [pid("33333333333333333333333333333333"), NOW.to_string()],
    );
    sql(
        &core,
        "INSERT INTO exec_providers (provider_id, kind, label, key, enrollment, state, grant_json, obs_quality, last_seen_at, created_at, updated_at)
         VALUES (?1, 'yard', 'yard-quar', 'ed25519:44', 1, 'quarantined', '{}', 'current', '2026-12-13T11:59:00.000Z', ?2, ?2)",
        [pid("44444444444444444444444444444444"), NOW.to_string()],
    );
    let found = run(&core, &facts(&core));
    let p = of(&found, "providers");
    assert!(p.iter().any(|x| x.level == Level::Note && x.text.contains("yard-drain") && x.text.contains("draining")), "{p:?}");
    assert!(p.iter().any(|x| x.level == Level::Warn && x.text.contains("yard-down")), "{p:?}");
    assert!(p.iter().any(|x| x.level == Level::Bad && x.text.contains("yard-quar") && x.text.contains("quarantined")), "{p:?}");
}

/// `wh doctor` `worker_config` check warns on locked-key drift, `slots_ceiling`
/// clamping, unsynced revision while online, and missing agent hooks.
#[test]
fn worker_config_doctor_checks() {
    let shared = crate::control::worker_api::tests::hub();
    let mbp = host(&shared, "mbp", 14);
    let core = shared.lock();
    let desired = json!({
        "revision": 3,
        "slots": 8,
        "path_dirs": ["/custom/bin"]
    })
    .to_string();
    let report = json!({
        "applied_revision": 2,
        "local": { "path_dirs": ["/local/bin"] },
        "effective": { "revision": 2, "slots": 4, "path_dirs": ["/local/bin"] },
        "locked_keys": ["path_dirs"],
        "slots_ceiling": 4
    })
    .to_string();
    let caps = json!({
        "agents": [
            { "app": "claude-code", "hooks": false },
            { "app": "codex", "hooks": true }
        ]
    })
    .to_string();
    sql(
        &core,
        "UPDATE exec_workers SET obs_quality = 'current', last_seen_at = '2026-12-13T11:59:30.000Z', config_json = ?2, config_report_json = ?3, capabilities = ?4 WHERE worker_id = ?1",
        [mbp.hex(), desired, report, caps],
    );
    let found = run(&core, &facts(&core));
    let wc = of(&found, "worker_config");
    assert!(wc.iter().any(|x| x.level == Level::Warn && x.text.contains("locally locked") && x.text.contains("path_dirs")), "{wc:?}");
    assert!(wc.iter().any(|x| x.level == Level::Warn && x.text.contains("slots_ceiling") && x.text.contains("4")), "{wc:?}");
    assert!(wc.iter().any(|x| x.level == Level::Warn && x.text.contains("not applied config rev 3")), "{wc:?}");
    assert!(wc.iter().any(|x| x.level == Level::Warn && x.text.contains("missing Wheelhouse hooks") && x.text.contains("claude-code")), "{wc:?}");
}

/// `wh doctor` `auth` check reports owner token counts and `hub.require_owner_token` state.
#[test]
fn auth_doctor_checks() {
    let shared = crate::control::worker_api::tests::hub();
    let core = shared.lock();

    // Default: require_owner_token = false, 0 tokens -> Note.
    let f0 = facts(&core);
    let r0 = run(&core, &f0);
    let a0 = of(&r0, "auth");
    assert_eq!(a0.len(), 1);
    assert_eq!(a0[0].level, Level::Note);
    assert!(a0[0].text.contains("no owner tokens"));

    // require_owner_token = true, 0 tokens -> Bad with fix.
    let mut f_req = facts(&core);
    f_req.hub_require_owner_token = true;
    let r1 = run(&core, &f_req);
    let a1 = of(&r1, "auth");
    assert_eq!(a1.len(), 1);
    assert_eq!(a1[0].level, Level::Bad);
    assert!(a1[0].fix.as_deref().unwrap_or("").contains("wh auth token create"));

    // Insert 1 active token and 1 revoked token -> counts only active (1), Ok.
    sql(&core, "INSERT INTO exec_owner_tokens (token_id, label, token_hash, created_at) VALUES ('tok-1', 'laptop', 'h1', ?1)", [NOW]);
    sql(&core, "INSERT INTO exec_owner_tokens (token_id, label, token_hash, created_at, revoked_at) VALUES ('tok-2', 'old', 'h2', ?1, ?1)", [NOW]);
    let r2 = run(&core, &f_req);
    let a2 = of(&r2, "auth");
    assert_eq!(a2.len(), 1);
    assert_eq!(a2[0].level, Level::Ok);
    assert!(a2[0].text.contains("1 active owner token"));
}

/// `wh doctor` `control_repos` warns when a configured repo has neither local checkout nor
/// publisher bare mirror, and turns Ok once a publisher bare mirror exists.
#[test]
fn control_repos_doctor_checks() {
    let shared = crate::control::worker_api::tests::hub();
    let core = shared.lock();
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-doc-repos-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();

    let mut f = facts(&core);
    f.state_dir = dir.0.clone();
    f.control_repos.insert("acme/api".into(), dir.0.join("missing-checkout"));
    let r1 = run(&core, &f);
    let cr1 = of(&r1, "control_repos");
    assert_eq!(cr1.len(), 1);
    assert_eq!(cr1[0].level, Level::Warn);
    assert!(cr1[0].text.contains("acme/api"));

    // Create bare mirror HEAD under `<state_dir>/mirrors/acme/api.git` (zero local checkout!).
    let bare = crate::control::bundles::mirror_path(&dir.0, "acme/api").unwrap();
    std::fs::create_dir_all(&bare).unwrap();
    std::fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let r2 = run(&core, &f);
    let cr2 = of(&r2, "control_repos");
    assert_eq!(cr2.len(), 1);
    assert_eq!(cr2[0].level, Level::Ok);
    assert!(cr2[0].text.contains("1 control-plane repo ready"));
}

/// S-173: `fleet_crypto` reports legacy Ed25519 `exec-control`, workers, and
/// providers as `Level::Note` with actionable migration fixes, and `Level::Ok`
/// once all active Fleet keys use ML-DSA-65.
#[test]
fn s173_fleet_crypto_doctor_checks() {
    let shared = crate::control::worker_api::tests::hub();

    // Legacy exec-control + legacy host worker + legacy provider -> three notes.
    let _w_ed = crate::control::worker_api::tests::Caller::new(&shared, "legacy-mbp", crate::record::Key::from_seed("w", &[0x61u8; 32]).unwrap()).worker;
    let core = shared.lock();
    let prov_id = crate::execution::ids::ProviderId(cs::new_id());
    let grant = serde_json::to_string(&crate::execution::worker::Grant {
        revision: 1,
        projects: Default::default(),
        roles: Default::default(),
        pools: Default::default(),
        max_slots: 0,
        trust: crate::execution::worker::TrustClass::Sandbox,
        labels: Default::default(),
    })
    .unwrap();
    sql(
        &core,
        "INSERT INTO exec_providers (provider_id, kind, label, key, enrollment, state, grant_json, created_at, updated_at)
         VALUES (?1, 'external', 'yard', 'ed25519:0000000000000000000000000000000000000000000000000000000000000000', 1, 'active', ?2, ?3, ?3)",
        [prov_id.hex(), grant, NOW.into()],
    );
    let mut f = facts(&core);
    f.control_key_algorithm = Some(crate::crypto::Algorithm::Ed25519);
    let found = run(&core, &f);
    let fc = of(&found, "fleet_crypto");
    assert!(fc.iter().any(|c| c.level == Level::Note && c.text.contains("exec-control") && c.fix.as_deref() == Some("wh control rotate-key")), "{fc:?}");
    assert!(
        fc.iter().any(|c| c.level == Level::Note && c.text.contains("legacy-mbp") && c.fix.as_deref().unwrap_or("").contains("wh workers invite legacy-mbp --rotate")),
        "{fc:?}"
    );
    assert!(fc.iter().any(|c| c.level == Level::Note && c.text.contains("yard") && c.fix.as_deref().unwrap_or("").contains("wh providers revoke yard")), "{fc:?}");

    // Upgrade everything to ML-DSA-65 -> single Level::Ok line.
    sql(&core, "UPDATE exec_workers SET key = 'mldsa65:1111111111111111111111111111111111111111111111111111111111111111'", []);
    sql(&core, "UPDATE exec_providers SET key = 'mldsa65:2222222222222222222222222222222222222222222222222222222222222222'", []);
    f.control_key_algorithm = Some(crate::crypto::Algorithm::MlDsa65);
    let ok_all = run(&core, &f);
    let ok = of(&ok_all, "fleet_crypto");
    assert_eq!(ok.len(), 1);
    assert_eq!(ok[0].level, Level::Ok);
    assert!(ok[0].text.contains("ML-DSA-65"), "{ok:?}");
}

/// `wh doctor` `worker_version` check warns when an online/recent worker lags
/// behind the control plane's commit, notes legacy workers omitting `commit`,
/// skips matching/prefix-matching/unknown commits, embedded workers, and stale
/// offline workers past 24 h.
#[test]
fn worker_version_doctor_checks() {
    let shared = crate::control::worker_api::tests::hub();
    let skewed = host(&shared, "mbp", 21);
    let legacy = host(&shared, "mini", 22);
    let matching = host(&shared, "air", 23);
    let old_offline = host(&shared, "imac", 24);
    let core = shared.lock();

    // Skewed online worker
    sql(
        &core,
        "UPDATE exec_workers SET obs_quality = 'current', last_seen_at = '2026-12-13T11:59:30.000Z', config_report_json = ?2 WHERE worker_id = ?1",
        [skewed.hex(), json!({ "version": "0.1.0", "commit": "b1c7cf6", "branch": "main" }).to_string()],
    );
    // Legacy recent worker (config_report present, commit omitted)
    sql(
        &core,
        "UPDATE exec_workers SET obs_quality = 'unreachable', last_seen_at = '2026-12-13T10:00:00.000Z', config_report_json = ?2 WHERE worker_id = ?1",
        [legacy.hex(), json!({ "version": "0.1.0" }).to_string()],
    );
    // Matching worker (7-char prefix of control commit)
    sql(
        &core,
        "UPDATE exec_workers SET obs_quality = 'current', last_seen_at = '2026-12-13T11:59:30.000Z', config_report_json = ?2 WHERE worker_id = ?1",
        [matching.hex(), json!({ "version": "0.1.0", "commit": "f231cc4", "branch": "main" }).to_string()],
    );
    // Offline > 24 h skewed worker -> skipped
    sql(
        &core,
        "UPDATE exec_workers SET obs_quality = 'unreachable', last_seen_at = '2026-12-11T10:00:00.000Z', config_report_json = ?2 WHERE worker_id = ?1",
        [old_offline.hex(), json!({ "version": "0.1.0", "commit": "deadbee" }).to_string()],
    );

    let ws = workers(core.store.conn()).unwrap();
    let f = facts(&core);
    let mut out = Vec::new();
    worker_version_against(&ws, &f, "f231cc413a", &mut out);
    assert_eq!(out.len(), 2, "{out:?}");

    let w_mbp = out.iter().find(|c| c.subject.as_deref() == Some(format!("worker:{}", skewed.hex()).as_str())).unwrap();
    assert_eq!(w_mbp.level, Level::Warn);
    assert_eq!(w_mbp.text, "mbp is on commit b1c7cf6 (control plane is f231cc413a)");
    assert_eq!(w_mbp.fix.as_deref(), Some("On mbp: git pull && just update"));

    let w_mini = out.iter().find(|c| c.subject.as_deref() == Some(format!("worker:{}", legacy.hex()).as_str())).unwrap();
    assert_eq!(w_mini.level, Level::Note);
    assert!(w_mini.text.contains("mini") && w_mini.text.contains("f231cc413a"), "{}", w_mini.text);
    assert_eq!(w_mini.fix.as_deref(), Some("On mini: git pull && just update"));

    // Control commit "unknown" skips the check entirely.
    let mut unknown_out = Vec::new();
    worker_version_against(&ws, &f, "unknown", &mut unknown_out);
    assert!(unknown_out.is_empty(), "{unknown_out:?}");

    // End-to-end via checks() when WH_COMMIT is known (non-unknown).
    if env!("WH_COMMIT") != "unknown" {
        let found = run(&core, &f);
        let wv = of(&found, "worker_version");
        assert!(wv.iter().any(|c| c.level == Level::Warn && c.text.starts_with("mbp is on commit b1c7cf6")), "{wv:?}");
        assert!(wv.iter().any(|c| c.level == Level::Note && c.text.starts_with("mini ")), "{wv:?}");
    }
}

#[test]
fn s180_pr4_provider_health_and_stopped_streams_checks() {
    use crate::execution::ids::{CommandId, ProviderId, RunId};
    use crate::execution::wire::{Command, Lane, PoolOffer, ProviderHealth, Wake, WireCommand};
    use crate::execution::worker::{Affinity, Capabilities, Grant, Limits, ProtocolRange, TrustClass, WorkspaceCaps};
    use std::collections::BTreeSet;

    let shared = crate::control::worker_api::tests::hub();
    let core = shared.lock();
    let prov = ProviderId(cs::new_id());
    let prov_subj = format!("provider:{}", prov.hex());
    let base_caps = Capabilities {
        protocol: ProtocolRange { major: 1, minor_min: 0, minor_max: 1 },
        features: BTreeSet::new(),
        os: "linux".into(),
        arch: "aarch64".into(),
        agents: vec![],
        tools: BTreeSet::new(),
        workspace: WorkspaceCaps { folder: false, modes: BTreeSet::new(), local_clone: false, bundles: true, repos: BTreeSet::new() },
        ephemeral: true,
        runtimes: vec![],
        limits: Limits { slots: 1, disk_free_mb: 32_768, max_bundle_mb: 128 },
    };
    let grant_empty = serde_json::to_string(&Grant {
        revision: 1,
        projects: BTreeSet::new(),
        roles: BTreeSet::new(),
        pools: BTreeSet::new(),
        max_slots: 0,
        trust: TrustClass::Sandbox,
        labels: BTreeSet::new(),
    })
    .unwrap();
    sql(
        &core,
        "INSERT INTO exec_providers (provider_id, kind, label, key, enrollment, state, obs_quality, last_seen_at, grant_json, pools, created_at, updated_at)
         VALUES (?1, 'external', 'gke-us', 'mldsa65:1111111111111111111111111111111111111111111111111111111111111111', 1, 'active', 'current', '2026-12-13T11:59:30.000Z', ?2, '[]', ?3, ?3)",
        [prov.hex(), grant_empty, NOW.into()],
    );

    // 1. Active provider advertising 0 pools -> Warn.
    let all0 = run(&core, &facts(&core));
    let c0 = of(&all0, "providers");
    assert!(c0.iter().any(|c| c.level == Level::Warn && c.text.contains("advertises 0 pools")), "{c0:?}");

    // 2. Provider offers pool not in grant.pools (even when grant.pools is empty!) -> Warn with exact `wh providers grant` fix.
    let offers_json = serde_json::to_string(&vec![PoolOffer {
        pool: "gke-us:review".into(),
        template: "review".into(),
        capabilities: base_caps,
        affinity: Affinity::Docket,
        max: Some(4),
        egress_profile: Some("review".into()),
        isolation: Some("gvisor".into()),
    }])
    .unwrap();
    sql(&core, "UPDATE exec_providers SET pools = ?2 WHERE provider_id = ?1", [prov.hex(), offers_json]);
    let all1 = run(&core, &facts(&core));
    let c1 = of(&all1, "providers");
    assert!(
        c1.iter().any(|c| c.level == Level::Warn
            && c.text.contains("blocked by its grant: gke-us:review")
            && c.fix.as_deref() == Some("wh providers grant gke-us --pools gke-us:review")),
        "{c1:?}"
    );

    // Grant the pool so mismatch clears; verify healthy provider emits Level::Ok.
    let grant_ok = serde_json::to_string(&Grant {
        revision: 2,
        projects: BTreeSet::new(),
        roles: BTreeSet::new(),
        pools: ["gke-us:review".into()].into(),
        max_slots: 0,
        trust: TrustClass::Sandbox,
        labels: BTreeSet::new(),
    })
    .unwrap();
    sql(&core, "UPDATE exec_providers SET grant_json = ?2 WHERE provider_id = ?1", [prov.hex(), grant_ok]);
    let all_ok = run(&core, &facts(&core));
    let c_ok = of(&all_ok, "providers");
    assert_eq!(c_ok.iter().map(|c| (c.level, c.text.as_str())).collect::<Vec<_>>(), [(Level::Ok, "1 provider reporting")]);

    // 3. Provider stopped principal stream -> Bad in stopped_streams AND surfaced in health::attention with label "gke-us".
    sql(
        &core,
        "INSERT INTO exec_events (principal, stream, seq, event_id, digest, bytes, disposition, reason, received_at)
         VALUES (?1, 'principal!conflict', 1, 'e1', 'sha256:aa', '{}', 'conflict', 'stream_conflict', '2026-12-13T11:55:00.000Z')",
        [&prov_subj],
    );
    let all_stopped = run(&core, &facts(&core));
    let stopped = of(&all_stopped, "stopped_streams");
    assert!(stopped.iter().any(|c| c.level == Level::Bad && c.text.contains("gke-us") && c.subject.as_deref() == Some(prov_subj.as_str())), "{stopped:?}");
    let attn = attention(&core);
    assert!(attn.iter().any(|a| a["check"] == "stopped_streams" && a["title"] == "gke-us"), "{attn:?}");
    sql(&core, "DELETE FROM exec_events WHERE principal = ?1", [&prov_subj]);

    // 4. Stuck Wake outbox command (> 5 min), long-queued offer (> 5 min), and stalled waking attempt (> sandbox_start_after).
    let wake_cmd = WireCommand {
        cmd_seq: 1,
        command: CommandId(cs::new_id()),
        lane: Lane::Run,
        attempt: None,
        expected_revision: None,
        body: Command::Wake(Wake { sandbox: "sb-d1".into() }),
    };
    sql(
        &core,
        "INSERT INTO exec_outbox (principal, cmd_seq, command_id, lane, body, state, created_at)
         VALUES (?1, 1, ?2, 'run', ?3, 'pending', '2026-12-13T11:50:00.000Z')",
        [prov_subj.clone(), wake_cmd.command.hex(), serde_json::to_string(&wake_cmd).unwrap()],
    );
    let r_q = RunId(cs::new_id());
    let r_w = RunId(cs::new_id());
    let sbx_wake = WorkerId(cs::new_id());
    sql(
        &core,
        "INSERT INTO exec_workers (worker_id, kind, provider_id, label, state, enrollment, obs_quality, grant_json, created_at, updated_at)
         VALUES (?1, 'sandbox', ?2, 'sb-d-wake', 'active', 1, 'current', '{}', '2026-12-13T11:00:00.000Z', '2026-12-13T11:00:00.000Z')",
        [sbx_wake.hex(), prov.hex()],
    );
    let spec_json = serde_json::to_string(&spec_a()).unwrap();
    for (rid, ord) in [(r_q, 1u32), (r_w, 2u32)] {
        sql(
            &core,
            "INSERT INTO exec_runs (run_id, docket, ordinal, role_kind, spec, spec_digest, policy, principal, origin, status, desired, revision, current_n, created_at, updated_at)
             VALUES (?1, 'D-99', ?2, 'agent', ?3, 'sha256:00', '{}', 'owner', 'api', 'starting', 'run', 1, 1, '2026-12-13T11:45:00.000Z', '2026-12-13T11:45:00.000Z')",
            rusqlite::params![rid.hex(), ord, spec_json],
        );
    }
    sql(
        &core,
        "INSERT INTO exec_attempts (run_id, n, kind, activation, offer_id, workspace_key, provider_id, pool, phase, obs_quality, obs_at, revision, created_at, updated_at)
         VALUES (?1, 1, 'remote', 'required', 'off_q', 'ws_q', ?2, 'gke-us:review', 'offered', 'current', '2026-12-13T11:52:00.000Z', 1, '2026-12-13T11:52:00.000Z', '2026-12-13T11:52:00.000Z')",
        [r_q.hex(), prov.hex()],
    );
    sql(
        &core,
        "INSERT INTO exec_attempts (run_id, n, kind, activation, offer_id, workspace_key, worker_id, provider_id, pool, phase, obs_quality, obs_at, revision, created_at, updated_at)
         VALUES (?1, 1, 'remote', 'required', 'off_w', 'ws_w', ?2, ?3, 'gke-us:review', 'waking', 'waking', '2026-12-13T11:50:00.000Z', 1, '2026-12-13T11:50:00.000Z', '2026-12-13T11:50:00.000Z')",
        [r_w.hex(), sbx_wake.hex(), prov.hex()],
    );

    // 5. Orphaned sandbox volume on a closed (`done`) docket.
    let sbx_w = WorkerId(cs::new_id());
    let r_done = RunId(cs::new_id());
    sql(&core, "INSERT INTO dockets (id, n, state) VALUES ('D-CLOSED', 999, '{\"id\":\"D-CLOSED\",\"status\":\"done\"}')", []);
    sql(
        &core,
        "INSERT INTO exec_workers (worker_id, kind, provider_id, label, state, enrollment, obs_quality, grant_json, created_at, updated_at)
         VALUES (?1, 'sandbox', ?2, 'sb-d-closed', 'active', 1, 'current', '{}', '2026-12-13T11:00:00.000Z', '2026-12-13T11:00:00.000Z')",
        [sbx_w.hex(), prov.hex()],
    );
    sql(
        &core,
        "INSERT INTO exec_runs (run_id, docket, ordinal, role_kind, spec, spec_digest, policy, principal, origin, status, desired, revision, current_n, created_at, updated_at)
         VALUES (?1, 'D-CLOSED', 1, 'agent', ?2, 'sha256:00', '{}', 'owner', 'api', 'ended', 'run', 1, 1, '2026-12-13T11:00:00.000Z', '2026-12-13T11:05:00.000Z')",
        [r_done.hex(), spec_json],
    );
    sql(
        &core,
        "INSERT INTO exec_attempts (run_id, n, kind, activation, offer_id, workspace_key, worker_id, provider_id, phase, obs_quality, revision, created_at, updated_at, ended_at)
         VALUES (?1, 1, 'remote', 'required', 'off_done', 'ws_done', ?2, ?3, 'ended', 'current', 1, '2026-12-13T11:00:00.000Z', '2026-12-13T11:05:00.000Z', '2026-12-13T11:05:00.000Z')",
        [r_done.hex(), sbx_w.hex(), prov.hex()],
    );

    // 6. Connector self-reported ProviderHealth failures (`yard_ok=false`, `codex_auth=permanently_invalid`, `tailscale_socks5_ok=false`).
    let bad_health = ProviderHealth {
        yard_ok: false,
        yard_error: Some("connection refused".into()),
        codex_auth: Some("permanently_invalid".into()),
        codex_auth_detail: Some("invalid_grant".into()),
        tailscale_socks5_ok: Some(false),
        tailscale_error: Some("dial tcp refused".into()),
        checked_at: Some("2026-12-13T11:59:30.000Z".into()),
    };
    sql(&core, "UPDATE exec_providers SET health_json = ?2 WHERE provider_id = ?1", [prov.hex(), serde_json::to_string(&bad_health).unwrap()]);

    let all_found = run(&core, &facts(&core));
    let found = of(&all_found, "providers");
    assert!(found.iter().any(|c| c.level == Level::Warn && c.text.contains("pending wake/release command")), "{found:?}");
    assert!(found.iter().any(|c| c.level == Level::Warn && c.text.contains("capacity offer(s) queued")), "{found:?}");
    assert!(found.iter().any(|c| c.level == Level::Warn && c.text.contains("has been waking on provider gke-us")), "{found:?}");
    assert!(found.iter().any(|c| c.level == Level::Warn && c.text.contains("orphaned sandbox volume")), "{found:?}");
    assert!(found.iter().any(|c| c.level == Level::Bad && c.text.contains("cannot reach Yard API: connection refused")), "{found:?}");
    assert!(
        found.iter().any(|c| c.level == Level::Bad && c.text.contains("permanently invalid") && c.fix.as_deref().unwrap_or("").contains("create-auth-secrets.sh --codex")),
        "{found:?}"
    );
    assert!(found.iter().any(|c| c.level == Level::Bad && c.text.contains("Tailscale SOCKS5 proxy is down")), "{found:?}");

    // Expiring Codex auth -> Warn.
    let exp_health = ProviderHealth {
        yard_ok: true,
        yard_error: None,
        codex_auth: Some("expiring".into()),
        codex_auth_detail: Some("expires in 2h".into()),
        tailscale_socks5_ok: Some(true),
        tailscale_error: None,
        checked_at: Some("2026-12-13T11:59:30.000Z".into()),
    };
    sql(&core, "UPDATE exec_providers SET health_json = ?2 WHERE provider_id = ?1", [prov.hex(), serde_json::to_string(&exp_health).unwrap()]);
    let all_exp = run(&core, &facts(&core));
    let found_exp = of(&all_exp, "providers");
    assert!(found_exp.iter().any(|c| c.level == Level::Warn && c.text.contains("Codex OAuth token is expiring")), "{found_exp:?}");
}
