//! The scheduler's tests: `m3/placement.json` and `m3/fairness.json`
//! replayed through `plan`, `explain` and `preview`; every eligibility row;
//! and the scheduler's properties over seeded snapshots.

use super::fixtures::{self, fair_json};
use super::*;
use crate::execution::ids::GitOid;
use crate::execution::spec::{AgentProfile, Resources, RoleSpec, Target};
use crate::execution::worker::{AgentCap, CreateIdempotency, InputCaps, Limits, ProtocolRange, RuntimeCap, WorkspaceCaps};
use serde_json::{Value, json};

fn alias_of(aliases: &Value, run: RunId) -> String {
    aliases[run.hex()].as_str().unwrap_or_else(|| panic!("no alias for {run}")).to_string()
}

fn to_json(to: &Destination) -> Value {
    match to {
        Destination::Worker { worker, kind } => json!({ "kind": "worker", "worker": worker, "attempt_kind": kind }),
        Destination::Pool { provider, pool } => json!({ "kind": "pool", "provider": provider, "pool": pool }),
        Destination::Basic { worker } => json!({ "kind": "basic", "worker": worker }),
    }
}

fn offer_json(o: &Planned, aliases: &Value) -> Value {
    json!({
        "run": o.run, "alias": alias_of(aliases, o.run), "revision": o.revision, "to": to_json(&o.to), "slots": o.slots,
        "permits": o.permits, "flow": { "project": o.flow.project.0, "role": o.flow.role }, "effective": o.effective,
        "rank": o.rank, "score": score(&o.rank), "note": o.note,
    })
}

fn wait_json(w: &Wait, aliases: &Value) -> Value {
    json!({ "run": w.run, "alias": alias_of(aliases, w.run), "revision": w.revision, "code": w.code, "text": w.text })
}

