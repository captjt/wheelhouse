//! Recap across Macs: one recap, whichever Mac it's opened on.
//!
//! Each Mac counts only its own work (`recap::counts_here`, and the tokens
//! of the transcripts on its own disk), and asks each peer for its part,
//! live, over a signed `/fleet/v1/recap` for the same window. Every total
//! crosses; what names a docket (a PR's title, a docket's title and
//! summary, a decision's words, a docket among the most tokens) crosses
//! only for a docket the answering Mac serves the asker, by its own
//! `fleet.serve`, or the asker's own. The rest is counted, unnamed. A peer
//! that doesn't answer, or runs a build from before this, is named as
//! missing, never left out quietly.
//!
//! Everything a peer sends is checked here and rebuilt from what passes:
//! a part that fails any check is left out whole, and named.

use anyhow::{Result, anyhow, bail, ensure};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::time::Duration;

use super::link;
use crate::hub::Shared;

/// What `/fleet/v1/recap` answers with: `{v, part}`.
pub const VERSION: i64 = 1;
/// How long a peer has to answer, all told (it connects within
/// `follow::CONNECT`). A week's part takes it under a second once it has
/// read its transcripts' folders; the first after it starts, a few.
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// How long the recap waits for a peer's part after its own is made: then
/// it's shown without it ("isn't ready yet"), and the peer, which goes on
/// making it, has it kept for the next reload (`CACHE`).
pub const GRACE: Duration = Duration::from_secs(3);
/// How long a part made for a peer is kept, to answer it again at once:
/// the apps reload the recap each minute while it's seen.
pub const CACHE: Duration = Duration::from_secs(120);
/// The most parts kept at once.
const CACHE_MAX: usize = 16;
/// The most a peer's answer may be.
pub const MAX_PART: usize = 4 << 20;
/// The longest window a peer is asked for: the app's 30 days, with the 30
/// before for its comparisons, and a little over.
pub const MAX_DAYS: i64 = 93;
/// The most of each list a part may carry: 30 days of a busy reviewer's
/// PRs, and their 30 before, fit.
const MAX_ITEMS: usize = 2000;
/// How long a peer's ask waits for one of the two recaps made at once.
pub const PERMIT_WAIT: Duration = Duration::from_secs(1);
/// The most review waits a part may carry, for the median.
const MAX_WAITS: usize = 20_000;
/// No count is more than this; a bigger one is garbage.
const MAX_COUNT: u64 = 1_000_000_000_000_000;
/// No cost is more than this many dollars.
const MAX_USD: f64 = 1e9;
/// The most models, providers or top dockets a part's usage may name.
const MAX_MODELS: usize = 200;

// ---- this Mac's part, for a peer ----

/// Whether `peer` may see `docket` named: this Mac serves it to that peer
/// (`fleet.serve`, decided here), or it's the peer's own.
pub fn nameable(roster: Option<&super::roster::Roster>, served: &link::Served, peer: &str, docket: &str) -> bool {
    served.has_for(docket, peer) || roster.and_then(|r| r.home_of(docket)).is_some_and(|n| n.node == peer)
}

/// The window a peer asks for, checked: two times, the first before the
/// second, at most `MAX_DAYS` apart.
pub fn window_ok(since: &str, until: &str) -> Result<()> {
    use time::OffsetDateTime;
    use time::format_description::well_known::Rfc3339;
    ensure!(since.len() <= 40 && until.len() <= 40, "since and until are times");
    let (s, u) = (OffsetDateTime::parse(since, &Rfc3339), OffsetDateTime::parse(until, &Rfc3339));
    let (Ok(s), Ok(u)) = (s, u) else { bail!("since and until are times (RFC 3339)") };
    ensure!(s < u, "since is before until");
    ensure!(u - s <= time::Duration::days(MAX_DAYS), "a recap across Macs is {MAX_DAYS} days at most");
    Ok(())
}

/// A part with what `named` doesn't pass taken out of its lists, each
/// counted instead (`unnamed`). The usage's dockets were folded already
/// (`recap::part_for`).
pub fn redact(mut part: Value, named: impl Fn(&str) -> bool) -> Value {
    let keep = |list: &mut Value, key: &str| -> usize {
        let Some(a) = list.as_array_mut() else { return 0 };
        let before = a.len();
        a.retain(|x| x[key].as_str().is_some_and(&named));
        before - a.len()
    };
    let mut prs = Map::new();
    for g in ["merged", "open", "closed"] {
        prs.insert(g.into(), json!(keep(&mut part["reviews"]["prs"][g], "docket")));
    }
    part["reviews"]["unnamed"] = Value::Object(prs);
    part["agents"]["unnamed"] = json!(keep(&mut part["agents"]["done"], "id"));
    part["builds"]["unnamed"] = json!(keep(&mut part["builds"]["list"], "id"));
    part["you"]["unnamed"] = json!(keep(&mut part["you"]["decisions"], "docket"));
    part
}

