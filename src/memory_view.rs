//! What the app shows of memory (crate::memory): each repo's memories with
//! how often they were handed out, one memory's story (its versions, what
//! it was handed to, its links and its neighbours by meaning), what a
//! docket's agent was given, a preview of what a question would get, and a
//! map of a repo's memories laid out by meaning.
//!
//! Everything here reads; nothing goes on the record.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use crate::memory::{self as m, Mem};
use crate::memory_find::{self as f, Found};

/// A memory's vector, by its id.
type Vectors = HashMap<String, Vec<f32>>;
/// Each layout's ids, as a hash, and their places.
type Layout = (u64, HashMap<String, [f64; 2]>);
/// One row of `memory_log`, as `given` reads it.
type Handout = (String, String, Option<String>, String, i64, Option<String>);

/// What counts as new: the last week.
const NEW_SECS: i64 = 7 * 24 * 3600;
/// The events that hand an agent memories it didn't list itself: a
/// prompt's, and its own `wh recall`. A session's start hands out a whole
/// index in some modes, which says nothing about one memory's use.
const HANDING: &str = "('UserPromptSubmit', 'recall')";

/// Each repo with memory: how many live, whose, how many new this week and
/// waiting for a person, and how often its memory was handed out this week.
pub fn repos(conn: &Connection) -> Result<Value> {
    let week = crate::time::ms_ago(NEW_SECS);
    let handed: HashMap<String, i64> = {
        let mut st = conn.prepare(&format!("SELECT repo, COUNT(*) FROM memory_log WHERE at >= ?1 AND ids != '[]' AND repo IS NOT NULL AND event IN {HANDING} GROUP BY repo"))?;
        st.query_map(params![week], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?
    };
    let mut st = conn.prepare(
        "SELECT repo, COUNT(*), SUM(tier = 'accepted'), SUM(tier = 'agent'), SUM(tier IN ('proposed', 'quarantined')), SUM(recorded_at >= ?1), MAX(recorded_at)
         FROM memory WHERE expired_at IS NULL GROUP BY repo ORDER BY COUNT(*) DESC, repo",
    )?;
    let rows: Vec<Value> = st
        .query_map(params![week], |r| {
            let repo: String = r.get(0)?;
            Ok(json!({
                "repo": repo, "live": r.get::<_, i64>(1)?, "person": r.get::<_, i64>(2)?, "agent": r.get::<_, i64>(3)?,
                "waiting": r.get::<_, i64>(4)?, "new": r.get::<_, i64>(5)?, "latest": r.get::<_, Option<String>>(6)?,
                "handed_week": handed.get(&repo).copied().unwrap_or(0),
            }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(json!({ "repos": rows }))
}

/// How often each memory of a repo was handed out, and when last.
fn use_of(conn: &Connection, repo: &str) -> Result<HashMap<String, (i64, String)>> {
    let mut st = conn.prepare(&format!(
        "SELECT j.value, COUNT(*), MAX(l.at) FROM memory_log l, json_each(l.ids) j WHERE l.repo = ?1 AND l.event IN {HANDING} AND json_valid(l.ids) GROUP BY j.value"
    ))?;
    Ok(st.query_map(params![repo], |r| Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?))))?.collect::<rusqlite::Result<_>>()?)
}

/// How often one memory was handed out, and when last.
fn use_one(conn: &Connection, mm: &Mem) -> Result<Option<(i64, String)>> {
    let sql = format!("SELECT COUNT(*), MAX(l.at) FROM memory_log l, json_each(l.ids) j WHERE l.repo = ?1 AND j.value = ?2 AND l.event IN {HANDING} AND json_valid(l.ids)");
    let (n, at): (i64, Option<String>) = conn.query_row(&sql, params![mm.repo, mm.id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(at.filter(|_| n > 0).map(|at| (n, at)))
}

/// A memory as the app lists it: the memory, and its use.
fn listed(mm: &Mem, used: Option<&(i64, String)>, week: &str) -> Value {
    let mut v = serde_json::to_value(mm).unwrap_or(Value::Null);
    if let Some(o) = v.as_object_mut() {
        o.insert("handed".into(), json!(used.map_or(0, |u| u.0)));
        o.insert("last_handed".into(), json!(used.map(|u| u.1.clone())));
        o.insert("new".into(), json!(mm.recorded_at.as_str() >= week));
    }
    v
}

/// A repo's live memories, every tier, newest first, with their use.
pub fn list(conn: &Connection, repo: &str) -> Result<Value> {
    let week = crate::time::ms_ago(NEW_SECS);
    let used = use_of(conn, repo)?;
    let mems = m::live(conn, repo, &["accepted", "agent", "proposed", "quarantined"], 5_000)?;
    // Without their bodies: a list shows subjects and summaries, and a body is up to 64 KiB.
    let rows: Vec<Value> = mems
        .iter()
        .map(|mm| {
            let mut v = listed(mm, used.get(&mm.id), &week);
            if let Some(o) = v.as_object_mut() {
                o.remove("body");
            }
            v
        })
        .collect();
    Ok(json!({ "repo": repo, "memories": rows }))
}

/// `[[name]]` links in a body, in order, each once.
fn link_names(body: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut rest = body;
    while let Some(i) = rest.find("[[") {
        rest = &rest[i + 2..];
        let Some(j) = rest.find("]]") else { break };
        let name = rest[..j].trim();
        if !name.is_empty() && name.len() <= 200 && !name.contains('\n') && !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
        rest = &rest[j + 2..];
    }
    out
}

/// What a `[[name]]` names among `mems`: its subject, or the file it came from.
fn named<'a>(mems: &'a [Mem], name: &str) -> Option<&'a Mem> {
    let file = format!("{name}.md");
    mems.iter().find(|mm| mm.subject == name).or_else(|| mems.iter().find(|mm| mm.source.as_deref() == Some(file.as_str())))
}

/// The name others link to a memory by: its file's stem, else its subject.
fn link_name(mm: &Mem) -> &str {
    mm.source.as_deref().and_then(|s| s.strip_suffix(".md")).unwrap_or(&mm.subject)
}

/// Live memories' vectors in a repo, whatever text they were made from.
fn vectors(conn: &Connection, repo: &str) -> Result<Vectors> {
    let mut st = conn.prepare("SELECT m.id, v.vec FROM memory m JOIN memory_vecs v ON v.sha = m.doc_sha AND v.model = ?2 WHERE m.repo = ?1 AND m.expired_at IS NULL")?;
    Ok(st.query_map(params![repo, f::MODEL], |r| Ok((r.get::<_, String>(0)?, f::from_blob(&r.get::<_, Vec<u8>>(1)?))))?.collect::<rusqlite::Result<_>>()?)
}

/// A closeness to three places, as people read it (no f32 noise: 0.825, not 0.824999988).
fn three(c: f32) -> f64 {
    (c as f64 * 1000.0).round() / 1000.0
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// A short form of a memory, for lists of others.
fn brief(mm: &Mem) -> Value {
    json!({ "id": mm.id, "repo": mm.repo, "subject": mm.subject, "summary": mm.summary, "type": mm.typ, "tier": mm.tier, "live": mm.expired_at.is_none(), "node": mm.node, "signer": mm.signer })
}

/// One memory's story. `None` when there's no such memory.
pub fn one(conn: &Connection, id: &str) -> Result<Option<Value>> {
    let Some(mm) = m::get(conn, id)? else { return Ok(None) };
    let week = crate::time::ms_ago(NEW_SECS);
    // Its versions: back along `replaced_by`, and forward to the newest.
    let mut versions: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::from([mm.id.clone()]);
    let mut older = conn.prepare(&format!("SELECT {} FROM memory m WHERE m.replaced_by = ?1", m::COLS))?;
    // Every one before it: an accept that settles a proposal replaces two at once.
    let mut queue = vec![mm.id.clone()];
    while let Some(at) = queue.pop() {
        for prev in older.query_map(params![at], m::mem)?.collect::<rusqlite::Result<Vec<_>>>()? {
            if versions.len() >= 50 || !seen.insert(prev.id.clone()) {
                continue;
            }
            queue.push(prev.id.clone());
            versions.push(json!({ "id": prev.id, "recorded_at": prev.recorded_at, "actor": prev.actor, "tier": prev.tier, "body": prev.body }));
        }
    }
    versions.sort_by(|a, b| b["recorded_at"].as_str().cmp(&a["recorded_at"].as_str()));
    let mut newer: Option<Value> = None;
    let mut retired = false;
    if let Some(next) = &mm.replaced_by {
        match m::get(conn, next)? {
            Some(n) => newer = Some(brief(&n)),
            None => retired = true,
        }
    }
    // What it was handed to: the latest 50 (its repo's rows only, on their index).
    let mut st = conn.prepare(
        "SELECT l.at, l.event, l.docket, l.how, l.session FROM memory_log l, json_each(l.ids) j WHERE l.repo = ?2 AND j.value = ?1 AND json_valid(l.ids) ORDER BY l.n DESC LIMIT 50",
    )?;
    let handed: Vec<Value> = st
        .query_map(params![mm.id, mm.repo], |r| {
            Ok(json!({ "at": r.get::<_, String>(0)?, "event": r.get::<_, String>(1)?, "docket": r.get::<_, Option<String>>(2)?, "how": r.get::<_, Option<String>>(3)?, "session": r.get::<_, Option<String>>(4)? }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let used = use_one(conn, &mm)?;
    // Its links, each with the name the text links it by (so the app can
    // make `[[name]]` a link), found by name: no other memory's text is read.
    let mut by_name = conn.prepare(&format!(
        "SELECT {} FROM memory m WHERE m.repo = ?1 AND m.expired_at IS NULL AND m.id != ?2 AND (m.subject = ?3 OR m.source = ?4) ORDER BY m.subject = ?3 DESC, m.recorded_at DESC LIMIT 1",
        m::COLS
    ))?;
    let mut links: Vec<Value> = Vec::new();
    for n in link_names(&mm.body).iter().take(50) {
        if let Some(o) = by_name.query_row(params![mm.repo, mm.id, n, format!("{n}.md")], m::mem).optional()? {
            let mut b = brief(&o);
            b["name"] = json!(n);
            links.push(b);
        }
    }
    // Linked from: by its file's name or its subject, as `named` reads a link.
    let (stem, subject) = (format!("[[{}]]", link_name(&mm)), format!("[[{}]]", mm.subject));
    let mut from = conn.prepare(&format!(
        "SELECT {} FROM memory m WHERE m.repo = ?1 AND m.expired_at IS NULL AND m.id != ?2 AND (instr(m.body, ?3) > 0 OR instr(m.body, ?4) > 0) ORDER BY m.recorded_at DESC LIMIT 50",
        m::COLS
    ))?;
    let backlinks: Vec<Value> = from.query_map(params![mm.repo, mm.id, stem, subject], m::mem)?.map(|o| o.map(|o| brief(&o))).collect::<rusqlite::Result<_>>()?;
    // Its neighbours by meaning: vectors only, then the six closest read.
    let vecs = vectors(conn, &mm.repo)?;
    let mut near: Vec<Value> = Vec::new();
    if let Some(v) = vecs.get(&mm.id) {
        let mut by: Vec<(&String, f32)> = vecs.iter().filter(|(id, _)| **id != mm.id).map(|(id, o)| (id, dot(v, o))).filter(|(_, c)| c.is_finite()).collect();
        by.sort_by(|a, b| b.1.total_cmp(&a.1));
        for (id, c) in by.into_iter().take(6) {
            if let Some(o) = m::get(conn, id)? {
                let mut b = brief(&o);
                b["cos"] = json!(three(c));
                near.push(b);
            }
        }
    }
    // The other live versions, while it's in a conflict.
    let rivals: Vec<Value> = match &mm.conflict {
        Some(t) => conn
            .prepare(&format!("SELECT {} FROM memory m WHERE m.conflict = ?1 AND m.expired_at IS NULL AND m.id != ?2 ORDER BY m.signer != 'person', m.id", m::COLS))?
            .query_map(params![t, mm.id], m::mem)?
            .map(|o| o.map(|o| brief(&o)))
            .collect::<rusqlite::Result<_>>()?,
        None => Vec::new(),
    };
    Ok(Some(json!({
        "memory": listed(&mm, used.as_ref(), &week),
        "rivals": rivals,
        "versions": versions, "newer": newer, "retired": retired,
        "handed": handed, "links": links, "backlinks": backlinks, "near": near,
        "proposes": match &mm.proposes { Some(p) => m::get(conn, p)?.map(|o| brief(&o)), None => None },
    })))
}

/// What a docket's agents were given, newest first: each hand-out, and each
/// memory once with how often.
pub fn given(conn: &Connection, docket: &str) -> Result<Value> {
    let mut st = conn.prepare("SELECT at, event, how, ids, chars, repo FROM memory_log WHERE docket = ?1 AND ids != '[]' ORDER BY n DESC LIMIT 200")?;
    let rows: Vec<Handout> = st.query_map(params![docket], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut mems: HashMap<String, Option<Mem>> = HashMap::new();
    let mut counts: Vec<(String, i64, String)> = Vec::new();
    let mut outs = Vec::new();
    for (at, event, how, ids, chars, repo) in rows {
        let ids: Vec<String> = serde_json::from_str(&ids).unwrap_or_default();
        for id in &ids {
            if !mems.contains_key(id) {
                let got = m::get(conn, id).ok().flatten();
                mems.insert(id.clone(), got);
            }
            match counts.iter_mut().find(|c| &c.0 == id) {
                Some(c) => c.1 += 1,
                None => counts.push((id.clone(), 1, at.clone())),
            }
        }
        outs.push(json!({ "at": at, "event": event, "how": how, "chars": chars, "repo": repo, "ids": ids }));
    }
    let memories: Vec<Value> = counts
        .iter()
        .filter_map(|(id, n, last)| {
            let mut b = brief(mems.get(id)?.as_ref()?);
            b["times"] = json!(n);
            b["last"] = json!(last);
            Some(b)
        })
        .collect();
    Ok(json!({ "docket": docket, "handouts": outs, "memories": memories }))
}

/// A preview, from what the hook itself found (`crate::memory_find::find`):
/// the shortlist in order, each with its keyword and meaning ranks and its
/// closeness, and which were handed over.
/// `fits`: the ids the hook's text would hold (crate::memory::fitted), in
/// order; `off`: why the hub hands out nothing at all, if it doesn't.
pub fn explained(repo: &str, q: &str, found: &Found, fits: &[String], off: Option<&str>) -> Value {
    let t = &found.trace;
    let mut by_meaning: Vec<(&String, &f32)> = t.cos.iter().collect();
    by_meaning.sort_by(|a, b| b.1.total_cmp(a.1).then_with(|| a.0.cmp(b.0)));
    let meaning: HashMap<&str, usize> = by_meaning.iter().enumerate().map(|(i, (id, _))| (id.as_str(), i + 1)).collect();
    let kw: HashMap<&str, usize> = t.keywords.iter().enumerate().map(|(i, id)| (id.as_str(), i + 1)).collect();
    let handed: Vec<&str> = if off.is_some() { Vec::new() } else { fits.iter().map(String::as_str).collect() };
    // Found, but over the hook's budget: shown as such.
    let cut: Vec<&str> = found.hits.iter().map(|(mm, _)| mm.id.as_str()).filter(|id| !handed.contains(id)).collect();
    let row = |mm: &Mem, rank: Option<usize>| {
        let mut b = brief(mm);
        b["rank"] = json!(rank);
        b["keywords"] = json!(kw.get(mm.id.as_str()));
        b["meaning"] = json!(meaning.get(mm.id.as_str()));
        b["cos"] = json!(t.cos.get(&mm.id).map(|c| three(*c)));
        b["handed"] = json!(handed.iter().position(|h| *h == mm.id).map(|i| i + 1));
        b["cut"] = json!(cut.contains(&mm.id.as_str()));
        b
    };
    let mut shortlist: Vec<Value> = t.shortlist.iter().enumerate().map(|(i, mm)| row(mm, Some(i + 1))).collect();
    // A pick may hand over what the trace didn't keep (it never should): shown all the same.
    for (mm, _) in &found.hits {
        if !t.shortlist.iter().any(|s| s.id == mm.id) {
            shortlist.push(row(mm, None));
        }
    }
    json!({
        "repo": repo, "query": q, "how": found.how, "floor": three(t.floor), "by_meaning": !t.cos.is_empty(),
        "shortlist": shortlist, "handed": handed, "off": off,
    })
}

// ---- the map ----

/// The last layout of each repo: its ids' places, kept to start the next
/// one from, so a memory added or retired doesn't throw the map about.
/// How many repos' layouts are kept (for tests).
#[cfg(test)]
pub fn layouts_kept() -> usize {
    LAYOUTS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(0, HashMap::len)
}

/// A layout's places, by memory id.
type Places = HashMap<String, [f64; 2]>;
static LAYOUTS: Mutex<Option<HashMap<String, Layout>>> = Mutex::new(None);
/// More than this many memories in a repo: no map (exact t-SNE is O(n²)).
pub const MAP_MAX: usize = 800;
/// One layout at a time: a phone, a browser and the Mac asking at once wait
/// for the first, then find its map cached.
static LAYING: Mutex<()> = Mutex::new(());
/// Repos whose layouts are kept: enough for every repo a person has.
const LAYOUTS_KEPT: usize = 64;

/// What a repo's map is made from: its live memories with a vector.
pub fn map_input(conn: &Connection, repo: &str) -> Result<(Vec<Mem>, Vectors)> {
    let mems = m::live(conn, repo, &["accepted", "agent", "proposed", "quarantined"], 5_000)?;
    let vecs = vectors(conn, repo)?;
    Ok((mems, vecs))
}

/// A repo's map: each memory with a vector placed in [0, 1]² by meaning,
/// and the links between them. Off the lock: this is the slow part.
pub fn map(repo: &str, mems: &[Mem], vecs: &Vectors) -> Value {
    let mut placed: Vec<(&Mem, &Vec<f32>)> = mems.iter().filter_map(|mm| Some((mm, vecs.get(&mm.id)?))).collect();
    placed.sort_by(|a, b| a.0.id.cmp(&b.0.id));
    let unplaced = mems.len() - placed.len();
    if placed.len() > MAP_MAX {
        return json!({ "repo": repo, "points": [], "links": [], "unplaced": mems.len(), "too_many": true });
    }
    let key = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for (mm, _) in &placed {
            mm.id.hash(&mut h);
        }
        h.finish()
    };
    // The same memories: the same map. Else the last places, to start from.
    // Ok(Some): this very map; Err: the last places, to start from.
    let cached = || -> Result<Option<Places>, Places> {
        let g = LAYOUTS.lock().unwrap_or_else(|e| e.into_inner());
        match g.as_ref().and_then(|l| l.get(repo)) {
            Some((k, pts)) if *k == key => Ok(Some(pts.clone())),
            Some((_, pts)) => Err(pts.clone()),
            None => Ok(None),
        }
    };
    if let Ok(Some(pts)) = cached() {
        return drawn(repo, &placed, &pts, unplaced, mems);
    }
    let _laying = LAYING.lock().unwrap_or_else(|e| e.into_inner());
    let prev = match cached() {
        // Laid out while this waited its turn.
        Ok(Some(pts)) => return drawn(repo, &placed, &pts, unplaced, mems),
        Ok(None) => HashMap::new(),
        Err(prev) => prev,
    };
    let ids: Vec<&str> = placed.iter().map(|(mm, _)| mm.id.as_str()).collect();
    let vs: Vec<&[f32]> = placed.iter().map(|(_, v)| v.as_slice()).collect();
    let start: Vec<Option<[f64; 2]>> = ids.iter().map(|id| prev.get(*id).copied()).collect();
    let ys = tsne(&vs, &start);
    let pts: HashMap<String, [f64; 2]> = ids.iter().zip(ys).map(|(id, y)| (id.to_string(), y)).collect();
    // Kept only when there's a map to keep, and for so many repos: a name
    // asked for that has no memories doesn't grow the cache.
    if placed.len() >= 2 {
        let mut g = LAYOUTS.lock().unwrap_or_else(|e| e.into_inner());
        let l = g.get_or_insert_with(HashMap::new);
        if l.len() >= LAYOUTS_KEPT && !l.contains_key(repo) {
            l.clear();
        }
        l.insert(repo.to_string(), (key, pts.clone()));
    }
    drawn(repo, &placed, &pts, unplaced, mems)
}

/// The map's answer from a layout: points scaled into [0, 1]², the links.
fn drawn(repo: &str, placed: &[(&Mem, &Vec<f32>)], pts: &HashMap<String, [f64; 2]>, unplaced: usize, mems: &[Mem]) -> Value {
    let all: Vec<[f64; 2]> = placed.iter().filter_map(|(mm, _)| pts.get(&mm.id).copied()).collect();
    let (mut lo, mut hi) = ([f64::MAX; 2], [f64::MIN; 2]);
    for p in &all {
        for d in 0..2 {
            lo[d] = lo[d].min(p[d]);
            hi[d] = hi[d].max(p[d]);
        }
    }
    let span = (hi[0] - lo[0]).max(hi[1] - lo[1]).max(1e-9);
    let off = [(span - (hi[0] - lo[0])) / 2.0, (span - (hi[1] - lo[1])) / 2.0];
    let points: Vec<Value> = placed
        .iter()
        .filter_map(|(mm, _)| {
            let p = pts.get(&mm.id)?;
            let x = if all.len() < 2 { 0.5 } else { (p[0] - lo[0] + off[0]) / span };
            let y = if all.len() < 2 { 0.5 } else { (p[1] - lo[1] + off[1]) / span };
            Some(json!({ "id": mm.id, "x": (x * 10_000.0).round() / 10_000.0, "y": (y * 10_000.0).round() / 10_000.0 }))
        })
        .collect();
    let on: HashSet<&str> = placed.iter().map(|(mm, _)| mm.id.as_str()).collect();
    let mut links: Vec<[&str; 2]> = Vec::new();
    for mm in mems.iter().filter(|mm| on.contains(mm.id.as_str())) {
        for n in link_names(&mm.body) {
            if let Some(o) = named(mems, &n).filter(|o| o.id != mm.id && on.contains(o.id.as_str())) {
                let pair = if mm.id < o.id { [mm.id.as_str(), o.id.as_str()] } else { [o.id.as_str(), mm.id.as_str()] };
                if !links.contains(&pair) {
                    links.push(pair);
                }
            }
        }
    }
    json!({ "repo": repo, "points": points, "links": links, "unplaced": unplaced })
}

/// A small, deterministic random source (xorshift), for t-SNE's start.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
    fn normal(&mut self) -> f64 {
        let (u, v) = (self.next().max(1e-12), self.next());
        (-2.0 * u.ln()).sqrt() * (std::f64::consts::TAU * v).cos()
    }
}

/// Exact t-SNE of unit vectors into 2-D (van der Maaten & Hinton, 2008),
/// distances by cosine. `start`: a place to begin each from, when it had
/// one in the last layout; the rest start beside their nearest that did,
/// or at random. Begun from an old layout, it runs shorter and without
/// early exaggeration, so the map moves only as much as it must.
pub fn tsne(vs: &[&[f32]], start: &[Option<[f64; 2]>]) -> Vec<[f64; 2]> {
    let n = vs.len();
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![[0.0, 0.0]];
    }
    // Squared distances on the unit sphere: 2 − 2·cos.
    let mut d = vec![0.0f64; n * n];
    for i in 0..n {
        for j in i + 1..n {
            let c = vs[i].iter().zip(vs[j]).map(|(a, b)| (*a as f64) * (*b as f64)).sum::<f64>();
            let v = (2.0 - 2.0 * c).max(0.0);
            d[i * n + j] = v;
            d[j * n + i] = v;
        }
    }
    // P: each row's Gaussian at the perplexity, by bisection on its precision.
    let perplexity = (18.0f64).min((n as f64 - 1.0) / 3.0).max(1.0);
    let target = perplexity.ln();
    let mut p = vec![0.0f64; n * n];
    for i in 0..n {
        let (mut beta, mut lo, mut hi) = (1.0f64, 0.0f64, f64::INFINITY);
        for _ in 0..64 {
            let mut sum = 0.0;
            let mut h = 0.0;
            for j in 0..n {
                if j != i {
                    let w = (-beta * d[i * n + j]).exp();
                    p[i * n + j] = w;
                    sum += w;
                    h += w * d[i * n + j];
                }
            }
            if sum <= 0.0 {
                hi = beta;
                beta = (lo + hi) / 2.0;
                continue;
            }
            let entropy = sum.ln() + beta * h / sum;
            for j in 0..n {
                p[i * n + j] /= sum;
            }
            let diff = entropy - target;
            if diff.abs() < 1e-5 {
                break;
            }
            if diff > 0.0 {
                lo = beta;
                beta = if hi.is_finite() { (beta + hi) / 2.0 } else { beta * 2.0 };
            } else {
                hi = beta;
                beta = (beta + lo) / 2.0;
            }
        }
    }
    for i in 0..n {
        for j in i + 1..n {
            let v = ((p[i * n + j] + p[j * n + i]) / (2.0 * n as f64)).max(1e-12);
            p[i * n + j] = v;
            p[j * n + i] = v;
        }
        p[i * n + i] = 0.0;
    }
    // Where each starts.
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ n as u64);
    let warm = start.iter().filter(|s| s.is_some()).count() * 2 >= n;
    let mut y: Vec<[f64; 2]> = (0..n)
        .map(|i| match start.get(i).copied().flatten() {
            Some(s) if warm => s,
            _ => [rng.normal() * 1e-4, rng.normal() * 1e-4],
        })
        .collect();
    if warm {
        // The new ones begin beside their nearest that has a place.
        for i in 0..n {
            if start.get(i).copied().flatten().is_none()
                && let Some(j) = (0..n).filter(|&j| start.get(j).copied().flatten().is_some()).min_by(|&a, &b| d[i * n + a].total_cmp(&d[i * n + b]))
            {
                y[i] = [y[j][0] + rng.normal() * 0.5, y[j][1] + rng.normal() * 0.5];
            }
        }
    }
    let (iters, exaggerate) = if warm { (300, 0) } else { (1000, 250) };
    let lr = (n as f64 / 12.0).max(50.0);
    let mut gains = vec![[1.0f64; 2]; n];
    let mut vel = vec![[0.0f64; 2]; n];
    let mut q = vec![0.0f64; n * n];
    for it in 0..iters {
        let ex = if it < exaggerate { 12.0 } else { 1.0 };
        let momentum = if it < 250 && !warm { 0.5 } else { 0.8 };
        let mut qsum = 0.0;
        for i in 0..n {
            for j in i + 1..n {
                let dx = y[i][0] - y[j][0];
                let dy = y[i][1] - y[j][1];
                let w = 1.0 / (1.0 + dx * dx + dy * dy);
                q[i * n + j] = w;
                q[j * n + i] = w;
                qsum += 2.0 * w;
            }
        }
        let qsum = qsum.max(1e-12);
        for i in 0..n {
            let mut g = [0.0f64; 2];
            for j in 0..n {
                if i == j {
                    continue;
                }
                let w = q[i * n + j];
                let m = (ex * p[i * n + j] - w / qsum) * w;
                g[0] += 4.0 * m * (y[i][0] - y[j][0]);
                g[1] += 4.0 * m * (y[i][1] - y[j][1]);
            }
            for k in 0..2 {
                gains[i][k] = if (g[k] > 0.0) != (vel[i][k] > 0.0) { gains[i][k] + 0.2 } else { (gains[i][k] * 0.8).max(0.01) };
                vel[i][k] = momentum * vel[i][k] - lr * gains[i][k] * g[k];
            }
        }
        let mut mean = [0.0f64; 2];
        for i in 0..n {
            for k in 0..2 {
                y[i][k] += vel[i][k];
                mean[k] += y[i][k] / n as f64;
            }
        }
        for yi in y.iter_mut() {
            yi[0] -= mean[0];
            yi[1] -= mean[1];
        }
    }
    y
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(v: &[f32]) -> Vec<f32> {
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        v.iter().map(|x| x / n).collect()
    }

    #[test]
    fn the_map_keeps_close_things_close_and_stays_put() {
        // Two tight groups far apart.
        let mut vs: Vec<Vec<f32>> = Vec::new();
        for i in 0..8 {
            vs.push(unit(&[1.0, 0.05 * i as f32, 0.0, 0.0]));
            vs.push(unit(&[0.0, 0.0, 1.0, 0.05 * i as f32]));
        }
        let refs: Vec<&[f32]> = vs.iter().map(Vec::as_slice).collect();
        let y = tsne(&refs, &vec![None; refs.len()]);
        let dist = |a: [f64; 2], b: [f64; 2]| ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt();
        let within: f64 = (0..7).map(|i| dist(y[2 * i], y[2 * i + 2])).sum::<f64>() / 7.0;
        let across: f64 = (0..8).map(|i| dist(y[2 * i], y[2 * i + 1])).sum::<f64>() / 8.0;
        assert!(across > 2.0 * within, "groups apart: within {within:.2}, across {across:.2}");
        // The same input: the same layout. Begun from it with one added: little moves.
        assert_eq!(tsne(&refs, &vec![None; refs.len()]), y);
        let mut more = refs.clone();
        let extra = unit(&[1.0, 0.2, 0.0, 0.0]);
        more.push(&extra);
        let start: Vec<Option<[f64; 2]>> = y.iter().map(|p| Some(*p)).chain([None]).collect();
        let y2 = tsne(&more, &start);
        let spread: f64 = y.iter().map(|p| dist(*p, [0.0, 0.0])).fold(0.0, f64::max);
        let moved: f64 = (0..y.len()).map(|i| dist(y[i], y2[i])).sum::<f64>() / y.len() as f64;
        assert!(moved < spread * 0.5, "moved {moved:.2} of a map {spread:.2} across");
        assert!(dist(y2[16], y2[0]) < dist(y2[16], y2[1]), "the new one lands by its own kind");
        assert!(tsne(&[], &[]).is_empty() && tsne(&[&extra], &[None]) == vec![[0.0, 0.0]]);
    }

    #[test]
    fn links_are_read_once_each_and_only_whole() {
        assert_eq!(link_names("see [[a]] and [[b-c]], [[a]] again, [[ ]] and [[unclosed"), ["a", "b-c"]);
        assert!(link_names("[[two\nlines]]").is_empty());
    }
}