/// `m3/placement.json`: one pass, byte for byte. Each try's rows (row 0
/// included), the offers in order with their ranks, scores and notes, each
/// wait's live code and text, the fairness state after, one run's
/// explanation, a preview after the pass, the held run left out, and the
/// tie example's hashes.
#[test]
fn placement_json_replays_through_plan_explain_and_preview() {
    let f = fixtures::load("placement.json");
    let g = &f["given"];
    let snap = fixtures::snapshot(&g["snapshot"]);
    let demand = fixtures::demand(&g["demand"]);
    let fair = fixtures::fair(&g["fair"]);
    let aliases = &g["aliases"];
    // The held docket's run isn't in the demand.
    let held = RunId::parse(f["held"]["run"].as_str().unwrap()).unwrap();
    assert!(demand.iter().all(|d| d.run != held && d.docket != "D-65"));
    // Aging, as the fixture says.
    for d in &demand {
        let want: Priority = serde_json::from_value(g["effective"][alias_of(aliases, d.run)].clone()).unwrap();
        assert_eq!(effective(d.spec.priority, d.waited_ms, &snap.tuning), want, "{}", alias_of(aliases, d.run));
    }

    let (plan, trace) = plan_traced(&snap, &demand, &fair);
    // Every try's rows.
    let tries: Vec<Value> = trace
        .iter()
        .map(|t| {
            let rows: serde_json::Map<String, Value> = t.rows.iter().map(|(l, r)| (l.clone(), json!(r))).collect();
            json!({ "class": t.class, "flow": format!("{}|{}", t.flow.project.0, role_word(t.flow.role)), "run": alias_of(aliases, t.run), "rows": rows })
        })
        .collect();
    assert_eq!(Value::Array(tries), f["rows"], "the rows of each try");
    // The plan.
    let offers: Vec<Value> = plan.offers.iter().map(|o| offer_json(o, aliases)).collect();
    assert_eq!(Value::Array(offers), f["plan"]["offers"]);
    let waits: Vec<Value> = plan.waits.iter().map(|w| wait_json(w, aliases)).collect();
    assert_eq!(Value::Array(waits), f["plan"]["waits"]);
    assert_eq!(fair_json(&plan.fair), f["plan"]["fair"]);
    // Deterministic: again, the same.
    let again = plan_of(&snap, &demand, &fair);
    assert_eq!(again, plan_key(&plan));

    // D-61/r1's explanation, computed live.
    let now = g["facts"]["now"].as_str().unwrap();
    let run = RunId::parse(f["explanation"]["run"].as_str().unwrap()).unwrap();
    let mut x = explain(&snap, &demand, &fair, run);
    x.at = now.into();
    assert_eq!(serde_json::to_value(&x).unwrap(), f["explanation"]);

    // A preview of a run not made, after the pass (its charges in the snapshot).
    let raw: crate::execution::spec::RawRunSpec = serde_json::from_value(f["preview"]["request"]["body"]["spec"].clone()).unwrap();
    let ctx = crate::control::normalize::Ctx { home: "/Users/you".into(), worker: snap.embedded };
    let spec = crate::control::normalize::spec(raw, &ctx).unwrap();
    let d = Demand {
        run: RunId(Id128::from_bytes([0; 16])),
        revision: 0,
        docket: "D-62".into(),
        project: ProjectKey("repo:acme/web".into()),
        spec,
        queue_seq: u64::MAX,
        waited_ms: 0,
        origin: None,
        lineage_home: None,
        lineage_exclude: None,
        lineage_parked: None,
        lineage_moving: false,
        needs: BTreeSet::new(),
        declined: Vec::new(),
        writer_key: None,
        auto_pools: None,
    };
    let mut p = preview(&after(&snap, &plan), &d, &plan.fair);
    p.at = now.into();
    assert_eq!(serde_json::to_value(&p).unwrap(), f["preview"]["response"]["body"]);

    // The held run: nothing tried, its stored reason.
    let h = &f["held"]["explanation"];
    // Its words as the commit's pen hold writes them, computed: D-65's pen is on mbp.
    let text = crate::control::dispatch::pen_away_text(f["held"]["docket"].as_str().unwrap(), "mbp");
    let mut x = super::held(held, h["revision"].as_u64().unwrap(), ReasonCode::PenAway, &text);
    x.at = now.into();
    assert_eq!(serde_json::to_value(&x).unwrap(), *h);

    // The tie example: the lower hash wins.
    let t = &f["tie_example"];
    let run = RunId::parse(t["run"].as_str().unwrap()).unwrap();
    for c in t["candidates"].as_array().unwrap() {
        let w = WorkerId::parse(c["worker"].as_str().unwrap()).unwrap();
        assert_eq!(tie(run, w.0), c["tie"].as_str().unwrap());
    }
    let mut ranks: Vec<(Rank, &str)> = t["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (Rank { affinity: 1, origin: false, free_permille: 500, tie: c["tie"].as_str().unwrap().into() }, c["worker"].as_str().unwrap()))
        .collect();
    ranks.sort_by(|a, b| b.0.key().cmp(&a.0.key()));
    assert_eq!(ranks[0].1, t["winner"].as_str().unwrap());
}

type PlanKey = (Vec<(RunId, Destination, String, Vec<String>)>, Vec<(RunId, ReasonCode, String)>, Fair);

fn plan_key(p: &Plan) -> PlanKey {
    (
        p.offers.iter().map(|o| (o.run, o.to.clone(), o.rank.tie.clone(), o.permits.clone())).collect(),
        p.waits.iter().map(|w| (w.run, w.code, w.text.clone())).collect(),
        p.fair.clone(),
    )
}

fn plan_of(snap: &Snapshot, demand: &[Demand], fair: &Fair) -> PlanKey {
    plan_key(&plan(snap, demand, fair))
}

/// `m3/fairness.json`: four passes, each with its own demand (each run's
/// wait at that pass). The snapshot carries what earlier passes
/// offered, less what ended; `Fair` carries over. A noisy project's normal
/// runs keep one slot per worker for interactive work until they've waited
/// 10 min; a late interactive run places in the pass it arrives.
#[test]
fn fairness_json_replays_four_passes() {
    let f = fixtures::load("fairness.json");
    let g = &f["given"];
    let mut snap = fixtures::snapshot(&g["snapshot"]);
    let aliases = &g["aliases"];
    let mut fair = Fair::default();
    let mut placed: BTreeMap<String, WorkerId> = BTreeMap::new();
    for pass in f["passes"].as_array().unwrap() {
        let n = pass["pass"].as_u64().unwrap();
        for gone in pass["ended_before"].as_array().unwrap() {
            let w = placed.remove(gone.as_str().unwrap()).unwrap();
            let c = snap.workers.iter_mut().find(|c| c.worker == w).unwrap();
            c.charged -= 1;
        }
        let demand = fixtures::demand(&pass["demand"]);
        let p = plan(&snap, &demand, &fair);
        let offers: Vec<Value> = p
            .offers
            .iter()
            .map(|o| {
                let Destination::Worker { worker, .. } = &o.to else { panic!("{o:?}") };
                let label = snap.workers.iter().find(|c| c.worker == *worker).unwrap().label.clone();
                json!({ "alias": alias_of(aliases, o.run), "worker": worker, "label": label, "rank": o.rank, "note": o.note })
            })
            .collect();
        assert_eq!(Value::Array(offers), pass["offers"], "pass {n}'s offers");
        let want = pass["waits"].as_array().unwrap();
        let shown = want.len() - 1;
        let waits: Vec<Value> = p.waits.iter().take(shown).map(|w| json!({ "alias": alias_of(aliases, w.run), "code": w.code, "text": w.text })).collect();
        assert_eq!(waits[..], want[..shown], "pass {n}'s waits");
        assert_eq!(p.waits.len() - shown, want[shown]["more"].as_u64().unwrap() as usize, "pass {n}'s other waits");
        // Every wait of the pass: the rest wait as the last shown, in the demand's order.
        let last = &want[shown - 1];
        let order: Vec<RunId> = demand.iter().map(|d| d.run).filter(|r| p.waits.iter().any(|w| w.run == *r)).collect();
        assert_eq!(p.waits.iter().map(|w| w.run).collect::<Vec<_>>(), order, "pass {n}: waits in the demand's order");
        for w in p.waits.iter().skip(shown) {
            assert_eq!((json!(w.code), w.text.as_str()), (last["code"].clone(), last["text"].as_str().unwrap()), "pass {n}: {}", alias_of(aliases, w.run));
        }
        // Each wait's class after aging.
        for w in &p.waits {
            let d = demand.iter().find(|d| d.run == w.run).unwrap();
            let want: Priority = serde_json::from_value(pass["effective"][alias_of(aliases, w.run)].clone()).unwrap();
            assert_eq!(effective(d.spec.priority, d.waited_ms, &snap.tuning), want, "pass {n}");
        }
        assert_eq!(fair_json(&p.fair), pass["fair"], "pass {n}'s fairness");
        for o in &p.offers {
            let Destination::Worker { worker, .. } = o.to else { unreachable!() };
            snap.workers.iter_mut().find(|c| c.worker == worker).unwrap().charged += o.slots;
            placed.insert(alias_of(aliases, o.run), worker);
        }
        fair = p.fair;
    }
}

// ---- builders --------------------------------------------------------------------------

fn wid(n: u8) -> WorkerId {
    WorkerId::parse(&format!("{n:02x}").repeat(16)).unwrap()
}

fn rid(n: u32) -> RunId {
    RunId::parse(&format!("{n:032x}")).unwrap()
}

fn caps(repos: &[&str]) -> Capabilities {
    Capabilities {
        protocol: ProtocolRange { major: 1, minor_min: 0, minor_max: 0 },
        features: ["activation.exec_gate".to_string()].into(),
        os: "macos".into(),
        arch: "aarch64".into(),
        runtimes: vec![RuntimeCap {
            kind: RuntimeKind::Rex,
            version: "1.0.1".into(),
            instance: "host".into(),
            boot: "boot".into(),
            create_idempotency: CreateIdempotency::None,
            coverage: true,
            input: InputCaps { readiness: true, paste: true, keys: true, answers: vec![] },
        }],
        agents: vec![AgentCap { app: AgentApp::ClaudeCode, version: None, hooks: true, models: vec![] }],
        tools: ["git".to_string()].into(),
        workspace: WorkspaceCaps { folder: true, modes: [IsolationMode::Isolated].into(), local_clone: true, bundles: false, repos: repos.iter().map(|r| r.to_string()).collect() },
        limits: Limits { slots: 4, disk_free_mb: 40_000, max_bundle_mb: 0 },
        ephemeral: false,
    }
}

fn worker(n: u8, slots: u32) -> Candidate {
    let caps = caps(&["acme/api", "acme/web"]);
    Candidate {
        worker: wid(n),
        label: format!("w{n}"),
        kind: if n == 1 { WorkerKind::Embedded } else { WorkerKind::Host },
        state: WorkerState::Active,
        enrollment: 1,
        revision: 1,
        reachable: true,
        grant: Grant {
            revision: 1,
            projects: ["acme/*".to_string()].into(),
            roles: [RoleKind::Agent, RoleKind::Reviewer, RoleKind::Checker, RoleKind::Builder, RoleKind::Helper].into(),
            pools: ["mac".to_string()].into(),
            max_slots: slots,
            trust: TrustClass::Owner,
            labels: BTreeSet::new(),
        },
        repos: caps.workspace.repos.clone(),
        caps: Some(caps),
        minor: 0,
        features: ["activation.exec_gate".to_string()].into(),
        slots,
        charged: 0,
        unmanaged: 0,
        preparing: 0,
        disk_free_mb: Some(40_000),
    }
}

fn git_spec(repo: &str, placement: Placement, priority: Priority) -> RunSpec {
    RunSpec {
        v: 1,
        target: Target::NewDocket,
        role: RoleSpec { kind: RoleKind::Agent, instance: None, label: None, round: None },
        agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
        prompt: None,
        workspace: WorkspaceSpec::Git { repo: repo.into(), base: None, head: GitOid::parse(&"2".repeat(40)).unwrap(), mode: IsolationMode::Isolated, lineage: None },
        placement,
        resources: Resources { slots: 1 },
        priority,
        title: None,
    }
}

fn auto() -> Placement {
    Placement::Auto { requires: BTreeSet::new() }
}

fn demand(n: u32, repo: &str, priority: Priority) -> Demand {
    Demand {
        run: rid(n),
        revision: 1,
        docket: format!("D-{n}"),
        spec: git_spec(repo, auto(), priority),
        project: ProjectKey(format!("repo:{repo}")),
        queue_seq: u64::from(n),
        waited_ms: 0,
        origin: None,
        lineage_home: None,
        lineage_exclude: None,
        lineage_parked: None,
        lineage_moving: false,
        needs: BTreeSet::new(),
        declined: Vec::new(),
        writer_key: None,
        auto_pools: None,
    }
}

fn snap_of(workers: Vec<Candidate>) -> Snapshot {
    Snapshot { embedded: Some(wid(1)), workers, ..Default::default() }
}

fn codes(r: Result<(), Vec<ReasonCode>>) -> Vec<ReasonCode> {
    r.err().unwrap_or_default()
}

// ---- Eligibility, row by row ----------------------------------------------------------

/// Each row fails with its code, and every failing row is listed in order.
#[test]
fn each_row_fails_with_its_code() {
    let s = snap_of(vec![worker(1, 4), worker(2, 4)]);
    let d = demand(1, "acme/api", Priority::Interactive);
    assert_eq!(eligible(&s, &d, &s.workers[1]), Ok(()));
    let with = |f: &dyn Fn(&mut Candidate)| {
        let mut c = s.workers[1].clone();
        f(&mut c);
        codes(eligible(&s, &d, &c))
    };
    assert_eq!(with(&|c| c.state = WorkerState::Draining), [ReasonCode::WorkerDraining]);
    assert_eq!(with(&|c| c.state = WorkerState::Quarantined), [ReasonCode::WorkerQuarantined]);
    assert_eq!(with(&|c| c.reachable = false), [ReasonCode::WorkerUnreachable]);
    assert_eq!(
        with(&|c| {
            c.grant.roles.remove(&RoleKind::Agent);
        }),
        [ReasonCode::GrantRole]
    );
    assert_eq!(with(&|c| c.grant.projects = ["other/*".to_string()].into()), [ReasonCode::GrantProject]);
    assert_eq!(with(&|c| c.grant.projects = BTreeSet::new()), [ReasonCode::GrantProject], "no patterns: folders only");
    assert_eq!(with(&|c| c.caps.as_mut().unwrap().agents.clear()), [ReasonCode::MissingAgent]);
    assert_eq!(with(&|c| c.caps.as_mut().unwrap().runtimes[0].coverage = false), [ReasonCode::RuntimeUnavailable]);
    assert_eq!(with(&|c| c.caps.as_mut().unwrap().workspace.modes.clear()), [ReasonCode::UnsupportedMode]);
    assert_eq!(with(&|c| c.repos.clear()), [ReasonCode::NoSource]);
    assert_eq!(with(&|c| c.disk_free_mb = Some(100)), [ReasonCode::DiskLow]);
    assert_eq!(with(&|c| c.disk_free_mb = Some(0)), [], "a reported 0 is unknown: it passes");
    assert_eq!(with(&|c| c.disk_free_mb = None), []);
    assert_eq!(with(&|c| c.charged = 4), [ReasonCode::NoCapacity]);
    assert_eq!(
        with(&|c| {
            c.charged = 3;
            c.unmanaged = 1;
        }),
        [ReasonCode::NoCapacity],
        "unmanaged agents take slots"
    );
    assert_eq!(with(&|c| c.preparing = 4), [ReasonCode::PreparingFull]);
    // Never registered with capabilities: judged by its grant (as M1 and
    // M2), but a Git workspace needs its modes and clones known.
    assert_eq!(with(&|c| c.caps = None), [ReasonCode::UnsupportedMode]);
    // Several at once, in order.
    assert_eq!(
        with(&|c| {
            c.reachable = false;
            c.repos.clear();
            c.charged = 4;
        }),
        [ReasonCode::WorkerUnreachable, ReasonCode::NoSource, ReasonCode::NoCapacity]
    );

    // 6: a feature the role needs; 7 and 8: requires.
    let mut needs = d.clone();
    needs.needs = ["results.v1".to_string()].into();
    assert_eq!(codes(eligible(&s, &needs, &s.workers[1])), [ReasonCode::MissingFeature]);
    let req = |r: &[&str]| {
        let mut x = d.clone();
        x.spec.placement = Placement::Auto { requires: r.iter().map(|s| s.to_string()).collect() };
        codes(eligible(&s, &x, &s.workers[1]))
    };
    assert_eq!(req(&["os:linux"]), [ReasonCode::OsMismatch]);
    assert_eq!(req(&["os:macos", "arch:aarch64", "git"]), []);
    assert_eq!(req(&["rust"]), [ReasonCode::MissingTool]);
    assert_eq!(req(&["label:gpu"]), [ReasonCode::MissingTool]);
    let mut labeled = s.clone();
    labeled.workers[1].grant.labels.insert("gpu".into());
    let mut x = d.clone();
    x.spec.placement = Placement::Auto { requires: ["label:gpu".to_string()].into() };
    assert_eq!(eligible(&labeled, &x, &labeled.workers[1]), Ok(()));
    // 9: a model its agent doesn't list.
    let mut m = d.clone();
    m.spec.agent.model = Some("opus".into());
    assert_eq!(eligible(&s, &m, &s.workers[1]), Ok(()), "no models listed: any");
    let mut listed = s.clone();
    listed.workers[1].caps.as_mut().unwrap().agents[0].models = vec!["sonnet".into()];
    assert_eq!(codes(eligible(&listed, &m, &listed.workers[1])), [ReasonCode::MissingAgent]);
    // 11: a locked writer key fails it for every candidate.
    let mut locked = s.clone();
    locked.locked.insert("git:acme/api:main".into());
    let mut w = d.clone();
    w.writer_key = Some("git:acme/api:main".into());
    assert_eq!(codes(eligible(&locked, &w, &locked.workers[0])), [ReasonCode::WorkspaceLocked]);
    assert_eq!(codes(eligible(&locked, &w, &locked.workers[1])), [ReasonCode::WorkspaceLocked]);
}

/// Row 3: a pin is its worker only; a host pool is its members (by grant),
/// narrowed by the pool's roles and projects.
#[test]
fn pins_and_pools_choose_their_candidates() {
    let mut s = snap_of(vec![worker(1, 4), worker(2, 4)]);
    s.workers[1].grant.pools.clear();
    s.host_pools.insert("mac".into(), HostPool { name: "mac".into(), generation: 1, revision: 1, projects: BTreeSet::new(), roles: BTreeSet::new() });
    let mut d = demand(1, "acme/api", Priority::Interactive);
    d.spec.placement = Placement::Pool { pool: "mac".into(), requires: BTreeSet::new() };
    assert_eq!(eligible(&s, &d, &s.workers[0]), Ok(()));
    assert_eq!(codes(eligible(&s, &d, &s.workers[1])), [ReasonCode::NotInPool]);
    s.host_pools.get_mut("mac").unwrap().roles = [RoleKind::Reviewer].into();
    assert_eq!(codes(eligible(&s, &d, &s.workers[0])), [ReasonCode::GrantRole]);
    s.host_pools.get_mut("mac").unwrap().roles.clear();
    s.host_pools.get_mut("mac").unwrap().projects = ["acme/web".to_string()].into();
    assert_eq!(codes(eligible(&s, &d, &s.workers[0])), [ReasonCode::GrantProject]);
    // A pin: only its worker is a candidate; its code is its worker's.
    let mut pin = demand(2, "acme/api", Priority::Interactive);
    pin.spec.placement = Placement::Pin { worker: wid(2), requires: BTreeSet::new() };
    let p = plan(&s, std::slice::from_ref(&pin), &Fair::default());
    assert!(
        matches!(&p.offers[..], [o] if o.to == Destination::Worker { worker: wid(2), kind: AttemptKind::Remote } && o.note.codes == [ReasonCode::Pinned, ReasonCode::RepoCached])
    );
    s.workers[1].reachable = false;
    let p = plan(&s, std::slice::from_ref(&pin), &Fair::default());
    assert_eq!((p.waits[0].code, p.waits[0].text.as_str()), (ReasonCode::PinnedWorkerOffline, "Waiting · pinned to w2, which isn't reporting"));
    s.workers[1].reachable = true;
    s.workers[1].state = WorkerState::Draining;
    let p = plan(&s, std::slice::from_ref(&pin), &Fair::default());
    assert_eq!((p.waits[0].code, p.waits[0].text.as_str()), (ReasonCode::PinnedWorkerDraining, "Waiting · pinned to w2, which is draining"));
    pin.spec.placement = Placement::Pin { worker: wid(9), requires: BTreeSet::new() };
    assert_eq!(plan(&s, std::slice::from_ref(&pin), &Fair::default()).waits[0].code, ReasonCode::PinnedWorkerOffline, "a worker it doesn't know");
    // A folder is on one Mac: a pin to it, or (from before M3) auto on the embedded worker.
    let mut folder = demand(3, "acme/api", Priority::Interactive);
    folder.spec.workspace = WorkspaceSpec::Folder { path: "/Users/you/git/api".into() };
    assert_eq!(eligible(&s, &folder, &s.workers[0]), Ok(()));
    assert_eq!(codes(eligible(&s, &folder, &s.workers[1])), [ReasonCode::WorkerDraining, ReasonCode::UnsupportedMode]);
}

/// Row 0: a worker that declined the run waits out
/// `declined_for_ms`, or for good when it was permanent; never for a pin,
/// nor when it's the run's only candidate passing rows 1 to 11.
#[test]
fn row_0_skips_a_pin_and_a_sole_candidate() {
    let s = snap_of(vec![worker(1, 4), worker(2, 4)]);
    let mut d = demand(1, "acme/api", Priority::Interactive);
    d.declined = vec![Declined { worker: wid(2), reason: ReasonCode::DiskLow, permanent: false, ago_ms: 60_000 }];
    assert_eq!(codes(eligible(&s, &d, &s.workers[1])), [ReasonCode::DeclinedHere]);
    // A worker in row 0 is never chosen, though it ranks first.
    let mut first = s.clone();
    first.workers[0].charged = 3;
    let p = plan(&first, std::slice::from_ref(&d), &Fair::default());
    assert_eq!(p.offers[0].to, Destination::Worker { worker: wid(1), kind: AttemptKind::Embedded });
    // Long enough ago: tried again.
    d.declined[0].ago_ms = 600_000;
    assert_eq!(eligible(&s, &d, &s.workers[1]), Ok(()));
    // Permanent: for good.
    d.declined[0].permanent = true;
    assert_eq!(codes(eligible(&s, &d, &s.workers[1])), [ReasonCode::DeclinedHere]);
    // The only candidate passing rows 1 to 11: tried again, and its own rows say why it waits.
    let mut alone = s.clone();
    alone.workers[0].reachable = false;
    d.declined[0].permanent = false;
    d.declined[0].ago_ms = 1_000;
    assert_eq!(eligible(&alone, &d, &alone.workers[1]), Ok(()));
    // A pin: never row 0.
    let mut pin = d.clone();
    pin.spec.placement = Placement::Pin { worker: wid(2), requires: BTreeSet::new() };
    assert_eq!(eligible(&s, &pin, &s.workers[1]), Ok(()));
    // With no other candidate after a decline, the code is row 0's.
    let mut busy = s.clone();
    busy.workers[0].charged = 4;
    let p = plan(&busy, std::slice::from_ref(&d), &Fair::default());
    assert_eq!(p.waits[0].code, ReasonCode::NoCapacity, "w1 got further down the rows");
    let mut off = s.clone();
    off.workers[0].state = WorkerState::Draining;
    off.workers[0].reachable = true;
    let mut two = s.clone();
    two.workers.push(worker(3, 4));
    two.workers[0].reachable = false;
    two.workers[2].reachable = false;
    let p = plan(&two, std::slice::from_ref(&d), &Fair::default());
    assert!(p.offers.len() == 1, "w2, the only one passing rows 1 to 11, is tried again");
}

/// Affinity, then the submitting worker, then load, then the tie;
/// the note says why it won.
#[test]
fn rank_orders_affinity_origin_load_then_tie() {
    let mut s = snap_of(vec![worker(1, 4), worker(2, 4), worker(3, 4)]);
    s.workers[0].repos.clear();
    s.workers[0].caps.as_mut().unwrap().workspace.bundles = true;
    s.workers[2].charged = 2;
    let mut d = demand(1, "acme/api", Priority::Interactive);
    // w2 and w3 have the checkout; w2 is freer.
    let p = plan(&s, std::slice::from_ref(&d), &Fair::default());
    assert_eq!(p.offers[0].to, Destination::Worker { worker: wid(2), kind: AttemptKind::Remote });
    assert_eq!(p.offers[0].note.codes, [ReasonCode::RepoCached, ReasonCode::MostFree]);
    assert_eq!(p.offers[0].note.text, "w2 · checkout here · most free");
    assert_eq!(p.offers[0].rank, Rank { affinity: 1, origin: false, free_permille: 750, tie: tie(d.run, wid(2).0) });
    // The submitting worker beats load, below affinity.
    d.origin = Some(wid(3));
    let p = plan(&s, std::slice::from_ref(&d), &Fair::default());
    assert_eq!(p.offers[0].to, Destination::Worker { worker: wid(3), kind: AttemptKind::Remote });
    assert_eq!(p.offers[0].note.text, "w3 · checkout here · where you started it");
    d.origin = Some(wid(1));
    let p = plan(&s, std::slice::from_ref(&d), &Fair::default());
    assert_eq!(p.offers[0].to, Destination::Worker { worker: wid(2), kind: AttemptKind::Remote }, "origin never beats affinity");
    // Unlimited slots rank as wholly free, and never underflow.
    let mut open = snap_of(vec![worker(1, u32::MAX)]);
    open.workers[0].charged = 7;
    assert_eq!(rank(&d, &open.workers[0]).free_permille, 1000);
    let mut full = snap_of(vec![worker(1, 2)]);
    full.workers[0].charged = 5;
    assert_eq!(rank(&d, &full.workers[0]).free_permille, 0);
    // Equal candidates rotate by run: the tie decides, the same way every time.
    let even = snap_of(vec![worker(2, 4), worker(3, 4)]);
    let mut winners = BTreeSet::new();
    for n in 0..16 {
        let p = plan(&even, &[demand(n, "acme/api", Priority::Interactive)], &Fair::default());
        let Destination::Worker { worker, .. } = p.offers[0].to else { unreachable!() };
        assert_eq!(p.offers[0].note.text, format!("{} · checkout here", label_of(&even, worker)));
        winners.insert(worker);
    }
    assert_eq!(winners.len(), 2, "both win some");
}

/// Permits: every applying account is charged; one at its limit
/// fails row 16 for every worker it covers, with free slots.
#[test]
fn permits_apply_by_app_and_worker() {
    let mut s = snap_of(vec![worker(1, 8), worker(2, 8)]);
    s.accounts = vec![
        Account { name: "claude".into(), apps: [AgentApp::ClaudeCode].into(), workers: ["*".to_string()].into(), max: 2, charged: 1 },
        Account { name: "studio".into(), apps: [AgentApp::ClaudeCode].into(), workers: ["w1".to_string()].into(), max: 5, charged: 0 },
        Account { name: "codex".into(), apps: [AgentApp::Codex].into(), workers: ["*".to_string()].into(), max: 0, charged: 0 },
    ];
    let demand: Vec<Demand> = (1..=3).map(|n| demand(n, "acme/api", Priority::Interactive)).collect();
    let p = plan(&s, &demand, &Fair::default());
    assert_eq!(p.offers.len(), 1, "claude has one permit left");
    assert!(p.offers[0].permits == ["claude", "studio"] || p.offers[0].permits == ["claude"]);
    assert!(p.waits.iter().all(|w| w.code == ReasonCode::FairShare), "eligible when the pass began: {:?}", p.waits);
    // Already full when the pass begins: the account's words.
    s.accounts[0].charged = 2;
    let p = plan(&s, &demand, &Fair::default());
    assert!(p.offers.is_empty());
    assert_eq!(p.waits[0].text, "Waiting · the claude account is at its limit (2 of 2)");
    assert_eq!(stage_of(p.waits[0].code), Stage::Permits);
}

/// The project cap: a project at `project_max_active` waits `project_cap`.
#[test]
fn a_project_cap_holds_its_project_only() {
    let mut s = snap_of(vec![worker(1, 8)]);
    s.tuning.project_max_active = Some(2);
    s.active.insert(ProjectKey("repo:acme/api".into()), 1);
    let demand = vec![demand(1, "acme/api", Priority::Interactive), demand(2, "acme/api", Priority::Interactive), demand(3, "acme/web", Priority::Interactive)];
    let p = plan(&s, &demand, &Fair::default());
    let placed: Vec<RunId> = p.offers.iter().map(|o| o.run).collect();
    assert_eq!(placed, [rid(1), rid(3)]);
    assert_eq!((p.waits[0].code, p.waits[0].text.as_str()), (ReasonCode::ProjectCap, "Waiting · acme/api has 2 runs live, its limit"));
}

/// A basic placement is the hub's (A30), unless its Rex is enrolled.
#[test]
fn basic_is_the_hubs_unless_its_rex_is_enrolled() {
    let mut s = snap_of(vec![worker(1, 4)]);
    s.hosts.insert("rex:mini".into(), "host-mini".into());
    let mut d = demand(1, "acme/api", Priority::Interactive);
    d.spec.placement = Placement::Basic { host: "rex:mini".into() };
    d.spec.workspace = WorkspaceSpec::Folder { path: "/Users/you/git/api".into() };
    assert_eq!(check(&s, &d.spec), Ok(()));
    let p = plan(&s, std::slice::from_ref(&d), &Fair::default());
    assert_eq!(p.offers[0].to, Destination::Basic { worker: wid(1) });
    assert_eq!(p.offers[0].note.text, "mini · basic · the hub drives its Rex");
    s.workers.push(worker(2, 4));
    s.runtimes.insert("host-mini".into(), wid(2));
    assert!(matches!(check(&s, &d.spec), Err(Refusal::RuntimeEnrolled(m)) if m.contains("w2")));
    assert_eq!(plan(&s, std::slice::from_ref(&d), &Fair::default()).waits[0].code, ReasonCode::IdentityConflict);
}

/// `check` refuses a pool nobody defined, before accept.
#[test]
fn an_unknown_pool_is_refused_before_accept() {
    let mut s = snap_of(vec![worker(1, 4)]);
    let spec = git_spec("acme/api", Placement::Pool { pool: "gpu".into(), requires: BTreeSet::new() }, Priority::Interactive);
    assert_eq!(check(&s, &spec), Err(Refusal::Invalid("There's no pool `gpu`.".into())));
    s.host_pools.insert("gpu".into(), HostPool { name: "gpu".into(), generation: 1, revision: 1, projects: BTreeSet::new(), roles: BTreeSet::new() });
    assert_eq!(check(&s, &spec), Ok(()));
}

/// `any_other`: rows 1 and 3 to 11 for a worker not excluded.
#[test]
fn any_other_is_rows_1_and_3_to_11() {
    let mut ws = vec![worker(1, 4), worker(2, 4)];
    let spec = git_spec("acme/api", auto(), Priority::Interactive);
    assert!(any_other(&ws, &BTreeMap::new(), &spec, &[wid(2)].into()));
    ws[0].charged = 4;
    ws[0].reachable = false;
    assert!(any_other(&ws, &BTreeMap::new(), &spec, &[wid(2)].into()), "slots and reachability aren't asked");
    ws[0].state = WorkerState::Draining;
    assert!(!any_other(&ws, &BTreeMap::new(), &spec, &[wid(2)].into()));
    ws[0].state = WorkerState::Active;
    ws[0].repos.clear();
    assert!(!any_other(&ws, &BTreeMap::new(), &spec, &[wid(2)].into()));
    let pin = git_spec("acme/api", Placement::Pin { worker: wid(2), requires: BTreeSet::new() }, Priority::Interactive);
    assert!(!any_other(&[worker(1, 4), worker(2, 4)], &BTreeMap::new(), &pin, &[wid(2)].into()), "a pin has no other");
    // A host pool's roles and projects narrow it too.
    let pools = BTreeMap::from([("mac".to_string(), HostPool { name: "mac".into(), generation: 1, revision: 1, projects: BTreeSet::new(), roles: [RoleKind::Reviewer].into() })]);
    let in_pool = git_spec("acme/api", Placement::Pool { pool: "mac".into(), requires: BTreeSet::new() }, Priority::Interactive);
    let ws = vec![worker(1, 4), worker(2, 4)];
    assert!(!any_other(&ws, &pools, &in_pool, &[wid(2)].into()), "the pool takes reviewers only");
    let mut reviewer = in_pool.clone();
    reviewer.role.kind = RoleKind::Reviewer;
    assert!(any_other(&ws, &pools, &reviewer, &[wid(2)].into()));
    assert!(!any_other(&ws, &BTreeMap::new(), &reviewer, &[wid(2)].into()), "a pool nobody defined: no candidate");
}

/// `eligible_pool` (M3: types and unit tests only).
#[test]
fn eligible_pool_checks_the_provider_and_its_offer() {
    let mut offer_caps = caps(&[]);
    offer_caps.workspace = WorkspaceCaps { folder: false, modes: [IsolationMode::Isolated].into(), local_clone: false, bundles: true, repos: BTreeSet::new() };
    let p = PoolCandidate {
        provider: ProviderId(Id128::from_bytes([7; 16])),
        label: "yard".into(),
        pool: "yard:rex-claude".into(),
        state: WorkerState::Active,
        reachable: true,
        grant: Grant {
            revision: 1,
            projects: ["acme/*".to_string()].into(),
            roles: [RoleKind::Agent].into(),
            pools: ["yard:rex-claude".to_string()].into(),
            max_slots: 0,
            trust: TrustClass::Sandbox,
            labels: BTreeSet::new(),
        },
        offer: PoolOffer {
            pool: "yard:rex-claude".into(),
            template: "rex-claude".into(),
            capabilities: offer_caps,
            affinity: crate::execution::worker::Affinity::Docket,
            max: Some(2),
            egress_profile: None,
            isolation: None,
        },
        charged: 0,
        preparing: 0,
    };
    let mut s = snap_of(vec![]);
    s.pools.push(p.clone());
    let mut d = demand(1, "acme/api", Priority::Interactive);
    d.spec.placement = Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() };
    assert_eq!(eligible_pool(&s, &d, &p), Ok(()));
    let mut full = p.clone();
    full.charged = 2;
    assert_eq!(codes(eligible_pool(&s, &d, &full)), [ReasonCode::NoCapacity]);
    let mut folder = d.clone();
    folder.spec.workspace = WorkspaceSpec::Folder { path: "/x".into() };
    assert!(codes(eligible_pool(&s, &folder, &p)).contains(&ReasonCode::UnsupportedMode), "a sandbox has no folder");
    let mut auto_run = d.clone();
    auto_run.spec.placement = auto();
    assert_eq!(codes(eligible_pool(&s, &auto_run, &p)), [ReasonCode::NotInPool], "auto never spends a sandbox");
}

