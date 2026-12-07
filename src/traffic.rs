//! Traffic: the messages between agents, and between agents and you, as
//! they move. The apps' Traffic view draws them live (docs: features/traffic).
//!
//! Read-only by construction: nothing here marks a message read (as
//! `GET /api/messages/N` does for its own pane), answers one, or changes a
//! status. It reads the messages table and the prompts you queued, and the
//! mirror for which app each pane runs.
//!
//! - `GET /api/traffic?window=SECS` reads the window whole: every message
//!   created in it, and every one still in flight however old.
//! - `GET /api/traffic?window=SECS&after=CURSOR` reads only what changed at
//!   or since the cursor the last answer gave, so a view following events
//!   fetches a few rows, not the hour. It's inclusive: the rows changed in the
//!   cursor's own millisecond come back each time, so one written later in
//!   that millisecond isn't missed; the apps keep the latest by id. `more`
//!   says the answer was cut at `MAX_ROWS`: ask again from its cursor.
//! - Prompts come whole each time (they're few): the window's, those still
//!   queued, and with `after`, those sent since it. One that was waiting and
//!   is gone from the answer was cancelled.
//! - `GET /api/traffic/messages/N` and `/api/traffic/prompts/N` read one's
//!   whole text.

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

use crate::hub::Core;
use crate::store::{Message, TrafficPrompt};

/// The window when none is asked for: an hour.
pub const DEFAULT_WINDOW: u64 = 3600;
/// The shortest and longest windows: a minute, a week.
pub const MIN_WINDOW: u64 = 60;
pub const MAX_WINDOW: u64 = 7 * 24 * 3600;
/// How much of each message's words a row carries; the rest is a click away.
pub const EXCERPT: usize = 280;
/// The most rows of each kind one answer holds.
pub const MAX_ROWS: usize = 2000;

/// A cursor the apps sent back, as the store writes times (so it compares
/// as text), or why it isn't one.
pub fn cursor(after: &str) -> Result<String> {
    let t = crate::time::parse(after.trim()).ok_or_else(|| anyhow!("after isn't a time: send back the cursor the last answer gave"))?;
    let ms = (t.unix_timestamp_nanos() / 1_000_000) as i64;
    crate::time::from_unix_ms(ms).ok_or_else(|| anyhow!("after is out of range"))
}

/// The window asked for, within a minute and a week.
pub fn window(asked: Option<u64>) -> u64 {
    asked.unwrap_or(DEFAULT_WINDOW).clamp(MIN_WINDOW, MAX_WINDOW)
}

fn excerpt(body: &str) -> String {
    let mut out: String = body.chars().take(EXCERPT).collect();
    if body.chars().nth(EXCERPT).is_some() {
        out.push('…');
    }
    out
}

/// The app a pane runs, as the apps name it, while the hub can see the pane.
/// The app's id (`claude-code`, `codex`, `agy`, `pi`), as `/api/state`'s agents give it.
fn app_of(core: &Core, block: Option<&str>) -> Option<String> {
    let b = block?;
    core.mirror.panes.get(b).and_then(|p| p.app()).map(str::to_string)
}

fn message(core: &Core, m: &Message) -> Value {
    let member = |b: &Option<String>| b.as_deref().and_then(crate::team::member::remote_block).map(|(who, _)| who);
    json!({
        "id": m.id,
        "docket": m.docket,
        "from": m.from_addr,
        "from_block": m.from_block,
        "from_app": app_of(core, m.from_block.as_deref()),
        "from_member": member(&m.from_block),
        "to": m.to_addr,
        "to_block": m.to_block,
        "to_app": app_of(core, m.to_block.as_deref()),
        "to_member": member(&m.to_block),
        "subject": m.subject,
        "excerpt": excerpt(&m.body),
        "size": m.body.chars().count(),
        "options": m.options,
        "choice": m.choice,
        "reply_to": m.reply_to,
        "status": m.status,
        "why": m.why,
        "created_at": m.created_at,
        "updated_at": m.updated_at,
    })
}

fn prompt(core: &Core, p: &TrafficPrompt) -> Value {
    json!({
        "id": p.id,
        "docket": p.docket,
        "to_block": p.block,
        "to_app": app_of(core, Some(&p.block)),
        "excerpt": excerpt(&p.body),
        "size": p.body.chars().count(),
        "status": p.status,
        "created_at": p.created_at,
        "sent_at": p.sent_at,
    })
}

