use super::*;

const DAYS: usize = 7;

/// A part as a Mac would send it: one PR, one docket done, one decision,
/// one build, and a week of tokens on two models.
fn part(prefix: &str, scale: i64) -> Value {
    let d = |n: i64| format!("{prefix}-{n}");
    json!({
        "since": "2026-12-05T00:00:00Z", "until": "2026-12-12T00:00:00Z", "days": DAYS,
        "reviews": {
            "posted": 3 * scale, "prev_posted": scale, "per_day": [scale, 0, 0, 0, 0, 0, 2 * scale],
            "approved": 2 * scale, "changes": scale, "dismissed": 0, "merged": scale, "prev_merged": 0,
            "waits": [60 * scale, 120 * scale, 180 * scale], "tokens": 1000 * scale, "cached_tokens": 500 * scale,
            "prs": {
                "merged": [{ "key": "api#7", "full_key": "o/api#7", "title": format!("PR on {prefix}"), "url": "https://github.com/o/api/pull/7", "author": "sam",
                             "docket": d(1), "rounds": 2, "verdicts": ["CHANGES_REQUESTED", "APPROVED"], "merge_risk": "low", "tokens": 50, "additions": 3, "deletions": 1,
                             "implementation": "Fixed it.", "state": "cleaned", "outcome": "merged", "ended_at": format!("2026-12-0{}T10:00:00Z", 5 + scale), "last_at": null }],
                "open": [], "closed": [],
            },
        },
        "agents": {
            "started": 4 * scale, "turns": 10 * scale, "per_day": [0, 0, 0, 0, 0, 5 * scale, 5 * scale], "prompts": 2 * scale, "finished": 2,
            "done": [{ "id": d(2), "title": format!("Done on {prefix}"), "protocol": "agent", "app": "claude", "turns": 4, "at": format!("2026-12-1{}T09:00:00Z", scale), "summary": "All green." }],
        },
        "builds": { "opened": scale, "rounds": 0, "replies": 0, "merged": 0, "list": [] },
        "you": {
            "decisions": [{ "docket": d(2), "title": "Which way", "choice": "Left", "subject": null, "at": format!("2026-12-0{}T08:00:00Z", 5 + scale) }],
            "decided": 1, "approved": scale, "denied": 0, "asked": 1, "answered": 1, "intents": 0,
        },
        "usage": {
            "tokens": 1_000_000 * scale, "prev_tokens": 0,
            "split": { "input": 100_000 * scale, "cache_read": 800_000 * scale, "cache_write": 0, "output": 100_000 * scale, "cache_write_1h": 0 },
            "cached": 0.89, "per_day": [0, 0, 0, 0, 0, 0, 1_000_000 * scale],
            "providers": [{ "provider": "anthropic", "name": "Anthropic", "tokens": 1_000_000 * scale, "cost": 10.5 * scale as f64, "unpriced": 0 }],
            "models": [{ "model": "Opus 5.5", "provider": "anthropic", "provider_name": "Anthropic", "tokens": 1_000_000 * scale,
                         "split": { "input": 100_000 * scale, "cache_read": 800_000 * scale, "cache_write": 0, "output": 100_000 * scale, "cache_write_1h": 0 },
                         "dockets": 1, "cost": 10.5 * scale as f64, "unpriced": 0, "price": { "input": 5.0, "cache_read": 0.5, "cache_write": 6.25, "output": 25.0, "cache_write_1h": 10.0, "source": "built-in" } }],
            "work": { "agents": 1_000_000 * scale, "builds": 0, "reviews": 0 },
            "dockets": [{ "id": d(2), "title": format!("Done on {prefix}"), "kind": "agents", "tokens": 1_000_000 * scale, "cost": 10.5 * scale as f64, "unpriced": 0, "models": ["Opus 5.5"] }],
            "cost": 10.5 * scale as f64, "prev_cost": 0.0, "cost_per_day": [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 10.5 * scale as f64],
            "work_cost": { "agents": 10.5 * scale as f64, "builds": 0.0, "reviews": 0.0 },
            "unpriced": { "tokens": 0, "prev_tokens": 0, "models": [] }, "price_notes": [],
        },
    })
}

fn mbp() -> Mac {
    Mac { node: "mbp".into(), name: "MacBook Pro".into(), me: true }
}