/// A part as the asker takes one: each list its newest `MAX_ITEMS`, the
/// waits at most `MAX_WAITS`, and all of it within `MAX_PART`, the longest
/// list halved until it fits. What's cut is still in the totals, which are
/// counts of their own; only its line in a list goes.
pub fn fit(mut part: Value) -> Value {
    const LISTS: [(&[&str], &[&str]); 6] = [
        (&["reviews", "prs", "merged"], &["ended_at", "last_at"]),
        (&["reviews", "prs", "open"], &["last_at"]),
        (&["reviews", "prs", "closed"], &["ended_at", "last_at"]),
        (&["agents", "done"], &["at"]),
        (&["builds", "list"], &["at"]),
        (&["you", "decisions"], &["at"]),
    ];
    fn at<'a>(v: &'a mut Value, path: &[&str]) -> Option<&'a mut Vec<Value>> {
        path.iter().try_fold(v, |v, k| v.get_mut(*k))?.as_array_mut()
    }
    for (path, by) in LISTS {
        if let Some(a) = at(&mut part, path) {
            let t = |x: &Value| by.iter().find_map(|k| x[*k].as_str().map(str::to_string)).unwrap_or_default();
            a.sort_by_key(|x| std::cmp::Reverse(t(x)));
            a.truncate(MAX_ITEMS);
        }
    }
    if let Some(w) = at(&mut part, &["reviews", "waits"]) {
        // Evenly through them, so the median stays about where it was.
        if w.len() > MAX_WAITS {
            let step = w.len().div_ceil(MAX_WAITS);
            *w = w.iter().step_by(step).cloned().collect();
        }
    }
    // Room for the answer's wrapping.
    while serde_json::to_vec(&part).map_or(0, |b| b.len()) > MAX_PART - 1024 {
        let longest = LISTS.iter().map(|(p, _)| *p).max_by_key(|p| at(&mut part, p).map_or(0, |a| a.len()));
        match longest.and_then(|p| at(&mut part, p)) {
            Some(a) if !a.is_empty() => a.truncate(a.len() / 2),
            _ => break,
        }
    }
    part
}

/// A part made for a peer: who asked, for what window, under what this
/// Mac served then (`Served::mark`), so a docket unshared since never
/// comes back named.
pub type Key = (String, String, String, String);

fn kept() -> &'static std::sync::Mutex<Vec<(Key, std::time::Instant, Value)>> {
    static K: std::sync::OnceLock<std::sync::Mutex<Vec<(Key, std::time::Instant, Value)>>> = std::sync::OnceLock::new();
    K.get_or_init(Default::default)
}

/// The part kept for `key`, if it was made within `CACHE`.
pub fn cached(key: &Key) -> Option<Value> {
    let mut k = kept().lock().unwrap_or_else(|e| e.into_inner());
    k.retain(|(_, at, _)| at.elapsed() < CACHE);
    k.iter().find(|(x, _, _)| x == key).map(|(_, _, v)| v.clone())
}

/// Keep a part made for `key`: the newest `CACHE_MAX`.
pub fn keep(key: Key, part: Value) {
    let mut k = kept().lock().unwrap_or_else(|e| e.into_inner());
    k.retain(|(x, at, _)| x != &key && at.elapsed() < CACHE);
    k.push((key, std::time::Instant::now(), part));
    let over = k.len().saturating_sub(CACHE_MAX);
    k.drain(..over);
}

// ---- a peer's part, here ----

/// Why a peer's part isn't in the recap.
#[derive(Debug, Clone, PartialEq)]
pub enum Missing {
    /// It never connected: asleep, or off the network.
    Asleep,
    /// It took the call and didn't answer in time, or broke off.
    NoAnswer,
    /// Its build is from before this route.
    Older,
    /// It said no (its words, cleaned).
    Refused(String),
    /// It answered with a part that doesn't pass.
    Unreadable,
    /// It's making another recap now.
    Busy,
    /// The window is longer than a peer is asked for.
    TooLong,
    /// It's still making it: the next reload has it.
    NotReady,
}

impl Missing {
    pub fn code(&self) -> &'static str {
        match self {
            Missing::Asleep => "asleep",
            Missing::NoAnswer => "no_answer",
            Missing::Older => "older",
            Missing::Refused(_) => "refused",
            Missing::Unreadable => "unreadable",
            Missing::Busy => "busy",
            Missing::TooLong => "too_long",
            Missing::NotReady => "not_ready",
        }
    }

    /// Why `name`'s part isn't in the recap, as a sentence. `ago` is how
    /// long since it was last heard, when known.
    pub fn words(&self, name: &str, ago: Option<&str>) -> String {
        if *self == Missing::NotReady {
            return format!("{name}'s part isn't ready yet: it comes with the next refresh");
        }
        format!("{name}'s part isn't included: {}", self.why(ago))
    }

    fn why(&self, ago: Option<&str>) -> String {
        match self {
            Missing::Asleep => match ago {
                Some(a) => format!("asleep, or off the network (last heard {a} ago)"),
                None => "asleep, or off the network".into(),
            },
            Missing::NoAnswer => format!("it didn't answer within {} seconds", TIMEOUT.as_secs()),
            Missing::Older => "it runs an older Wheelhouse; update it to include its part".into(),
            Missing::Refused(why) => format!("it refused ({why})"),
            Missing::Unreadable => "it sent a recap this Mac couldn't read".into(),
            Missing::Busy => "it's busy making another recap; try again in a moment".into(),
            Missing::TooLong => format!("other Macs' parts come for {MAX_DAYS} days at most"),
            Missing::NotReady => "it isn't ready yet".into(),
        }
    }
}

/// One Mac's part of the recap, or why it's missing.
pub struct Peer {
    pub node: String,
    pub name: String,
    pub part: std::result::Result<Value, Missing>,
    /// When it was last heard (Unix ms), for the words.
    pub last_heard: Option<i64>,
}

/// The peers being asked for their parts: each its own task, which runs
/// to its end (`TIMEOUT` at most) whether or not it's waited for.
pub struct Asking(Vec<(String, String, tokio::task::JoinHandle<Peer>)>);

