//! `/api/state` by what changed. Every app reads the hub's state on every
//! change anywhere: every docket's row, Review's list, what needs you. Read
//! whole, that's over a megabyte and every docket's row made again, under
//! the hub's lock, each time. So the hub keeps each part as it last sent
//! it, and when it changed; an app that says what it has (`?since=`, the
//! `cursor` its last answer gave) gets only what changed since.
//!
//! - A docket's row is made again only when its state was written since
//!   (`Rev`), or when it has agents on it: their live state (working,
//!   blocked, gone) isn't on the record.
//! - Every other part (`review`, `asks`, …) is compared as sent.
//! - An answer after `since` has `"delta": true`, the parts that changed,
//!   `dockets` that changed (newest first), and `ids` (every docket,
//!   newest first) only when a docket came or went. A part it leaves out
//!   is as it was.
//! - A cursor this hub didn't give (another run's, or none) gets the whole
//!   state, as an app that doesn't ask by cursor always does.
//!
//! The rows and parts are kept as JSON text, so answering is joining text.

use crate::record::DocketState;
use crate::store::Rev;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

pub struct Listing {
    /// This run's: a cursor from another (the hub restarted) isn't ours.
    epoch: String,
    /// The last change stamped. A request stamps what it changes with the
    /// next number, and takes it when it answers.
    counter: u64,
    /// Something changed in this request.
    pending: bool,
    rows: HashMap<String, Row>,
    /// Every docket, newest first, as of the last refresh.
    order: Vec<String>,
    /// When `order` last changed (a docket came or went).
    members: u64,
    /// The other parts, in the order they're sent.
    parts: Vec<(String, Part)>,
}

struct Row {
    rev: u64,
    /// Made from more than its state: made again every time.
    live: bool,
    json: Arc<str>,
    changed: u64,
}

struct Part {
    json: Arc<str>,
    changed: u64,
    /// Sent in every answer, a delta too, changed or not (`always`).
    always: bool,
}

impl Default for Listing {
    fn default() -> Self {
        let r = crate::record::keys::random32();
        Listing { epoch: crate::record::hex::encode(&r[..6]), counter: 0, pending: false, rows: HashMap::new(), order: Vec::new(), members: 0, parts: Vec::new() }
    }
}

impl Listing {
    fn stamp(&mut self) -> u64 {
        self.pending = true;
        self.counter + 1
    }

    /// Bring the rows up to `revs` (every docket, newest first): `live`
    /// says whether a docket's row depends on more than its state, `row`
    /// makes one. Only rows whose state moved, or that are live, are made.
    pub fn dockets(&mut self, revs: &[Rev], live: impl Fn(&DocketState) -> bool, mut row: impl FnMut(&DocketState) -> Value) {
        let mut order = Vec::with_capacity(revs.len());
        for r in revs {
            let id = &r.st.id;
            order.push(id.clone());
            let is_live = live(&r.st);
            if let Some(have) = self.rows.get(id)
                && have.rev == r.rev
                && !have.live
                && !is_live
            {
                continue;
            }
            let json = serde_json::to_string(&row(&r.st)).unwrap_or_else(|_| "null".into());
            match self.rows.get_mut(id) {
                Some(have) if *have.json == *json => {
                    have.rev = r.rev;
                    have.live = is_live;
                }
                _ => {
                    let changed = self.stamp();
                    self.rows.insert(id.clone(), Row { rev: r.rev, live: is_live, json: json.into(), changed });
                }
            }
        }
        if order != self.order {
            let keep: std::collections::HashSet<&String> = order.iter().collect();
            self.rows.retain(|id, _| keep.contains(id));
            self.members = self.stamp();
            self.order = order;
        }
    }

    /// One of the other parts, as it is now.
    pub fn part(&mut self, key: &str, v: &Value) {
        self.put(key, v, false);
    }

    /// A part sent in every answer, whole or after a cursor: a small one
    /// an app reads on its own from any answer (who this hub is: `fleet`).
    pub fn always(&mut self, key: &str, v: &Value) {
        self.put(key, v, true);
    }

    fn put(&mut self, key: &str, v: &Value, always: bool) {
        let json = serde_json::to_string(v).unwrap_or_else(|_| "null".into());
        match self.parts.iter().position(|(k, _)| k == key) {
            Some(i) if *self.parts[i].1.json == *json => self.parts[i].1.always = always,
            Some(i) => {
                let changed = self.stamp();
                self.parts[i].1 = Part { json: json.into(), changed, always };
            }
            None => {
                let changed = self.stamp();
                self.parts.push((key.to_string(), Part { json: json.into(), changed, always }));
            }
        }
    }

