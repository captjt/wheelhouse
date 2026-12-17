//! M3-B's dispatcher tests (docs/fleet-v2.md §18.1, §18.8, §29.2): the
//! pass off the lock, `commit_plan`'s rechecks, the fast path, the held
//! dockets, A3w (`m3/withdraw.json`), T06's races, and a Git run prepared
//! from a local clone.

use super::*;
use crate::control::admit::tests as at;
use crate::execution::ids::GitOid;
use crate::execution::wire::{EventBody, Principal};
use crate::settings::registry::{AccountSetting, ExecutionSettings, execution_settings_from};

thread_local! {
    /// A test's scheduler settings, in place of the settings file every test shares.
    pub(crate) static SETTINGS: std::cell::RefCell<Option<ExecutionSettings>> = const { std::cell::RefCell::new(None) };
}

/// §18.13's settings, as `f` changes them, for this test's thread.
fn settings(f: impl FnOnce(&mut ExecutionSettings)) {
    let mut s = execution_settings_from(&json!({}));
    f(&mut s);
    SETTINGS.with(|x| *x.borrow_mut() = Some(s));
}

fn claude(max: u32) -> AccountSetting {
    AccountSetting { name: "claude".into(), apps: [crate::execution::spec::AgentApp::ClaudeCode].into(), workers: ["*".to_string()].into(), max }
}

/// An enrolled host, its link fresh (exchanged a second ago), with the
/// clones of `repos`, isolated Git workspaces, and `slots` by its grant.
fn host(core: &mut Core, n: u8, label: &str, slots: u32, repos: &[&str]) -> WorkerId {
    let w = WorkerId::parse(&format!("{n:02x}").repeat(16)).unwrap();
    let mut caps = at::embedded_caps();
    caps.workspace.modes = [IsolationMode::Isolated].into();
    caps.workspace.local_clone = true;
    caps.workspace.repos = repos.iter().map(|r| r.to_string()).collect();
    caps.runtimes[0].instance = format!("host-{label}");
    let grant =
        json!({ "revision": 1, "projects": ["acme/*"], "roles": ["agent", "reviewer", "checker", "builder", "helper"], "pools": ["mac"], "max_slots": slots, "trust": "owner" });
    let mut seed = [n; 32];
    seed[31] = 0x5a;
    let key = crate::record::Key::from_seed("worker", &seed).unwrap().keyid();
    let at = crate::time::now_ms();
    // The test hub's embedded worker is labeled `mbp`; it's the Studio here.
    core.store.conn().execute("UPDATE exec_workers SET label = 'studio' WHERE kind = 'embedded' AND label = ?1", [label]).unwrap();
    core.store
        .conn()
        .execute(
            "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, capabilities, created_at, updated_at) VALUES (?1, 'host', ?2, ?3, 1, 'active', ?4, ?5, ?6, ?6)",
            params![w.hex(), label, key, grant.to_string(), serde_json::to_string(&caps).unwrap(), at],
        )
        .unwrap();
    core.runs.since.insert(w, 1_000);
    w
}

fn git(repo: &str, placement: Placement) -> RunSpec {
    let mut s = at::spec_a();
    s.workspace = WorkspaceSpec::Git { repo: repo.into(), base: None, head: GitOid::parse(&"3".repeat(40)).unwrap(), mode: IsolationMode::Isolated, lineage: None };
    s.placement = placement;
    s
}

fn auto() -> Placement {
    Placement::Auto { requires: Default::default() }
}

/// A run accepted (R1) and not placed.
fn queued(core: &mut Core, spec: RunSpec, request: &str) -> RunId {
    accept::submit_in(core, &at::submission(spec, request)).unwrap().run
}

/// Step 1 to 3 for `runs` only, as a pass would: facts, snapshot, plan.
fn planned(core: &Core, runs: &[RunId]) -> (Snapshot, Plan, Facts) {
    let f = facts(core);
    let (snap, demand) = snapshot_on(core.store.conn(), &f, &Settings::now()).unwrap();
    let demand: Vec<Demand> = demand.into_iter().filter(|d| runs.contains(&d.run)).collect();
    let plan = scheduler::plan(&snap, &demand, &f.fair);
    (snap, plan, f)
}

fn run_of(core: &Core, run: RunId) -> RunRow {
    cs::run(core.store.conn(), run).unwrap().unwrap()
}

fn count(core: &Core, sql: &str) -> i64 {
    core.store.conn().query_row(sql, [], |r| r.get(0)).unwrap()
}

/// What a failed recheck must leave as it was: attempts, allocations, the outbox.
fn written(core: &Core) -> (i64, i64, i64) {
    (count(core, "SELECT COUNT(*) FROM exec_attempts"), count(core, "SELECT COUNT(*) FROM exec_allocations"), count(core, "SELECT COUNT(*) FROM exec_outbox"))
}

fn to_worker(plan: &Plan) -> Vec<WorkerId> {
    plan.offers
        .iter()
        .map(|o| match o.to {
            Destination::Worker { worker, .. } => worker,
            ref d => panic!("{d:?}"),
        })
        .collect()
}

/// Whether the dispatcher was woken (one extra pass, M3r1-S2e).
async fn woken(core: &Core) -> bool {
    tokio::time::timeout(Duration::from_millis(20), core.runs.wake.notified()).await.is_ok()
}

/// T06: two runs planned from one snapshot race the last slot, and then the
/// last permit. One offer commits; the other's recheck writes nothing, the
/// dispatcher is woken once more, and the next plan has it wait with the
/// right code. A restart charges what was charged (allocations are rows),
/// and an offer that expired at the worker frees its slot, its late
/// `Reserved` never activating anything.
#[tokio::test]
async fn t06_two_offers_race_the_last_slot_and_the_last_permit() {
    let mut core = at::core();
    let mbp = host(&mut core, 0xa3, "mbp", 1, &["acme/api"]);
    let a = queued(&mut core, git("acme/api", auto()), "a0000000000000000000000000000001");
    let b = queued(&mut core, git("acme/api", auto()), "a0000000000000000000000000000002");
    let (sa, pa, fa) = planned(&core, &[a]);
    let (sb, pb, fb) = planned(&core, &[b]);
    assert_eq!((to_worker(&pa), to_worker(&pb)), (vec![mbp], vec![mbp]), "both plans want mbp's last slot");
    let done = commit_plan(&mut core, &pa, &sa, &fa).unwrap();
    assert!(matches!(&done.placed[..], [(r, Placed::Offered(_))] if *r == a));
    after_commit(&mut core, done, &fa);
    let (before, rev) = (written(&core), run_of(&core, b).revision);
    let done = commit_plan(&mut core, &pb, &sb, &fb).unwrap();
    assert_eq!((done.skipped, done.placed.len()), (1, 0));
    after_commit(&mut core, done, &fb);
    assert!(woken(&core).await, "woken once more");
    assert_eq!((written(&core), run_of(&core, b).revision, run_of(&core, b).queue), (before, rev, None), "nothing written for the loser");
    // Planned again from a fresh snapshot: it waits for the slot.
    place(&mut core, b).unwrap();
    let q = run_of(&core, b).queue.unwrap();
    assert_eq!((q.code, q.text.as_str(), q.stage), (ReasonCode::NoCapacity, "Waiting · no free slot: mbp 1 of 1", Some(crate::execution::placement::Stage::Capacity)));
    // A restart: the dispatcher's memory is new, its allocations aren't.
    core.runs = Runs::default();
    at::link(&mut core);
    core.runs.since.insert(mbp, 1_000);
    place(&mut core, b).unwrap();
    assert!(cs::attempts(core.store.conn(), b).unwrap().is_empty(), "still one winner after a restart");
    // A's offer expires at mbp (A3, requeued): the slot is free, and the older run takes it again.
    let a1 = cs::attempt(core.store.conn(), AttemptRef { run: a, n: 1 }).unwrap().unwrap();
    let mbp_as = Principal::Worker { worker: mbp, enrollment: 1 };
    let expired = EventBody::Declined { offer: a1.offer_id.unwrap(), reason: ReasonCode::OfferExpired, permanent: false };
    admit::batch(&mut core, &mbp_as, &[at::event(a1.attempt_ref(), 1, &expired)]).unwrap();
    assert_eq!((run_of(&core, a).status, run_of(&core, a).requeues), (RunStatus::Queued, 1), "counted");
    let (s, p, f) = planned(&core, &[a, b]);
    assert_eq!(p.offers.iter().map(|o| o.run).collect::<Vec<_>>(), [a], "the older run first, one slot");
    let done = commit_plan(&mut core, &p, &s, &f).unwrap();
    after_commit(&mut core, done, &f);
    // The stale offer's `Reserved` arrives late: stored, and nothing moves.
    let late = admit::batch(&mut core, &mbp_as, &[at::event(a1.attempt_ref(), 2, &EventBody::Reserved { offer: a1.offer_id.unwrap(), workspace: None })]).unwrap();
    assert_eq!(late.taken[0].disposition, admit::Disposition::Late);
    assert_eq!(cs::attempt(core.store.conn(), a1.attempt_ref()).unwrap().unwrap().phase, AttemptPhase::Ended);
    assert_eq!(cs::outbox_of(core.store.conn(), a1.attempt_ref()).unwrap().iter().filter(|c| !matches!(c.body, Command::Offer(_))).count(), 0, "nothing more for the stale offer");

    // The last permit: two runs, room on mbp, one claude permit.
    settings(|s| s.accounts = vec![claude(1)]);
    let mut core = at::core();
    let mbp = host(&mut core, 0xa3, "mbp", 4, &["acme/api"]);
    let a = queued(&mut core, git("acme/api", auto()), "a0000000000000000000000000000003");
    let b = queued(&mut core, git("acme/api", auto()), "a0000000000000000000000000000004");
    let (sa, pa, fa) = planned(&core, &[a]);
    let (sb, pb, fb) = planned(&core, &[b]);
    assert_eq!((to_worker(&pa), to_worker(&pb)), (vec![mbp], vec![mbp]));
    let done = commit_plan(&mut core, &pa, &sa, &fa).unwrap();
    after_commit(&mut core, done, &fa);
    assert_eq!(cs::charged(core.store.conn(), "permit:claude").unwrap(), 1, "A1 charges the permit, provisional");
    let before = written(&core);
    let done = commit_plan(&mut core, &pb, &sb, &fb).unwrap();
    assert_eq!(done.skipped, 1);
    assert_eq!(written(&core), before);
    place(&mut core, b).unwrap();
    let q = run_of(&core, b).queue.unwrap();
    assert_eq!((q.code, q.text.as_str()), (ReasonCode::PermitExhausted, "Waiting · the claude account is at its limit (1 of 1)"));
}