/// Ask each peer for its part of the window, at once and side by side,
/// each given `timeout`. The hub's lock is held only to sign each request
/// and to note who answered.
pub fn ask_all(shared: &Shared, since: &str, until: &str, timeout: Duration) -> Asking {
    let peers: Vec<(String, String)> = {
        let core = shared.lock();
        if !core.link.in_fleet() {
            return Asking(Vec::new());
        }
        super::store::peers(core.store.conn()).unwrap_or_default().into_iter().map(|p| (p.node.clone(), link::peer_name(&core, &p.node))).collect()
    };
    let days = days_of(since, until);
    let asked = window_ok(since, until).is_ok();
    let path = format!("/fleet/v1/recap?since={}&until={}", enc(since), enc(until));
    let tasks = peers
        .into_iter()
        .map(|(node, name)| {
            let (shared, path, n, nm) = (shared.clone(), path.clone(), node.clone(), name.clone());
            let task = tokio::spawn(async move {
                // A window a peer wouldn't take isn't asked for: it's missing.
                let part = if asked { ask(&shared, &n, &path, days, timeout).await } else { Err(Missing::TooLong) };
                let last_heard = shared.lock().link.presence.get(&n).and_then(|p| p.last_heard);
                Peer { node: n, name: nm, part, last_heard }
            });
            (node, name, task)
        })
        .collect();
    Asking(tasks)
}

impl Asking {
    /// Each peer's part, or why it's missing: one not in by `deadline`
    /// isn't ready yet. Never fails.
    pub async fn parts(self, shared: &Shared, deadline: tokio::time::Instant) -> Vec<Peer> {
        let mut out = Vec::new();
        for (node, name, task) in self.0 {
            let part = match tokio::time::timeout_at(deadline, task).await {
                Ok(Ok(p)) => {
                    out.push(p);
                    continue;
                }
                // A task that panicked has no part to give: said in the log.
                Ok(Err(e)) => {
                    say!("fleet: asking {node} for its recap failed: {e}");
                    Err(Missing::NoAnswer)
                }
                Err(_) => Err(Missing::NotReady),
            };
            let last_heard = shared.lock().link.presence.get(&node).and_then(|p| p.last_heard);
            out.push(Peer { node, name, part, last_heard });
        }
        out
    }
}

/// A query value, percent-encoded.
fn enc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// The days a window spans, as `recap` counts them.
fn days_of(since: &str, until: &str) -> Option<usize> {
    use time::OffsetDateTime;
    use time::format_description::well_known::Rfc3339;
    let (s, u) = (OffsetDateTime::parse(since, &Rfc3339).ok()?, OffsetDateTime::parse(until, &Rfc3339).ok()?);
    Some((((u - s).whole_hours() as f64) / 24.0).ceil().max(1.0) as usize)
}

async fn ask(shared: &Shared, node: &str, path: &str, days: Option<usize>, timeout: Duration) -> std::result::Result<Value, Missing> {
    let Some(days) = days else { return Err(Missing::Unreadable) };
    let req = super::follow::request(shared, node, "GET", path, None).map_err(|e| Missing::Refused(clean(&format!("{e:#}"), 200)))?;
    let resp = match req.timeout(timeout).send().await {
        Ok(r) => r,
        Err(e) if e.is_connect() => return Err(Missing::Asleep),
        Err(_) => return Err(Missing::NoAnswer),
    };
    super::presence::heard(&mut shared.lock(), node);
    let status = resp.status();
    let got = match tokio::time::timeout(timeout, super::follow::read_capped(resp, MAX_PART)).await {
        Ok(Ok(b)) => b,
        // Its words stopped coming in time: no answer. Too many: unreadable.
        Ok(Err(e)) if e.downcast_ref::<reqwest::Error>().is_some_and(|e| e.is_timeout()) => return Err(Missing::NoAnswer),
        Ok(Err(_)) => return Err(Missing::Unreadable),
        Err(_) => return Err(Missing::NoAnswer),
    };
    let v: Option<Value> = serde_json::from_slice(&got).ok();
    if status.is_success() {
        // An older build serves its app's page for a route it doesn't know.
        let Some(v) = v.filter(|v| v["v"].is_i64()) else { return Err(Missing::Older) };
        if v["v"].as_i64().is_none_or(|n| n < VERSION) {
            return Err(Missing::Older);
        }
        return clean_part(&v["part"], days).map_err(|e| {
            say!("fleet: {node}'s recap isn't one this Mac reads: {e:#}");
            Missing::Unreadable
        });
    }
    let said = v.as_ref().and_then(|v| v["error"].as_str()).map(|s| clean(s, 200));
    match (status.as_u16(), said) {
        (503, Some(_)) => Err(Missing::Busy),
        (_, Some(why)) => Err(Missing::Refused(why)),
        (404, None) => Err(Missing::Older),
        (code, None) => Err(Missing::Refused(format!("{code}"))),
    }
}

// ---- checking what a peer sent ----

/// Text a peer sent: on one line, nothing that hides, at most `max`
/// characters.
fn clean(s: &str, max: usize) -> String {
    let t: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).filter(|c| !crate::approve::hidden(*c)).collect();
    let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().count() <= max { t } else { t.chars().take(max.saturating_sub(1)).chain(['…']).collect() }
}

fn count(v: &Value, what: &str) -> Result<i64> {
    match v {
        Value::Null => Ok(0),
        _ => v.as_u64().filter(|n| *n <= MAX_COUNT).map(|n| n as i64).ok_or_else(|| anyhow!("{what} isn't a count")),
    }
}

fn usd(v: &Value, what: &str) -> Result<f64> {
    match v {
        Value::Null => Ok(0.0),
        _ => v.as_f64().filter(|d| d.is_finite() && (0.0..=MAX_USD).contains(d)).ok_or_else(|| anyhow!("{what} isn't dollars")),
    }
}

fn opt_usd(v: &Value, what: &str) -> Result<Value> {
    Ok(if v.is_null() { Value::Null } else { json!(usd(v, what)?) })
}

fn series(v: &Value, days: usize, what: &str, item: impl Fn(&Value) -> Result<Value>) -> Result<Value> {
    let a = v.as_array().ok_or_else(|| anyhow!("{what} isn't a list"))?;
    ensure!(a.len() == days, "{what} has {} days, not {days}", a.len());
    Ok(Value::Array(a.iter().map(item).collect::<Result<_>>()?))
}