    /// Where a cursor this hub gave stands: none when it's another run's,
    /// isn't one, or is ahead of this one.
    fn since(&self, cursor: Option<&str>) -> Option<u64> {
        let (epoch, n) = cursor?.split_once('.')?;
        let n: u64 = n.parse().ok()?;
        (epoch == self.epoch && n <= self.counter).then_some(n)
    }

    /// The answer: everything, or what changed after `cursor`; JSON text.
    pub fn answer(&mut self, cursor: Option<&str>) -> String {
        // What this request changed is stamped: the cursor it gives covers it.
        let since = self.since(cursor);
        if self.pending {
            self.counter += 1;
            self.pending = false;
        }
        let after = since.unwrap_or(0);
        let whole = since.is_none();
        let mut out = String::with_capacity(if whole { 64 + self.rows.values().map(|r| r.json.len() + 1).sum::<usize>() } else { 256 });
        out.push('{');
        for (k, p) in &self.parts {
            if whole || p.always || p.changed > after {
                push_key(&mut out, k);
                out.push_str(&p.json);
                out.push(',');
            }
        }
        push_key(&mut out, "dockets");
        out.push('[');
        let mut first = true;
        for id in &self.order {
            let Some(r) = self.rows.get(id) else { continue };
            if whole || r.changed > after {
                if !first {
                    out.push(',');
                }
                first = false;
                out.push_str(&r.json);
            }
        }
        out.push(']');
        if !whole {
            out.push_str(",\"delta\":true");
            if self.members > after {
                out.push(',');
                push_key(&mut out, "ids");
                out.push_str(&serde_json::to_string(&self.order).unwrap_or_else(|_| "[]".into()));
            }
        }
        out.push(',');
        push_key(&mut out, "cursor");
        out.push_str(&serde_json::to_string(&format!("{}.{}", self.epoch, self.counter)).unwrap_or_default());
        out.push('}');
        out
    }
}

fn push_key(out: &mut String, k: &str) {
    out.push_str(&serde_json::to_string(k).unwrap_or_default());
    out.push(':');
}