/// §18.1's recheck (M3r1-S2): a placement whose run, worker or pool
/// revision changed between plan and commit, or whose account's `max` was
/// lowered meanwhile, writes nothing, wakes the dispatcher once more, and
/// is planned again.
#[tokio::test]
async fn a_failed_recheck_writes_nothing_and_the_run_is_planned_again() {
    for case in ["run", "worker", "pool", "accounts"] {
        settings(|s| s.accounts = vec![claude(2)]);
        let mut core = at::core();
        let mbp = host(&mut core, 0xa3, "mbp", 4, &["acme/api"]);
        let at_ = crate::time::now_ms();
        core.store.conn().execute("INSERT INTO exec_pools (name, projects, roles, generation, created_at, updated_at) VALUES ('mac', '[]', '[]', 1, ?1, ?1)", [&at_]).unwrap();
        let placement = if case == "pool" { Placement::Pool { pool: "mac".into(), requires: Default::default() } } else { auto() };
        let run = queued(&mut core, git("acme/api", placement), "b0000000000000000000000000000001");
        let (snap, plan, f) = planned(&core, &[run]);
        assert_eq!(to_worker(&plan), [mbp], "{case}");
        let c = core.store.conn();
        match case {
            "run" => {
                let r = run_of(&core, run);
                let mut q = r.clone();
                q.queue = Some(Queue { code: ReasonCode::Other, text: "Waiting · moved".into(), since: at_.clone(), stage: None });
                cs::put_run(c, &r, &q, &at_).unwrap();
            }
            "worker" => {
                let was: i64 = c.query_row("SELECT revision FROM exec_workers WHERE worker_id = ?1", [mbp.hex()], |r| r.get(0)).unwrap();
                c.execute("UPDATE exec_workers SET grant_json = json_set(grant_json, '$.max_slots', 3) WHERE worker_id = ?1", [mbp.hex()]).unwrap();
                let now: i64 = c.query_row("SELECT revision FROM exec_workers WHERE worker_id = ?1", [mbp.hex()], |r| r.get(0)).unwrap();
                assert!(now > was, "a narrowed grant raises the worker's revision");
            }
            "pool" => {
                c.execute("UPDATE exec_pools SET roles = '[\"reviewer\"]' WHERE name = 'mac'", []).unwrap();
            }
            _ => settings(|s| s.accounts = vec![claude(0)]),
        }
        let (before, rev) = (written(&core), run_of(&core, run).revision);
        let done = commit_plan(&mut core, &plan, &snap, &f).unwrap();
        assert_eq!((done.skipped, done.placed.len()), (1, 0), "{case}");
        after_commit(&mut core, done, &f);
        assert!(woken(&core).await, "{case}: woken once more");
        assert_eq!((written(&core), run_of(&core, run).revision), (before, rev), "{case}: nothing written");
        assert_eq!(core.runs.fair, f.fair, "{case}: fairness keeps only what committed");
        // Planned again, from what's true now.
        place(&mut core, run).unwrap();
        let r = run_of(&core, run);
        match case {
            "pool" => assert_eq!(r.queue.map(|q| q.code), Some(ReasonCode::GrantRole), "{case}"),
            "accounts" => assert_eq!(r.queue.map(|q| q.code), Some(ReasonCode::PermitExhausted), "{case}"),
            _ => assert_eq!(r.status, RunStatus::Placing, "{case}"),
        }
    }
}

/// A wait is written only when its code changed, and only if the run is
/// still at the plan's revision (M3r1-S2d): one whose run moved is skipped.
#[test]
fn a_wait_whose_run_moved_is_skipped() {
    let mut core = at::core();
    let run =
        queued(&mut core, git("acme/api", Placement::Pin { worker: WorkerId::parse(&"9".repeat(32)).unwrap(), requires: Default::default() }), "c0000000000000000000000000000001");
    let (snap, plan, f) = planned(&core, &[run]);
    assert_eq!(plan.waits[0].code, ReasonCode::PinnedWorkerOffline);
    let r = run_of(&core, run);
    let mut moved = r.clone();
    moved.queue = Some(Queue { code: ReasonCode::Other, text: "Waiting · its own".into(), since: r.created_at.clone(), stage: None });
    cs::put_run(core.store.conn(), &r, &moved, &r.created_at).unwrap();
    let done = commit_plan(&mut core, &plan, &snap, &f).unwrap();
    assert!(done.waited.is_empty());
    assert_eq!(run_of(&core, run).queue.unwrap().code, ReasonCode::Other, "the newer reason stays");
    // At the plan's revision, the plan's code is written once, and not again.
    let (snap, plan, f) = planned(&core, &[run]);
    let done = commit_plan(&mut core, &plan, &snap, &f).unwrap();
    assert_eq!(done.waited, [run]);
    let rev = run_of(&core, run).revision;
    let (snap, plan, f) = planned(&core, &[run]);
    commit_plan(&mut core, &plan, &snap, &f).unwrap();
    assert_eq!(run_of(&core, run).revision, rev, "the same code: no new revision");
}

/// r2-N8 and M3r1-B3: the pen hold is the one failed recheck that writes,
/// as a wait in its own savepoint, and its docket is held: its runs leave
/// the demand until a `docket` event for it, or 60 s. Another offer whose
/// recheck fails in the same commit writes nothing.
#[test]
fn the_pen_hold_is_written_as_a_wait_and_holds_its_docket() {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-m3b-pen-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let (mut core, _) = crate::hub::fleet_tests::mbp_with_studio(&dir);
    at::enroll(&mut core);
    let clock = Arc::new(crate::clock::FakeClock::at("2026-12-13T10:00:00.000Z"));
    core.clock = clock.clone();
    let mbp = host(&mut core, 0xa3, "mini", 4, &["acme/api"]);
    let d = core.open(&Who::Owner, "Moving", json!({ "protocol": "agent" })).unwrap();
    let mut on_d = at::spec_a();
    on_d.target = Target::Docket { docket: d.clone() };
    let held_run = queued(&mut core, on_d, "d0000000000000000000000000000001");
    let other = queued(&mut core, git("acme/api", auto()), "d0000000000000000000000000000002");
    let (snap, plan, f) = planned(&core, &[held_run, other]);
    assert_eq!(plan.offers.len(), 2);
    crate::hub::fleet_tests::pen_to_studio(&mut core, &d);
    core.store.conn().execute("UPDATE exec_workers SET label = 'mini2' WHERE worker_id = ?1", [mbp.hex()]).unwrap();
    let before = written(&core);
    let done = commit_plan(&mut core, &plan, &snap, &f).unwrap();
    assert_eq!((done.skipped, done.waited.clone()), (1, vec![held_run]));
    after_commit(&mut core, done, &f);
    assert_eq!(written(&core), before, "no attempt, allocation or command for either");
    let q = run_of(&core, held_run).queue.unwrap();
    assert_eq!((q.code, q.stage), (ReasonCode::PenAway, Some(crate::execution::placement::Stage::Held)));
    assert!(q.text.contains("pen is on studio"), "{}", q.text);
    assert_eq!(run_of(&core, other).queue, None, "the other failed recheck wrote nothing");
    // Held: its runs aren't in the demand, and its explanation is the stored reason.
    let f = facts(&core);
    assert_eq!(f.held.get(&d), Some(&ReasonCode::PenAway));
    let (_, demand) = snapshot_on(core.store.conn(), &f, &Settings::now()).unwrap();
    assert!(demand.iter().all(|x| x.run != held_run) && demand.iter().any(|x| x.run == other));
    let x = crate::control::placement::explain_on(core.store.conn(), &f, &Settings::now(), &held_run.hex()).unwrap();
    assert_eq!((x.stage, x.code, x.text.as_str()), (crate::execution::placement::Stage::Held, Some(ReasonCode::PenAway), q.text.as_str()));
    // A `docket` event lifts it; so does 60 s with none.
    assert!(core.runs.unhold(&d));
    assert!(!core.runs.unhold(&d));
    core.runs.held.insert(d.clone(), (ReasonCode::PenAway, clock.mono_ms()));
    clock.advance(HELD_FOR_MS);
    let shared = Shared::new(core);
    let _ = pass(&shared);
    assert!(!shared.lock().runs.held().contains_key(&d) || shared.lock().runs.held()[&d] == ReasonCode::PenAway, "expired, then held again by this pass's own recheck");
}

/// §18.1's fast path (X2): a lone submit is placed in the submit's own
/// call; with another run queued it isn't, and the next pass places it in
/// its turn. No start skips the queue.
#[test]
fn a_lone_submit_is_placed_at_once_and_one_behind_others_waits_its_turn() {
    let mut core = at::core();
    let acc = submit_in(&mut core, &Submitter::Owner, rid("e0000000000000000000000000000001"), at::spec_a(), None, Origin::Api, PolicyInput::start(), &BTreeMap::new()).unwrap();
    let r = run_of(&core, acc.run);
    assert_eq!((r.status, r.current_n), (RunStatus::Placing, Some(1)), "placed in the submit's call");
    assert_eq!((r.project.as_deref(), r.origin_worker), (Some("folder:/Users/you/git/api"), Some(at::worker())), "R1's M3 columns");
    // A run that waits (pinned to a worker this hub doesn't know) is queued ahead.
    let mut pinned = at::spec_a();
    pinned.placement = Placement::Pin { worker: WorkerId::parse(&"9".repeat(32)).unwrap(), requires: Default::default() };
    let waits = submit_in(&mut core, &Submitter::Owner, rid("e0000000000000000000000000000002"), pinned, None, Origin::Api, PolicyInput::start(), &BTreeMap::new()).unwrap();
    assert_eq!(run_of(&core, waits.run).queue.unwrap().code, ReasonCode::PinnedWorkerOffline);
    let next = submit_in(&mut core, &Submitter::Owner, rid("e0000000000000000000000000000003"), at::spec_a(), None, Origin::Api, PolicyInput::start(), &BTreeMap::new()).unwrap();
    assert_eq!((run_of(&core, next.run).status, run_of(&core, next.run).current_n), (RunStatus::Queued, None), "another run waits: the pass places it");
    let shared = Shared::new(core);
    let _ = pass(&shared);
    assert_eq!(run_of(&shared.lock(), next.run).status, RunStatus::Placing);
    assert_eq!(run_of(&shared.lock(), waits.run).status, RunStatus::Queued, "a pin to a worker that isn't there never blocks its flow");
}

/// §18.11 on the control plane: a Git run on a worker with its clone is
/// prepared from it (`LocalClone`), and its workspace key is §3.8's
/// `git:<repo>:isolated:<run>.<n>`.
#[test]
fn a_git_run_is_prepared_from_a_local_clone() {
    let mut core = at::core();
    let mbp = host(&mut core, 0xa3, "mbp", 4, &["acme/api"]);
    let run = queued(&mut core, git("acme/api", auto()), "f0000000000000000000000000000001");
    place(&mut core, run).unwrap();
    let a = cs::attempt(core.store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap();
    assert_eq!((a.worker_id, a.kind), (Some(mbp), AttemptKind::Remote));
    assert_eq!(a.workspace_key.as_deref(), Some(format!("git:acme/api:isolated:{}.1", run.hex()).as_str()));
    let note: String = core.store.conn().query_row("SELECT placement FROM exec_attempts WHERE run_id = ?1", [run.hex()], |r| r.get(0)).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&note).unwrap()["text"], "mbp · the only worker · checkout here");
    let mbp_as = Principal::Worker { worker: mbp, enrollment: 1 };
    admit::batch(&mut core, &mbp_as, &[at::event(a.attempt_ref(), 1, &EventBody::Reserved { offer: a.offer_id.unwrap(), workspace: None })]).unwrap();
    assert!(drive(&mut core).unwrap());
    let prepare = cs::outbox_of(core.store.conn(), a.attempt_ref()).unwrap().into_iter().find_map(|c| if let Command::Prepare(p) = c.body { Some(p) } else { None }).unwrap();
    assert!(matches!(prepare.source, Some(crate::execution::workspace::CodeSource::LocalClone { ref repo }) if repo == "acme/api"), "{prepare:?}");
    // A folder's Prepare names no source.
    let folder = queued(&mut core, at::spec_a(), "f0000000000000000000000000000002");
    place(&mut core, folder).unwrap();
    let a = cs::attempt(core.store.conn(), AttemptRef { run: folder, n: 1 }).unwrap().unwrap();
    assert_eq!(a.workspace_key.as_deref(), Some(format!("folder:{}:/Users/you/git/api", at::worker()).as_str()));
}