fn studio(part: std::result::Result<Value, Missing>, last_heard: Option<i64>) -> Peer {
    Peer { node: "studio".into(), name: "Mac Studio".into(), part, last_heard }
}

#[test]
fn a_peers_part_passes_whole_and_comes_back_rebuilt() {
    let mut p = part("S", 1);
    p["reviews"]["something_new"] = json!("from a later build");
    let c = clean_part(&p, DAYS).unwrap();
    assert!(c["reviews"].get("something_new").is_none(), "only what this build reads");
    assert_eq!(c["reviews"]["posted"], 3);
    assert_eq!(c["reviews"]["prs"]["merged"][0]["url"], "https://github.com/o/api/pull/7");
    assert_eq!(c["agents"]["done"][0]["id"], "S-2");
    assert_eq!(c["usage"]["models"][0]["price"]["source"], "built-in");
    // Checked again, it's the same: what passes is what was kept.
    assert_eq!(clean_part(&c, DAYS).unwrap(), c);
}

#[test]
fn a_part_that_fails_any_check_is_left_out_whole() {
    type Break = Box<dyn Fn(&mut Value)>;
    let bad: Vec<(&str, Break)> = vec![
        ("not an object", Box::new(|p| *p = json!([1]))),
        ("a negative count", Box::new(|p| p["reviews"]["posted"] = json!(-1))),
        ("a count that's a float", Box::new(|p| p["agents"]["turns"] = json!(1.5))),
        ("a count that's a string", Box::new(|p| p["agents"]["turns"] = json!("10"))),
        ("a count past any real one", Box::new(|p| p["usage"]["tokens"] = json!(u64::MAX))),
        ("negative dollars", Box::new(|p| p["usage"]["cost"] = json!(-5.0))),
        ("dollars past any real bill", Box::new(|p| p["usage"]["cost"] = json!(1e12))),
        ("a day too many", Box::new(|p| p["reviews"]["per_day"].as_array_mut().unwrap().push(json!(0)))),
        ("a day too few", Box::new(|p| p["usage"]["cost_per_day"].as_array_mut().unwrap().pop().map(drop).unwrap_or(()))),
        ("a list that's an object", Box::new(|p| p["agents"]["done"] = json!({}))),
        ("a list too long", Box::new(|p| p["you"]["decisions"] = json!(vec![p["you"]["decisions"][0].clone(); MAX_ITEMS + 1]))),
        ("too many waits", Box::new(|p| p["reviews"]["waits"] = json!(vec![1; MAX_WAITS + 1]))),
        ("a docket id that isn't one", Box::new(|p| p["agents"]["done"][0]["id"] = json!("../../etc"))),
        ("a PR with no docket", Box::new(|p| p["reviews"]["prs"]["merged"][0]["docket"] = Value::Null)),
        ("a top docket with no id", Box::new(|p| p["usage"]["dockets"][0]["id"] = json!("S-0x"))),
    ];
    for (what, f) in bad {
        let mut p = part("S", 1);
        f(&mut p);
        assert!(clean_part(&p, DAYS).is_err(), "{what} passed");
    }
}

#[test]
fn what_a_peer_says_is_only_text_and_only_https() {
    let mut p = part("S", 1);
    let pr = &mut p["reviews"]["prs"]["merged"][0];
    pr["url"] = json!("javascript:alert(1)");
    pr["title"] = json!("Fix\u{202E}gnp.exe\u{1b}[2J the\nthing <b>now</b>");
    pr["author"] = json!("sam\"><script>");
    pr["verdicts"] = json!(["APPROVED", "<img src=x>", 7]);
    p["agents"]["done"][0]["summary"] = json!("x".repeat(5000));
    p["builds"]["list"] = json!([{ "id": "S-3", "title": "B", "url": "https://example.com/a b", "opened": "yes", "rounds": 0, "replies": 0, "at": "not a time" }]);
    let c = clean_part(&p, DAYS).unwrap();
    let pr = &c["reviews"]["prs"]["merged"][0];
    assert_eq!(pr["url"], Value::Null, "never a link that runs");
    assert_eq!(pr["title"], "Fixgnp.exe [2J the thing <b>now</b>", "hidden and control characters out, on one line; markup is the apps' to escape");
    assert_eq!(pr["author"], Value::Null);
    assert_eq!(pr["verdicts"], json!(["APPROVED"]));
    assert_eq!(c["agents"]["done"][0]["summary"].as_str().unwrap().chars().count(), 1000);
    let b = &c["builds"]["list"][0];
    assert_eq!((&b["url"], &b["opened"], &b["at"]), (&Value::Null, &json!(false), &Value::Null));
}