/// The traffic in a window (`window` seconds back), or what changed since
/// `after` (a cursor, already checked with [`cursor`]).
pub fn traffic(core: &Core, window_secs: u64, after: Option<&str>) -> Result<Value> {
    let since = crate::time::ms_ago(window(Some(window_secs)) as i64);
    let msgs = core.store.messages_traffic(&since, after, MAX_ROWS)?;
    let prompts = core.store.prompts_traffic(&since, after, MAX_ROWS)?;
    // The next ask starts from the latest change seen: in what came back,
    // or anywhere when nothing did (so a quiet window's cursor still moves).
    let latest = msgs.iter().map(|m| m.updated_at.as_str()).max().map(str::to_string);
    let cursor = match (latest, after) {
        (Some(l), Some(a)) if a > l.as_str() => a.to_string(),
        (Some(l), _) => l,
        (None, Some(a)) => a.to_string(),
        (None, None) => core.store.messages_changed_last()?.unwrap_or_else(crate::time::now_ms),
    };
    Ok(json!({
        "now": crate::time::now_ms(),
        "since": since,
        "cursor": cursor,
        "whole": after.is_none(),
        "more": msgs.len() >= MAX_ROWS,
        "messages": msgs.iter().map(|m| message(core, m)).collect::<Vec<_>>(),
        "prompts": prompts.iter().map(|p| prompt(core, p)).collect::<Vec<_>>(),
    }))
}