/// `m3/withdraw.json` (§18.8, §27.1): an `auto` run offered to a laptop
/// that goes quiet is withdrawn at the start of the first pass 150 s after
/// its last exchange, its pending Offer voided and a `ReleaseOffer` queued,
/// its requeue uncounted with its place kept and nothing on the record; the
/// same pass places it on the Studio. Its late `Reserved` is stored late.
/// A run pinned to the laptop keeps its offer, and says so; a canceled run
/// in Stopping with no Bind is withdrawn `canceled`.
/// The world of `m3/withdraw.json`: the Studio (draining at first, so it's
/// full) takes isolated Git runs of acme/web; mbp, the fixture's laptop,
/// with `acked` commands acknowledged before; the claude account.
fn withdraw_world(x: &Value, acked: u64) -> (Core, WorkerId, WorkerId) {
    let g = &x["given"];
    settings(|s| s.accounts = vec![claude(6)]);
    let mut core = at::core();
    let studio = at::worker();
    let mut caps = at::embedded_caps();
    caps.workspace.modes = [IsolationMode::Isolated].into();
    caps.workspace.repos = ["acme/web".to_string()].into();
    let c = core.store.conn();
    c.execute(
        "UPDATE exec_workers SET capabilities = ?2, state = 'draining', grant_json = json_set(grant_json, '$.projects', json('[\"acme/*\"]')) WHERE worker_id = ?1",
        params![studio.hex(), serde_json::to_string(&caps).unwrap()],
    )
    .unwrap();
    let tmp = host(&mut core, 0x10, "mbp", 4, &["acme/web"]);
    // The fixture's laptop: its ID.
    let mbp = WorkerId::parse(g["workers"][1]["worker"].as_str().unwrap()).unwrap();
    core.store.conn().execute("UPDATE exec_workers SET worker_id = ?2 WHERE worker_id = ?1", params![tmp.hex(), mbp.hex()]).unwrap();
    core.runs.since.remove(&tmp);
    core.runs.since.insert(mbp, 0);
    for n in 1..=acked {
        let cmd = wire::WireCommand {
            cmd_seq: n,
            command: crate::execution::ids::CommandId(crate::execution::ids::Id128::from_bytes([n as u8; 16])),
            lane: Lane::Control,
            attempt: None,
            expected_revision: None,
            body: Command::Undrain,
        };
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_outbox (principal, cmd_seq, command_id, lane, body, state, created_at) VALUES (?1, ?2, ?3, 'control', ?4, 'acked', ?5)",
                params![cs::worker_principal(mbp), n as i64, cmd.command.hex(), serde_json::to_string(&cmd).unwrap(), crate::time::now_ms()],
            )
            .unwrap();
    }
    (core, studio, mbp)
}

/// At 155 s: 150 s since mbp's last exchange, and the Studio has a slot again.
fn at_155_s(mut core: Core, studio: WorkerId, mbp: WorkerId) -> Shared {
    core.runs.since.insert(mbp, 150_000);
    core.store.conn().execute("UPDATE exec_workers SET state = 'active' WHERE worker_id = ?1", [studio.hex()]).unwrap();
    let shared = Shared::new(core);
    let _ = pass(&shared);
    shared
}

/// `m3/withdraw.json` (§18.8, §27.1): an `auto` run offered to a laptop
/// that goes quiet is withdrawn at the start of the first pass 150 s after
/// its last exchange, its pending Offer voided and a `ReleaseOffer` queued,
/// its requeue uncounted with its place kept and nothing on the record; the
/// same pass places it on the Studio. Its late `Reserved` is stored late.
#[test]
fn withdraw_json_replays_a3w() {
    let x = crate::scheduler::fixtures::load("withdraw.json");
    let g = &x["given"];
    let (mut core, studio, mbp) = withdraw_world(&x, 16);
    let mut spec: RunSpec = serde_json::from_value(g["run"]["spec"].clone()).unwrap();
    spec.target = Target::NewDocket;
    let run = queued(&mut core, spec, "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1");
    // Its place and requeues as the fixture's.
    core.store.conn().execute("UPDATE exec_runs SET requeues = 3, queue_seq = 812, queued_at = '2026-12-13T09:55:00.000Z' WHERE run_id = ?1", [run.hex()]).unwrap();
    // 0 s: offered to mbp (the Studio was full then).
    let step0 = &x["steps"][0];
    cs::NEXT_IDS.with(|q| q.borrow_mut().extend([crate::execution::ids::Id128::parse(step0["attempt"]["offer_id"].as_str().unwrap()).unwrap()]));
    place(&mut core, run).unwrap();
    let a1 = cs::attempt(core.store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap();
    assert_eq!((a1.worker_id, a1.phase, a1.offer_id.map(|o| o.hex())), (Some(mbp), AttemptPhase::Offered, step0["attempt"]["offer_id"].as_str().map(str::to_string)));
    let offer = cs::outbox_of(core.store.conn(), a1.attempt_ref()).unwrap().remove(0);
    assert_eq!(offer.cmd_seq, step0["outbox"][0]["cmd_seq"].as_u64().unwrap());
    let mut want = step0["outbox"][0]["body"].clone();
    want["body"]["attempt"]["run"] = json!(run.hex());
    want["body"]["workspace_key"] = json!(format!("git:acme/web:isolated:{}.1", run.hex()));
    let mut got = serde_json::to_value(&offer.body).unwrap();
    got["body"]["spec_digest"] = want["body"]["spec_digest"].clone();
    got["body"]["docket"] = want["body"]["docket"].clone();
    assert_eq!(got, want, "the Offer, as the fixture's");
    let allocs: Vec<(String, u32, String)> = cs::allocations_of(core.store.conn(), run).unwrap().into_iter().map(|a| (a.class, a.amount, a.state)).collect();
    assert_eq!(allocs, [("permit:claude".to_string(), 1, "provisional".into()), (format!("slot:{mbp}"), 1, "provisional".into())]);
    let docket = run_of(&core, run).docket;
    let entries_before = at::entries(&core, &docket).len();

    let shared = at_155_s(core, studio, mbp);
    let core = shared.lock();
    let w = &x["steps"][3];
    let a = cs::attempt(core.store.conn(), a1.attempt_ref()).unwrap().unwrap();
    assert_eq!((a.phase, a.outcome, a.end_reason), (AttemptPhase::Ended, Some(Outcome::NotStarted), Some(ReasonCode::Withdrawn)), "A3w");
    let allocs: Vec<(String, String)> = cs::allocations_of(core.store.conn(), run).unwrap().into_iter().filter(|x| x.attempt.n == 1).map(|a| (a.class, a.state)).collect();
    assert_eq!(allocs, [("permit:claude".to_string(), "released".to_string()), (format!("slot:{mbp}"), "released".into())]);
    let rows: Vec<(i64, String, String)> = core
        .store
        .conn()
        .prepare("SELECT cmd_seq, state, body FROM exec_outbox WHERE principal = ?1 AND run_id = ?2 AND n = 1 ORDER BY cmd_seq")
        .unwrap()
        .query_map(params![cs::worker_principal(mbp), run.hex()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    // V16: the pending Offer is rewritten in place as its ReleaseOffer, at 17, still pending.
    assert_eq!(rows.len(), 1, "no second row: {rows:?}");
    let release: wire::WireCommand = serde_json::from_str(&rows[0].2).unwrap();
    assert_eq!((rows[0].0, rows[0].1.as_str(), release.lane, release.command), (17, "pending", Lane::Run, offer.command), "its cmd_seq and command_id kept");
    let mut want = w["outbox"][0]["body"].clone();
    want["body"]["attempt"]["run"] = json!(run.hex());
    assert_eq!(serde_json::to_value(&release.body).unwrap(), want, "ReleaseOffer for when it's back");
    // Requeued uncounted, its place kept, nothing on the record; then the same pass placed it on the Studio.
    let r = run_of(&core, run);
    assert_eq!((r.requeues, r.queue_seq, r.queued_at.as_deref()), (3, Some(812), Some("2026-12-13T09:55:00.000Z")));
    assert_eq!((r.status, r.current_n, r.queue.as_ref().map(|q| q.code)), (RunStatus::Placing, Some(2), None));
    let a2 = cs::attempt(core.store.conn(), AttemptRef { run, n: 2 }).unwrap().unwrap();
    assert_eq!((a2.worker_id, a2.kind, a2.phase), (Some(studio), AttemptKind::Embedded, AttemptPhase::Offered));
    let ended: Vec<_> = at::entries(&core, &docket).into_iter().skip(entries_before).filter(|e| e.data["event"] == "ended").collect();
    assert!(ended.is_empty(), "A3w of an offer that never started puts nothing on the record: {ended:?}");
    drop(core);
    // mbp's unacked `Reserved` arrives: its attempt isn't the run's current one, so it's late.
    let mbp_as = Principal::Worker { worker: mbp, enrollment: 1 };
    let bytes = x["steps"][6]["event"]["bytes"].as_str().unwrap().replace("942234f00aa9918b2a35da71fa2c382b", &run.hex());
    let body: EventBody = serde_json::from_str(&bytes).unwrap();
    let b = admit::batch(&mut shared.lock(), &mbp_as, &[at::event(a1.attempt_ref(), 1, &body)]).unwrap();
    assert_eq!(b.taken[0].disposition, admit::Disposition::Late);
}

/// `m3/withdraw.json`'s other two: a run pinned to the quiet laptop keeps
/// its offer, and says it starts when mbp is back; a run canceled while its
/// offer was pending, Stopping with no Bind, is withdrawn `canceled`, its
/// run ended and its permit free, with `run ended` on the record.
#[test]
fn withdraw_json_keeps_a_pin_and_ends_a_stopping_run_canceled() {
    let x = crate::scheduler::fixtures::load("withdraw.json");
    let (mut core, studio, mbp) = withdraw_world(&x, 0);
    let pinned = queued(&mut core, git("acme/web", Placement::Pin { worker: mbp, requires: Default::default() }), "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a2");
    let stopping = queued(&mut core, git("acme/web", auto()), "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a3");
    place(&mut core, pinned).unwrap();
    place(&mut core, stopping).unwrap();
    cancel_locked(&mut core, &Submitter::Owner, stopping, Cancel::plain(Pane::Close, None)).unwrap();
    assert_eq!(cs::attempt(core.store.conn(), AttemptRef { run: stopping, n: 1 }).unwrap().unwrap().phase, AttemptPhase::Stopping);
    let shared = at_155_s(core, studio, mbp);
    let core = shared.lock();
    let p = cs::attempt(core.store.conn(), AttemptRef { run: pinned, n: 1 }).unwrap().unwrap();
    assert_eq!(p.phase, AttemptPhase::Offered);
    let f = facts(&core);
    let ex = crate::control::placement::explain_on(core.store.conn(), &f, &Settings::now(), &pinned.hex()).unwrap();
    assert_eq!((ex.stage, ex.text.as_str()), (crate::execution::placement::Stage::Preparation, x["pinned"]["explanation"]["text"].as_str().unwrap()));
    let s = cs::attempt(core.store.conn(), AttemptRef { run: stopping, n: 1 }).unwrap().unwrap();
    assert_eq!((s.phase, s.outcome, s.end_reason), (AttemptPhase::Ended, Some(Outcome::Canceled), Some(ReasonCode::CanceledByOwner)));
    assert_eq!((run_of(&core, stopping).status, run_of(&core, stopping).outcome), (RunStatus::Ended, Some(Outcome::Canceled)));
    let sd = run_of(&core, stopping).docket;
    assert!(at::entries(&core, &sd).iter().any(|e| e.data["event"] == "ended" && e.data["outcome"] == "canceled" && e.data["attempt"] == 1));
    assert_eq!(cs::charged(core.store.conn(), "permit:claude").unwrap(), 1, "the pinned one's only");
}

/// §18.7 (r2-call1): `retry --supersede` of an Unknown attempt holds it as
/// `mark_lost` does: `held`, its slot still charged, until stop proof
/// releases it. On a revoked worker, whose runtime is fenced, it releases
/// at once (M3r1-S7).
#[tokio::test]
async fn a_supersede_of_an_unknown_attempt_is_held_until_stop_proof() {
    use tower::ServiceExt;
    for revoked in [false, true] {
        let mut core = at::core();
        let (acc, me, _) = at::running(&mut core, if revoked { "9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9b" } else { "9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a" }, "block:u1");
        crate::control::api::tests::to_phase(&mut core, me, Event::Reconcile(crate::execution::transition::Evidence::Doubt), Actor::Observer, ReasonCode::CoverageFailed);
        assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Unknown);
        if revoked {
            core.store.conn().execute("UPDATE exec_workers SET state = 'revoked' WHERE worker_id = ?1", [at::worker().hex()]).unwrap();
        }
        let rev = run_of(&core, acc.run).revision;
        let shared = Shared::new(core);
        let body = json!({ "command_id": cs::new_id(), "action": "retry", "expected_revision": rev, "supersede": true }).to_string();
        let req = axum::http::Request::builder()
            .method("POST")
            .uri(format!("/api/v1/runs/{}/commands", acc.run.hex()))
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body))
            .unwrap();
        let res = crate::control::api::routes().with_state(shared.clone()).oneshot(req).await.unwrap();
        assert_eq!(res.status(), axum::http::StatusCode::OK, "revoked {revoked}");
        let core = shared.lock();
        let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
        assert_eq!((a.phase, a.outcome, a.held), (AttemptPhase::Ended, Some(Outcome::Superseded), !revoked), "revoked {revoked}");
        let slot = cs::allocations_of(core.store.conn(), acc.run).unwrap().into_iter().find(|x| x.attempt == me).unwrap();
        assert_eq!(slot.state, if revoked { "released" } else { "claimed" }, "Unknown is never a free slot");
        drop(core);
        if !revoked {
            // Stop proof from its worker: the slot and the lock go.
            let mut core = shared.lock();
            at::send(&mut core, me, &[EventBody::Stopped { never_started: false, process_gone: true, workspace: wire::WorkspaceDisposition::Released }]);
            let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
            let slot = cs::allocations_of(core.store.conn(), acc.run).unwrap().into_iter().find(|x| x.attempt == me).unwrap();
            assert_eq!((a.held, slot.state.as_str()), (false, "released"));
        }
    }
}