fn list<'a>(v: &'a Value, max: usize, what: &str) -> Result<&'a [Value]> {
    match v {
        Value::Null => Ok(&[]),
        _ => {
            let a = v.as_array().ok_or_else(|| anyhow!("{what} isn't a list"))?;
            ensure!(a.len() <= max, "{what} has {} items", a.len());
            Ok(a)
        }
    }
}

/// A string, cleaned, or null.
fn text(v: &Value, max: usize) -> Value {
    v.as_str().map(|s| clean(s, max)).filter(|s| !s.is_empty()).map_or(Value::Null, Value::String)
}

/// A short word from a closed shape: letters, digits, `_`, `-`, `.`, and
/// `[]` (a bot's login, `dependabot[bot]`).
fn word(v: &Value, max: usize) -> Value {
    v.as_str().filter(|s| !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.[]".contains(&b))).map_or(Value::Null, |s| json!(s))
}

/// A docket id, spelled as one, or an error: an item names its docket.
fn docket(v: &Value, what: &str) -> Result<Value> {
    match v.as_str() {
        Some(d) if crate::fleet::DocketId::parse(d).is_some() => Ok(json!(d)),
        _ => bail!("{what} isn't a docket id"),
    }
}

/// A link to open: https only, on one line, at most 500 bytes.
fn url(v: &Value) -> Value {
    v.as_str()
        .filter(|u| {
            u.len() <= 500
                && u.starts_with("https://")
                && !u.chars().any(|c| c.is_whitespace() || c.is_control() || crate::approve::hidden(c) || matches!(c, '<' | '>' | '"' | '\\' | '`' | '(' | ')' | '[' | ']'))
        })
        .map_or(Value::Null, |u| json!(u))
}

/// A time, as RFC 3339, or null.
fn when(v: &Value) -> Value {
    use time::OffsetDateTime;
    use time::format_description::well_known::Rfc3339;
    // In UTC, as this Mac's own are, so the lists sort by time as text.
    v.as_str()
        .filter(|s| s.len() <= 40)
        .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok())
        .and_then(|t| t.checked_to_offset(time::UtcOffset::UTC))
        .and_then(|t| t.format(&Rfc3339).ok())
        .map_or(Value::Null, Value::String)
}

fn pr(p: &Value) -> Result<Value> {
    let verdicts = list(&p["verdicts"], 100, "a PR's verdicts")?.iter().map(|v| word(v, 32)).filter(|v| !v.is_null()).collect::<Vec<_>>();
    Ok(json!({
        "key": text(&p["key"], 120), "full_key": text(&p["full_key"], 200), "title": text(&p["title"], 300), "url": url(&p["url"]),
        "author": word(&p["author"], 60), "docket": docket(&p["docket"], "a PR's docket")?,
        "rounds": count(&p["rounds"], "a PR's rounds")?, "verdicts": verdicts,
        "merge_risk": word(&p["merge_risk"], 20),
        "tokens": if p["tokens"].is_null() { Value::Null } else { json!(count(&p["tokens"], "a PR's tokens")?) },
        "additions": if p["additions"].is_null() { Value::Null } else { json!(count(&p["additions"], "a PR's additions")?) },
        "deletions": if p["deletions"].is_null() { Value::Null } else { json!(count(&p["deletions"], "a PR's deletions")?) },
        "implementation": text(&p["implementation"], 1000),
        "state": word(&p["state"], 20), "outcome": word(&p["outcome"], 20),
        "ended_at": when(&p["ended_at"]), "last_at": when(&p["last_at"]),
    }))
}

fn split(v: &Value, what: &str) -> Result<Value> {
    let mut o = Map::new();
    for k in ["input", "cache_read", "cache_write", "output", "cache_write_1h"] {
        o.insert(k.into(), json!(count(&v[k], what)?));
    }
    Ok(Value::Object(o))
}

/// A model's price, for its tooltip: the four rates and where it came from.
fn price(v: &Value) -> Value {
    let Some(o) = v.as_object() else { return Value::Null };
    let mut out = Map::new();
    for (k, x) in o {
        match k.as_str() {
            "source" => {
                out.insert(k.clone(), text(x, 40));
            }
            _ if crate::pricing::FIELDS.contains(&k.as_str()) => match x.as_f64().filter(|d| d.is_finite() && (0.0..=1e6).contains(d)) {
                Some(d) => {
                    out.insert(k.clone(), json!(d));
                }
                None => return Value::Null,
            },
            _ => {}
        }
    }
    Value::Object(out)
}