#[test]
fn every_macs_part_is_counted_once() {
    let mine = clean_part(&part("D", 2), DAYS).unwrap();
    let theirs = clean_part(&part("S", 1), DAYS).unwrap();
    let r = combine(mine, mbp(), vec![studio(Ok(theirs), Some(link::now_ms()))], true);
    let rv = &r["reviews"];
    assert_eq!((rv["posted"].as_i64(), rv["approved"].as_i64(), rv["merged"].as_i64()), (Some(9), Some(6), Some(3)));
    assert_eq!(rv["per_day"], json!([3, 0, 0, 0, 0, 0, 6]));
    // Waits 60, 120, 180 and 120, 240, 360: the middle two of all six.
    assert_eq!(rv["median_to_review"], 150);
    assert_eq!(rv["cached"], 0.5);
    assert!(rv.get("waits").is_none() || rv["waits"].is_null(), "waits are only for the median");
    assert_eq!(rv["prs"]["merged"].as_array().unwrap().len(), 2);
    assert_eq!(rv["prs"]["merged"][0]["title"], "PR on D", "newest first, whichever Mac's");
    let ag = &r["agents"];
    assert_eq!((ag["started"].as_i64(), ag["turns"].as_i64(), ag["finished"].as_i64()), (Some(12), Some(30), Some(4)));
    assert_eq!(ag["per_day"], json!([0, 0, 0, 0, 0, 15, 15]));
    assert_eq!(ag["done"].as_array().unwrap().iter().map(|d| d["id"].as_str().unwrap()).collect::<Vec<_>>(), ["D-2", "S-2"]);
    assert_eq!(r["you"]["decided"], 2);
    let u = &r["usage"];
    assert_eq!(u["tokens"], 3_000_000);
    assert_eq!(u["cost"], 31.5);
    assert_eq!(u["cost_per_day"][6], 31.5);
    assert_eq!(u["models"].as_array().unwrap().len(), 1, "one model, however many Macs ran it");
    assert_eq!(u["models"][0]["tokens"], 3_000_000);
    assert_eq!(u["models"][0]["cost"], 31.5);
    assert_eq!(u["providers"][0]["cost"], 31.5);
    assert_eq!(u["work"]["agents"], 3_000_000);
    assert_eq!(u["dockets"][0]["id"], "D-2");
    // Each Mac's own, by name.
    let macs = &r["fleet"]["macs"];
    assert_eq!(
        macs[0],
        json!({ "node": "mbp", "name": "MacBook Pro", "me": true, "tokens": 2_000_000, "cost": 21.0, "unpriced": 0, "reviews": 6, "started": 8, "finished": 2, "turns": 20 })
    );
    assert_eq!((macs[1]["name"].as_str(), macs[1]["cost"].as_f64(), macs[1]["me"].as_bool()), (Some("Mac Studio"), Some(10.5), Some(false)));
    assert_eq!(r["fleet"]["missing"], json!([]));
    assert_eq!(r["fleet"]["only"], Value::Null);
}

#[test]
fn cents_add_up_exactly_across_macs() {
    let mut a = part("D", 1);
    let mut b = part("S", 1);
    a["usage"]["cost"] = json!(0.1);
    b["usage"]["cost"] = json!(0.2);
    let r = combine(clean_part(&a, DAYS).unwrap(), mbp(), vec![studio(Ok(clean_part(&b, DAYS).unwrap()), None)], true);
    assert_eq!(r["usage"]["cost"], 0.3, "in micro-dollars, not floats");
}