/// B1, decision V16: A3w rewrites the pending Offer in place, so the
/// laptop's command stream has no hole. Back from sleep, it journals what's
/// pending and acks its highest contiguous `cmd_seq`: the acks pass the
/// rewritten row and the command after it, and nothing stays pending. (At
/// `35b5e4a` the Offer was voided: the worker's ack stopped at 16, and the
/// release and every later command stayed pending for good.)
#[test]
fn a3w_keeps_the_command_stream_contiguous() {
    let x = crate::scheduler::fixtures::load("withdraw.json");
    let (mut core, studio, mbp) = withdraw_world(&x, 16);
    let run = queued(&mut core, git("acme/web", auto()), "ac000000000000000000000000000001");
    place(&mut core, run).unwrap();
    assert_eq!(cs::attempt(core.store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap().worker_id, Some(mbp));
    // mbp sleeps before its next exchange: the Offer (cmd_seq 17) never reaches it.
    let shared = at_155_s(core, studio, mbp);
    let core = shared.lock();
    let principal = cs::worker_principal(mbp);
    cs::outbox_push(core.store.conn(), &principal, Lane::Control, None, None, Command::Undrain, "x").unwrap();
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-m3b-hole-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let (mut j, _) = crate::worker::journal::Journal::open(&dir.0).unwrap();
    let control = cs::control_id(core.store.conn()).unwrap();
    j.tx(|t| {
        for n in 1..=16u64 {
            let cmd = wire::WireCommand {
                cmd_seq: n,
                command: crate::execution::ids::CommandId(crate::execution::ids::Id128::from_bytes([n as u8; 16])),
                lane: Lane::Control,
                attempt: None,
                expected_revision: None,
                body: Command::Undrain,
            };
            t.put_command(control, &cmd, "accepted")?;
        }
        Ok(())
    })
    .unwrap();
    let sent = cs::outbox_pending(core.store.conn(), &principal).unwrap();
    assert_eq!(sent.iter().map(|c| c.cmd_seq).collect::<Vec<_>>(), [17, 18], "contiguous: the release at 17, the Undrain at 18");
    assert!(matches!(sent[0].body, Command::ReleaseOffer(_)));
    j.tx(|t| {
        for c in &sent {
            t.put_command(control, c, "accepted")?;
        }
        Ok(())
    })
    .unwrap();
    let ack = j.commands_acked(control).unwrap();
    assert_eq!(ack, 18);
    cs::ack_commands(core.store.conn(), &principal, ack).unwrap();
    assert!(cs::outbox_pending(core.store.conn(), &principal).unwrap().is_empty(), "nothing stays pending");
}

fn writable(repo: &str, lineage: &str) -> RunSpec {
    let mut s = at::spec_a();
    s.workspace = WorkspaceSpec::Git { repo: repo.into(), base: None, head: GitOid::parse(&"3".repeat(40)).unwrap(), mode: IsolationMode::Writable, lineage: Some(lineage.into()) };
    s.placement = auto();
    s
}

/// A host whose capabilities take writable workspaces too (M4's; set by hand here).
fn writable_host(core: &mut Core, n: u8) -> WorkerId {
    let w = host(core, n, "mbp", 8, &["acme/api"]);
    core.store
        .conn()
        .execute("UPDATE exec_workers SET capabilities = json_set(capabilities, '$.workspace.modes', json('[\"isolated\",\"writable\"]')) WHERE worker_id = ?1", [w.hex()])
        .unwrap();
    w
}

/// S1 (the reviewer's probe): two writable runs on one lineage and an
/// unrelated isolated run, in one pass. The demand carries each writer's
/// key, so the plan places one writer and the other waits
/// `workspace_locked`; the unrelated run places. (At `35b5e4a` the plan
/// placed both writers, the second's insert broke `exec_attempts_writer`,
/// and the whole commit rolled back every pass, the unrelated run with it.)
#[test]
fn one_lineage_planned_twice_never_stalls_the_pass() {
    let mut core = at::core();
    writable_host(&mut core, 0xa3);
    let a = queued(&mut core, writable("acme/api", "main"), "aa000000000000000000000000000001");
    let b = queued(&mut core, writable("acme/api", "main"), "aa000000000000000000000000000002");
    let c = queued(&mut core, git("acme/api", auto()), "aa000000000000000000000000000003");
    let (_, plan, _) = planned(&core, &[a, b, c]);
    assert_eq!(plan.offers.iter().map(|o| o.run).collect::<Vec<_>>(), [a, c], "one writer per lineage in a plan");
    assert_eq!(plan.waits.iter().map(|w| (w.run, w.code)).collect::<Vec<_>>(), [(b, ReasonCode::WorkspaceLocked)]);
    let shared = Shared::new(core);
    let _ = pass(&shared);
    let core = shared.lock();
    assert_eq!((run_of(&core, a).status, run_of(&core, b).status, run_of(&core, c).status), (RunStatus::Placing, RunStatus::Queued, RunStatus::Placing));
    // Two plans made apart race one lineage: the second's recheck (§18.1
    // item 6) skips it, and a constraint the store refuses is a skip too,
    // never the pass's error: the other offers in its plan commit.
    drop(core);
    let mut core = at::core();
    writable_host(&mut core, 0xa4);
    let a = queued(&mut core, writable("acme/api", "main"), "ab000000000000000000000000000001");
    let b = queued(&mut core, writable("acme/api", "main"), "ab000000000000000000000000000002");
    let c = queued(&mut core, git("acme/api", auto()), "ab000000000000000000000000000003");
    let (sa, pa, fa) = planned(&core, &[a]);
    let (sb, pb, fb) = planned(&core, &[b, c]);
    commit_plan(&mut core, &pa, &sa, &fa).unwrap();
    let done = commit_plan(&mut core, &pb, &sb, &fb).expect("one offer's fault isn't the pass's");
    assert_eq!(done.skipped, 1);
    assert_eq!((run_of(&core, b).status, run_of(&core, c).status), (RunStatus::Queued, RunStatus::Placing));
}

/// S1 (the reviewer's probe): a writer live on lineage `main` and another
/// queued on it: the queued one waits `workspace_locked` in the plan and
/// takes no slot, and an unrelated run places. (At `35b5e4a` every pass's
/// commit failed, and the unrelated run never placed.)
#[test]
fn a_live_writer_never_blocks_the_fleet() {
    let mut core = at::core();
    writable_host(&mut core, 0xa5);
    let a = queued(&mut core, writable("acme/api", "main"), "ac100000000000000000000000000001");
    place(&mut core, a).unwrap();
    assert_eq!(run_of(&core, a).status, RunStatus::Placing);
    let b = queued(&mut core, writable("acme/api", "main"), "ac100000000000000000000000000002");
    let c = queued(&mut core, git("acme/api", auto()), "ac100000000000000000000000000003");
    let shared = Shared::new(core);
    let _ = pass(&shared);
    let core = shared.lock();
    assert_eq!(run_of(&core, c).status, RunStatus::Placing, "the unrelated run places");
    let q = run_of(&core, b).queue.unwrap();
    assert_eq!((run_of(&core, b).status, q.code, q.text.as_str()), (RunStatus::Queued, ReasonCode::WorkspaceLocked, "Waiting · its workspace is still held by an earlier attempt"));
}

/// S3 (the reviewer's probe): S10 applies in the pass. A queued basic run
/// whose host's Rex was enrolled as a worker after the run was accepted
/// waits `identity_conflict` (one driver per Rex); and one enrolled between
/// plan and commit is skipped by the recheck. (At `35b5e4a` the pass never
/// filled `snap.hosts`, so the run was placed on a Rex a worker drives.)
#[test]
fn a_basic_run_waits_when_its_rex_was_enrolled_since_accept() {
    let enroll_mini = |core: &Core| {
        let at = crate::time::now_ms();
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_workers (worker_id, kind, label, enrollment, state, grant_json, created_at, updated_at) VALUES ('a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3', 'host', 'mini', 1, 'active', '{}', ?1, ?1)",
                [&at],
            )
            .unwrap();
        core.store
            .conn()
            .execute("INSERT INTO exec_runtimes (runtime, instance, worker_id, seen_at) VALUES ('rex', 'host-mini', 'a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3', ?1)", [&at])
            .unwrap();
    };
    let setup = || {
        let mut core = at::core();
        // Something queued first, so the basic run isn't placed by the fast path.
        submit_in(&mut core, &Submitter::Owner, RequestId(cs::new_id()), git("acme/none", auto()), None, Origin::Api, PolicyInput::start(), &BTreeMap::new()).unwrap();
        let mut spec = at::spec_a();
        spec.placement = Placement::Basic { host: "rex:mini".into() };
        let hosts = BTreeMap::from([("rex:mini".to_string(), "host-mini".to_string())]);
        let basic = submit_in(&mut core, &Submitter::Owner, RequestId(cs::new_id()), spec, None, Origin::Start, PolicyInput::start(), &hosts).unwrap();
        assert_eq!(run_of(&core, basic.run).status, RunStatus::Queued);
        (core, basic.run)
    };
    let (core, basic) = setup();
    enroll_mini(&core);
    let shared = Shared::new(core);
    let _ = pass(&shared);
    let core = shared.lock();
    let q = run_of(&core, basic).queue.unwrap();
    assert_eq!((run_of(&core, basic).status, q.code, q.text.as_str()), (RunStatus::Queued, ReasonCode::IdentityConflict, "Waiting · this host's Rex is an enrolled worker's"));
    assert!(cs::attempts(core.store.conn(), basic).unwrap().is_empty());
    drop(core);
    // Enrolled between plan and commit: the recheck skips it.
    let (mut core, basic) = setup();
    let (snap, plan, f) = planned(&core, &[basic]);
    assert!(matches!(plan.offers[..], [ref o] if matches!(o.to, Destination::Basic { .. })));
    enroll_mini(&core);
    let done = commit_plan(&mut core, &plan, &snap, &f).unwrap();
    assert_eq!(done.skipped, 1);
    assert!(cs::attempts(core.store.conn(), basic).unwrap().is_empty());
}