/// `src/scheduler/` imports `crate::execution` and `sha2` only, and
/// nothing in it keeps time, reaches settings or the clock, or iterates a
/// hash map (whose order would make a plan depend on more than its input).
#[test]
fn the_scheduler_imports_execution_and_sha2_only() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/scheduler");
    let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".rs")).collect();
    names.sort();
    assert!(names.contains(&"mod.rs".to_string()) && names.contains(&"tests.rs".to_string()), "{names:?}");
    for name in &names {
        let src = std::fs::read_to_string(dir.join(name)).unwrap();
        if name == "mod.rs" {
            for line in src.lines().filter(|l| l.trim_start().starts_with("use ")) {
                let path = line.trim_start().trim_start_matches("use ").trim();
                let ok = ["std::collections::", "crate::execution::", "sha2::", "super::"].iter().any(|p| path.starts_with(p));
                assert!(ok, "{name}: {line}");
            }
            assert!(!src.contains("crate::control") && !src.contains("crate::store") && !src.contains("rusqlite") && !src.contains("tokio"), "{name} reaches outside");
        }
        // Built so a test's own words don't trip it.
        for bad in [["std", "::time"], ["Hash", "Map"], ["Hash", "Set"], ["crate::", "settings"], ["crate::", "clock"]] {
            let bad = bad.concat();
            assert!(!src.contains(&bad), "{name} names {bad}");
        }
    }
}