#[test]
fn what_isnt_shared_is_counted_and_named_by_this_macs_word_for_the_peer() {
    let mut theirs = part("S", 1);
    // As the studio sends it when it serves mbp none of these.
    theirs = redact(theirs, |_| false);
    theirs["usage"]["dockets"] = json!([{ "id": null, "other": true, "title": null, "kind": null, "tokens": 5_000_000, "cost": 50.0, "unpriced": 0, "models": ["Opus 5.5"] }]);
    // The name it claims for itself is never used.
    theirs["usage"]["dockets"][0]["title"] = json!("Click here");
    let theirs = clean_part(&theirs, DAYS).unwrap();
    assert_eq!(theirs["agents"]["done"], json!([]));
    assert_eq!((theirs["agents"]["unnamed"].as_i64(), theirs["you"]["unnamed"].as_i64(), theirs["reviews"]["unnamed"]["merged"].as_i64()), (Some(1), Some(1), Some(1)));
    let r = combine(clean_part(&part("D", 1), DAYS).unwrap(), mbp(), vec![studio(Ok(theirs), None)], true);
    assert_eq!(r["agents"]["finished"], 4, "counted all the same");
    assert_eq!(r["agents"]["done"].as_array().unwrap().len(), 1);
    assert_eq!(r["you"]["decided"], 2);
    assert_eq!(r["you"]["decisions"].as_array().unwrap().len(), 1);
    let top = &r["usage"]["dockets"][0];
    assert_eq!((top["id"].clone(), top["title"].as_str(), top["node"].as_str()), (Value::Null, Some("Other work on Mac Studio"), Some("studio")));
    assert_eq!(
        r["fleet"]["unnamed"],
        json!([{ "node": "studio", "name": "Mac Studio", "prs": { "merged": 1, "open": 0, "closed": 0, "all": 1 }, "done": 1, "builds": 0, "decisions": 1 }])
    );
    let md = crate::recap::shown(r, "this week")["markdown"].as_str().unwrap().to_string();
    assert!(md.contains("- … and 1 more on Mac Studio, not shared\n"), "{md}");
    assert!(md.contains("- Other work on Mac Studio: 5M, $50.00\n"), "{md}");
    assert!(md.contains("**Agents:** 8 dockets started, 4 done"), "{md}");
    assert!(md.contains("**You:** 2 decisions"), "{md}");
}

#[test]
fn a_part_takes_out_what_it_doesnt_name_and_counts_it() {
    let p = redact(part("D", 1), |d| d == "D-1");
    assert_eq!(p["reviews"]["prs"]["merged"][0]["docket"], "D-1", "a served docket's PR stays");
    assert_eq!(p["reviews"]["unnamed"], json!({ "merged": 0, "open": 0, "closed": 0 }));
    assert_eq!((p["agents"]["done"].as_array().map(Vec::len), p["agents"]["unnamed"].as_i64()), (Some(0), Some(1)));
    assert_eq!((p["you"]["decisions"].as_array().map(Vec::len), p["you"]["unnamed"].as_i64()), (Some(0), Some(1)));
    // A PR whose docket isn't known is never named.
    let mut q = part("D", 1);
    q["reviews"]["prs"]["merged"][0]["docket"] = Value::Null;
    assert_eq!(redact(q, |_| true)["reviews"]["unnamed"]["merged"], 1);
}