/// S5, decision V17: wait codes don't churn. Five normal runs on one host
/// of 2 slots (the reserve keeps one): over passes where a slot frees and
/// is taken again, the waiting runs' live code moves between `fair_share`
/// (eligible when the pass began, lost to an earlier placement) and
/// `interactive_reserve`, both the capacity class, so each run's stored
/// wait is written once, and its revision moves once. (At `35b5e4a` a
/// wait was written each time its code changed: every such pass.)
#[test]
fn capacity_waits_are_written_once_while_their_code_moves() {
    let mut core = at::core();
    let mbp = host(&mut core, 0xa3, "mbp", 2, &["acme/api"]);
    let normal = || {
        let mut s = git("acme/api", auto());
        s.priority = crate::execution::spec::Priority::Normal;
        s
    };
    let runs: Vec<RunId> = (1..=5u8).map(|n| queued(&mut core, normal(), &format!("{n:02x}").repeat(16))).collect();
    let shared = Shared::new(core);
    let mbp_as = Principal::Worker { worker: mbp, enrollment: 1 };
    let mut codes: BTreeMap<RunId, Vec<ReasonCode>> = BTreeMap::new();
    let mut revisions: BTreeMap<RunId, Vec<u64>> = BTreeMap::new();
    for round in 0..6u64 {
        // What this pass plans, from the state it starts with.
        {
            let core = shared.lock();
            let f = facts(&core);
            let (snap, demand) = snapshot_on(core.store.conn(), &f, &Settings::now()).unwrap();
            for w in &crate::scheduler::plan(&snap, &demand, &f.fair).waits {
                codes.entry(w.run).or_default().push(w.code);
            }
        }
        let _ = pass(&shared);
        let mut core = shared.lock();
        for r in &runs {
            let row = run_of(&core, *r);
            if row.status == RunStatus::Queued {
                revisions.entry(*r).or_default().push(row.revision);
            }
        }
        // Every other round, the offered attempt's offer expires at mbp: its
        // slot frees (A3), and its run queues again.
        if round % 2 == 1 {
            continue;
        }
        let offered: Vec<cs::AttemptRow> = runs
            .iter()
            .filter_map(|r| run_of(&core, *r).current_n.and_then(|n| cs::attempt(core.store.conn(), AttemptRef { run: *r, n }).unwrap()))
            .filter(|a| a.phase == AttemptPhase::Offered)
            .collect();
        for a in offered {
            let ev = EventBody::Declined { offer: a.offer_id.unwrap(), reason: ReasonCode::OfferExpired, permanent: false };
            admit::batch(&mut core, &mbp_as, &[at::event(a.attempt_ref(), 1, &ev)]).unwrap();
        }
    }
    let moved = codes.values().any(|c| c.contains(&ReasonCode::FairShare)) && codes.values().any(|c| c.contains(&ReasonCode::InteractiveReserve));
    assert!(moved, "the live codes moved within the capacity class: {codes:?}");
    for (r, revs) in &revisions {
        let writes = revs.windows(2).filter(|w| w[0] != w[1]).count();
        assert!(writes <= 1, "{}: its wait was rewritten as its code moved: revisions {revs:?}, codes {:?}", r.short(), codes.get(r));
    }
}

