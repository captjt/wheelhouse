use super::*;
use crate::hub::test_core;
use std::sync::Arc;

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn set(xs: &[&str]) -> BTreeSet<String> {
    xs.iter().map(|x| x.to_string()).collect()
}

fn said(on: bool, since: Option<i64>) -> PeerSaid {
    let mut s = PeerSaid::new();
    s.insert(Ctl::Review, Said { on, since });
    s.insert(Ctl::Build, Said::default());
    s
}

fn view(node: &str, heard: Option<i64>, s: Option<std::result::Result<PeerSaid, String>>) -> View {
    View { node: node.into(), name: node.into(), heard, said_at: heard, said: s, asleep_at: None }
}

/// A config folder of the test's own, with a review config listing one
/// repo, in place of `~/.config/wheelhouse`. Set while the caller holds
/// `settings::ENV_LOCK`; put back when the guard drops.
fn stand_in_config(tag: &str) -> (crate::hub::TestDir, crate::settings::EnvGuard) {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-ctl-{tag}-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    let cfg = dir.0.join("cfg");
    std::fs::create_dir_all(dir.0.join("api/.git")).unwrap();
    std::fs::create_dir_all(&cfg).unwrap();
    let review = cfg.join("review.lua");
    std::fs::write(&review, format!("return {{ repos = {{ [\"acme/api\"] = {{ checkout = {:?} }} }} }}\n", dir.0.join("api").display().to_string())).unwrap();
    let env = crate::settings::EnvGuard::set(&[
        ("WH_CONFIG", Some(&cfg)),
        ("WH_SETTINGS", Some(&cfg.join("settings.json"))),
        ("WH_REVIEW_CONFIG", Some(&review)),
        ("WH_BUILD_CONFIG", Some(&cfg.join("build.lua"))),
    ]);
    (dir, env)
}

// ---- what a peer says ----

/// An older build says nothing of controllers: all off. What's there is
/// checked: out of shape can't be read, and never counts as off.
#[test]
fn a_peers_controllers_are_read_strictly() {
    let none = read_said(None).unwrap();
    assert!(Ctl::ALL.iter().all(|c| !none[c].on));
    let ok = read_said(Some(&json!({ "review": { "on": true, "since": 5 }, "build": { "on": false, "since": null } }))).unwrap();
    assert_eq!(ok[&Ctl::Review], Said { on: true, since: Some(5) });
    assert_eq!(ok[&Ctl::Build], Said { on: false, since: None });
    // A controller it doesn't name: off, as an older build's.
    assert!(!read_said(Some(&json!({ "review": { "on": false } }))).unwrap()[&Ctl::Build].on);
    for bad in [
        json!([]),
        json!("on"),
        json!({ "review": { "on": "yes" } }),
        json!({ "review": {} }),
        json!({ "review": { "on": true, "since": -1 } }),
        json!({ "review": { "on": true, "since": 1.5 } }),
        json!({ "review": { "on": true, "since": i64::MAX } }),
    ] {
        assert!(read_said(Some(&bad)).is_err(), "{bad}");
    }
}

/// What the presence loop keeps: an answer it couldn't read is unread, not off.
#[test]
fn an_unreadable_answer_is_kept_as_unread() {
    let mut core = test_core();
    keep_said(&mut core, "studio", None);
    assert!(matches!(core.link.presence["studio"].controllers, Some(Err(_))));
    keep_said(&mut core, "studio", Some(&json!({ "node": "studio" })));
    assert!(matches!(&core.link.presence["studio"].controllers, Some(Ok(s)) if !s[&Ctl::Review].on));
    keep_said(&mut core, "studio", Some(&json!({ "controllers": { "review": { "on": 1 } } })));
    assert!(matches!(core.link.presence["studio"].controllers, Some(Err(_))));
}

// ---- who runs it ----

#[test]
fn with_no_peer_it_runs() {
    assert_eq!(decide(Ctl::Review, "mbp", None, &[], 1_000_000), Gate::Run);
}