// ---- Properties -------------------------------------------------------------------------

/// A small seeded generator (xorshift), so a failure names its seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// A random fleet and queue: up to 6 workers of 1 to 6 slots (some
/// unlimited, unreachable, draining, held by unknown attempts), two
/// accounts, up to 40 queued runs over 4 projects and 3 roles, some pinned,
/// some declined, some with a locked key.
fn world(seed: u64) -> (Snapshot, Vec<Demand>) {
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let n = 1 + r.below(6) as u8;
    let mut s = snap_of((1..=n).map(|i| worker(i, if r.below(5) == 0 { u32::MAX } else { 1 + r.below(6) as u32 })).collect());
    for c in &mut s.workers {
        if !unlimited(c.slots) {
            c.charged = r.below(u64::from(c.slots) + 1) as u32;
        }
        c.unmanaged = r.below(2) as u32;
        c.reachable = r.below(6) != 0;
        if r.below(8) == 0 {
            c.state = WorkerState::Draining;
        }
        c.preparing = r.below(3) as u32;
        if r.below(3) == 0 {
            c.repos.remove("acme/web");
        }
    }
    s.accounts = vec![
        Account { name: "claude".into(), apps: [AgentApp::ClaudeCode].into(), workers: ["*".to_string()].into(), max: 1 + r.below(10) as u32, charged: r.below(4) as u32 },
        Account { name: "w1".into(), apps: [AgentApp::ClaudeCode].into(), workers: ["w1".to_string()].into(), max: 1 + r.below(3) as u32, charged: 0 },
    ];
    s.locked.insert("git:acme/web:lineage".into());
    s.tuning.max_offers_per_pass = 1 + r.below(64) as u32;
    let repos = ["acme/api", "acme/web", "acme/ops", "acme/docs"];
    let roles = [RoleKind::Agent, RoleKind::Reviewer, RoleKind::Helper];
    let prios = [Priority::Interactive, Priority::Normal, Priority::Background];
    let demand = (0..r.below(40) as u32)
        .map(|k| {
            let repo = repos[r.below(4) as usize];
            let mut d = demand(k + 1, repo, prios[r.below(3) as usize]);
            d.spec.role.kind = roles[r.below(3) as usize];
            d.waited_ms = r.below(3_000_000);
            if r.below(6) == 0 {
                d.spec.placement = Placement::Pin { worker: wid(1 + r.below(u64::from(n) + 1) as u8), requires: BTreeSet::new() };
            }
            if r.below(6) == 0 {
                d.declined.push(Declined { worker: wid(1 + r.below(u64::from(n)) as u8), reason: ReasonCode::DiskLow, permanent: r.below(2) == 0, ago_ms: r.below(1_200_000) });
            }
            if r.below(10) == 0 {
                d.writer_key = Some("git:acme/web:lineage".into());
            }
            d
        })
        .collect();
    (s, demand)
}