/// What an app does with an answer (web/src/follow.ts `foldState`, the Mac
/// app's `HubState.fold`): the state it holds, with a delta laid over it.
/// None when the delta names a docket it neither has nor sends.
#[cfg(test)]
pub fn fold(held: Option<&Value>, got: &Value) -> Option<Value> {
    let mut got = got.clone();
    let o = got.as_object_mut()?;
    let delta = o.remove("delta").is_some_and(|d| d == true);
    let ids = o.remove("ids");
    let Some(held) = held.filter(|_| delta) else { return Some(got) };
    let mut out = held.as_object()?.clone();
    let rows: HashMap<String, Value> = o["dockets"].as_array()?.iter().map(|d| (d["id"].as_str().unwrap_or_default().to_string(), d.clone())).collect();
    let had: HashMap<String, Value> = out["dockets"].as_array()?.iter().map(|d| (d["id"].as_str().unwrap_or_default().to_string(), d.clone())).collect();
    let order: Vec<String> = match &ids {
        Some(ids) => ids.as_array()?.iter().filter_map(|i| i.as_str().map(str::to_string)).collect(),
        None => out["dockets"].as_array()?.iter().filter_map(|d| d["id"].as_str().map(str::to_string)).collect(),
    };
    let mut list = Vec::new();
    for id in &order {
        list.push(rows.get(id).or_else(|| had.get(id))?.clone());
    }
    for (k, v) in o.iter() {
        if k != "dockets" {
            out.insert(k.clone(), v.clone());
        }
    }
    out.insert("dockets".into(), Value::Array(list));
    Some(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn st(id: &str, title: &str) -> DocketState {
        let mut s = DocketState::new(id);
        s.title = title.into();
        s
    }

    /// A tiny store's revisions: each `put` a new one.
    #[derive(Default)]
    struct Revs {
        next: u64,
        all: Vec<Rev>,
    }

    impl Revs {
        fn put(&mut self, s: DocketState) {
            self.next += 1;
            self.all.retain(|r| r.st.id != s.id);
            let n = |id: &str| id.rsplit_once('-').and_then(|(_, n)| n.parse::<i64>().ok()).unwrap_or(0);
            self.all.push(Rev { rev: self.next, st: Arc::new(s) });
            self.all.sort_by(|a, b| n(&b.st.id).cmp(&n(&a.st.id)).then_with(|| a.st.id.cmp(&b.st.id)));
        }
        fn drop_one(&mut self, id: &str) {
            self.all.retain(|r| r.st.id != id);
        }
    }

    fn refresh(l: &mut Listing, revs: &Revs, live: &str, extra: &Value, cursor: Option<&str>) -> Value {
        l.dockets(&revs.all, |s| s.id == live, |s| json!({ "id": s.id, "title": s.title, "live": s.id == live }));
        l.part("review", extra);
        l.part("owner", &json!("you"));
        serde_json::from_str(&l.answer(cursor)).unwrap()
    }

    fn without_cursor(mut v: Value) -> Value {
        v.as_object_mut().unwrap().remove("cursor");
        v
    }

    /// A part sent always is in every answer, a delta that changed nothing
    /// too; a part that isn't, only when it changed.
    #[test]
    fn a_part_sent_always_is_in_every_answer() {
        let mut l = Listing::default();
        l.part("owner", &json!("jo"));
        l.always("fleet", &json!({ "prefix": "D" }));
        let whole: Value = serde_json::from_str(&l.answer(None)).unwrap();
        let c = whole["cursor"].as_str().unwrap().to_string();
        l.part("owner", &json!("jo"));
        l.always("fleet", &json!({ "prefix": "D" }));
        let d: Value = serde_json::from_str(&l.answer(Some(&c))).unwrap();
        assert_eq!(d["fleet"], json!({ "prefix": "D" }));
        assert!(d.get("owner").is_none());
        let mut want = whole.clone();
        want["cursor"] = d["cursor"].clone();
        assert_eq!(fold(Some(&whole), &d).unwrap(), want);
    }

    #[test]
    fn a_refresh_after_a_cursor_carries_only_what_changed() {
        let mut l = Listing::default();
        let mut revs = Revs::default();
        for i in 1..=5 {
            revs.put(st(&format!("D-{i}"), &format!("Docket {i}")));
        }
        let full = refresh(&mut l, &revs, "", &json!({ "prs": [] }), None);
        assert_eq!(full["dockets"].as_array().unwrap().len(), 5);
        assert!(full.get("delta").is_none() && full.get("ids").is_none());
        assert_eq!(full["dockets"][0]["id"], "D-5", "newest first");
        let c1 = full["cursor"].as_str().unwrap().to_string();

        // Nothing changed: nothing but the cursor, the same one.
        let none = refresh(&mut l, &revs, "", &json!({ "prs": [] }), Some(&c1));
        assert_eq!(none, json!({ "dockets": [], "delta": true, "cursor": c1 }));

        // One docket written, Review moved: those two only.
        revs.put(st("D-3", "Renamed"));
        let d = refresh(&mut l, &revs, "", &json!({ "prs": [1] }), Some(&c1));
        assert_eq!(d["dockets"], json!([{ "id": "D-3", "title": "Renamed", "live": false }]));
        assert_eq!(d["review"], json!({ "prs": [1] }));
        assert!(d.get("owner").is_none() && d.get("ids").is_none());
        let c2 = d["cursor"].as_str().unwrap().to_string();
        assert_ne!(c1, c2);

        // A state written again the same: no change to send.
        revs.put(st("D-3", "Renamed"));
        assert_eq!(refresh(&mut l, &revs, "", &json!({ "prs": [1] }), Some(&c2))["dockets"], json!([]));

        // A new docket, one gone: the list's ids come along.
        revs.put(st("D-6", "New"));
        revs.drop_one("D-1");
        let d = refresh(&mut l, &revs, "", &json!({ "prs": [1] }), Some(&c2));
        assert_eq!(d["ids"], json!(["D-6", "D-5", "D-4", "D-3", "D-2"]));
        assert_eq!(d["dockets"], json!([{ "id": "D-6", "title": "New", "live": false }]));

        // An old cursor still gets everything since it.
        let d = refresh(&mut l, &revs, "", &json!({ "prs": [1] }), Some(&c1));
        let ids: Vec<&str> = d["dockets"].as_array().unwrap().iter().map(|x| x["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["D-6", "D-3"]);
    }

    #[test]
    fn a_cursor_this_run_didnt_give_gets_the_whole_state() {
        let mut l = Listing::default();
        let mut revs = Revs::default();
        revs.put(st("D-1", "One"));
        let full = refresh(&mut l, &revs, "", &json!(null), None);
        let mine = full["cursor"].as_str().unwrap().to_string();
        let (epoch, n) = mine.split_once('.').unwrap();
        let ahead = format!("{epoch}.{}", n.parse::<u64>().unwrap() + 5);
        for c in ["", "garbage", "abc.1", "0.0", &format!("{epoch}.x"), &ahead, &format!("other{epoch}.1")] {
            let got = refresh(&mut l, &revs, "", &json!(null), Some(c));
            assert_eq!(without_cursor(got.clone()), without_cursor(full.clone()), "{c}");
            assert!(got.get("delta").is_none(), "{c}");
        }
    }

    #[test]
    fn a_live_dockets_row_is_made_every_time_and_sent_when_it_differs() {
        let mut l = Listing::default();
        let mut revs = Revs::default();
        revs.put(st("D-1", "Quiet"));
        revs.put(st("D-2", "Busy"));
        let made = std::cell::Cell::new(0);
        let go = |l: &mut Listing, cursor: Option<&str>, busy: &str| -> Value {
            l.dockets(
                &revs.all,
                |s| s.id == "D-2",
                |s| {
                    made.set(made.get() + 1);
                    json!({ "id": s.id, "live": if s.id == "D-2" { busy } else { "" } })
                },
            );
            serde_json::from_str(&l.answer(cursor)).unwrap()
        };
        let full = go(&mut l, None, "working");
        assert_eq!(made.get(), 2);
        let c = full["cursor"].as_str().unwrap().to_string();
        let same = go(&mut l, Some(&c), "working");
        assert_eq!(made.get(), 3, "only the live one made again");
        assert_eq!(same["dockets"], json!([]));
        let moved = go(&mut l, Some(&c), "blocked");
        assert_eq!(moved["dockets"], json!([{ "id": "D-2", "live": "blocked" }]));
    }

    /// The property every app relies on: whatever happens between two
    /// refreshes, the state it holds after folding the delta is the whole
    /// state, exactly. Many random runs of writes, new and gone dockets,
    /// live rows and parts, with apps holding cursors of every age.
    #[test]
    fn folding_deltas_always_gives_the_whole_state() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for _run in 0..40 {
            let mut l = Listing::default();
            let mut revs = Revs::default();
            let mut next_id = 1;
            // Apps, each holding what it folded (and its cursor).
            let mut apps: Vec<Option<Value>> = vec![None; 4];
            let mut review = json!({ "prs": [] });
            let mut live = String::new();
            for _step in 0..60 {
                match rnd(6) {
                    0 => {
                        revs.put(st(&format!("D-{next_id}"), "new"));
                        next_id += 1;
                    }
                    1 if !revs.all.is_empty() => {
                        let i = rnd(revs.all.len() as u64) as usize;
                        let id = revs.all[i].st.id.clone();
                        revs.put(st(&id, &format!("t{}", rnd(3))));
                    }
                    2 if !revs.all.is_empty() => {
                        let i = rnd(revs.all.len() as u64) as usize;
                        let id = revs.all[i].st.id.clone();
                        revs.drop_one(&id);
                    }
                    3 => review = json!({ "prs": [rnd(3)] }),
                    4 => live = format!("D-{}", rnd(next_id as u64 + 1)),
                    _ => {}
                }
                let app = rnd(apps.len() as u64) as usize;
                let cursor = apps[app].as_ref().and_then(|v| v["cursor"].as_str().map(str::to_string));
                let lv = live.clone();
                let flip = rnd(2);
                l.dockets(&revs.all, |s| s.id == lv, |s| json!({ "id": s.id, "title": s.title, "live": s.id == lv && flip == 1 }));
                l.part("review", &review);
                let got: Value = serde_json::from_str(&l.answer(cursor.as_deref())).unwrap();
                let folded = fold(apps[app].as_ref(), &got).expect("a delta over what it holds");
                // The whole state, asked for fresh, says the same.
                let whole: Value = serde_json::from_str(&l.answer(None)).unwrap();
                assert_eq!(without_cursor(folded.clone()), without_cursor(whole), "app {app} after a delta from {cursor:?}");
                apps[app] = Some(folded);
            }
        }
    }
}