/// S7: one clock (§18.14). A run's `queued_at` is the hub's clock's at
/// accept, so aging follows a `FakeClock`; a decline admitted from a worker
/// ends its attempt at the clock's time, so row 0's ten minutes follow it
/// too. (At `35b5e4a` both were the system clock's: an advanced FakeClock
/// moved neither.)
#[test]
fn aging_and_row_0_follow_the_hubs_clock() {
    let mut core = at::core();
    let clock = Arc::new(crate::clock::FakeClock::at("2030-01-01T00:00:00.000Z"));
    core.clock = clock.clone();
    let mbp = host(&mut core, 0xa3, "mbp", 4, &["acme/api"]);
    let mini = host(&mut core, 0xb4, "mini", 4, &["acme/api"]);
    let mut spec = git("acme/api", auto());
    spec.priority = crate::execution::spec::Priority::Normal;
    let run = queued(&mut core, spec, "d7d7d7d7d7d7d7d7d7d7d7d7d7d7d7d7");
    assert_eq!(run_of(&core, run).queued_at.as_deref(), Some("2030-01-01T00:00:00.000Z"));
    clock.advance(11 * 60_000);
    let f = facts(&core);
    let (_, demand) = snapshot_on(core.store.conn(), &f, &Settings::now()).unwrap();
    assert_eq!(demand.iter().find(|d| d.run == run).unwrap().waited_ms, 11 * 60_000, "aging on the hub's clock");
    // mbp declines it: its attempt ends at the clock's time, and row 0 keeps mbp out for 10 min of it.
    core.store.conn().execute("UPDATE exec_workers SET state = 'draining' WHERE worker_id = ?1", [mini.hex()]).unwrap();
    place(&mut core, run).unwrap();
    let a = cs::attempt(core.store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap();
    assert_eq!(a.worker_id, Some(mbp));
    core.store.conn().execute("UPDATE exec_workers SET state = 'active' WHERE worker_id = ?1", [mini.hex()]).unwrap();
    let decline = EventBody::Declined { offer: a.offer_id.unwrap(), reason: ReasonCode::DiskLow, permanent: false };
    admit::batch(&mut core, &Principal::Worker { worker: mbp, enrollment: 1 }, &[at::event(a.attempt_ref(), 1, &decline)]).unwrap();
    let ended = cs::attempt(core.store.conn(), a.attempt_ref()).unwrap().unwrap();
    assert_eq!(ended.ended_at.as_deref(), Some("2030-01-01T00:11:00.000Z"));
    clock.advance(9 * 60_000);
    let declined = |core: &Core| {
        let f = facts(core);
        let (_, demand) = snapshot_on(core.store.conn(), &f, &Settings::now()).unwrap();
        demand.into_iter().find(|d| d.run == run).unwrap().declined
    };
    assert_eq!(declined(&core).iter().map(|d| (d.worker, d.ago_ms)).collect::<Vec<_>>(), [(mbp, 9 * 60_000)]);
    clock.advance(60_000);
    assert_eq!(declined(&core)[0].ago_ms, 10 * 60_000, "row 0 lets mbp go at 10 min of the hub's clock");
}

/// S6: `placement.json`'s `given.facts`, decoded, through `snapshot_on` on a
/// store holding its workers, their live attempts and allocations, gives
/// `given.snapshot`: reachability from each link's time since its last
/// exchange (mini, 95 s: unreachable) and the embedded link; unmanaged
/// agents from each report; a reported disk of 0 as unknown (mbp); slots,
/// charges, permits and live attempts per project from the rows. The held
/// docket's run is left out of the demand. Planned from it, the fixture's
/// demand gives the fixture's plan. One gap: `given.facts.links` has no
/// entry for the Studio, whose `unmanaged` is 1 in the snapshot; its
/// register's report (`LinkSource`, the embedded worker's) is added here.
#[test]
fn placement_json_facts_derive_its_snapshot() {
    use crate::scheduler::fixtures;
    let f = fixtures::load("placement.json");
    let g = &f["given"];
    let want = fixtures::snapshot(&g["snapshot"]);
    let mut core = at::core();
    let c = core.store.conn();
    let at_ = g["facts"]["now"].as_str().unwrap().to_string();
    for w in g["snapshot"]["workers"].as_array().unwrap() {
        let (id, kind) = (w["worker"].as_str().unwrap(), w["kind"].as_str().unwrap());
        let caps = w["caps"].to_string();
        let grant = w["grant"].to_string();
        if kind == "embedded" {
            c.execute(
                "UPDATE exec_workers SET label = ?2, capabilities = ?3, grant_json = ?4, created_at = '2026-12-01T00:00:00.000Z' WHERE worker_id = ?1",
                params![id, w["label"].as_str().unwrap(), caps, grant],
            )
            .unwrap();
        } else {
            let key = crate::record::Key::from_seed("worker", &[id.as_bytes()[0]; 32]).unwrap().keyid();
            c.execute(
                "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, capabilities, created_at, updated_at) VALUES (?1, 'host', ?2, ?3, 1, 'active', ?4, ?5, ?6, ?6)",
                params![id, w["label"].as_str().unwrap(), key, grant, caps, at_],
            )
            .unwrap();
        }
        c.execute("UPDATE exec_workers SET revision = ?2 WHERE worker_id = ?1", params![id, w["revision"].as_i64().unwrap()]).unwrap();
    }
    // Seven live attempts: six on the Studio, one on mbp; four of acme/api, three of acme/web; four claude permits, two codex.
    let studio = WorkerId::parse(g["snapshot"]["embedded"].as_str().unwrap()).unwrap();
    let mbp = WorkerId::parse("a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3").unwrap();
    let live = [
        (studio, "repo:acme/api", Some("claude")),
        (studio, "repo:acme/api", Some("claude")),
        (studio, "repo:acme/api", Some("codex")),
        (studio, "repo:acme/api", Some("codex")),
        (studio, "repo:acme/web", Some("claude")),
        (studio, "repo:acme/web", None),
        (mbp, "repo:acme/web", Some("claude")),
    ];
    for (k, (w, project, permit)) in live.iter().enumerate() {
        let sub = at::submission(at::spec_a(), &format!("{:032x}", 0xe000 + k));
        let acc = accept::submit_with(&mut core, &sub, &accept::Placing { project: Some(project.to_string()), origin_worker: None }).unwrap();
        let c = core.store.conn();
        let me = AttemptRef { run: acc.run, n: 1 };
        let kind = if *w == studio { AttemptKind::Embedded } else { AttemptKind::Remote };
        let key = format!("folder:{w}:/Users/you/git/{k}");
        cs::insert_attempt(
            c,
            &cs::NewAttempt {
                run_id: acc.run,
                n: 1,
                worker_id: *w,
                kind,
                phase: AttemptPhase::Running,
                offer_id: Some(crate::execution::ids::OfferId(cs::new_id())),
                workspace_key: Some(&key),
                placement: None,
                at: &at_,
            },
        )
        .unwrap();
        c.execute("UPDATE exec_runs SET status = 'running', current_n = 1 WHERE run_id = ?1", [acc.run.hex()]).unwrap();
        cs::allocate(c, me, &cs::slot_class(*w), 1, "claimed", &at_).unwrap();
        if let Some(p) = permit {
            cs::allocate(c, me, &cs::permit_class(p), 1, "claimed", &at_).unwrap();
        }
    }
    // A run on the held docket, queued: never in the demand.
    let held = queued(&mut core, git("acme/api", auto()), "e100000000000000000000000000000f");
    let held_docket = run_of(&core, held).docket;
    // The facts, decoded.
    let gf = &g["facts"];
    let mut links: BTreeMap<WorkerId, LinkFacts> = gf["links"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(id, l)| {
            let lf = LinkFacts {
                since_last_exchange_ms: l["since_last_exchange_ms"].as_u64().unwrap(),
                minor: l["minor"].as_u64().unwrap() as u16,
                features: serde_json::from_value(l["features"].clone()).unwrap(),
                capacity: serde_json::from_value(l["capacity"].clone()).unwrap(),
                offer_silent: false,
            };
            (WorkerId::parse(id).unwrap(), lf)
        })
        .collect();
    links.insert(studio, LinkFacts { capacity: Some(CapacityNow { slots_free: 1, slots_total: 8, unmanaged_agents: 1, disk_free_mb: 0, draining: false }), ..Default::default() });
    let mut held_map: BTreeMap<String, ReasonCode> = serde_json::from_value(gf["held"].clone()).unwrap();
    held_map.insert(held_docket, ReasonCode::PenAway);
    let facts = Facts {
        clock: Arc::new(crate::clock::SystemClock),
        now_mono_ms: 0,
        now: gf["now"].as_str().unwrap().into(),
        embedded_linked: gf["embedded_linked"].as_bool().unwrap(),
        links,
        provider_links: BTreeMap::new(),
        held: held_map,
        fair: Default::default(),
        pass: 0,
    };
    let mut exec = execution_settings_from(&json!({}));
    exec.accounts = serde_json::from_value(
        serde_json::to_value(
            g["snapshot"]["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| json!({ "name": a["name"], "apps": a["apps"], "workers": a["workers"], "max": a["max"] }))
                .collect::<Vec<_>>(),
        )
        .unwrap(),
    )
    .unwrap();
    let settings = Settings { exec, stale_after_ms: 30_000 };
    let (snap, demand) = snapshot_on(core.store.conn(), &facts, &settings).unwrap();
    assert!(demand.iter().all(|d| d.run != held), "the held docket's run isn't planned");
    assert_eq!(snap.embedded, want.embedded);
    assert_eq!(snap.workers.len(), want.workers.len());
    for (got, w) in snap.workers.iter().zip(&want.workers) {
        let who = |c: &Candidate| (c.worker, c.label.clone(), c.kind, c.state, c.enrollment, c.revision, c.reachable);
        let load = |c: &Candidate| (c.slots, c.charged, c.unmanaged, c.preparing, c.disk_free_mb, c.repos.clone(), c.minor, c.features.clone());
        assert_eq!(who(got), who(w), "{}", w.label);
        assert_eq!(load(got), load(w), "{}", w.label);
        assert_eq!(serde_json::to_value(&got.grant).unwrap(), serde_json::to_value(&w.grant).unwrap(), "{}", w.label);
    }
    let accounts = |s: &Snapshot| s.accounts.iter().map(|a| (a.name.clone(), a.apps.clone(), a.workers.clone(), a.max, a.charged)).collect::<Vec<_>>();
    assert_eq!(accounts(&snap), accounts(&want));
    assert_eq!((snap.active.clone(), snap.locked.clone(), snap.host_pools.len()), (want.active.clone(), want.locked.clone(), 0));
    let t = |s: &Snapshot| format!("{:?}", s.tuning);
    assert_eq!(t(&snap), t(&want));
    // The fixture's demand, planned from the derived snapshot: the fixture's plan.
    let fixture_demand = fixtures::demand(&g["demand"]);
    let mut derived = snap.clone();
    derived.host_pools = want.host_pools.clone();
    let p = crate::scheduler::plan(&derived, &fixture_demand, &Default::default());
    let offers: Vec<(String, u32)> = p.offers.iter().map(|o| (o.run.hex(), o.rank.free_permille as u32)).collect();
    let want_offers: Vec<(String, u32)> =
        f["plan"]["offers"].as_array().unwrap().iter().map(|o| (o["run"].as_str().unwrap().to_string(), o["rank"]["free_permille"].as_u64().unwrap() as u32)).collect();
    assert_eq!(offers, want_offers);
    let waits: Vec<(String, String)> = p.waits.iter().map(|w| (w.run.hex(), w.text.clone())).collect();
    let want_waits: Vec<(String, String)> =
        f["plan"]["waits"].as_array().unwrap().iter().map(|w| (w["run"].as_str().unwrap().to_string(), w["text"].as_str().unwrap().to_string())).collect();
    assert_eq!(waits, want_waits);
}

/// Calls `routes` with a body, as an owner's client does.
async fn call(shared: &Shared, method: &str, uri: &str, body: &str) -> (axum::http::StatusCode, Value) {
    use tower::ServiceExt;
    let req = axum::http::Request::builder().method(method).uri(uri).header("content-type", "application/json").body(axum::body::Body::from(body.to_string())).unwrap();
    let res = crate::control::placement::routes().with_state(shared.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// S6: placement's routes. `run_placement` is 404 for a run it doesn't know.
/// `preview_route` is 400 for a body that isn't one, 422 for a spec
/// normalization or `check` refuses, and 200 with the explanation of a run
/// not made: built as the pass's demand would be (its writer key, so a
/// held lineage waits; its held docket, held). `targets_route` starts the
/// picker at the docket's last run's placement, else this Mac for a
/// docket with a folder, else auto.
#[tokio::test]
async fn placement_routes_answer_as_section_28_4_says() {
    let mut core = at::core();
    let mbp = host(&mut core, 0xa3, "mbp", 4, &["acme/api"]);
    let shared = Shared::new(core);
    // 404.
    let (st, v) = call(&shared, "GET", &format!("/api/v1/runs/{}/placement", cs::new_id().hex()), "").await;
    assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (404, Some("not_found")), "{v}");
    // 400 and 422.
    let (st, v) = call(&shared, "POST", "/api/v1/placement/preview", "not json").await;
    assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (400, Some("malformed")));
    let (st, _) = call(&shared, "POST", "/api/v1/placement/preview", "{}").await;
    assert_eq!(st.as_u16(), 400);
    let spec = |placement: Value, workspace: Value| {
        json!({ "spec": { "v": 1, "target": { "kind": "new_docket" }, "role": { "kind": "agent" }, "agent": { "app": "claude" }, "workspace": workspace, "placement": placement } })
            .to_string()
    };
    let folder = json!({ "kind": "folder", "path": "/abs" });
    let repo = json!({ "kind": "git", "repo": "acme/api", "head": "2".repeat(40), "mode": "isolated" });
    let (st, v) = call(&shared, "POST", "/api/v1/placement/preview", &spec(json!({ "mode": "pool", "pool": "mac" }), folder)).await;
    assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (422, Some("invalid_spec")));
    let (st, v) = call(&shared, "POST", "/api/v1/placement/preview", &spec(json!({ "mode": "pool", "pool": "gpu" }), repo.clone())).await;
    assert_eq!((st.as_u16(), v["error"]["message"].as_str()), (422, Some("There's no pool `gpu`.")));
    // 200: where it would start, written nothing.
    let (st, v) = call(&shared, "POST", "/api/v1/placement/preview", &spec(json!({ "mode": "auto" }), repo)).await;
    assert_eq!(st.as_u16(), 200, "{v}");
    assert_eq!((v.get("run"), v["stage"].as_str()), (None, Some("queue")));
    assert!(v["text"].as_str().unwrap().starts_with("Would start on mbp"), "{v}");
    assert_eq!(count(&shared.lock(), "SELECT COUNT(*) FROM exec_runs"), 0, "nothing written");
    // The demand it builds: a writable lineage held by a live writer waits.
    {
        let mut core = shared.lock();
        core.store
            .conn()
            .execute("UPDATE exec_workers SET capabilities = json_set(capabilities, '$.workspace.modes', json('[\"isolated\",\"writable\"]')) WHERE worker_id = ?1", [mbp.hex()])
            .unwrap();
        let a = queued(&mut core, writable("acme/api", "main"), "f1000000000000000000000000000001");
        place(&mut core, a).unwrap();
    }
    let w = json!({ "spec": { "v": 1, "target": { "kind": "new_docket" }, "role": { "kind": "agent" }, "agent": { "app": "claude" }, "workspace": { "kind": "git", "repo": "acme/api", "head": "2".repeat(40), "mode": "writable", "lineage": "main" } } });
    let (_, v) = call(&shared, "POST", "/api/v1/placement/preview", &w.to_string()).await;
    assert_eq!(v["code"], "workspace_locked", "{v}");
    // Targets: no docket, auto; a docket whose last run was pinned, that worker.
    let (st, v) = call(&shared, "GET", "/api/v1/placement/targets", "").await;
    assert_eq!((st.as_u16(), v["default"]["kind"].as_str()), (200, Some("auto")));
    let docket = {
        let mut core = shared.lock();
        let mut pin = at::spec_a();
        pin.placement = Placement::Pin { worker: mbp, requires: Default::default() };
        let r = queued(&mut core, pin, "f1000000000000000000000000000002");
        run_of(&core, r).docket
    };
    let (_, v) = call(&shared, "GET", &format!("/api/v1/placement/targets?docket={docket}"), "").await;
    assert_eq!(v["default"], json!({ "kind": "worker", "worker": mbp }), "{v}");
    // A docket with no run whose agent works in a folder: this Mac.
    let folder_docket = {
        let mut core = shared.lock();
        let d = core.open(&Who::Owner, "A folder's", json!({ "protocol": "agent" })).unwrap();
        let claim = json!({ "source": "wheelhouse", "agent": { "app": "claude-code", "host": "local", "block": "block:t1", "rex_session": "wheelhouse", "pane": d, "cwd": "/Users/you/git/api" } });
        core.append(&d, "claim", &Who::Hub, None, claim).unwrap();
        d
    };
    let (_, v) = call(&shared, "GET", &format!("/api/v1/placement/targets?docket={}", folder_docket.to_lowercase()), "").await;
    assert_eq!(v["default"], json!({ "kind": "worker", "worker": at::worker() }), "{v}");
}

/// S6: `explain_on` at each stage: queued (the plan's live code), Preparation
/// (A3w's words for a quiet worker and a draining one; a pin's), Startup,
/// Placed (the placement note), and Ended.
#[test]
fn a_runs_explanation_says_where_it_is() {
    let mut core = at::core();
    core.clock = Arc::new(crate::clock::FakeClock::at("2030-01-01T00:00:00.000Z"));
    let mbp = host(&mut core, 0xa3, "mbp", 4, &["acme/api"]);
    let explain = |core: &Core, run: RunId| {
        let f = facts(core);
        crate::control::placement::explain_on(core.store.conn(), &f, &Settings::now(), &run.hex()).unwrap()
    };
    // Queued: the live code.
    let mut gone = at::spec_a();
    gone.placement = Placement::Pin { worker: WorkerId::parse(&"9".repeat(32)).unwrap(), requires: Default::default() };
    let q = queued(&mut core, gone, "e2000000000000000000000000000001");
    let x = explain(&core, q);
    assert_eq!((x.stage, x.code, x.status), (crate::execution::placement::Stage::Eligibility, Some(ReasonCode::PinnedWorkerOffline), Some(RunStatus::Queued)));
    // Offered to a quiet mbp: A3w takes it back at its time; draining: now.
    let r = queued(&mut core, git("acme/api", auto()), "e2000000000000000000000000000002");
    place(&mut core, r).unwrap();
    core.runs.since.insert(mbp, 60_000);
    let x = explain(&core, r);
    assert_eq!(
        (x.stage, x.text.as_str()),
        (crate::execution::placement::Stage::Preparation, "Offered to mbp, which isn't reporting: A3w takes it back at 2030-01-01T00:01:30.000Z")
    );
    core.runs.since.insert(mbp, 1_000);
    assert_eq!(explain(&core, r).text, "Offered to mbp");
    core.store.conn().execute("UPDATE exec_workers SET state = 'draining' WHERE worker_id = ?1", [mbp.hex()]).unwrap();
    assert!(explain(&core, r).text.starts_with("Offered to mbp, which is draining: A3w takes it back at "), "{}", explain(&core, r).text);
    core.store.conn().execute("UPDATE exec_workers SET state = 'active' WHERE worker_id = ?1", [mbp.hex()]).unwrap();
    // Startup and Placed, through the embedded worker's events; then Ended.
    let (acc, me, bind, _) = at::registered(&mut core, "e2000000000000000000000000000003", "block:e3");
    assert_eq!(explain(&core, acc.run).text, format!("Starting on {}", cs::worker(core.store.conn(), at::worker()).unwrap().unwrap().label));
    assert_eq!(explain(&core, acc.run).stage, crate::execution::placement::Stage::Startup);
    let _ = (me, bind);
    let (acc, _, _) = at::running(&mut core, "e2000000000000000000000000000004", "block:e4");
    let c = core.store.conn();
    c.execute("UPDATE exec_attempts SET placement = '{\"codes\":[\"pinned\"],\"text\":\"This Mac · pinned\"}' WHERE run_id = ?1", [acc.run.hex()]).unwrap();
    let x = explain(&core, acc.run);
    assert_eq!((x.stage, x.text.as_str()), (crate::execution::placement::Stage::Placed, "This Mac · pinned"));
    cancel_locked(&mut core, &Submitter::Owner, q, Cancel::plain(Pane::Close, None)).unwrap();
    let x = explain(&core, q);
    assert_eq!((x.stage, x.text.as_str()), (crate::execution::placement::Stage::Ended, "Ended: canceled"));
}

/// S6: a v1 request accepted before M3 (a folder with `auto`, which M1 kept
/// `auto`) replays through `submit` after the upgrade: normalized under the
/// rules it was accepted with, its stored digest matches, and it gets its
/// first answer. One accepted after `exec.m3_at` is normalized as M3 does.
#[test]
fn a_request_accepted_before_m3_replays_through_submit() {
    let req = || -> RunRequest {
        serde_json::from_value(json!({
            "v": 1, "request_id": "0123456789abcdef0123456789abcdef",
            "spec": { "v": 1, "target": { "kind": "new_docket" }, "role": { "kind": "agent" }, "agent": { "app": "claude" },
                      "workspace": { "kind": "folder", "path": "/tmp" }, "placement": { "mode": "auto" } }
        }))
        .unwrap()
    };
    let accepted = |backdate: bool| {
        let shared = Shared::new(at::core());
        let r = req();
        // As M1 accepted it, with the endpoint `submit` uses: the folder with `auto` stays `auto`.
        let here = Ctx::here(shared.lock().runs.embedded());
        let spec = normalize::spec_under(r.spec.clone(), &here, normalize::Rules::M1).unwrap();
        assert!(matches!(spec.placement, Placement::Auto { .. }), "M1 kept a folder's auto");
        let first = submit_spec(&shared, &Submitter::Owner, r.request_id, spec, None, Origin::Api, PolicyInput::start(), &BTreeMap::new()).unwrap();
        if backdate {
            shared.lock().store.conn().execute("UPDATE exec_requests SET created_at = '2020-01-01T00:00:00.000Z'", []).unwrap();
        }
        (shared, first)
    };
    let (shared, first) = accepted(true);
    let again = submit(&shared, &Submitter::Owner, req(), Origin::Api, PolicyInput::start()).unwrap();
    assert_eq!((again.replayed, again.run, again.body), (true, first.run, first.body));
    let (shared, _) = accepted(false);
    let e = submit(&shared, &Submitter::Owner, req(), Origin::Api, PolicyInput::start()).unwrap_err();
    assert!(matches!(e.code, ErrorCode::RequestConflict | ErrorCode::InvalidSpec), "after m3_at, M3's rules: {e:?}");
}

/// P02's shape (simulated, §29.3; with M3-Q): 50 workers of 4 slots and
/// 100 queued runs across 10 projects and two roles. One pass (snapshot on
/// the store, plan, commit) offers 64, the budget, keeping each worker's
/// interactive reserve; its time is printed.
#[test]
fn a_pass_at_p02s_size() {
    let mut core = at::core();
    let repos: Vec<String> = (0..10).map(|p| format!("acme/p{p}")).collect();
    let refs: Vec<&str> = repos.iter().map(String::as_str).collect();
    for n in 0..50u8 {
        host(&mut core, 0x10 + n, &format!("w{n}"), 4, &refs);
    }
    for k in 0..100u32 {
        let mut s = git(&repos[(k % 10) as usize], auto());
        s.priority = crate::execution::spec::Priority::Normal;
        if k % 2 == 0 {
            s.role = crate::execution::spec::RoleSpec { kind: crate::execution::spec::RoleKind::Reviewer, instance: Some(format!("review:{k}")), label: None, round: None };
        }
        queued(&mut core, s, &format!("{:032x}", 0xf0000 + k));
    }
    let shared = Shared::new(core);
    let t = std::time::Instant::now();
    let _ = pass(&shared);
    let took = t.elapsed();
    let core = shared.lock();
    let offered = count(&core, "SELECT COUNT(*) FROM exec_attempts WHERE phase = 'offered'");
    eprintln!("P02 (simulated): one pass over 100 queued runs on 50 workers of 4 slots: {offered} offers in {took:?}");
    assert_eq!(offered, 64, "the budget");
    let most = count(&core, "SELECT COALESCE(MAX(n), 0) FROM (SELECT COUNT(*) AS n FROM exec_attempts WHERE phase = 'offered' GROUP BY worker_id)");
    assert!(most <= 3, "each worker keeps its reserved slot: {most}");
}

/// Nit: a settings file that can't be read keeps the last good settings,
/// and so does an `execution.accounts` that doesn't read; never the
/// defaults, whose empty accounts would place offers with no permits.
#[test]
fn a_bad_settings_read_keeps_the_last_good_settings() {
    let mut last = None;
    let good = json!({ "execution": { "accounts": [{ "name": "claude", "apps": ["claude-code"], "workers": ["*"], "max": 2 }], "max_preparing": 3 } });
    let s = settings_or_last(Ok(good), &mut last);
    assert_eq!((s.accounts.len(), s.max_preparing), (1, 3));
    let s = settings_or_last(Err(anyhow!("settings.json isn't JSON")), &mut last);
    assert_eq!((s.accounts.len(), s.max_preparing), (1, 3), "the last good, whole");
    let s = settings_or_last(Ok(json!({ "execution": { "accounts": [{ "name": "claude", "max": "lots" }] } })), &mut last);
    assert_eq!(s.accounts.len(), 1, "accounts that don't read keep the last good accounts");
    let s = settings_or_last(Err(anyhow!("gone")), &mut None);
    assert!(s.accounts.is_empty(), "with none read yet, the defaults");
}

/// Nit: capabilities that don't decode are restrictive (rows 7 to 11 fail),
/// said once, never permissive as unknown capabilities are.
#[test]
fn capabilities_that_dont_read_take_nothing() {
    let mut core = at::core();
    let mbp = host(&mut core, 0xa3, "mbp", 4, &["acme/api"]);
    let mut spec = at::spec_a();
    spec.placement = Placement::Pin { worker: mbp, requires: Default::default() };
    let run = queued(&mut core, spec, "c4c4c4c4c4c4c4c4c4c4c4c4c4c4c4c4");
    core.store.conn().execute("UPDATE exec_workers SET capabilities = '{\"not\": \"capabilities\"}' WHERE worker_id = ?1", [mbp.hex()]).unwrap();
    let f = facts(&core);
    let (snap, demand) = snapshot_on(core.store.conn(), &f, &Settings::now()).unwrap();
    let d = demand.iter().find(|d| d.run == run).unwrap();
    let c = snap.workers.iter().find(|c| c.worker == mbp).unwrap();
    assert!(c.caps.is_some(), "known, and empty");
    let codes = crate::scheduler::eligible(&snap, d, c).unwrap_err();
    assert!(codes.contains(&ReasonCode::MissingAgent) && codes.contains(&ReasonCode::RuntimeUnavailable) && codes.contains(&ReasonCode::UnsupportedMode), "{codes:?}");
    // With no capabilities at all (never registered with them): judged by its grant.
    core.store.conn().execute("UPDATE exec_workers SET capabilities = NULL WHERE worker_id = ?1", [mbp.hex()]).unwrap();
    let (snap, _) = snapshot_on(core.store.conn(), &f, &Settings::now()).unwrap();
    let c = snap.workers.iter().find(|c| c.worker == mbp).unwrap();
    assert_eq!(crate::scheduler::eligible(&snap, d, c), Ok(()));
}

/// Nit: `Fair.served` keeps only flows with queued runs, or that placed a
/// run in the last hour.
#[test]
fn fairness_forgets_a_quiet_flow_after_an_hour() {
    let mut runs = Runs::default();
    let flow = |p: &str| crate::scheduler::FlowKey { project: crate::scheduler::ProjectKey(p.into()), role: crate::execution::spec::RoleKind::Agent };
    for (p, at) in [("repo:a", 1), ("repo:b", 2), ("repo:c", 3)] {
        runs.fair.served.insert(flow(p), at);
        runs.fair_at.insert(flow(p), 0);
    }
    runs.fair_at.insert(flow("repo:c"), 3_000_000);
    runs.prune_fair(&[flow("repo:a")].into(), FAIR_FOR_MS + 10);
    assert_eq!(runs.fair.served.keys().cloned().collect::<Vec<_>>(), [flow("repo:a"), flow("repo:c")], "a: queued; c: placed within the hour; b: gone");
    assert_eq!(runs.fair_at.len(), 2);
}

/// S1's safety net: a constraint the store refuses inside one offer's
/// savepoint (here a trigger refusing one run's attempt) skips that offer,
/// and the rest of the plan commits; never the pass's error. (At
/// `35b5e4a` it rolled back the whole commit, every pass.)
#[test]
fn a_constraint_inside_one_offer_is_skipped_not_the_pass() {
    let mut core = at::core();
    host(&mut core, 0xa3, "mbp", 4, &["acme/api"]);
    let a = queued(&mut core, git("acme/api", auto()), "c5000000000000000000000000000001");
    let b = queued(&mut core, git("acme/api", auto()), "c5000000000000000000000000000002");
    core.store
        .conn()
        .execute_batch(&format!("CREATE TEMP TRIGGER refuse_one BEFORE INSERT ON exec_attempts WHEN NEW.run_id = '{}' BEGIN SELECT RAISE(ABORT, 'refused'); END;", a.hex()))
        .unwrap();
    let (snap, plan, f) = planned(&core, &[a, b]);
    assert_eq!(plan.offers.len(), 2);
    let done = commit_plan(&mut core, &plan, &snap, &f).expect("one offer's fault isn't the pass's");
    assert_eq!(done.skipped, 1);
    assert_eq!((run_of(&core, a).status, run_of(&core, b).status), (RunStatus::Queued, RunStatus::Placing));
    assert!(cs::attempts(core.store.conn(), a).unwrap().is_empty(), "nothing written for the refused one");
}

/// V18: an attempt still Offered whose Offer row in exec_outbox is still
/// pending is withdrawn at `execution.offer_unacked_after` (default 10 s)
/// when the worker has not exchanged since it was queued, rewriting the Offer
/// in place as ReleaseOffer (V16) and requeuing the run uncounted.
#[test]
fn v18_unacked_offer_is_withdrawn_at_10_s_on_a_silent_worker() {
    let clock = std::sync::Arc::new(crate::clock::FakeClock::at("2026-12-14T10:00:00.000Z"));
    let mut core = at::core();
    core.clock = clock.clone();
    core.workers = crate::control::worker_api::Links::with_clock(clock.clone());
    let w = host(&mut core, 0xb1, "mbp", 4, &["acme/api"]);
    core.runs.since.remove(&w);
    core.workers.seen_now(w);

    let run = queued(&mut core, git("acme/api", auto()), "d1000000000000000000000000000001");
    core.store.conn().execute("UPDATE exec_runs SET requeues = 2, queue_seq = 42 WHERE run_id = ?1", [run.hex()]).unwrap();
    place(&mut core, run).unwrap();
    let me = AttemptRef { run, n: 1 };
    let offer_row = cs::outbox_of(core.store.conn(), me).unwrap().remove(0);

    // At 9.999 s: still Offered, not withdrawn yet.
    clock.advance(9_999);
    assert!(withdraw_with(&mut core, clock.as_ref(), &Settings::now()).unwrap().is_empty());
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Offered);

    // At 10 s: withdrawn early (A3w), Offer rewritten in place as ReleaseOffer, run requeued uncounted.
    clock.advance(1);
    let moved = withdraw_with(&mut core, clock.as_ref(), &Settings::now()).unwrap();
    assert_eq!(moved, vec![run]);
    let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
    assert_eq!((a.phase, a.outcome, a.end_reason), (AttemptPhase::Ended, Some(Outcome::NotStarted), Some(ReasonCode::Withdrawn)));
    let r = run_of(&core, run);
    assert_eq!((r.status, r.requeues, r.queue_seq), (RunStatus::Queued, 2, Some(42)), "uncounted requeue keeps queue_seq");
    let rows = cs::outbox_of(core.store.conn(), me).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].cmd_seq, rows[0].command), (offer_row.cmd_seq, offer_row.command), "V16 rewritten in place");
    assert!(matches!(rows[0].body, wire::Command::ReleaseOffer(_)));
}