/// Over 1,000 seeded worlds: the same input gives the same plan;
/// at most `max_offers_per_pass` offers, and no worker past its slots,
/// its preparation room or an account's permits; an Unknown attempt's
/// slot (it's charged) is never offered; a locked key never takes a slot;
/// a worker in row 0 is never chosen; every offer's candidate passes every
/// row; and nothing eligible is left while an eligible slot stays free
/// (work-conserving).
#[test]
fn plan_properties_over_a_thousand_worlds() {
    for seed in 0..1000u64 {
        let (s, demand) = world(seed);
        let fair = Fair::default();
        let p = plan(&s, &demand, &fair);
        assert_eq!(format!("{p:?}"), format!("{:?}", plan(&s, &demand, &fair)), "seed {seed}: deterministic, the whole plan");
        assert!(p.offers.len() as u32 <= s.tuning.max_offers_per_pass, "seed {seed}: bounded");
        assert_eq!(p.offers.len() + p.waits.len(), demand.len(), "seed {seed}: every run decided");
        let after = after(&s, &p);
        for c in &after.workers {
            let before = s.workers.iter().find(|x| x.worker == c.worker).unwrap();
            if c.charged > before.charged {
                assert!(unlimited(c.slots) || c.charged + c.unmanaged <= c.slots, "seed {seed}: {} past its slots", c.label);
                assert!(unlimited(c.slots) || c.preparing <= s.tuning.max_preparing.max(before.preparing), "seed {seed}: {} prepares too many", c.label);
                assert!(c.state == WorkerState::Active && c.reachable, "seed {seed}: offered to {} ({:?}, reachable {})", c.label, c.state, c.reachable);
            }
        }
        for (a, b) in after.accounts.iter().zip(&s.accounts) {
            assert!(a.charged <= a.max.max(b.charged), "seed {seed}: {} over its max", a.name);
        }
        for o in &p.offers {
            let d = demand.iter().find(|d| d.run == o.run).unwrap();
            assert!(d.writer_key.as_ref().is_none_or(|k| !s.locked.contains(k)), "seed {seed}: a locked key took a slot");
            if let Destination::Worker { worker, .. } = o.to {
                let pinned = matches!(d.spec.placement, Placement::Pin { .. });
                if !pinned && d.declined.iter().any(|x| x.worker == worker && (x.permanent || x.ago_ms < s.tuning.declined_for_ms)) {
                    // Only as the sole candidate passing rows 1 to 11.
                    let others = s.workers.iter().filter(|c| c.worker != worker && rows_1_to_11(&s, d, c).is_empty()).count();
                    assert_eq!(others, 0, "seed {seed}: row 0's worker chosen beside another");
                }
            }
        }
        // Work-conserving: with the budget left, no waiting run is eligible now.
        if (p.offers.len() as u32) < s.tuning.max_offers_per_pass {
            for w in &p.waits {
                let d = demand.iter().find(|d| d.run == w.run).unwrap();
                if w.code == ReasonCode::ProjectCap || matches!(d.spec.placement, Placement::Basic { .. }) {
                    continue;
                }
                let eff = effective(d.spec.priority, d.waited_ms, &after.tuning);
                let rows = static_rows(&after, d);
                let free = rows.iter().any(|(i, f)| f.is_empty() && dynamic_rows(&after, d, *i, eff, &Load::of(&after)).is_empty());
                assert!(!free, "seed {seed}: {} waits ({:?}) with an eligible slot free", w.run, w.code);
            }
        }
    }
}