/// Both on: the later turn-on runs; the same time goes to the lower node
/// id; a time beats none.
#[test]
fn both_on_the_later_turn_on_runs() {
    let now = 10_000_000;
    let at = Some(now - 1000);
    let peer = |since| [view("studio", at, Some(Ok(said(true, since))))];
    assert!(matches!(decide(Ctl::Review, "mbp", Some(100), &peer(Some(200)), now), Gate::Yield(w) if w.contains("studio runs it") && w.contains("wh review on")));
    assert_eq!(decide(Ctl::Review, "mbp", Some(300), &peer(Some(200)), now), Gate::Run);
    assert!(matches!(decide(Ctl::Review, "mbp", None, &peer(Some(1)), now), Gate::Yield(_)));
    assert_eq!(decide(Ctl::Review, "mbp", Some(1), &peer(None), now), Gate::Run);
    // The same time: the lower node id runs.
    assert!(matches!(decide(Ctl::Review, "studio", Some(5), &[view("mbp", at, Some(Ok(said(true, Some(5)))))], now), Gate::Yield(w) if w.contains("its node id comes first")));
    assert_eq!(decide(Ctl::Review, "mbp", Some(5), &[view("studio", at, Some(Ok(said(true, Some(5)))))], now), Gate::Run);
    // Off there: runs here.
    assert_eq!(decide(Ctl::Review, "mbp", None, &[view("studio", at, Some(Ok(said(false, Some(9_999_999)))))], now), Gate::Run);
    // Another controller on there doesn't hold this one.
    assert_eq!(decide(Ctl::Build, "mbp", None, &peer(Some(200)), now), Gate::Run);
}

/// Not heard from in 30 s: asked live first, unless a call just now didn't
/// connect (asleep). What it said that didn't read holds.
#[test]
fn a_quiet_peer_is_asked_and_an_unread_one_holds() {
    let now = 10_000_000;
    let stale = Some(now - presence::SILENT_MS - 1);
    assert_eq!(decide(Ctl::Review, "mbp", None, &[view("studio", stale, Some(Ok(said(false, None))))], now), Gate::Ask("studio".into()));
    assert_eq!(decide(Ctl::Review, "mbp", None, &[view("studio", None, None)], now), Gate::Ask("studio".into()));
    let mut asleep = view("studio", stale, Some(Ok(said(true, Some(now)))));
    asleep.asleep_at = Some(now - 1000);
    assert_eq!(decide(Ctl::Review, "mbp", None, &[asleep.clone()], now), Gate::Run);
    // Heard 5 s ago, but a connect failed since (it just stopped): asleep.
    let mut stopped = view("studio", Some(now - 5000), Some(Ok(said(true, Some(now)))));
    stopped.asleep_at = Some(now - 1000);
    assert_eq!(decide(Ctl::Review, "mbp", None, &[stopped], now), Gate::Run);
    // Asleep long ago: asked again.
    asleep.asleep_at = Some(now - presence::SILENT_MS - 5);
    assert_eq!(decide(Ctl::Review, "mbp", None, &[asleep], now), Gate::Ask("studio".into()));
    // Heard, but what it said is old: asked.
    let mut old = view("studio", Some(now - 10), Some(Ok(said(false, None))));
    old.said_at = stale;
    assert_eq!(decide(Ctl::Review, "mbp", None, &[old], now), Gate::Ask("studio".into()));
    assert!(matches!(decide(Ctl::Review, "mbp", None, &[view("studio", Some(now - 10), Some(Err("x".into())))], now), Gate::Hold(w) if w.contains("can't read")));
}

// ---- the hand-over ----

fn row(repo: &str, pr: i64, state: &str) -> Value {
    json!({ "repo": repo, "pr": pr, "state": state, "round": 2, "head": SHA, "reviewed_head": SHA, "requested_at": "2026-12-01T10:00:00Z", "posted_at": "2026-12-01T11:00:00Z", "trigger": "request", "verdict": "APPROVE", "docket": "D-41" })
}

/// Every field of a handed-over row is checked; a repo this Mac doesn't
/// review is refused.
#[test]
fn a_row_is_checked_field_by_field() {
    let repos = set(&["acme/api"]);
    let r = read_row(&row("acme/api", 7, "posted"), &repos).unwrap();
    assert_eq!((r.repo.as_str(), r.pr, r.round, r.docket.as_deref()), ("acme/api", 7, 2, Some("D-41")));
    assert!(read_row(&row("acme/web", 7, "posted"), &repos).is_err());
    assert!(read_row(&row("acme/api", 7, "reviewing"), &repos).is_err());
    assert!(read_row(&row("acme/api", 0, "queued"), &repos).is_err());
    for (k, bad) in [
        ("head", json!("ABCDEF")),
        ("head", json!("../../x")),
        ("round", json!(-1)),
        ("requested_at", json!("yesterday")),
        ("trigger", json!("rm -rf")),
        ("verdict", json!("approve\u{1b}[2J")),
        ("docket", json!("../D-1")),
        ("docket", json!(7)),
        ("repo", json!("acme/../api")),
    ] {
        let mut v = row("acme/api", 7, "posted");
        v[k] = bad.clone();
        assert!(read_row(&v, &set(&["acme/api", "acme/../api"])).is_err(), "{k}: {bad}");
    }
}