fn usage(u: &Value, days: usize) -> Result<Value> {
    if u.is_null() {
        return Ok(Value::Null);
    }
    let w = |v: &Value, what: &str| -> Result<Value> {
        Ok(json!({ "agents": count(&v["agents"], what)?, "builds": count(&v["builds"], what)?, "reviews": count(&v["reviews"], what)? }))
    };
    let wc =
        |v: &Value, what: &str| -> Result<Value> { Ok(json!({ "agents": usd(&v["agents"], what)?, "builds": usd(&v["builds"], what)?, "reviews": usd(&v["reviews"], what)? })) };
    let providers = list(&u["providers"], MAX_MODELS, "providers")?
        .iter()
        .map(|p| -> Result<Value> {
            Ok(json!({ "provider": word(&p["provider"], 40), "name": text(&p["name"], 60), "tokens": count(&p["tokens"], "a provider's tokens")?, "cost": usd(&p["cost"], "a provider's cost")?, "unpriced": count(&p["unpriced"], "a provider's unpriced")? }))
        })
        .collect::<Result<Vec<_>>>()?;
    let models = list(&u["models"], MAX_MODELS, "models")?
        .iter()
        .map(|m| -> Result<Value> {
            Ok(json!({
                "model": text(&m["model"], 80), "provider": word(&m["provider"], 40), "provider_name": text(&m["provider_name"], 60),
                "tokens": count(&m["tokens"], "a model's tokens")?, "split": split(&m["split"], "a model's split")?, "dockets": count(&m["dockets"], "a model's dockets")?,
                "cost": opt_usd(&m["cost"], "a model's cost")?, "unpriced": count(&m["unpriced"], "a model's unpriced")?, "price": price(&m["price"]),
            }))
        })
        .collect::<Result<Vec<_>>>()?;
    let dockets = list(&u["dockets"], MAX_MODELS, "top dockets")?
        .iter()
        .map(|d| -> Result<Value> {
            let models = list(&d["models"], 50, "a docket's models")?.iter().map(|m| text(m, 80)).filter(|m| !m.is_null()).collect::<Vec<_>>();
            let kind = match d["kind"].as_str() {
                Some(k @ ("agents" | "builds" | "reviews")) => json!(k),
                _ => Value::Null,
            };
            let (id, title) = if d["other"] == true { (Value::Null, Value::Null) } else { (docket(&d["id"], "a top docket")?, text(&d["title"], 300)) };
            Ok(json!({
                "id": id, "title": title, "other": d["other"] == true, "kind": kind, "models": models,
                "tokens": count(&d["tokens"], "a docket's tokens")?, "cost": usd(&d["cost"], "a docket's cost")?, "unpriced": count(&d["unpriced"], "a docket's unpriced")?,
            }))
        })
        .collect::<Result<Vec<_>>>()?;
    let unpriced_models = list(&u["unpriced"]["models"], MAX_MODELS, "unpriced models")?
        .iter()
        .map(|m| -> Result<Value> {
            Ok(json!({ "model": text(&m["model"], 80), "provider": word(&m["provider"], 40), "provider_name": text(&m["provider_name"], 60), "tokens": count(&m["tokens"], "unpriced tokens")? }))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({
        "tokens": count(&u["tokens"], "tokens")?, "prev_tokens": count(&u["prev_tokens"], "prev_tokens")?, "split": split(&u["split"], "the split")?,
        "per_day": series(&u["per_day"], days, "tokens per day", |v| Ok(json!(count(v, "a day's tokens")?)))?,
        "providers": providers, "models": models, "work": w(&u["work"], "work")?, "dockets": dockets,
        "cost": usd(&u["cost"], "cost")?, "prev_cost": usd(&u["prev_cost"], "prev_cost")?,
        "cost_per_day": series(&u["cost_per_day"], days, "cost per day", |v| Ok(json!(usd(v, "a day's cost")?)))?,
        "work_cost": wc(&u["work_cost"], "work cost")?,
        "unpriced": { "tokens": count(&u["unpriced"]["tokens"], "unpriced tokens")?, "prev_tokens": count(&u["unpriced"]["prev_tokens"], "unpriced tokens")?, "models": unpriced_models },
    }))
}

/// A peer's part, checked and rebuilt from what passes; any check that
/// fails leaves the whole part out.
pub fn clean_part(p: &Value, days: usize) -> Result<Value> {
    ensure!(p.is_object(), "a part is an object");
    let rv = &p["reviews"];
    let prs = |g: &str| -> Result<Vec<Value>> { list(&rv["prs"][g], MAX_ITEMS, "PRs")?.iter().map(pr).collect() };
    let waits = list(&rv["waits"], MAX_WAITS, "waits")?.iter().map(|v| count(v, "a wait")).collect::<Result<Vec<_>>>()?;
    let unnamed_prs =
        json!({ "merged": count(&rv["unnamed"]["merged"], "unnamed")?, "open": count(&rv["unnamed"]["open"], "unnamed")?, "closed": count(&rv["unnamed"]["closed"], "unnamed")? });
    let reviews = json!({
        "posted": count(&rv["posted"], "posted")?, "prev_posted": count(&rv["prev_posted"], "prev_posted")?,
        "per_day": series(&rv["per_day"], days, "reviews per day", |v| Ok(json!(count(v, "a day's reviews")?)))?,
        "approved": count(&rv["approved"], "approved")?, "changes": count(&rv["changes"], "changes")?, "dismissed": count(&rv["dismissed"], "dismissed")?,
        "merged": count(&rv["merged"], "merged")?, "prev_merged": count(&rv["prev_merged"], "prev_merged")?,
        "waits": waits, "tokens": count(&rv["tokens"], "review tokens")?, "cached_tokens": count(&rv["cached_tokens"], "cached tokens")?,
        "prs": { "merged": prs("merged")?, "open": prs("open")?, "closed": prs("closed")? }, "unnamed": unnamed_prs,
    });
    let ag = &p["agents"];
    let done = list(&ag["done"], MAX_ITEMS, "done")?
        .iter()
        .map(|d| -> Result<Value> {
            Ok(json!({
                "id": docket(&d["id"], "a done docket")?, "title": text(&d["title"], 300), "protocol": word(&d["protocol"], 20), "app": word(&d["app"], 20),
                "turns": count(&d["turns"], "a docket's turns")?, "at": when(&d["at"]), "summary": text(&d["summary"], 1000),
            }))
        })
        .collect::<Result<Vec<_>>>()?;
    let agents = json!({
        "started": count(&ag["started"], "started")?, "turns": count(&ag["turns"], "turns")?,
        "per_day": series(&ag["per_day"], days, "turns per day", |v| Ok(json!(count(v, "a day's turns")?)))?,
        "prompts": count(&ag["prompts"], "prompts")?, "finished": count(&ag["finished"], "finished")?, "done": done, "unnamed": count(&ag["unnamed"], "unnamed")?,
    });
    let bs = &p["builds"];
    let builds_list = list(&bs["list"], MAX_ITEMS, "builds")?
        .iter()
        .map(|b| -> Result<Value> {
            Ok(json!({
                "id": docket(&b["id"], "a build")?, "title": text(&b["title"], 300), "key": text(&b["key"], 200), "repo": text(&b["repo"], 200),
                "pr": if b["pr"].is_null() { Value::Null } else { json!(count(&b["pr"], "a PR number")?) }, "url": url(&b["url"]),
                "opened": b["opened"] == true, "rounds": count(&b["rounds"], "rounds")?, "replies": count(&b["replies"], "replies")?,
                "outcome": word(&b["outcome"], 20), "at": when(&b["at"]),
            }))
        })
        .collect::<Result<Vec<_>>>()?;
    let builds = json!({
        "opened": count(&bs["opened"], "opened")?, "rounds": count(&bs["rounds"], "rounds")?, "replies": count(&bs["replies"], "replies")?, "merged": count(&bs["merged"], "merged")?,
        "list": builds_list, "unnamed": count(&bs["unnamed"], "unnamed")?,
    });
    let you = &p["you"];
    let decisions = list(&you["decisions"], MAX_ITEMS, "decisions")?
        .iter()
        .map(|d| -> Result<Value> {
            Ok(json!({ "docket": docket(&d["docket"], "a decision's docket")?, "title": text(&d["title"], 300), "choice": text(&d["choice"], 300), "subject": text(&d["subject"], 300), "at": when(&d["at"]) }))
        })
        .collect::<Result<Vec<_>>>()?;
    let you = json!({
        "decisions": decisions, "decided": count(&you["decided"], "decided")?, "approved": count(&you["approved"], "approved")?, "denied": count(&you["denied"], "denied")?,
        "asked": count(&you["asked"], "asked")?, "answered": count(&you["answered"], "answered")?, "intents": count(&you["intents"], "intents")?, "unnamed": count(&you["unnamed"], "unnamed")?,
    });
    Ok(json!({ "reviews": reviews, "agents": agents, "builds": builds, "you": you, "usage": usage(&p["usage"], days)? }))
}

// ---- one recap from every Mac's part ----

fn n(v: &Value) -> i64 {
    v.as_i64().unwrap_or(0)
}

fn micros(v: &Value) -> i64 {
    crate::pricing::usd_micros(v.as_f64().unwrap_or(0.0))
}

fn dollars(m: i64) -> Value {
    json!(m as f64 / 1e6)
}

/// Sums of counts at `keys`, across parts.
fn sum(parts: &[&Value], keys: &[&str]) -> Map<String, Value> {
    keys.iter().map(|k| (k.to_string(), json!(parts.iter().fold(0i64, |a, p| a.saturating_add(n(&p[*k])))))).collect()
}

/// Per-day series added day by day (the parts' windows are the same).
fn add_series(parts: &[&Value], money: bool) -> Value {
    let len = parts.iter().filter_map(|p| p.as_array().map(Vec::len)).max().unwrap_or(0);
    let mut out = vec![0i64; len];
    for p in parts {
        for (i, v) in p.as_array().into_iter().flatten().enumerate() {
            out[i] = out[i].saturating_add(if money { micros(v) } else { n(v) });
        }
    }
    if money { json!(out.into_iter().map(|m| m as f64 / 1e6).collect::<Vec<_>>()) } else { json!(out) }
}

fn median(mut v: Vec<i64>) -> Option<i64> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    let k = v.len();
    Some(if k % 2 == 1 { v[k / 2] } else { ((v[k / 2 - 1] as i128 + v[k / 2] as i128) / 2) as i64 })
}