/// T22: no starvation with spare eligible capacity. Two workers of 2
/// slots, a reserve of 1 each; normal and background runs that never end
/// arrive at once, more than the unreserved slots, and a late interactive
/// run comes at 60 s. Passes run every 30 s. The interactive run places in
/// its pass; each normal run places by its aging bound plus one pass while
/// a reserved slot is free, and so does each background run.
#[test]
fn no_run_waits_past_its_aging_bound_plus_a_pass() {
    let mut s = snap_of(vec![worker(1, 2), worker(2, 2)]);
    let mut queue: Vec<(Demand, u64)> = vec![
        (demand(1, "acme/api", Priority::Normal), 0),
        (demand(2, "acme/api", Priority::Normal), 0),
        (demand(3, "acme/api", Priority::Normal), 0),
        (demand(4, "acme/ops", Priority::Background), 0),
    ];
    s.workers[0].repos.insert("acme/ops".into());
    s.workers[1].repos.insert("acme/ops".into());
    let mut fair = Fair::default();
    let pass = 30_000;
    let mut placed_at: BTreeMap<RunId, u64> = BTreeMap::new();
    for step in 0..100u64 {
        let now = step * pass;
        if now == 60_000 {
            queue.push((demand(100, "acme/web", Priority::Interactive), now));
        }
        let demand: Vec<Demand> = queue.iter().map(|(d, at)| Demand { waited_ms: now - at, ..d.clone() }).collect();
        let p = plan(&s, &demand, &fair);
        for o in &p.offers {
            let Destination::Worker { worker, .. } = o.to else { unreachable!() };
            s.workers.iter_mut().find(|c| c.worker == worker).unwrap().charged += 1;
            placed_at.insert(o.run, now);
        }
        queue.retain(|(d, _)| !p.offers.iter().any(|o| o.run == d.run));
        fair = p.fair;
    }
    assert!(queue.iter().all(|(d, _)| d.run == rid(4)), "all but the background run placed");
    let t = Tuning::default();
    // Two unreserved slots: the first two normal runs at once.
    assert_eq!((placed_at[&rid(1)], placed_at[&rid(2)]), (0, 0));
    // The late interactive run takes a reserved slot in the pass it arrives.
    assert_eq!(placed_at[&rid(100)], 60_000);
    // The third normal run takes the last reserved slot once it counts as interactive.
    assert!(placed_at[&rid(3)] <= t.normal_ages_ms + pass, "normal waited {}", placed_at[&rid(3)]);
    // Nothing left for the background run: every slot is taken by runs that
    // never end, so there's no spare eligible capacity, and it waits on.
    assert!(placed_at.get(&rid(4)).is_none_or(|at| *at >= t.background_ages_ms));
}

/// T22 again, with spare capacity: a background run alone behind the
/// reserve places by its aging bound (30 min to normal, 40 to interactive)
/// plus one pass.
#[test]
fn a_background_run_ages_into_the_reserve() {
    let mut s = snap_of(vec![worker(1, 2)]);
    s.workers[0].charged = 1;
    let d = demand(1, "acme/api", Priority::Background);
    let t = Tuning::default();
    let pass = 30_000;
    let mut at = None;
    for step in 0..200u64 {
        let now = step * pass;
        let p = plan(&s, &[Demand { waited_ms: now, ..d.clone() }], &Fair::default());
        if !p.offers.is_empty() {
            at = Some(now);
            break;
        }
        assert_eq!(p.waits[0].code, ReasonCode::InteractiveReserve, "at {now}");
    }
    let at = at.expect("placed");
    assert!(at >= t.background_ages_ms + t.normal_ages_ms && at <= t.background_ages_ms + t.normal_ages_ms + pass, "placed at {at}");
}