fn handed(on: bool, rows: Vec<Value>) -> Value {
    json!({ "v": HANDOVER_V, "controller": "review", "node": "mbp", "on": on, "since": 1, "in_flight": [], "uncovered": [], "ready": !on, "rows": rows })
}

/// A hand-over is refused whole: on there, rounds in flight, repos this Mac
/// wouldn't review (unless --drop-repos), a bad row, a row twice.
#[test]
fn a_handover_is_taken_whole_or_not_at_all() {
    let (repos, teams) = (set(&["acme/api"]), set(&[]));
    let read = |v: &Value, o: Opts| read_handover(Ctl::Review, "studio", "mbp", "mbp", v, &repos, &teams, o);
    let t = read(&handed(false, vec![row("acme/api", 7, "posted"), row("acme/api", 8, "queued")]), Opts::default()).unwrap();
    assert_eq!((t.from.as_deref(), t.rows.len()), (Some("mbp"), 2));

    let e = read(&handed(true, vec![]), Opts::default()).unwrap_err().to_string();
    assert!(e.contains("Review is on at mbp") && e.contains("wh review off"), "{e}");

    let mut busy = handed(false, vec![]);
    busy["in_flight"] = json!([{ "repo": "acme/api", "pr": 9, "round": 3 }]);
    busy["ready"] = json!(false);
    let e = read(&busy, Opts::default()).unwrap_err().to_string();
    assert!(e.contains("round 3 of acme/api#9") && e.contains("a round is in flight on mbp"), "{e}");

    let mut wide = handed(false, vec![row("acme/api", 7, "posted")]);
    wide["uncovered"] = json!([{ "repo": "acme/web", "prs": 3 }, { "repo": "acme/docs", "prs": 0 }]);
    let e = read(&wide, Opts::default()).unwrap_err().to_string();
    assert!(e.contains("not reviewed at studio: acme/web (3 open PRs), acme/docs") && e.contains("studio's review config") && e.contains("--drop-repos"), "{e}");
    let t = read(&wide, Opts { drop_repos: true, ..Default::default() }).unwrap();
    assert_eq!(t.dropped, vec!["acme/web (3 open PRs)".to_string(), "acme/docs".into()]);

    let e = read(&handed(false, vec![row("acme/api", 7, "posted"), row("acme/web", 1, "posted")]), Opts::default()).unwrap_err().to_string();
    assert!(e.contains("nothing was taken"), "{e}");
    let e = read(&handed(false, vec![row("acme/api", 7, "posted"), row("acme/api", 7, "queued")]), Opts::default()).unwrap_err().to_string();
    assert!(e.contains("twice"), "{e}");
    let too_many: Vec<Value> = (1..=MAX_ROWS as i64 + 1).map(|n| row("acme/api", n, "posted")).collect();
    assert!(read(&handed(false, too_many), Opts::default()).is_err());
    // Another Mac's hand-over, or another controller's: not this one.
    let mut other = handed(false, vec![]);
    other["node"] = json!("laptop");
    assert!(read(&other, Opts::default()).is_err());
}

/// Build's hand-over: queued Builds and waiting offers refuse it; repos and
/// teams this Mac wouldn't take in are named; keys are checked.
#[test]
fn builds_handover_names_what_it_wouldnt_take_in() {
    let (repos, teams) = (set(&["acme/api"]), set(&["ENG"]));
    let base = || json!({ "v": HANDOVER_V, "controller": "build", "node": "mbp", "on": false, "queued": [], "offers": 0, "uncovered": [], "uncovered_teams": [], "ready": true, "keys": ["ENG-12", "acme/api#4"] });
    let read = |v: &Value, o: Opts| read_handover(Ctl::Build, "studio", "mbp", "mbp", v, &repos, &teams, o);
    assert_eq!(read(&base(), Opts::default()).unwrap().keys, vec!["ENG-12".to_string(), "acme/api#4".into()]);
    let mut q = base();
    q["queued"] = json!([{ "docket": "D-9", "key": "ENG-1" }]);
    assert!(read(&q, Opts::default()).unwrap_err().to_string().contains("1 Build is queued on mbp (D-9)"));
    let mut o = base();
    o["offers"] = json!(2);
    assert!(read(&o, Opts::default()).unwrap_err().to_string().contains("2 Linear offers wait for your answer on mbp"));
    let mut u = base();
    u["uncovered"] = json!([{ "repo": "acme/web" }]);
    u["uncovered_teams"] = json!(["OPS"]);
    let e = read(&u, Opts::default()).unwrap_err().to_string();
    assert!(e.contains("not taken in at studio: acme/web, Linear team OPS") && e.contains("build.lua"), "{e}");
    for bad in ["OPS-1", "acme/web#1", "ENG-x", "acme/api#0", "rm -rf /"] {
        let mut k = base();
        k["keys"] = json!([bad]);
        assert!(read(&k, Opts::default()).is_err(), "{bad}");
    }
}