/// V18: an unacked Offer is NOT withdrawn early when the worker exchanged
/// after the Offer was queued (even if it has not acked the Offer yet).
#[test]
fn v18_unacked_offer_stays_when_worker_exchanged_after_queue() {
    let clock = std::sync::Arc::new(crate::clock::FakeClock::at("2026-12-14T10:00:00.000Z"));
    let mut core = at::core();
    core.clock = clock.clone();
    core.workers = crate::control::worker_api::Links::with_clock(clock.clone());
    let w = host(&mut core, 0xb2, "mbp", 4, &["acme/api"]);
    core.runs.since.remove(&w);
    core.workers.seen_now(w);

    let run = queued(&mut core, git("acme/api", auto()), "d2000000000000000000000000000002");
    place(&mut core, run).unwrap();
    let me = AttemptRef { run, n: 1 };

    // Worker exchanges 2 s later without acking the Offer yet.
    clock.advance(2_000);
    core.workers.seen_now(w);

    // At 15 s (past offer_unacked_after = 10 s, well below stale_after + withdraw_after = 150 s): stays Offered.
    clock.advance(13_000);
    assert!(withdraw_with(&mut core, clock.as_ref(), &Settings::now()).unwrap().is_empty());
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Offered);
}

/// V18: once the Offer row in exec_outbox is acked, V18 does not withdraw it
/// early even if the worker goes silent before sending Reserved.
#[test]
fn v18_acked_offer_is_not_withdrawn_early() {
    let clock = std::sync::Arc::new(crate::clock::FakeClock::at("2026-12-14T10:00:00.000Z"));
    let mut core = at::core();
    core.clock = clock.clone();
    core.workers = crate::control::worker_api::Links::with_clock(clock.clone());
    let w = host(&mut core, 0xb3, "mbp", 4, &["acme/api"]);
    core.runs.since.remove(&w);
    core.workers.seen_now(w);

    let run = queued(&mut core, git("acme/api", auto()), "d3000000000000000000000000000003");
    place(&mut core, run).unwrap();
    let me = AttemptRef { run, n: 1 };

    // Mark the Offer row acked without bumping exchange_seq to isolate the pending-row guard.
    core.store.conn().execute("UPDATE exec_outbox SET state = 'acked' WHERE run_id = ?1 AND n = ?2", params![run.hex(), me.n]).unwrap();

    clock.advance(20_000);
    assert!(withdraw_with(&mut core, clock.as_ref(), &Settings::now()).unwrap().is_empty());
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Offered);
}