/// A list from every part, newest first by `key`.
fn joined(parts: &[&Value], by: &[&str]) -> Vec<Value> {
    let mut all: Vec<Value> = parts.iter().flat_map(|p| p.as_array().cloned().unwrap_or_default()).collect();
    let t = |x: &Value| by.iter().find_map(|k| x[*k].as_str().map(str::to_string)).unwrap_or_default();
    all.sort_by_key(|x| std::cmp::Reverse(t(x)));
    all
}

fn usage_of(us: &[(&Mac, &Value)]) -> Value {
    let present: Vec<(&Mac, &Value)> = us.iter().copied().filter(|(_, u)| u.is_object()).collect();
    if present.is_empty() {
        return Value::Null;
    }
    let u: Vec<&Value> = present.iter().map(|(_, u)| *u).collect();
    let at = |k: &str| u.iter().map(|x| &x[k]).collect::<Vec<_>>();
    let tot = |k: &str| u.iter().fold(0i64, |a, x| a.saturating_add(n(&x[k])));
    let money = |k: &str| u.iter().fold(0i64, |a, x| a.saturating_add(micros(&x[k])));
    let split_of = |vs: &[&Value]| -> Value {
        let mut o = Map::new();
        for k in ["input", "cache_read", "cache_write", "output", "cache_write_1h"] {
            o.insert(k.into(), json!(vs.iter().fold(0i64, |a, s| a.saturating_add(n(&s[k])))));
        }
        Value::Object(o)
    };
    let split = split_of(&at("split"));
    let input_side = n(&split["input"]).saturating_add(n(&split["cache_read"])).saturating_add(n(&split["cache_write"]));
    // Providers and models, each once.
    let mut providers: BTreeMap<String, (Value, i64, i64, i64)> = BTreeMap::new();
    let mut models: BTreeMap<(String, String), Vec<&Value>> = BTreeMap::new();
    let mut unpriced: BTreeMap<(String, String), (Value, i64)> = BTreeMap::new();
    for x in &u {
        for p in x["providers"].as_array().into_iter().flatten() {
            let e = providers.entry(p["provider"].as_str().unwrap_or("").to_string()).or_insert((p["name"].clone(), 0, 0, 0));
            e.1 = e.1.saturating_add(n(&p["tokens"]));
            e.2 = e.2.saturating_add(micros(&p["cost"]));
            e.3 = e.3.saturating_add(n(&p["unpriced"]));
        }
        for m in x["models"].as_array().into_iter().flatten() {
            models.entry((m["provider"].as_str().unwrap_or("").to_string(), m["model"].as_str().unwrap_or("").to_string())).or_default().push(m);
        }
        for m in x["unpriced"]["models"].as_array().into_iter().flatten() {
            let e = unpriced.entry((m["provider"].as_str().unwrap_or("").to_string(), m["model"].as_str().unwrap_or("").to_string())).or_insert((m.clone(), 0));
            e.1 = e.1.saturating_add(n(&m["tokens"]));
        }
    }
    let mut providers: Vec<Value> =
        providers.into_iter().map(|(p, (name, t, c, un))| json!({ "provider": p, "name": name, "tokens": t, "cost": c as f64 / 1e6, "unpriced": un })).collect();
    providers.sort_by_key(|p| std::cmp::Reverse(n(&p["tokens"])));
    let mut models: Vec<Value> = models
        .into_values()
        .map(|ms| {
            let first = ms[0];
            let priced: Vec<&&Value> = ms.iter().filter(|m| !m["cost"].is_null()).collect();
            json!({
                "model": first["model"], "provider": first["provider"], "provider_name": first["provider_name"],
                "tokens": ms.iter().fold(0i64, |a, m| a.saturating_add(n(&m["tokens"]))),
                "split": split_of(&ms.iter().map(|m| &m["split"]).collect::<Vec<_>>()),
                "dockets": ms.iter().fold(0i64, |a, m| a.saturating_add(n(&m["dockets"]))),
                "cost": if priced.is_empty() { Value::Null } else { dollars(priced.iter().fold(0i64, |a, m| a.saturating_add(micros(&m["cost"])))) },
                "unpriced": ms.iter().fold(0i64, |a, m| a.saturating_add(n(&m["unpriced"]))),
                "price": ms.iter().map(|m| &m["price"]).find(|p| p.is_object()).cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    models.sort_by_key(|m| std::cmp::Reverse(n(&m["tokens"])));
    let mut unpriced: Vec<Value> =
        unpriced.into_values().map(|(m, t)| json!({ "model": m["model"], "provider": m["provider"], "provider_name": m["provider_name"], "tokens": t })).collect();
    unpriced.sort_by_key(|m| std::cmp::Reverse(n(&m["tokens"])));
    // The dockets that took the most, any Mac's, each once: a docket worked
    // on both Macs (under a pen) adds its parts. A peer's unnamed work is one
    // line, by the name this Mac knows it by.
    let mut by_key: BTreeMap<String, Value> = BTreeMap::new();
    for (mac, x) in &present {
        for d in x["dockets"].as_array().into_iter().flatten() {
            let mut d = d.clone();
            let key = if d["other"] == true {
                d["title"] = json!(format!("Other work on {}", mac.name));
                d["node"] = json!(mac.node);
                format!("other:{}", mac.node)
            } else {
                match d["id"].as_str() {
                    Some(id) => format!("id:{id}"),
                    None => continue,
                }
            };
            match by_key.get_mut(&key) {
                None => {
                    by_key.insert(key, d);
                }
                Some(e) => {
                    e["tokens"] = json!(n(&e["tokens"]).saturating_add(n(&d["tokens"])));
                    e["unpriced"] = json!(n(&e["unpriced"]).saturating_add(n(&d["unpriced"])));
                    if !(e["cost"].is_null() && d["cost"].is_null()) {
                        e["cost"] = dollars(micros(&e["cost"]).saturating_add(micros(&d["cost"])));
                    }
                    let mut ms: Vec<Value> = e["models"].as_array().cloned().unwrap_or_default();
                    for m in d["models"].as_array().into_iter().flatten() {
                        if !ms.contains(m) {
                            ms.push(m.clone());
                        }
                    }
                    e["models"] = json!(ms);
                    if e["title"].is_null() {
                        e["title"] = d["title"].clone();
                        e["kind"] = d["kind"].clone();
                    }
                }
            }
        }
    }
    let mut dockets: Vec<Value> = by_key.into_values().collect();
    dockets.sort_by_key(|d| std::cmp::Reverse(n(&d["tokens"])));
    dockets.truncate(10);
    let work = |k: &str| {
        let mut o = Map::new();
        for w in ["agents", "builds", "reviews"] {
            o.insert(
                w.into(),
                if k == "work_cost" {
                    dollars(u.iter().fold(0i64, |a, x| a.saturating_add(micros(&x[k][w]))))
                } else {
                    json!(u.iter().fold(0i64, |a, x| a.saturating_add(n(&x[k][w]))))
                },
            );
        }
        Value::Object(o)
    };
    let notes: Vec<Value> = present.iter().filter(|(m, _)| m.me).flat_map(|(_, x)| x["price_notes"].as_array().cloned().unwrap_or_default()).collect();
    json!({
        "tokens": tot("tokens"), "prev_tokens": tot("prev_tokens"), "split": split,
        "cached": if input_side > 0 { Some(n(&split["cache_read"]) as f64 / input_side as f64) } else { None },
        "per_day": add_series(&at("per_day"), false), "providers": providers, "models": models,
        "work": work("work"), "dockets": dockets,
        "cost": dollars(money("cost")), "prev_cost": dollars(money("prev_cost")),
        "cost_per_day": add_series(&at("cost_per_day"), true),
        "work_cost": work("work_cost"),
        "unpriced": { "tokens": u.iter().fold(0i64, |a, x| a.saturating_add(n(&x["unpriced"]["tokens"]))), "prev_tokens": u.iter().fold(0i64, |a, x| a.saturating_add(n(&x["unpriced"]["prev_tokens"]))), "models": unpriced },
        "price_notes": notes,
    })
}

/// A Mac whose part is in the recap.
pub struct Mac {
    pub node: String,
    pub name: String,
    pub me: bool,
}

/// One recap from this Mac's part (`mine`, first) and its peers'. `fleet`
/// says which Macs' parts are in it and which are missing; it's left out
/// on a hub that isn't in a fleet.
pub fn combine(mine: Value, me: Mac, peers: Vec<Peer>, in_fleet: bool) -> Value {
    let mut macs = vec![(me, mine)];
    let mut missing = Vec::new();
    let now = link::now_ms();
    for p in peers {
        match p.part {
            Ok(part) => macs.push((Mac { node: p.node, name: p.name, me: false }, part)),
            Err(why) => {
                let ago = p.last_heard.map(|t| crate::fleet::presence::ago(now.saturating_sub(t)));
                let words = why.words(&p.name, ago.as_deref());
                missing.push(json!({ "node": p.node, "name": p.name, "why": why.code(), "last_heard": p.last_heard, "words": words }));
            }
        }
    }
    let parts: Vec<&Value> = macs.iter().map(|(_, p)| p).collect();
    let of = |sec: &str| parts.iter().map(|p| &p[sec]).collect::<Vec<_>>();
    let (rv, ag, bs, you) = (of("reviews"), of("agents"), of("builds"), of("you"));
    let base = &macs[0].1;

    let mut reviews = sum(&rv, &["posted", "prev_posted", "approved", "changes", "dismissed", "merged", "prev_merged", "tokens", "cached_tokens"]);
    reviews.insert("per_day".into(), add_series(&rv.iter().map(|r| &r["per_day"]).collect::<Vec<_>>(), false));
    let waits: Vec<i64> = rv.iter().flat_map(|r| r["waits"].as_array().cloned().unwrap_or_default()).filter_map(|w| w.as_i64()).collect();
    reviews.insert("median_to_review".into(), json!(median(waits)));
    let (tok, cached) = (n(&reviews["tokens"]), n(&reviews["cached_tokens"]));
    reviews.insert("cached".into(), if tok > 0 { json!(cached as f64 / tok as f64) } else { Value::Null });
    let prs = |g: &str| json!(joined(&rv.iter().map(|r| &r["prs"][g]).collect::<Vec<_>>(), if g == "open" { &["last_at"] } else { &["ended_at", "last_at"] }));
    reviews.insert("prs".into(), json!({ "merged": prs("merged"), "open": prs("open"), "closed": prs("closed") }));

    let mut agents = sum(&ag, &["started", "turns", "prompts", "finished"]);
    agents.insert("per_day".into(), add_series(&ag.iter().map(|a| &a["per_day"]).collect::<Vec<_>>(), false));
    agents.insert("done".into(), json!(joined(&ag.iter().map(|a| &a["done"]).collect::<Vec<_>>(), &["at"])));

    let mut builds = sum(&bs, &["opened", "rounds", "replies", "merged"]);
    builds.insert("list".into(), json!(joined(&bs.iter().map(|b| &b["list"]).collect::<Vec<_>>(), &["at"])));

    let mut you_out = sum(&you, &["decided", "approved", "denied", "asked", "answered", "intents"]);
    you_out.insert("decisions".into(), json!(joined(&you.iter().map(|y| &y["decisions"]).collect::<Vec<_>>(), &["at"])));

    let usage = usage_of(&macs.iter().map(|(m, p)| (m, &p["usage"])).collect::<Vec<_>>());

    let mut out = json!({
        "since": base["since"], "until": base["until"], "days": base["days"],
        "reviews": reviews, "agents": agents, "builds": builds, "you": you_out,
    });
    if !usage.is_null() {
        out["usage"] = usage;
    }
    if in_fleet {
        let by_mac: Vec<Value> = macs
            .iter()
            .map(|(m, p)| {
                let u = &p["usage"];
                json!({
                    "node": m.node, "name": m.name, "me": m.me,
                    "tokens": n(&u["tokens"]), "cost": dollars(micros(&u["cost"])), "unpriced": n(&u["unpriced"]["tokens"]),
                    "reviews": n(&p["reviews"]["posted"]), "started": n(&p["agents"]["started"]), "finished": n(&p["agents"]["finished"]), "turns": n(&p["agents"]["turns"]),
                })
            })
            .collect();
        let unnamed: Vec<Value> = macs
            .iter()
            .filter(|(m, _)| !m.me)
            .map(|(m, p)| {
                let prs = n(&p["reviews"]["unnamed"]["merged"]).saturating_add(n(&p["reviews"]["unnamed"]["open"])).saturating_add(n(&p["reviews"]["unnamed"]["closed"]));
                json!({
                    "node": m.node, "name": m.name,
                    "prs": { "merged": n(&p["reviews"]["unnamed"]["merged"]), "open": n(&p["reviews"]["unnamed"]["open"]), "closed": n(&p["reviews"]["unnamed"]["closed"]), "all": prs },
                    "done": n(&p["agents"]["unnamed"]), "builds": n(&p["builds"]["unnamed"]), "decisions": n(&p["you"]["unnamed"]),
                })
            })
            .filter(|u| ["done", "builds", "decisions"].iter().any(|k| n(&u[*k]) > 0) || n(&u["prs"]["all"]) > 0)
            .collect();
        // Totals that leave a Mac out say so: whose they are.
        let only = (!missing.is_empty()).then(|| {
            let have: Vec<&str> = macs.iter().map(|(m, _)| m.name.as_str()).collect();
            if have.len() == 1 { format!("These totals are {}'s only.", have[0]) } else { format!("These totals are {} only.", and_list(&have)) }
        });
        out["fleet"] = json!({ "macs": by_mac, "missing": missing, "unnamed": unnamed, "only": only });
    }
    out
}

/// "A and B", "A, B and C": each Mac's own.
fn and_list(names: &[&str]) -> String {
    let own: Vec<String> = names.iter().map(|n| format!("{n}'s")).collect();
    match own.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests;