fn review_cfg(core: &mut Core, repos: &[&str]) {
    let r: serde_json::Map<String, Value> = repos.iter().map(|r| (r.to_string(), json!({ "checkout": "/src/x" }))).collect();
    let cfg = crate::review::config::from_value("/x".into(), json!({ "repos": r })).unwrap();
    core.review.config = Some((Arc::new(cfg), None, None));
}

fn put(core: &mut Core, p: &Pr, docket: Option<&str>) {
    core.store.put_review_pr(&p.key(), &p.repo, p.pr, docket, &serde_json::to_string(p).unwrap()).unwrap();
}

fn pr(repo: &str, n: i64, state: &str, round: i64) -> Pr {
    let mut p = Pr::new(repo, n);
    p.state = state.into();
    p.round = round;
    p.head = Some(SHA.into());
    p.requested_at = Some("2026-12-01T10:00:00Z".into());
    p
}

/// The Mac giving it up: rows only when it's off and drained, only for the
/// repos asked, never a round in progress or history; what the peer
/// wouldn't cover named with its open PRs.
#[test]
fn the_giver_hands_over_only_what_the_peer_covers() {
    let mut core = test_core();
    review_cfg(&mut core, &["acme/api", "acme/web", "acme/docs"]);
    let mut a = pr("acme/api", 1, "posted", 2);
    a.history.push(json!({ "round": 1, "secret": "notes" }));
    put(&mut core, &a, None);
    put(&mut core, &pr("acme/api", 2, "queued", 0), None);
    put(&mut core, &pr("acme/api", 3, "merged", 4), None);
    for n in 1..=3 {
        put(&mut core, &pr("acme/web", n, "queued", 0), None);
    }
    let asked = set(&["acme/api", "acme/other"]);
    let v = handover(&core, Ctl::Review, &asked, &set(&[])).unwrap();
    assert_eq!(v["ready"], true);
    let rows = v["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows.iter().all(|r| r["repo"] == "acme/api" && r.get("history").is_none() && r.get("title").is_none()));
    assert_eq!(v["uncovered"], json!([{ "repo": "acme/docs", "prs": 0 }, { "repo": "acme/web", "prs": 3 }]));
    // What it hands over reads back at the receiver, but for what it doesn't cover.
    let e = read_handover(Ctl::Review, "studio", "", "mbp", &v, &asked, &set(&[]), Opts::default()).unwrap_err().to_string();
    assert!(e.contains("acme/web (3 open PRs)"), "{e}");

    // A round in flight, or Review on: the facts, never rows.
    put(&mut core, &pr("acme/api", 4, "reviewing", 1), None);
    let v = handover(&core, Ctl::Review, &asked, &set(&[])).unwrap();
    assert_eq!((v["ready"].clone(), v.get("rows").is_none(), v["in_flight"].as_array().unwrap().len()), (json!(false), true, 1));
    core.store.meta_set("review.enabled", "1").unwrap();
    assert_eq!(handover(&core, Ctl::Review, &asked, &set(&[])).unwrap()["on"], true);
}

/// More than a hand-over carries: nothing is handed over, and the Mac
/// taking it says so; never the first 5,000 and the rest dropped unsaid.
#[test]
fn past_the_cap_nothing_is_handed_over() {
    let mut core = test_core();
    core.store.meta_set("build.paused", "1").unwrap();
    let keys: Vec<String> = (1..=MAX_ROWS + 1).map(|n| format!("acme/api#{n}")).collect();
    core.store.meta_set("build.linear.handled", &serde_json::to_string(&keys).unwrap()).unwrap();
    let asked = set(&["acme/api"]);
    let v = handover(&core, Ctl::Build, &asked, &set(&[])).unwrap();
    assert_eq!((v["ready"].clone(), v.get("keys").is_none(), v["too_many"].as_u64()), (json!(false), true, Some(MAX_ROWS as u64 + 1)));
    let e = read_handover(Ctl::Build, "studio", "", "mbp", &v, &asked, &set(&[]), Opts::default()).unwrap_err().to_string();
    assert!(e.contains("more than a hand-over carries") && e.contains("nothing was taken"), "{e}");
    // At the cap: all of them.
    core.store.meta_set("build.linear.handled", &serde_json::to_string(&keys[..MAX_ROWS]).unwrap()).unwrap();
    let v = handover(&core, Ctl::Build, &asked, &set(&[])).unwrap();
    assert_eq!(v["keys"].as_array().map(Vec::len), Some(MAX_ROWS));
}

/// The Mac taking it: a new row says where it came from and opens no docket
/// yet; one it had is taken only when newer, its round's leftovers cleared.
#[test]
fn the_receiver_takes_new_rows_and_newer_ones() {
    let mut core = test_core();
    let mut older = pr("acme/api", 2, "posted", 1);
    older.phase = Some("checker".into());
    older.posted_at = Some("2026-11-01T00:00:00Z".into());
    put(&mut core, &older, None);
    let mut newer_here = pr("acme/api", 3, "posted", 9);
    newer_here.extra.insert("moved_to".into(), json!({ "node": "mbp" }));
    put(&mut core, &newer_here, None);
    let repos = set(&["acme/api"]);
    let rows = [row("acme/api", 1, "queued"), row("acme/api", 2, "posted"), row("acme/api", 3, "posted")].iter().map(|r| read_row(r, &repos).unwrap()).collect();
    let t = Taking { from: Some("mbp".into()), rows, ..Default::default() };
    let took = import(&mut core, Ctl::Review, &t).unwrap();
    assert_eq!(took, vec!["acme/api#1".to_string(), "acme/api#2".into()]);
    let p1 = crate::review::get(&core, "acme/api#1").unwrap().unwrap();
    assert_eq!((p1.state.as_str(), p1.round), ("queued", 2));
    assert_eq!(p1.extra["moved_from"]["docket"], "D-41");
    assert_eq!(crate::review::docket_of(&core, "acme/api#1"), None);
    let p2 = crate::review::get(&core, "acme/api#2").unwrap().unwrap();
    assert_eq!((p2.round, p2.phase.clone()), (2, None));
    let p3 = crate::review::get(&core, "acme/api#3").unwrap().unwrap();
    assert_eq!(p3.round, 9);
    assert!(!p3.extra.contains_key("moved_to"), "it's here again");
}

/// Its review moved here: the docket it opens on says where the rounds
/// were, once; the Mac it left says where the next round is.
#[test]
fn the_dockets_say_where_the_review_went() {
    let mut core = test_core();
    let mut p = pr("acme/api", 5, "queued", 3);
    p.extra.insert("moved_from".into(), json!({ "node": "mbp", "docket": "D-41", "round": 3 }));
    put(&mut core, &p, None);
    let d = crate::review::docket_for(&mut core, &p).unwrap();
    let said = |core: &Core, d: &str| {
        core.store.entries(d).unwrap().iter().filter_map(|s| s.entry().ok()).map(|e| format!("{} {}", e.body.unwrap_or_default(), e.data)).collect::<Vec<_>>().join("\n")
    };
    let text = said(&core, &d);
    assert!(text.contains("Continues the review on D-41 (mbp): rounds 1 to 3 there."), "{text}");
    crate::review::docket_for(&mut core, &p).unwrap();
    assert_eq!(said(&core, &d).matches("Continues the review").count(), 1);

    // The giver: told it was taken, its docket says so once; not while it
    // has Review on, not for a round that isn't one that moves.
    let mut giver = test_core();
    let g = pr("acme/api", 5, "posted", 3);
    put(&mut giver, &g, None);
    let gd = crate::review::docket_for(&mut giver, &g).unwrap();
    assert_eq!(taken(&mut giver, Ctl::Review, "studio", &["acme/api#5".into(), "acme/api#99".into()]).unwrap(), 1);
    assert_eq!(taken(&mut giver, Ctl::Review, "studio", &["acme/api#5".into()]).unwrap(), 0);
    assert!(said(&giver, &gd).contains("Review moved to studio: its next round is there."));
    giver.store.meta_set("review.enabled", "1").unwrap();
    assert_eq!(taken(&mut giver, Ctl::Review, "laptop", &["acme/api#5".into()]).unwrap(), 0);
}

/// The lists a hand-over is asked with: each name checked, a bound on them.
#[test]
fn the_lists_asked_are_checked() {
    assert_eq!(read_list(Some("acme/api,acme/web"), repo_ok).unwrap(), set(&["acme/api", "acme/web"]));
    assert!(read_list(None, repo_ok).unwrap().is_empty());
    for bad in ["acme", "acme/..", "a/b/c", "acme/a pi", "/api"] {
        assert!(read_list(Some(bad), repo_ok).is_err(), "{bad}");
    }
    assert!(read_list(Some("ENG-1"), team_ok).is_err());
    let many: Vec<String> = (0..=MAX_ASKED).map(|n| format!("o/r{n}")).collect();
    assert!(read_list(Some(&many.join(",")), repo_ok).is_err());
    let p = handover_path(Ctl::Review, &set(&["acme/api", "acme/web"]), &set(&[]));
    assert_eq!(p, "/fleet/v1/controllers/review?repos=acme%2Fapi,acme%2Fweb&teams=");
}

/// In a fleet, a switch turned on without asking the other Mac is refused;
/// asked, it's on, and when it went on is kept.
#[test]
fn a_switch_in_a_fleet_turns_on_only_after_the_other_mac_was_asked() {
    use crate::fleet::roster::tests::Log;
    use crate::record::Key;
    let mut core = test_core();
    let (log, _) = Log::fleet(&[("mbp", "owner", &Key::generate("owner"))]);
    core.link.roster = Some(log.roster.clone());
    core.store.meta_set("build.paused", "1").unwrap();
    let rc = crate::review::config::from_value("/x".into(), json!({ "repos": { "acme/api": { "checkout": "/src/api" } } })).unwrap();
    let cfg = crate::build::config::from_value(None, json!({ "sources": { "github": { "label": "wh" } } }), Some(&rc)).unwrap();
    core.build.config = Some((Arc::new(cfg), None, None, None));
    let shared = Shared::new(core);
    let on = crate::settings::MetaChange { build_paused: Some(false), ..Default::default() };
    let e = crate::settings::apply_meta(&shared, &on).unwrap_err();
    assert!(format!("{e:?}").contains("asks the other Mac first"), "{e:?}");
    assert!(crate::build::paused(&shared.lock()));
    // Asked about another controller only: still refused.
    let other = crate::settings::MetaChange { handover: Some(Arc::new(vec![(Ctl::Review, Taking::default())])), ..on.clone() };
    assert!(crate::settings::apply_meta(&shared, &other).is_err());
    assert!(crate::build::paused(&shared.lock()));
    let checked = crate::settings::MetaChange { handover: Some(Arc::new(vec![(Ctl::Build, Taking::default())])), ..on.clone() };
    crate::settings::apply_meta(&shared, &checked).unwrap();
    assert!(!crate::build::paused(&shared.lock()));
    assert!(since(&shared.lock(), Ctl::Build).is_some());
    // Pausing never asks.
    crate::settings::apply_meta(&shared, &crate::settings::MetaChange { build_paused: Some(true), ..Default::default() }).unwrap();
}

/// In a fleet, a build.lua that gains a label, with Build unpaused, doesn't
/// start the intake: it waits for a turn-on here, which asks the other Mac.
#[test]
fn in_a_fleet_builds_intake_waits_to_be_turned_on() {
    use crate::fleet::roster::tests::Log;
    use crate::record::Key;
    let mut core = test_core();
    let rc = crate::review::config::from_value("/x".into(), json!({ "repos": { "acme/api": { "checkout": "/src/api" } } })).unwrap();
    let cfg = crate::build::config::from_value(None, json!({ "sources": { "github": { "label": "wh" } } }), Some(&rc)).unwrap();
    core.build.config = Some((Arc::new(cfg), None, None, None));
    assert!(on(&core, Ctl::Build), "alone, as before the fleet");
    let (log, _) = Log::fleet(&[("mbp", "owner", &Key::generate("owner"))]);
    core.link.roster = Some(log.roster.clone());
    assert!(!on(&core, Ctl::Build) && !crate::build::paused(&core));
    assert!(held(&core, Ctl::Build).is_some_and(|w| w.contains("wh build resume")));
    let shared = Shared::new(core);
    let resume = crate::settings::MetaChange { build_paused: Some(false), ..Default::default() };
    assert!(crate::settings::apply_meta(&shared, &resume).is_err(), "counts as a turn-on: asks first");
    let asked = crate::settings::MetaChange { handover: Some(Arc::new(vec![(Ctl::Build, Taking::default())])), ..resume.clone() };
    crate::settings::apply_meta(&shared, &asked).unwrap();
    assert!(on(&shared.lock(), Ctl::Build) && held(&shared.lock(), Ctl::Build).is_none());
}

/// A Mac that yielded to the other (both on, the other's the later turn-on)
/// stays off when the other turns it off: it never starts by itself, with
/// no hand-over. Turned on here again (asked), it runs; turned off, the
/// yield is past.
#[test]
fn a_mac_that_yielded_stays_off_until_turned_on_here_again() {
    use crate::fleet::roster::tests::Log;
    use crate::record::Key;
    // Turning Review on reads its config: the test's own, never yours.
    let _env_lock = crate::settings::ENV_LOCK.blocking_lock();
    let (_cfg, _env) = stand_in_config("yielded");
    let mut core = test_core();
    let (log, _) = Log::fleet(&[("mbp", "owner", &Key::generate("owner"))]);
    core.link.roster = Some(log.roster.clone());
    core.store.meta_set("review.enabled", "1").unwrap();
    assert!(on(&core, Ctl::Review));
    core.store.meta_set("controller.review.yielded", "Review is on here and on mbp …").unwrap();
    assert!(!on(&core, Ctl::Review), "yielded: off here whatever the other Mac does next");
    assert!(switch(&core, Ctl::Review));
    assert!(held(&core, Ctl::Review).is_some_and(|w| w.contains("on mbp")));
    let shared = Shared::new(core);
    // Turning it on again counts as a turn-on: it asks the other Mac first.
    let again = crate::settings::MetaChange { review_enabled: Some(true), ..Default::default() };
    assert!(crate::settings::apply_meta(&shared, &again).is_err());
    assert!(!on(&shared.lock(), Ctl::Review));
    let asked = crate::settings::MetaChange { handover: Some(Arc::new(vec![(Ctl::Review, Taking::default())])), ..again.clone() };
    crate::settings::apply_meta(&shared, &asked).unwrap();
    assert!(on(&shared.lock(), Ctl::Review) && yielded(&shared.lock(), Ctl::Review).is_none());
    // Off: what it yielded to is past either way.
    shared.lock().store.meta_set("controller.review.yielded", "x").unwrap();
    crate::settings::apply_meta(&shared, &crate::settings::MetaChange { review_enabled: Some(false), ..Default::default() }).unwrap();
    assert!(yielded(&shared.lock(), Ctl::Review).is_none() && held(&shared.lock(), Ctl::Review).is_none());
}

/// Build's repos alone (as Review's, which it takes on) take nothing in:
/// only a GitHub label or Linear teams make it an intake, so a Mac without
/// one resumes its own Builds without asking the other.
#[test]
fn builds_intake_is_its_label_or_its_teams() {
    let rc = crate::review::config::from_value("/x".into(), json!({ "repos": { "acme/api": { "checkout": "/src/api" } } })).unwrap();
    let none = crate::build::config::from_value(None, json!({}), Some(&rc)).unwrap();
    assert_eq!(build_intake(&none), (set(&[]), set(&[])));
    let label = crate::build::config::from_value(None, json!({ "sources": { "github": { "label": "wh" } } }), Some(&rc)).unwrap();
    assert_eq!(build_intake(&label), (set(&["acme/api"]), set(&[])));
    let linear = crate::build::config::from_value(None, json!({ "sources": { "linear": { "teams": { "ENG": "acme/api" }, "label": "wh" } } }), Some(&rc)).unwrap();
    assert_eq!(build_intake(&linear), (set(&[]), set(&["ENG"])));
    let mut core = test_core();
    core.build.config = Some((Arc::new(none), None, None, None));
    assert!(!on(&core, Ctl::Build), "no intake: not a controller");
    core.build.config = Some((Arc::new(label), None, None, None));
    assert!(on(&core, Ctl::Build));
    core.store.meta_set("build.paused", "1").unwrap();
    assert!(!on(&core, Ctl::Build));
}

/// What a peer sends that ends up in a message here shows as text only.
#[test]
fn a_peers_words_show_as_text_only() {
    assert_eq!(clean("ok\u{1b}[2J\u{202E}x"), "ok [2J x");
    assert!(clean(&"a".repeat(5000)).chars().count() <= 601);
    let mut busy = json!({ "v": HANDOVER_V, "controller": "review", "node": "mbp", "on": false, "ready": false, "uncovered": [],
        "in_flight": [{ "repo": "acme/api\u{1b}[2J", "pr": "45\u{1b}", "round": { "x": 1 } }] });
    let e = read_handover(Ctl::Review, "studio", "mbp", "mbp", &busy, &set(&["acme/api"]), &set(&[]), Opts::default()).unwrap_err().to_string();
    assert!(e.contains("round ? of a repo#?") && !e.contains('\u{1b}'), "{e}");
    busy["controller"] = json!("build");
    busy["queued"] = json!([{ "docket": "D-1\u{1b}[2J" }, { "docket": "D-2" }]);
    let e = read_handover(Ctl::Build, "studio", "mbp", "mbp", &busy, &set(&[]), &set(&[]), Opts::default()).unwrap_err().to_string();
    assert!(e.contains("(D-2)") && !e.contains('\u{1b}'), "{e}");
}

/// §25.1 (M4r1-B4, #23): a hub linked via `execution.control` refuses `wh review on`
/// and `wh build resume`, even before fleet peering is checked.
#[tokio::test]
async fn linked_hub_refuses_turning_controllers_on() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (dir, _env) = stand_in_config("linked-refuse");
    let settings_path = dir.0.join("cfg/settings.json");
    let shared = Shared::new(test_core());

    // Without execution.control, prepare_on passes (not in a fleet).
    assert!(prepare_on(&shared, Ctl::Review, Opts::default()).await.is_ok());
    assert!(prepare_on(&shared, Ctl::Build, Opts::default()).await.is_ok());

    // With execution.control set, both Review and Build are refused with §25.1's words.
    std::fs::write(&settings_path, r#"{"execution":{"control":"https://studio.ts.net"}}"#).unwrap();
    for c in Ctl::ALL {
        let err = prepare_on(&shared, c, Opts::default()).await.unwrap_err().to_string();
        assert_eq!(err, "Review and Build take new work on the Studio (studio): turn them on there", "for {c:?}");
    }
}

/// r1-S8: route-level refusal on a hub with `execution.control` set and NO fleet roster.
#[tokio::test]
async fn r1_s8_linked_hub_without_fleet_refuses_settings_routes() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (dir, _env) = stand_in_config("linked-routes");
    let settings_path = dir.0.join("cfg/settings.json");
    std::fs::write(&settings_path, r#"{"execution":{"control":"https://studio.ts.net"}}"#).unwrap();

    let shared = Shared::new(test_core());
    assert!(!shared.lock().link.in_fleet(), "test hub must not have a fleet roster");
    let app = crate::server::router(shared.clone());

    let cases = [
        ("/api/review/settings", json!({ "enabled": true })),
        ("/api/build/settings", json!({ "paused": false })),
        ("/api/settings", json!({ "review": { "enabled": true } })),
        ("/api/settings", json!({ "build": { "paused": false } })),
    ];
    for (uri, payload) in cases {
        let req = Request::post(uri)
            .header("host", "127.0.0.1:7500")
            .header("x-wheelhouse", "1")
            .header("content-type", "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT, "{uri} with {payload} must answer 409 Conflict");
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let msg = body["error"].as_str().unwrap_or("");
        assert_eq!(msg, "Review and Build take new work on the Studio (studio): turn them on there", "{uri} body={body}");
    }

    // Turning controllers OFF still succeeds on a linked hub.
    let req_off = Request::post("/api/review/settings")
        .header("host", "127.0.0.1:7500")
        .header("x-wheelhouse", "1")
        .header("content-type", "application/json")
        .body(Body::from(json!({ "enabled": false }).to_string()))
        .unwrap();
    let res_off = app.clone().oneshot(req_off).await.unwrap();
    assert_eq!(res_off.status(), StatusCode::OK, "turning review off on a linked hub must still succeed");

    // r2-nits: a single POST /api/settings patch setting BOTH execution.control AND review.enabled=true
    // (or build.paused=false) on an unlinked hub is refused with 409 Conflict, leaving both unwritten.
    std::fs::write(&settings_path, "{}").unwrap();
    for combo in [
        json!({ "execution": { "control": "https://studio.ts.net" }, "review": { "enabled": true } }),
        json!({ "execution": { "control": "https://studio.ts.net" }, "build": { "paused": false } }),
    ] {
        let req = Request::post("/api/settings")
            .header("host", "127.0.0.1:7500")
            .header("x-wheelhouse", "1")
            .header("content-type", "application/json")
            .body(Body::from(combo.to_string()))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT, "combined patch {combo} must answer 409 Conflict");
    }
    assert_eq!(std::fs::read_to_string(&settings_path).unwrap(), "{}", "refused combined patch must not write settings.json");
    assert!(!on(&shared.lock(), Ctl::Review), "refused combined patch must not enable Review");

    // r2-nits: restoring a settings.json from .history/ that has execution.control set while Review is
    // currently enabled is refused with 409 Conflict.
    shared.lock().store.meta_set("review.enabled", "1").unwrap();
    let hist_dir = dir.0.join("cfg/.history");
    std::fs::create_dir_all(&hist_dir).unwrap();
    let hist_id = "settings.json.20261213T120000Z";
    std::fs::write(hist_dir.join(hist_id), r#"{"execution":{"control":"https://studio.ts.net"}}"#).unwrap();
    let cur_hash = crate::settings::history::list(Some("settings.json")).unwrap().into_iter().find(|e| e.id == hist_id).unwrap().target_hash;
    let req_restore = Request::post("/api/settings/history/restore")
        .header("host", "127.0.0.1:7500")
        .header("x-wheelhouse", "1")
        .header("content-type", "application/json")
        .body(Body::from(json!({ "id": hist_id, "base": cur_hash }).to_string()))
        .unwrap();
    let res_restore = app.clone().oneshot(req_restore).await.unwrap();
    assert_eq!(res_restore.status(), StatusCode::CONFLICT, "restoring linked settings.json while Review is on must answer 409 Conflict");
    assert_eq!(std::fs::read_to_string(&settings_path).unwrap(), "{}", "refused history restore must not overwrite settings.json");
}