/// V18: a pinned run waits for its worker even when its Offer stays unacked
/// past `execution.offer_unacked_after`.
#[test]
fn v18_pinned_unacked_offer_waits_for_its_worker() {
    let clock = std::sync::Arc::new(crate::clock::FakeClock::at("2026-12-14T10:00:00.000Z"));
    let mut core = at::core();
    core.clock = clock.clone();
    core.workers = crate::control::worker_api::Links::with_clock(clock.clone());
    let w = host(&mut core, 0xb4, "mbp", 4, &["acme/api"]);
    core.runs.since.remove(&w);
    core.workers.seen_now(w);

    let run = queued(&mut core, git("acme/api", Placement::Pin { worker: w, requires: Default::default() }), "d4000000000000000000000000000004");
    place(&mut core, run).unwrap();
    let me = AttemptRef { run, n: 1 };

    clock.advance(20_000);
    assert!(withdraw_with(&mut core, clock.as_ref(), &Settings::now()).unwrap().is_empty());
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Offered);
}

/// V18: after an unacked Offer is withdrawn from a silent worker, that worker
/// stays ineligible (row 2) until it exchanges again, so the same pass places
/// the run onto a healthy worker instead of looping back to the silent one.
#[test]
fn v18_silent_worker_is_skipped_until_it_exchanges_again() {
    let clock = std::sync::Arc::new(crate::clock::FakeClock::at("2026-12-14T10:00:00.000Z"));
    let mut core = at::core();
    core.clock = clock.clone();
    core.workers = crate::control::worker_api::Links::with_clock(clock.clone());
    let w1 = host(&mut core, 0xb5, "mbp-1", 4, &["acme/api"]);
    let w2 = host(&mut core, 0xb6, "mbp-2", 4, &["acme/api"]);
    core.runs.since.remove(&w1);
    core.runs.since.remove(&w2);
    core.workers.seen_now(w1);
    core.workers.seen_now(w2);

    // Take w2 out of contention while placing the first offer onto w1.
    core.store.conn().execute("UPDATE exec_workers SET state = 'draining' WHERE worker_id = ?1", [w2.hex()]).unwrap();
    let run = queued(&mut core, git("acme/api", auto()), "d5000000000000000000000000000005");
    place(&mut core, run).unwrap();
    assert_eq!(cs::attempt(core.store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap().worker_id, Some(w1));

    // Bring w2 back active, then advance 10 s while w2 exchanges and w1 stays silent.
    core.store.conn().execute("UPDATE exec_workers SET state = 'active' WHERE worker_id = ?1", [w2.hex()]).unwrap();
    clock.advance(10_000);
    core.workers.seen_now(w2);

    let shared = Shared::new(core);
    let _ = pass(&shared);
    let run2 = {
        let mut core = shared.lock();
        let a2 = cs::attempt(core.store.conn(), AttemptRef { run, n: 2 }).unwrap().expect("re-offered in same pass");
        assert_eq!(a2.worker_id, Some(w2), "silent w1 is skipped in favor of healthy w2");
        assert!(facts(&core).links.get(&w1).unwrap().offer_silent, "w1 stays silent until it exchanges");
        queued(&mut core, git("acme/api", auto()), "d5000000000000000000000000000006")
    };
    let _ = pass(&shared);
    {
        let core = shared.lock();
        let a = cs::attempt(core.store.conn(), AttemptRef { run: run2, n: 1 }).unwrap().expect("run2 placed");
        assert_eq!(a.worker_id, Some(w2), "another queued run skips silent w1 too");
        core.workers.seen_now(w1);
        assert!(!facts(&core).links.get(&w1).unwrap().offer_silent, "new exchange clears offer_silent");
    }
}

/// S1 (r2-S1): an A3w `withdrawn` attempt is never treated as a row-0 decline;
/// row 0 covers only a worker's `Declined` or `PrepareFailed` event.
#[test]
fn withdrawn_attempt_is_not_a_row0_decline() {
    let clock = std::sync::Arc::new(crate::clock::FakeClock::at("2026-12-14T10:00:00.000Z"));
    let mut core = at::core();
    core.clock = clock.clone();
    core.workers = crate::control::worker_api::Links::with_clock(clock.clone());
    let w = host(&mut core, 0xb7, "mbp", 4, &["acme/api"]);
    core.runs.since.remove(&w);
    core.workers.seen_now(w);

    let run = queued(&mut core, git("acme/api", auto()), "d7000000000000000000000000000007");
    place(&mut core, run).unwrap();
    clock.advance(10_000);
    assert_eq!(withdraw_with(&mut core, clock.as_ref(), &Settings::now()).unwrap(), vec![run]);

    let r = run_of(&core, run);
    let dec = declined(core.store.conn(), &r, &clock.wall()).unwrap();
    assert!(dec.is_empty(), "A3w withdrawal must not become a row-0 decline: {dec:?}");
}

/// S4 (r2-S4): after a control-plane restart (`Runs` and `Links` fresh, so
/// `offer_queued` is empty), V18's boot rule measures pending Offers from
/// `boot_ms`: a worker that has not exchanged since boot loses its pending
/// Offer at `boot + offer_unacked_after`, while one that has exchanged since
/// boot keeps its Offer.
#[test]
fn v18_boot_rule_withdraws_pending_offer_for_silent_worker_after_restart() {
    let clock = std::sync::Arc::new(crate::clock::FakeClock::at("2026-12-14T10:00:00.000Z"));
    let mut core = at::core();
    core.clock = clock.clone();
    core.workers = crate::control::worker_api::Links::with_clock(clock.clone());
    let w_quiet = host(&mut core, 0xb8, "quiet", 4, &["acme/api"]);
    let w_back = host(&mut core, 0xb9, "back", 4, &["acme/api"]);
    core.runs.since.remove(&w_quiet);
    core.runs.since.remove(&w_back);
    core.workers.seen_now(w_quiet);
    core.workers.seen_now(w_back);

    // Place one auto run onto each worker before the simulated restart.
    core.store.conn().execute("UPDATE exec_workers SET state = 'draining' WHERE worker_id = ?1", [w_back.hex()]).unwrap();
    let run_quiet = queued(&mut core, git("acme/api", auto()), "d8000000000000000000000000000008");
    place(&mut core, run_quiet).unwrap();
    core.store.conn().execute("UPDATE exec_workers SET state = 'active' WHERE worker_id = ?1", [w_back.hex()]).unwrap();
    core.store.conn().execute("UPDATE exec_workers SET state = 'draining' WHERE worker_id = ?1", [w_quiet.hex()]).unwrap();
    let run_back = queued(&mut core, git("acme/api", auto()), "d9000000000000000000000000000009");
    place(&mut core, run_back).unwrap();
    core.store.conn().execute("UPDATE exec_workers SET state = 'active' WHERE worker_id = ?1", [w_quiet.hex()]).unwrap();

    // Simulate a control-plane restart at t + 5 s: fresh `Runs` (empty `offer_queued`)
    // and fresh `Links` whose `boot_ms` is t + 5 s.
    clock.advance(5_000);
    core.runs = Runs::default();
    core.workers = crate::control::worker_api::Links::with_clock(clock.clone());

    // `w_back` exchanges after boot (without acking the Offer yet); `w_quiet` never does.
    clock.advance(1_000);
    core.workers.seen_now(w_back);

    // At boot + 9.999 s: neither is withdrawn yet.
    clock.advance(8_999);
    assert!(withdraw_with(&mut core, clock.as_ref(), &Settings::now()).unwrap().is_empty());

    // At boot + 10.000 s: `w_quiet`'s pending Offer is withdrawn by the boot rule,
    // while `w_back`'s Offer stays Offered because it exchanged since boot.
    clock.advance(1);
    let moved = withdraw_with(&mut core, clock.as_ref(), &Settings::now()).unwrap();
    assert_eq!(moved, vec![run_quiet], "only the worker silent since boot is withdrawn");
    let a_quiet = cs::attempt(core.store.conn(), AttemptRef { run: run_quiet, n: 1 }).unwrap().unwrap();
    assert_eq!((a_quiet.phase, a_quiet.outcome, a_quiet.end_reason), (AttemptPhase::Ended, Some(Outcome::NotStarted), Some(ReasonCode::Withdrawn)));
    let a_back = cs::attempt(core.store.conn(), AttemptRef { run: run_back, n: 1 }).unwrap().unwrap();
    assert_eq!(a_back.phase, AttemptPhase::Offered, "worker that exchanged since boot keeps its Offer");
}