/// The words for a wait, by code.
#[test]
fn waits_say_why_in_section_18_10s_words() {
    let mut s = snap_of(vec![worker(1, 4), worker(2, 4)]);
    let mut d = demand(1, "acme/ops", Priority::Interactive);
    let one = |s: &Snapshot, d: &Demand| plan(s, std::slice::from_ref(d), &Fair::default()).waits.into_iter().next().map(|w| (w.code, w.text));
    assert_eq!(one(&s, &d), Some((ReasonCode::NoSource, "Waiting · no worker has acme/ops checked out".into())));
    d = demand(1, "acme/api", Priority::Interactive);
    d.spec.agent.app = AgentApp::Codex;
    assert_eq!(one(&s, &d), Some((ReasonCode::MissingAgent, "Waiting · no worker has Codex".into())));
    d = demand(1, "acme/api", Priority::Interactive);
    d.spec.placement = Placement::Auto { requires: ["rust".to_string()].into() };
    assert_eq!(one(&s, &d), Some((ReasonCode::MissingTool, "Waiting · no worker has rust".into())));
    d = demand(1, "acme/api", Priority::Normal);
    s.workers[0].charged = 3;
    s.workers[1].charged = 4;
    assert_eq!(one(&s, &d), Some((ReasonCode::InteractiveReserve, "Waiting · w1's last free slot is kept for interactive work (this run counts as interactive in 10 min)".into())));
    s.workers[0].charged = 4;
    // Both full: each listed, by rank (the tie decides between equals).
    let order = if tie(d.run, wid(2).0) < tie(d.run, wid(1).0) { "w2 4 of 4, w1 4 of 4" } else { "w1 4 of 4, w2 4 of 4" };
    assert_eq!(one(&s, &d), Some((ReasonCode::NoCapacity, format!("Waiting · no free slot: {order}"))));
    s.workers[0].charged = 0;
    s.workers[0].preparing = 4;
    s.workers[1].reachable = false;
    d.spec.priority = Priority::Interactive;
    assert_eq!(one(&s, &d), Some((ReasonCode::PreparingFull, "Waiting · w1 is preparing 4 runs already".into())));
    s.workers[0].preparing = 0;
    s.workers[0].disk_free_mb = Some(512);
    assert_eq!(one(&s, &d), Some((ReasonCode::DiskLow, "Waiting · w1 is low on disk (512 MB free)".into())));
    s.workers[0].reachable = false;
    s.workers[0].disk_free_mb = None;
    assert_eq!(one(&s, &d).unwrap().1, format!("Waiting · {} isn't reporting", if tie(d.run, wid(1).0) < tie(d.run, wid(2).0) { "w1" } else { "w2" }));
    assert_eq!(one(&snap_of(vec![]), &d), Some((ReasonCode::NoEligibleWorker, "Waiting · no worker can take it now".into())));
    let mut locked = snap_of(vec![worker(1, 4)]);
    locked.locked.insert("k".into());
    d.writer_key = Some("k".into());
    assert_eq!(one(&locked, &d), Some((ReasonCode::WorkspaceLocked, "Waiting · its workspace is still held by an earlier attempt".into())));
    let mut pool = demand(1, "acme/api", Priority::Interactive);
    let mut ps = snap_of(vec![worker(1, 4)]);
    ps.workers[0].grant.pools.clear();
    ps.host_pools.insert("gpu".into(), HostPool { name: "gpu".into(), generation: 1, revision: 1, projects: BTreeSet::new(), roles: BTreeSet::new() });
    pool.spec.placement = Placement::Pool { pool: "gpu".into(), requires: BTreeSet::new() };
    assert_eq!(one(&ps, &pool), Some((ReasonCode::NotInPool, "Waiting · no worker in pool gpu can take it".into())));
}

/// `os_mismatch`'s words name the platform
/// requirement that fails on the candidate, not the first in the list.
/// (At `35b5e4a`, `arch:aarch64` and `os:linux` on a macOS arm64 worker
/// said "no worker has aarch64".)
#[test]
fn os_mismatch_names_the_requirement_that_fails() {
    let s = snap_of(vec![worker(1, 4)]);
    let mut d = demand(1, "acme/api", Priority::Interactive);
    d.spec.placement = Placement::Auto { requires: ["arch:aarch64".to_string(), "os:linux".to_string()].into() };
    let p = plan(&s, std::slice::from_ref(&d), &Fair::default());
    assert_eq!((p.waits[0].code, p.waits[0].text.as_str()), (ReasonCode::OsMismatch, "Waiting · no worker has linux"));
    d.spec.placement = Placement::Auto { requires: ["arch:x86_64".to_string(), "os:macos".to_string()].into() };
    let p = plan(&s, std::slice::from_ref(&d), &Fair::default());
    assert_eq!(p.waits[0].text, "Waiting · no worker has x86_64");
}

/// The preview where it would start says one line: the worker,
/// the placement note's words, and the room it has.
#[test]
fn a_preview_says_where_it_would_start_and_the_room_there() {
    let mut s = snap_of(vec![worker(1, 4)]);
    s.workers[0].charged = 1;
    let p = preview(&s, &demand(1, "acme/api", Priority::Interactive), &Fair::default());
    assert_eq!((p.stage, p.code, p.text.as_str()), (Stage::Queue, None, "Would start on w1 · the only worker · checkout here · 3 of 4 free"));
    let open = snap_of(vec![worker(1, u32::MAX)]);
    assert_eq!(preview(&open, &demand(1, "acme/api", Priority::Interactive), &Fair::default()).text, "Would start on w1 · the only worker · checkout here · no slot limit");
}

/// X6: `Placement::Auto` and host pools never place onto a sandbox worker
/// (or a provider pool); only explicit `Placement::Pool { pool: "<p>:<t>" }`
/// places onto a provider pool.
#[test]
fn auto_and_host_pool_never_place_onto_sandbox_worker() {
    let mut sbx = worker(1, 1);
    sbx.kind = WorkerKind::Sandbox;
    sbx.grant.trust = TrustClass::Sandbox;
    sbx.grant.pools.insert("mac".into());
    let mut s = snap_of(vec![sbx]);
    s.host_pools.insert("mac".into(), HostPool { name: "mac".into(), generation: 1, revision: 1, projects: BTreeSet::new(), roles: BTreeSet::new() });
    let d_auto = demand(1, "acme/api", Priority::Interactive);
    let p_auto = plan(&s, std::slice::from_ref(&d_auto), &Fair::default());
    assert!(p_auto.offers.is_empty(), "Auto must never place onto a sandbox worker: {:?}", p_auto.offers);
    let mut d_pool = demand(2, "acme/api", Priority::Interactive);
    d_pool.spec.placement = Placement::Pool { pool: "mac".into(), requires: BTreeSet::new() };
    let p_pool = plan(&s, std::slice::from_ref(&d_pool), &Fair::default());
    assert!(p_pool.offers.is_empty(), "Host pool must never place onto a sandbox worker: {:?}", p_pool.offers);
    assert!(!any_other(&s.workers, &s.host_pools, &d_auto.spec, &BTreeSet::new()), "sandbox worker is not another Auto candidate");
}

/// `plan` places an explicit `Placement::Pool { pool: "yard:rex-claude" }`
/// run onto `Destination::Pool`, charges `pool_charged` and `pool_preparing` across
/// offers in a pass, and never matches a provider pool on `Placement::Auto`.
#[test]
fn plan_places_onto_provider_pool_never_auto() {
    let provider = ProviderId(wid(9).0);
    let mut caps = worker(1, 1).caps.unwrap();
    caps.workspace.bundles = true;
    caps.workspace.local_clone = false;
    caps.workspace.folder = false;
    caps.workspace.repos.clear();
    let pool = PoolCandidate {
        provider,
        label: "yard".into(),
        pool: "yard:rex-claude".into(),
        state: WorkerState::Active,
        reachable: true,
        grant: Grant {
            revision: 1,
            projects: ["acme/*".into()].into(),
            roles: [RoleKind::Agent].into(),
            pools: ["yard:rex-claude".into()].into(),
            max_slots: 0,
            trust: TrustClass::Sandbox,
            labels: BTreeSet::new(),
        },
        offer: PoolOffer {
            pool: "yard:rex-claude".into(),
            template: "rex-claude".into(),
            capabilities: caps,
            affinity: crate::execution::worker::Affinity::Docket,
            max: Some(2),
            egress_profile: None,
            isolation: None,
        },
        charged: 0,
        preparing: 0,
    };
    let mut s = snap_of(vec![]);
    s.pools.push(pool);
    // Auto never places onto a provider pool.
    let d_auto = demand(1, "acme/api", Priority::Interactive);
    let p_auto = plan(&s, std::slice::from_ref(&d_auto), &Fair::default());
    assert!(p_auto.offers.is_empty(), "Auto must never place onto a provider pool");
    // Explicit pool placement places up to `max = 2`, 3rd waits NoCapacity.
    let mk = |n: u32| {
        let mut d = demand(n, "acme/api", Priority::Interactive);
        d.spec.placement = Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() };
        d
    };
    let ds = vec![mk(10), mk(11), mk(12)];
    let p = plan(&s, &ds, &Fair::default());
    assert_eq!(p.offers.len(), 2, "two offers fit max=2: {:?}", p.offers);
    assert!(p.offers.iter().all(|o| o.to == Destination::Pool { provider, pool: "yard:rex-claude".into() }));
    assert!(!p.offers[0].note.codes.contains(&ReasonCode::Pinned), "provider pool placement note must not carry Pinned code: {:?}", p.offers[0].note);
    assert_eq!(p.waits.len(), 1);
    assert_eq!(p.waits[0].code, ReasonCode::FairShare, "3rd run lost the 2 slots to earlier runs this pass");
    // Next pass (against the snapshot after pass 1): 3rd run waits NoCapacity.
    let s2 = after(&s, &p);
    let p2 = plan(&s2, &ds[2..], &p.fair);
    assert!(p2.offers.is_empty());
    assert_eq!(p2.waits[0].code, ReasonCode::NoCapacity);
}