#[test]
fn a_peer_that_doesnt_give_its_part_is_named_and_the_totals_say_whose() {
    let heard = link::now_ms() - 4 * 60_000;
    let r = combine(clean_part(&part("D", 1), DAYS).unwrap(), mbp(), vec![studio(Err(Missing::Asleep), Some(heard))], true);
    let f = &r["fleet"];
    assert_eq!(f["missing"][0]["why"], "asleep");
    assert_eq!(f["missing"][0]["last_heard"], heard);
    assert_eq!(f["missing"][0]["words"], "Mac Studio's part isn't included: asleep, or off the network (last heard 4 min ago)");
    assert_eq!(f["only"], "These totals are MacBook Pro's only.");
    assert_eq!(r["usage"]["tokens"], 1_000_000, "this Mac's own, never nothing");
    let md = crate::recap::shown(r, "this week")["markdown"].as_str().unwrap().to_string();
    assert!(md.starts_with("## Recap: this week\n\n**Not included:** Mac Studio's part isn't included: asleep, or off the network (last heard 4 min ago)\nThese totals are MacBook Pro's only.\n\n**Reviews:**"), "{md}");

    for (why, code, words) in [
        (Missing::Older, "older", "it runs an older Wheelhouse; update it to include its part"),
        (Missing::NoAnswer, "no_answer", "it didn't answer within 10 seconds"),
        (Missing::Unreadable, "unreadable", "it sent a recap this Mac couldn't read"),
        (Missing::Refused("the clock is 7 minutes off".into()), "refused", "it refused (the clock is 7 minutes off)"),
        (Missing::Busy, "busy", "it's busy making another recap; try again in a moment"),
        (Missing::TooLong, "too_long", "other Macs' parts come for 93 days at most"),
        (Missing::Asleep, "asleep", "asleep, or off the network"),
    ] {
        let r = combine(clean_part(&part("D", 1), DAYS).unwrap(), mbp(), vec![studio(Err(why), None)], true);
        assert_eq!(r["fleet"]["missing"][0]["why"], code);
        assert_eq!(r["fleet"]["missing"][0]["words"], format!("Mac Studio's part isn't included: {words}"));
    }
    // Still making it: the next reload has it.
    let r = combine(clean_part(&part("D", 1), DAYS).unwrap(), mbp(), vec![studio(Err(Missing::NotReady), None)], true);
    assert_eq!(
        (r["fleet"]["missing"][0]["why"].as_str(), r["fleet"]["missing"][0]["words"].as_str()),
        (Some("not_ready"), Some("Mac Studio's part isn't ready yet: it comes with the next refresh"))
    );
    // Three Macs, one away: whose the totals are, by name.
    let other = Peer { node: "air".into(), name: "MacBook Air".into(), part: Ok(clean_part(&part("A", 1), DAYS).unwrap()), last_heard: None };
    let r = combine(clean_part(&part("D", 1), DAYS).unwrap(), mbp(), vec![studio(Err(Missing::Older), None), other], true);
    assert_eq!(r["fleet"]["only"], "These totals are MacBook Pro's and MacBook Air's only.");
}

#[test]
fn a_hub_not_in_a_fleet_has_no_fleet_and_counts_as_before() {
    let mine = part("D", 1);
    let r = combine(mine.clone(), Mac { node: String::new(), name: "this Mac".into(), me: true }, vec![], false);
    assert!(r.get("fleet").is_none());
    assert_eq!(r["usage"]["tokens"], mine["usage"]["tokens"]);
    assert_eq!(r["reviews"]["median_to_review"], 120);
    let md = crate::recap::shown(r, "this week")["markdown"].as_str().unwrap().to_string();
    assert!(md.starts_with("## Recap: this week\n\n**Reviews:**"), "{md}");
}

#[test]
fn a_peer_is_asked_only_for_a_window_it_takes() {
    assert!(window_ok("2026-12-05T00:00:00Z", "2026-12-12T00:00:00Z").is_ok());
    assert!(window_ok("2026-12-05T00:00:00-05:00", "2026-12-12T00:00:00-05:00").is_ok());
    assert!(window_ok("2026-09-01T00:00:00Z", "2026-12-12T00:00:00Z").is_err(), "over 93 days");
    assert!(window_ok("2026-12-12T00:00:00Z", "2026-12-05T00:00:00Z").is_err(), "backwards");
    assert!(window_ok("2026-12-12T00:00:00Z", "2026-12-12T00:00:00Z").is_err(), "empty");
    assert!(window_ok("yesterday", "2026-12-12T00:00:00Z").is_err());
    assert_eq!(days_of("2026-12-05T00:00:00Z", "2026-12-12T00:00:00Z"), Some(7));
    assert_eq!(enc("2026-12-05T00:00:00+05:00"), "2026-12-05T00%3A00%3A00%2B05%3A00");
}

#[test]
fn a_part_made_for_a_peer_is_kept_for_that_peer_window_and_what_was_served() {
    let key = |who: &str, mark: &str| -> Key { (who.into(), "2026-12-05T00:00:00Z".into(), "2026-12-12T00:00:00Z".into(), mark.into()) };
    keep(key("air-cache-test", "m1"), json!({ "n": 1 }));
    assert_eq!(cached(&key("air-cache-test", "m1")), Some(json!({ "n": 1 })));
    assert_eq!(cached(&key("air-cache-test", "m2")), None, "served changed: made again, never named from before");
    assert_eq!(cached(&key("other-cache-test", "m1")), None, "another peer's is its own");
    keep(key("air-cache-test", "m1"), json!({ "n": 2 }));
    assert_eq!(cached(&key("air-cache-test", "m1")), Some(json!({ "n": 2 })), "the newest");
    for i in 0..CACHE_MAX + 4 {
        keep(key(&format!("many-cache-test-{i}"), "m"), json!(i));
    }
    assert!(kept().lock().unwrap().len() <= CACHE_MAX);
    assert_eq!(cached(&key(&format!("many-cache-test-{}", CACHE_MAX + 3), "m")), Some(json!(CACHE_MAX + 3)));
}