/// One message's or one queued prompt's whole text (`kind`: `messages` or `prompts`).
pub fn one(core: &Core, kind: &str, id: i64) -> Result<Option<Value>> {
    match kind {
        "messages" => Ok(core.store.message(id)?.map(|m| {
            let mut v = message(core, &m);
            v["body"] = json!(m.body);
            v
        })),
        "prompts" => Ok(core.store.prompt(id)?.map(|p| {
            let mut v = prompt(core, &p);
            v["body"] = json!(p.body);
            v
        })),
        _ => bail!("there's no {kind} in traffic: ask for messages or prompts"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::{Who, test_core};

    fn msg(core: &mut Core, to_block: &str, status: &str, created: &str, body: &str) -> i64 {
        let m = Message {
            from_addr: "s/lead".into(),
            from_block: Some("block:lead".into()),
            to_addr: "s/worker".into(),
            to_block: Some(to_block.into()),
            body: body.into(),
            status: status.into(),
            created_at: created.into(),
            ..Default::default()
        };
        core.store.insert_message(&m).unwrap()
    }

    fn ids(v: &Value) -> Vec<i64> {
        let mut out: Vec<i64> = v["messages"].as_array().unwrap().iter().map(|m| m["id"].as_i64().unwrap()).collect();
        out.sort();
        out
    }

    #[test]
    fn the_window_holds_what_was_sent_in_it_and_whatever_is_still_in_flight() {
        let mut core = test_core();
        let old_done = msg(&mut core, "block:w", "delivered", "2020-01-01T00:00:00.000Z", "long ago");
        let old_waiting = msg(&mut core, "block:w", "queued", "2020-01-01T00:00:00.000Z", "still waiting");
        let old_open = msg(&mut core, "block:w", "open", "2020-01-01T00:00:00.000Z", "still asking you");
        let new_done = msg(&mut core, "block:w", "delivered", &crate::time::now_ms(), "just now");
        let v = traffic(&core, 3600, None).unwrap();
        assert_eq!(ids(&v), vec![old_waiting, old_open, new_done]);
        assert!(!ids(&v).contains(&old_done));
        assert_eq!(v["whole"], true);
    }

    #[test]
    fn after_a_cursor_only_what_changed_comes_back() {
        let mut core = test_core();
        let a = msg(&mut core, "block:w", "queued", &crate::time::now_ms(), "one");
        let b = msg(&mut core, "block:w", "queued", &crate::time::now_ms(), "two");
        let first = traffic(&core, 3600, None).unwrap();
        let c1 = first["cursor"].as_str().unwrap().to_string();
        std::thread::sleep(std::time::Duration::from_millis(5));
        core.store.set_message_status(b, "delivered", None).unwrap();
        let next = traffic(&core, 3600, Some(&cursor(&c1).unwrap())).unwrap();
        // b changed; a may come again only if it changed in the cursor's own millisecond.
        assert!(ids(&next).contains(&b));
        let b_row = next["messages"].as_array().unwrap().iter().find(|m| m["id"] == b).unwrap();
        assert_eq!(b_row["status"], "delivered");
        assert_eq!(next["whole"], false);
        let c2 = next["cursor"].as_str().unwrap();
        assert!(c2 >= c1.as_str(), "the cursor never goes back");
        let _ = a;
    }

    #[test]
    fn a_quiet_hub_still_gives_a_cursor_that_works() {
        let core = test_core();
        let v = traffic(&core, 3600, None).unwrap();
        let c = v["cursor"].as_str().unwrap();
        assert!(cursor(c).is_ok(), "{c}");
        assert!(ids(&v).is_empty());
    }

    #[test]
    fn a_cursor_that_isnt_a_time_is_refused() {
        for bad in ["", "yesterday", "1' OR 1=1 --", "2026-13-45T00:00:00Z"] {
            assert!(cursor(bad).is_err(), "{bad:?}");
        }
        // One the hub wrote comes back the same.
        let now = crate::time::now_ms();
        assert_eq!(cursor(&now).unwrap(), now);
        // A time in another form is written the hub's way, so it compares as text.
        assert_eq!(cursor("2026-12-07T12:00:00-05:00").unwrap(), "2026-12-07T17:00:00.000Z");
        // One that parses, but is in a year RFC 3339 can't write once in UTC, is refused, not a panic.
        for edge in ["0000-01-01T00:00:00+01:00", "9999-12-31T23:59:59-01:00"] {
            assert!(cursor(edge).is_err(), "{edge:?}");
        }
    }

    #[test]
    fn the_window_stays_between_a_minute_and_a_week() {
        assert_eq!(window(None), DEFAULT_WINDOW);
        assert_eq!(window(Some(0)), MIN_WINDOW);
        assert_eq!(window(Some(u64::MAX)), MAX_WINDOW);
        assert_eq!(window(Some(900)), 900);
    }

    #[test]
    fn reading_traffic_changes_nothing() {
        let mut core = test_core();
        let id = msg(&mut core, "block:w", "queued", &crate::time::now_ms(), "for the worker");
        let before = core.store.message(id).unwrap().unwrap();
        traffic(&core, 3600, None).unwrap();
        let whole = one(&core, "messages", id).unwrap().unwrap();
        assert_eq!(whole["body"], "for the worker");
        let after = core.store.message(id).unwrap().unwrap();
        // GET /api/messages/N marks a pane's own message read; this never does.
        assert_eq!((after.status.as_str(), after.updated_at.as_str()), (before.status.as_str(), before.updated_at.as_str()));
    }

    #[test]
    fn rows_carry_an_excerpt_and_the_whole_text_is_one_ask_away() {
        let mut core = test_core();
        let long = "word ".repeat(200);
        let id = msg(&mut core, "block:w", "delivered", &crate::time::now_ms(), &long);
        let v = traffic(&core, 3600, None).unwrap();
        let row = &v["messages"][0];
        assert_eq!(row["size"], 1000);
        assert_eq!(row["excerpt"].as_str().unwrap().chars().count(), EXCERPT + 1);
        assert!(row.get("body").is_none(), "rows don't carry whole bodies");
        assert_eq!(one(&core, "messages", id).unwrap().unwrap()["body"].as_str().unwrap().len(), 1000);
        assert!(one(&core, "messages", id + 100).unwrap().is_none());
        assert!(one(&core, "dockets", id).is_err());
    }

    #[test]
    fn prompts_you_queued_come_with_their_state() {
        let mut core = test_core();
        let d = core.open(&Who::Owner, "Work", json!({})).unwrap();
        let q = core.store.queue_prompt(&d, "block:w", "when you're done, run the tests").unwrap();
        let v = traffic(&core, 3600, None).unwrap();
        let p = &v["prompts"][0];
        assert_eq!((p["id"].as_i64(), p["status"].as_str(), p["to_block"].as_str()), (Some(q), Some("queued"), Some("block:w")));
        core.store.move_prompt(q, &d, "queued", "sending").unwrap();
        core.store.move_prompt(q, &d, "sending", "sent").unwrap();
        let v = traffic(&core, 3600, None).unwrap();
        assert_eq!(v["prompts"][0]["status"], "sent");
        assert!(v["prompts"][0]["sent_at"].is_string());
        assert_eq!(one(&core, "prompts", q).unwrap().unwrap()["body"], "when you're done, run the tests");
    }

    #[test]
    fn a_prompt_older_than_the_window_comes_back_once_its_sent() {
        let mut core = test_core();
        let d = core.open(&Who::Owner, "Work", json!({})).unwrap();
        let q = core.store.queue_prompt(&d, "block:w", "later").unwrap();
        core.store.backdate_prompt(q, "2020-01-01T00:00:00.000Z").unwrap();
        // Still queued: in the answer however old.
        let v = traffic(&core, 60, None).unwrap();
        assert_eq!(v["prompts"][0]["id"].as_i64(), Some(q));
        let cur = v["cursor"].as_str().unwrap().to_string();
        std::thread::sleep(std::time::Duration::from_millis(2));
        core.store.move_prompt(q, &d, "queued", "sending").unwrap();
        core.store.move_prompt(q, &d, "sending", "sent").unwrap();
        // Sent: out of the window, but an after-read from before it still says so.
        let v = traffic(&core, 60, Some(&cur)).unwrap();
        assert_eq!((v["prompts"][0]["id"].as_i64(), v["prompts"][0]["status"].as_str()), (Some(q), Some("sent")));
        // A whole read of the window leaves it out.
        assert!(traffic(&core, 60, None).unwrap()["prompts"].as_array().unwrap().is_empty());
        assert_eq!(v["more"], false);
    }

    #[test]
    fn a_teammates_agent_is_named_by_its_member() {
        let mut core = test_core();
        let m = Message {
            from_addr: "sam/codex".into(),
            from_block: Some("team:sam:block:x".into()),
            to_addr: "s/lead".into(),
            to_block: Some("block:lead".into()),
            body: "hi".into(),
            status: "waiting".into(),
            created_at: crate::time::now_ms(),
            ..Default::default()
        };
        core.store.insert_message(&m).unwrap();
        let v = traffic(&core, 3600, None).unwrap();
        assert_eq!(v["messages"][0]["from_member"], "sam");
        assert!(v["messages"][0]["to_member"].is_null());
    }
}