#[test]
fn opt_in_auto_pools_placement_ranking_and_exclusions() {
    let provider = ProviderId(wid(9).0);
    let mut linux_caps = worker(1, 1).caps.unwrap();
    linux_caps.os = "linux".into();
    linux_caps.arch = "aarch64".into();
    linux_caps.tools = ["git".into(), "node".into(), "gvisor".into()].into();
    linux_caps.workspace = WorkspaceCaps {
        folder: false,
        modes: [IsolationMode::Isolated, IsolationMode::Blind, IsolationMode::Writable].into(),
        local_clone: false,
        bundles: true,
        repos: BTreeSet::new(),
    };
    linux_caps.ephemeral = true;
    let yard_pool = PoolCandidate {
        provider,
        label: "yard".into(),
        pool: "yard:rex".into(),
        state: WorkerState::Active,
        reachable: true,
        grant: Grant {
            revision: 1,
            projects: ["acme/*".into()].into(),
            roles: [RoleKind::Agent, RoleKind::Reviewer, RoleKind::Checker, RoleKind::Builder].into(),
            pools: ["yard:rex".into()].into(),
            max_slots: 0,
            trust: TrustClass::Sandbox,
            labels: BTreeSet::new(),
        },
        offer: PoolOffer {
            pool: "yard:rex".into(),
            template: "rex".into(),
            capabilities: linux_caps,
            affinity: crate::execution::worker::Affinity::Docket,
            max: Some(2),
            egress_profile: None,
            isolation: None,
        },
        charged: 0,
        preparing: 0,
    };
    let mut mac = worker(1, 2);
    mac.label = "studio".into();
    if let Some(c) = mac.caps.as_mut() {
        c.os = "macos".into();
        c.tools.insert("xcode".into());
        c.tools.insert("macos".into());
        c.workspace.modes.insert(IsolationMode::Blind);
    }

    // 1. Default-off (`auto_pools` empty): `--auto` NEVER places onto a provider pool even when no host exists.
    let mut s_empty = snap_of(vec![]);
    s_empty.pools.push(yard_pool.clone());
    let d1 = demand(1, "acme/api", Priority::Interactive);
    let p_off = plan(&s_empty, std::slice::from_ref(&d1), &Fair::default());
    assert!(p_off.offers.is_empty(), "default-off auto_pools must never place on provider pool");
    assert_eq!(codes(eligible_pool(&s_empty, &d1, &yard_pool)), [ReasonCode::NotInPool]);
    assert!(!any_other_with_pools(&[], &BTreeMap::new(), &s_empty.pools, &BTreeSet::new(), &d1.spec, &BTreeSet::new()));

    // 2. Opted in (`execution.auto_pools = ["yard:rex"]`):
    //    Non-blind runs prefer eligible Mac workers with free slots first, spilling over to yard:rex when Mac is full.
    let mut s_opt = snap_of(vec![mac.clone()]);
    s_opt.pools.push(yard_pool.clone());
    s_opt.auto_pools.insert("yard:rex".into());

    let ds_spill = vec![demand(10, "acme/api", Priority::Interactive), demand(11, "acme/api", Priority::Interactive), demand(12, "acme/api", Priority::Interactive)];
    let p_spill = plan(&s_opt, &ds_spill, &Fair::default());
    assert_eq!(p_spill.offers.len(), 3, "2 on Mac + 1 spillover to yard:rex: {:?}", p_spill.offers);
    assert!(matches!(p_spill.offers[0].to, Destination::Worker { worker, .. } if worker == mac.worker));
    assert!(matches!(p_spill.offers[1].to, Destination::Worker { worker, .. } if worker == mac.worker));
    assert_eq!(p_spill.offers[2].to, Destination::Pool { provider, pool: "yard:rex".into() });

    // `explain()` and `preview()` show both Mac and opted-in pool candidates cleanly.
    let ex_spill = explain(&s_opt, &ds_spill, &Fair::default(), ds_spill[2].run);
    assert!(ex_spill.candidates.iter().any(|c| c.kind == "worker" && c.label == "studio"));
    assert!(ex_spill.candidates.iter().any(|c| c.kind == "pool" && c.label == "yard:rex" && c.chosen));

    // 3. Blind runs prefer opted-in isolated gVisor provider pool OVER host Mac even when Mac has free slots!
    let mut d_blind = demand(20, "acme/api", Priority::Normal);
    d_blind.spec.role.kind = RoleKind::Reviewer;
    if let WorkspaceSpec::Git { mode, .. } = &mut d_blind.spec.workspace {
        *mode = IsolationMode::Blind;
    }
    let p_blind = plan(&s_opt, std::slice::from_ref(&d_blind), &Fair::default());
    assert_eq!(p_blind.offers.len(), 1);
    assert_eq!(p_blind.offers[0].to, Destination::Pool { provider, pool: "yard:rex".into() }, "Blind run must prefer isolated gVisor pool over host Mac");
    let pv_blind = preview(&s_opt, &d_blind, &Fair::default());
    assert!(pv_blind.candidates.iter().any(|c| c.kind == "pool" && c.label == "yard:rex" && c.chosen), "preview marks gVisor pool chosen: {pv_blind:?}");
    assert!(pv_blind.candidates.iter().any(|c| c.kind == "worker" && c.label == "studio" && !c.chosen), "preview still lists host Mac candidate: {pv_blind:?}");

    // 4. `--requires os:macos`, `--requires macos`, and `--requires xcode` exclude the Linux Yard pool!
    let mut s_pool_only = snap_of(vec![]);
    s_pool_only.pools.push(yard_pool.clone());
    s_pool_only.auto_pools.insert("yard:rex".into());
    for (req, want) in [("os:macos", ReasonCode::OsMismatch), ("macos", ReasonCode::MissingTool), ("xcode", ReasonCode::MissingTool)] {
        let mut d_req = demand(30, "acme/api", Priority::Interactive);
        d_req.spec.placement = Placement::Auto { requires: [req.to_string()].into() };
        let p_req = plan(&s_pool_only, std::slice::from_ref(&d_req), &Fair::default());
        assert!(p_req.offers.is_empty(), "--requires {req} must exclude Linux yard:rex");
        assert_eq!(p_req.waits[0].code, want, "--requires {req}");
    }

    // 5. Per-repo `auto_pools` override:
    //    - Repo opts IN when global is empty -> places on yard:rex.
    let mut d_repo_in = demand(40, "acme/api", Priority::Interactive);
    d_repo_in.auto_pools = Some(["yard:rex".into()].into());
    let p_repo_in = plan(&s_empty, std::slice::from_ref(&d_repo_in), &Fair::default());
    assert_eq!(p_repo_in.offers.len(), 1);
    assert_eq!(p_repo_in.offers[0].to, Destination::Pool { provider, pool: "yard:rex".into() });
    //    - Repo opts OUT (`Some(empty)`) when global has yard:rex -> never places on yard:rex.
    let mut d_repo_out = demand(41, "acme/api", Priority::Interactive);
    d_repo_out.auto_pools = Some(BTreeSet::new());
    let p_repo_out = plan(&s_pool_only, std::slice::from_ref(&d_repo_out), &Fair::default());
    assert!(p_repo_out.offers.is_empty(), "per-repo empty auto_pools must opt out of global execution.auto_pools");

    // 6. `any_other_with_pools()` sees opted-in provider pool as another candidate when host workers are excluded.
    assert!(any_other_with_pools(&[mac.clone()], &BTreeMap::new(), &s_opt.pools, &s_opt.auto_pools, &d1.spec, &[mac.worker].into()));
    assert!(!any_other_with_pools(&[mac.clone()], &BTreeMap::new(), &s_opt.pools, &BTreeSet::new(), &d1.spec, &[mac.worker].into()));

    // 7. `placement::targets()` marks Auto reachable when an opted-in provider pool is active & reachable even with zero host workers.
    let t_off = crate::control::placement::targets(&s_empty, None, false);
    assert!(!t_off.targets[0].reachable, "Auto unreachable with no workers and no auto_pools");
    let t_on = crate::control::placement::targets(&s_pool_only, None, false);
    assert!(t_on.targets[0].reachable, "Auto reachable with opted-in active provider pool");
}