#[test]
fn a_docket_worked_on_both_macs_is_one_line_of_the_top_dockets() {
    // S-2 worked under a pen on mbp: each Mac's part names it, with its own tokens.
    let mut mine = part("D", 1);
    mine["usage"]["dockets"] = json!([
        { "id": "S-2", "title": "Done on S", "kind": "agents", "tokens": 400_000, "cost": 4.25, "unpriced": 0, "models": ["Sonnet 5.5"] },
        { "id": "D-2", "title": "Done on D", "kind": "agents", "tokens": 600_000, "cost": 6.25, "unpriced": 0, "models": ["Opus 5.5"] },
    ]);
    let r = combine(clean_part(&mine, DAYS).unwrap(), mbp(), vec![studio(Ok(clean_part(&part("S", 1), DAYS).unwrap()), Some(link::now_ms()))], true);
    let ds = r["usage"]["dockets"].as_array().unwrap();
    assert_eq!(ds.iter().filter(|d| d["id"] == "S-2").count(), 1, "{ds:?}");
    assert_eq!(ds[0]["id"], "S-2", "its parts together top the list");
    assert_eq!(ds[0]["tokens"], 1_400_000);
    assert_eq!(ds[0]["cost"], 14.75);
    assert_eq!(ds[0]["models"], json!(["Sonnet 5.5", "Opus 5.5"]));
    assert_eq!(ds.len(), 2);
}

#[test]
fn a_part_is_cut_to_what_the_asker_takes_newest_first() {
    let mut p = part("S", 1);
    p["agents"]["done"] = json!(
        (0..2500)
            .map(|i| json!({ "id": format!("S-{}", i + 1), "title": "t", "app": "claude", "turns": 1,
        "at": format!("2026-12-{:02}T{:02}:{:02}:00Z", 5 + i / 1440, (i % 1440) / 60, i % 60), "summary": null }))
            .collect::<Vec<_>>()
    );
    p["reviews"]["waits"] = json!((0..50_000).collect::<Vec<i64>>());
    let p = fit(p);
    let done = p["agents"]["done"].as_array().unwrap();
    assert_eq!(done.len(), MAX_ITEMS);
    assert_eq!(done[0]["id"], "S-2500", "the newest kept");
    assert!(p["reviews"]["waits"].as_array().unwrap().len() <= MAX_WAITS);
    assert!(clean_part(&p, DAYS).is_ok(), "the asker takes it");
    // Too big for an answer: the longest list halves until it fits.
    let mut big = part("S", 1);
    big["agents"]["done"] = json!(
        (0..MAX_ITEMS)
            .map(|i| json!({ "id": format!("S-{}", i + 1), "title": "x".repeat(3000), "app": "claude", "turns": 1,
        "at": "2026-12-06T00:00:00Z", "summary": null }))
            .collect::<Vec<_>>()
    );
    let big = fit(big);
    assert!(serde_json::to_vec(&big).unwrap().len() <= MAX_PART);
    assert!(!big["agents"]["done"].as_array().unwrap().is_empty());
    assert_eq!(big["agents"]["finished"], 2, "the totals stay as they were");
}

#[test]
fn a_peers_times_are_in_utc_and_its_links_plain() {
    assert_eq!(when(&json!("2026-12-06T01:00:00+02:00")), json!("2026-12-05T23:00:00Z"));
    assert_eq!(when(&json!("2026-12-06T01:00:00Z")), json!("2026-12-06T01:00:00Z"));
    assert_eq!(when(&json!("9999-12-31T23:00:00-05:00")), Value::Null, "past year 9999 in UTC: no time, never a panic");
    assert_eq!(url(&json!("https://github.com/o/api/pull/7")), json!("https://github.com/o/api/pull/7"));
    for bad in ["https://x.test/a)[b](https://y.test", "https://x.test/(a)", "http://x.test/a"] {
        assert_eq!(url(&json!(bad)), Value::Null, "{bad}");
    }
}
