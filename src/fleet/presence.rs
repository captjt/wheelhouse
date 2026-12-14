//! Presence: whether each peer is awake (Spec: "Inbox, approvals and
//! messages", Presence).
//!
//! Each hub asks each peer `/fleet/v1/presence` every 10 seconds, and any
//! answer a peer gives (to that, or to anything else this hub asks it)
//! counts as hearing from it. A peer not heard from for 30 seconds shows
//! as asleep or away, with when it was last heard. Presence is display
//! only: it never moves work, asks or controllers, and never refuses a
//! call by itself. A live call to a peer is always tried; presence only
//! words its failure ("studio is asleep (last heard 4 min ago)").

use serde_json::{Value, json};
use std::time::Duration;

use super::link;
use crate::hub::{Core, Shared};

/// How often a peer is asked.
pub const POLL: Duration = Duration::from_secs(10);
/// How long a peer may go unheard before it shows as asleep or away.
pub const SILENT_MS: i64 = 30_000;
/// The most asks a peer may say it has: a count, never a list.
const MAX_ASKS: u64 = 10_000;
/// The most dockets a peer may say it doesn't serve: a count, never a list.
const MAX_UNSERVED: u64 = 1_000_000;
/// The most a peer's answer to `presence` may be.
const MAX_PRESENCE: usize = 1 << 20;
/// The most of each kind of Inbox item that goes to a peer, newest first.
const MAX_ITEMS: usize = 50;
/// The most of a message's words that go to a peer: longer, it's cut, and
/// read in full on the Mac it's on.
const MAX_BODY: usize = 8 << 10;
/// A review's or a build's text, at most.
const MAX_TEXT: usize = 2000;

/// What this hub knows of a peer's presence.
#[derive(Clone, Debug, Default)]
pub struct Presence {
    /// When it last answered anything, by this hub's clock (Unix ms).
    pub last_heard: Option<i64>,
    /// How many of its agents on the dockets it serves this Mac wait on
    /// you, as it last said.
    pub asks: Option<u64>,
    /// How many of its open dockets it doesn't serve this Mac, as it last
    /// said: a count only (an older build says none).
    pub unserved: Option<u64>,
    /// What waits on you in its Inbox, on the dockets it serves this Mac:
    /// as it last said, checked as it came in.
    pub items: Items,
    /// Whether the apps were last told it's awake: a change is said once.
    shown_awake: bool,
    /// Whether your phone was told it went quiet with asks waiting, this
    /// time: once per sleep.
    asleep_told: bool,
    /// Since when this hub has been awake to watch it (Unix ms): a Mac's
    /// quiet counts only from then, so this hub waking from its own sleep
    /// doesn't take the other for asleep.
    watching_since: Option<i64>,
    /// Which controllers it said it has on (`super::controllers`), checked;
    /// an error when what it said couldn't be read.
    pub controllers: Option<std::result::Result<super::controllers::PeerSaid, String>>,
    /// When it said so, by this hub's clock (Unix ms).
    pub controllers_at: Option<i64>,
    /// When a call to it last didn't connect: asleep, or off the network.
    pub asleep_at: Option<i64>,
    /// When its `hello` was last asked again because the servers it names
    /// as its own changed since (`servers_v`), and the mark it said then.
    rehello_at: Option<i64>,
    rehello_for: Option<String>,
}

/// How long a Mac is quiet before your phone hears it's asleep with asks
/// waiting: longer than the 30 s the apps wait, so a blip doesn't push.
pub const ASLEEP_PUSH_MS: i64 = 60_000;

/// What to push when a Mac went quiet with asks waiting: on the phone's
/// origin only, once per sleep, and only for a Mac heard from since this
/// hub started (never at its start). `None`: nothing to push.
pub fn asleep_push(core: &mut Core, node: &str, now: i64) -> Option<Value> {
    if core.link.phone_origin.is_none() || core.link.phone_origin.as_deref() != core.fleet.node() {
        return None;
    }
    let p = core.link.presence.get(node)?;
    let asks = p.asks.filter(|n| *n > 0)?;
    let quiet_since = p.last_heard.map(|t| t.max(p.watching_since.unwrap_or(t)));
    if p.asleep_told || !quiet_since.is_some_and(|t| now.saturating_sub(t) >= ASLEEP_PUSH_MS) {
        return None;
    }
    let name = link::peer_name(core, node);
    core.link.presence.get_mut(node)?.asleep_told = true;
    let (s, them) = if asks == 1 { ("", "it") } else { ("s", "them") };
    Some(json!({
        "title": format!("{name} asleep with {asks} ask{s} waiting"),
        "body": format!("Answer {them} on {name} once it's back."),
        "tag": format!("asleep:{node}"),
        "url": "/#/inbox",
    }))
}

/// A peer's Inbox items that wait on you: its open messages to you, and
/// its reviews that need you. Shown with its node; a message is answered
/// from here through its hub, a review only on that Mac.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Items {
    pub messages: Vec<Value>,
    pub reviews: Vec<Value>,
    /// Its builds that stopped for you: read only here.
    pub builds: Vec<Value>,
}

/// Whether `p` was heard from within [`SILENT_MS`] of `now`.
pub fn awake_at(p: &Presence, now: i64) -> bool {
    p.last_heard.is_some_and(|t| now.saturating_sub(t) <= SILENT_MS)
}

/// Whether a peer is awake now, as far as this hub has heard.
pub fn awake(core: &Core, node: &str) -> bool {
    core.link.presence.get(node).is_some_and(|p| awake_at(p, link::now_ms()))
}

/// A peer answered (anything at all): it's awake.
pub fn heard(core: &mut Core, node: &str) {
    let p = core.link.presence.entry(node.to_string()).or_default();
    p.last_heard = Some(link::now_ms());
    p.asleep_told = false;
    if !p.shown_awake {
        p.shown_awake = true;
        shown(core);
    }
}

/// A call to a peer didn't connect: it's asleep, or off the network.
pub fn asleep(core: &mut Core, node: &str) {
    core.link.presence.entry(node.to_string()).or_default().asleep_at = Some(link::now_ms());
}

/// The apps are told presence changed.
fn shown(core: &mut Core) {
    core.live_changed();
    let _ = core.events.send(json!({ "type": "fleet" }));
}

/// Say a peer went quiet, once, when it has: called after each poll.
fn settle(core: &mut Core, node: &str) {
    let now = link::now_ms();
    super::answer::expire_held(core, node, now);
    let Some(p) = core.link.presence.get_mut(node) else { return };
    if p.shown_awake && !awake_at(p, now) {
        p.shown_awake = false;
        shown(core);
    }
}

/// A peer unheard so long that what it last said waits on you is let go,
/// as its agents are ([`super::answer::HELD_KEEP_MS`]).
fn let_go(p: &Presence, now: i64) -> bool {
    p.last_heard.is_none_or(|t| now.saturating_sub(t) > super::answer::HELD_KEEP_MS)
}

/// How long ago, in words: `12 s`, `4 min`, `3 h`.
pub fn ago(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    match s {
        0..=89 => format!("{s} s"),
        90..=5399 => format!("{} min", (s + 30) / 60),
        _ => format!("{} h", (s + 1800) / 3600),
    }
}

/// "Mac Studio is asleep (last heard 4 min ago)": how a failed live call
/// says the peer wasn't reached, by the Mac's name (its node id when it
/// gave none), as the apps show it. Never heard at all, it says so plainly.
pub fn asleep_words(core: &Core, node: &str) -> String {
    let name = link::peer_name(core, node);
    match core.link.presence.get(node).and_then(|p| p.last_heard) {
        Some(t) => format!("{name} is asleep, or off the network (last heard {} ago)", ago(link::now_ms().saturating_sub(t))),
        None => format!("{name} is asleep, or off the network"),
    }
}

/// Every peer's presence, for `/api/state`: its docket prefix, awake or
/// not, when last heard, and how many asks it last said wait. Display only.
pub fn status(core: &Core) -> Vec<Value> {
    if !core.link.in_fleet() {
        return Vec::new();
    }
    let now = link::now_ms();
    super::store::peers(core.store.conn())
        .unwrap_or_default()
        .into_iter()
        .map(|peer| {
            let p = core.link.presence.get(&peer.node).cloned().unwrap_or_default();
            // Its docket prefix, so the apps badge its dockets with its name.
            let prefix = core.link.roster.as_ref().and_then(|r| r.nodes.get(&peer.node)).map(|n| n.prefix.clone());
            let mut v = json!({ "node": peer.node, "prefix": prefix, "awake": awake_at(&p, now), "last_heard": p.last_heard, "asks": p.asks });
            // What the phone's one app needs of it: its name, its app's address, whether it relays pushes.
            if let (Some(o), Value::Object(m)) = (v.as_object_mut(), super::web::mac(core, &peer.node)) {
                o.extend(m);
            }
            v
        })
        .collect()
}

/// This hub's presence, for a peer: awake (it answered), its build, how
/// many of its agents on the dockets it serves that peer wait on you (a
/// count: which they are goes in `/fleet/v1/agents`, served alike), and
/// what else waits on you in its Inbox on those dockets. `reviews` is the
/// review controller's list (`review::watch::status`), read off the lock.
/// Nothing from a docket it doesn't serve that peer, nor a memory docket,
/// ever goes: not a title, not a word.
pub fn own(core: &Core, reviews: &Value) -> anyhow::Result<Value> {
    let served = super::answer::AgentsServed::now(core)?;
    let asks = super::answer::own_agents(core)?.iter().filter(|a| matches!(a["live"]["state"].as_str(), Some("blocked" | "error"))).count();
    let mut messages: Vec<Value> = core
        .store
        .messages_where("to_addr = 'me' AND status = 'open' AND docket IS NOT NULL AND entry IS NOT NULL AND from_addr <> ?1", [crate::messages::HUB])?
        .into_iter()
        .filter(|m| m.docket.as_deref().is_some_and(|d| served.has(core, d)))
        .map(|m| {
            // Its agents' asks only: never this hub's own (a Build's "Build
            // it?"), which are answered on this Mac. Cut here, so a few long
            // ones can't make the whole answer too big to take.
            let v = crate::messages::view(core, &m);
            let (body, cut) = cut_at(&m.body, MAX_BODY);
            json!({ "entry": m.entry, "docket": m.docket, "from": v["from"], "from_app": v["from_app"], "subject": m.subject, "body": body, "cut": cut, "options": m.options, "created_at": m.created_at })
        })
        .collect();
    messages.reverse();
    messages.truncate(MAX_ITEMS);
    let mut out_reviews: Vec<Value> = reviews["prs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| !p["attention"].is_null() && p["docket"].as_str().is_some_and(|d| served.has(core, d)))
        .map(|p| {
            let text = p["attention"]["text"].as_str().map(|t| cut_at(t, MAX_TEXT).0);
            json!({ "docket": p["docket"], "key": p["key"], "title": p["title"], "attention": { "kind": p["attention"]["kind"], "round": p["attention"]["round"], "text": text }, "updated_at": p["updated_at"] })
        })
        .collect();
    out_reviews.truncate(MAX_ITEMS);
    // A build's stop lives in this hub's memory, not on the record the peer holds.
    let builds: Vec<Value> = core
        .build
        .attention
        .iter()
        .filter(|(d, _)| served.has(core, d))
        .take(MAX_ITEMS)
        .map(|(d, a)| json!({ "docket": d, "kind": a.kind, "text": cut_at(&a.text, MAX_TEXT).0 }))
        .collect();
    let items = json!({ "messages": messages, "reviews": out_reviews, "builds": builds });
    // Its open dockets it doesn't serve: how many, never which.
    let unserved = super::web::unserved(core)?;
    Ok(json!({
        "node": core.fleet.node(), "time": link::now_ms(), "commit": env!("WH_COMMIT"), "live": super::answer::LIVE, "asks": asks, "unserved": unserved, "items": items,
        "controllers": super::controllers::own(core),
        "servers_v": link::servers_v(core),
    }))
}

/// At most `max` bytes of `t`, cut at a character; and whether it was cut.
fn cut_at(t: &str, max: usize) -> (String, bool) {
    if t.len() <= max {
        return (t.to_string(), false);
    }
    let mut end = max;
    while !t.is_char_boundary(end) {
        end -= 1;
    }
    (t[..end].to_string(), true)
}

/// Text a peer sent for show: only text, at most `max` bytes (cut at a
/// character, and marked), or `None` when it isn't a string.
fn shown_text(v: &Value, max: usize) -> Option<String> {
    let t = super::answer::only_text(v.as_str()?);
    if t.len() <= max {
        return Some(t);
    }
    let mut end = max;
    while !t.is_char_boundary(end) {
        end -= 1;
    }
    Some(format!("{}…", &t[..end]))
}

/// A word a peer sent (a kind, a key, a time): short, and only what such a
/// word is made of.
fn word(v: &Value, max: usize) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.:/#+@".contains(&b))).map(str::to_string)
}

/// What a peer said waits on you in its Inbox, checked: only on its own
/// dockets (whatever it says), each field in shape, only text.
pub fn items_from(core: &Core, node: &str, v: &Value) -> Items {
    let its = |d: &Value| d.as_str().filter(|d| d.len() <= 40 && core.pen_away(d).as_deref() == Some(node)).map(str::to_string);
    let messages = v["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_ITEMS)
        .filter_map(|m| {
            let docket = its(&m["docket"])?;
            let entry = m["entry"].as_str().filter(|e| e.len() == 71 && e.starts_with("sha256:") && e[7..].bytes().all(|b| b.is_ascii_hexdigit()))?;
            let body = m["body"].as_str()?;
            let cut = m["cut"] == true || body.len() > MAX_BODY;
            let options: Vec<String> =
                m["options"].as_array().into_iter().flatten().take(10).filter_map(|o| shown_text(o, 200)).filter(|o| !o.is_empty() && !o.contains('\n')).collect();
            let title = core.store.state(&docket).ok().flatten().map(|s| s.title);
            Some(json!({
                "node": node, "entry": entry, "docket": docket, "title": title,
                "from": shown_text(&m["from"], 120).unwrap_or_else(|| "an agent".into()), "from_app": shown_text(&m["from_app"], 40),
                "subject": shown_text(&m["subject"], 200), "body": shown_text(&json!(body), MAX_BODY), "cut": cut, "options": options,
                "created_at": word(&m["created_at"], 40),
            }))
        })
        .collect();
    let reviews = v["reviews"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_ITEMS)
        .filter_map(|r| {
            let docket = its(&r["docket"])?;
            let a = &r["attention"];
            Some(json!({
                "node": node, "docket": docket, "key": shown_text(&r["key"], 200), "title": shown_text(&r["title"], 300),
                "attention": { "kind": word(&a["kind"], 40), "round": a["round"].as_u64(), "text": shown_text(&a["text"], MAX_TEXT) },
                "updated_at": word(&r["updated_at"], 40),
            }))
        })
        .collect();
    let builds = v["builds"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_ITEMS)
        .filter_map(|b| Some(json!({ "node": node, "docket": its(&b["docket"])?, "kind": word(&b["kind"], 40), "text": shown_text(&b["text"], MAX_TEXT)? })))
        .collect();
    Items { messages, reviews, builds }
}

/// The other Macs' builds that stopped for you, for Attention: as this
/// hub's own build items are, with the Mac's name ("Build on Mac Studio:"),
/// its node id when it gave none, read only here.
pub fn attention(core: &Core) -> Vec<Value> {
    let now = link::now_ms();
    let mut out = Vec::new();
    for (node, p) in core.link.presence.iter().filter(|(_, p)| !let_go(p, now)) {
        let away = !awake_at(p, now);
        let name = link::peer_name(core, node);
        for b in &p.items.builds {
            let docket = b["docket"].as_str().unwrap_or_default();
            let title = core.store.state(docket).ok().flatten().map(|s| s.title);
            out.push(json!({ "docket": docket, "title": title, "kind": "build", "text": format!("Build on {name}: {}", b["text"].as_str().unwrap_or_default()), "node": node, "away": away, "at": null }));
        }
    }
    out
}

/// Every peer's Inbox items, for `/api/state` (`fleet_items`): each with its
/// node, and `away` while that Mac isn't heard from (shown as last heard,
/// greyed, with nothing to press).
pub fn items(core: &Core) -> Value {
    let now = link::now_ms();
    let (mut messages, mut reviews) = (Vec::new(), Vec::new());
    for (node, p) in core.link.presence.iter().filter(|(_, p)| !let_go(p, now)) {
        let away = !awake_at(p, now);
        // Whether that Mac takes this one's answers: if not, nothing to press here.
        let answers = super::answer::takes_answers(core, node) && super::answer::speaks_live(core, node);
        for m in &p.items.messages {
            let mut m = m.clone();
            m["away"] = json!(away);
            m["answers"] = json!(answers);
            messages.push(m);
        }
        for r in &p.items.reviews {
            let mut r = r.clone();
            r["away"] = json!(away);
            reviews.push(r);
        }
    }
    json!({ "messages": messages, "reviews": reviews })
}

/// A peer's message to you, answered from here: not shown again before its
/// hub says what's open next.
pub fn answered(core: &mut Core, node: &str, entry: &str) {
    if let Some(p) = core.link.presence.get_mut(node) {
        let before = p.items.messages.len();
        p.items.messages.retain(|m| m["entry"] != entry);
        if p.items.messages.len() != before {
            shown(core);
        }
    }
}

/// Ask a peer its presence every [`POLL`], for as long as it's a peer.
/// This hub watching a Mac at `now`, its last look at `last`: a gap far
/// longer than its poll means this hub slept (a Mac's lid, too), so the
/// other's quiet is counted from now.
pub fn watching(core: &mut Core, node: &str, last: Option<i64>, now: i64) {
    let slept = last.is_none_or(|l| now.saturating_sub(l) > 3 * POLL.as_millis() as i64);
    // Only for a Mac heard from before: one never heard has no quiet to count.
    if slept && let Some(p) = core.link.presence.get_mut(node) {
        p.watching_since = Some(now);
    }
}

pub async fn watch(shared: Shared, node: String) {
    let mut last = None;
    loop {
        let asked = link::now_ms();
        watching(&mut shared.lock(), &node, last, asked);
        last = Some(asked);
        let res = super::follow::call_raw(&shared, &node, "GET", "/fleet/v1/presence", None, MAX_PRESENCE).await;
        let asleep_now = res.as_ref().err().is_some_and(|e| e.downcast_ref::<super::follow::Asleep>().is_some());
        let answered = res.is_ok();
        let got = res.ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        let got_servers_v = got.as_ref().and_then(|v| v["servers_v"].as_str()).filter(|s| s.len() <= 32 && s.bytes().all(|b| b.is_ascii_hexdigit())).map(str::to_string);
        let told = {
            let mut core = shared.lock();
            // Which controllers it runs, as it said: what didn't read is kept
            // as unread, never as off.
            if answered {
                super::controllers::keep_said(&mut core, &node, got.as_ref());
            } else if asleep_now {
                asleep(&mut core, &node);
            }
            // Heard, but its answer not taken (too big, out of shape): what
            // it said before isn't kept as if it were still so.
            let heard_now = core.link.presence.get(&node).and_then(|p| p.last_heard).is_some_and(|t| t >= asked);
            let got = got.or_else(|| heard_now.then(|| json!({})));
            if let Some(v) = got {
                let asks = v["asks"].as_u64().map(|n| n.min(MAX_ASKS));
                let unserved = v["unserved"].as_u64().map(|n| n.min(MAX_UNSERVED));
                let items = items_from(&core, &node, &v["items"]);
                let p = core.link.presence.entry(node.clone()).or_default();
                if p.asks != asks || p.items != items || p.unserved != unserved {
                    p.asks = asks;
                    p.unserved = unserved;
                    p.items = items;
                    shown(&mut core);
                }
            }
            settle(&mut core, &node);
            asleep_push(&mut core, &node, link::now_ms())
        };
        if let Some(note) = told.filter(|_| crate::push::on())
            && let Err(e) = crate::push::send_all(&shared, &note).await
        {
            say!("push: {e:#}");
        }
        // The servers it names as its own aren't those its last `hello`
        // named (it learned one since: its Rex, its tailnet name): `hello`
        // again, so this hub keeps off them now, not when following next
        // starts again. At most once a minute.
        if stale_hello(&mut shared.lock(), &node, got_servers_v.as_deref()) {
            let _ = super::follow::rehello(&shared, &node).await;
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Whether `node`'s presence says its own servers changed since the
/// `hello` this hub holds: asked again at once for a mark it hadn't said
/// when last asked, and at most once a minute for the same one (a peer
/// whose `hello` and presence keep disagreeing isn't asked each poll).
fn stale_hello(core: &mut Core, node: &str, said: Option<&str>) -> bool {
    let Some(said) = said else { return false };
    let held = super::store::peers(core.store.conn())
        .unwrap_or_default()
        .into_iter()
        .find(|p| p.node == node)
        .and_then(|p| p.hello)
        .and_then(|h| h["servers_v"].as_str().map(str::to_string));
    if held.as_deref() == Some(said) {
        return false;
    }
    let now = link::now_ms();
    let p = core.link.presence.entry(node.to_string()).or_default();
    if p.rehello_for.as_deref() == Some(said) && p.rehello_at.is_some_and(|t| now.saturating_sub(t) < 60_000) {
        return false;
    }
    p.rehello_at = Some(now);
    p.rehello_for = Some(said.to_string());
    true
}

/// A peer that's gone: nothing of it kept.
pub fn drop_peer(core: &mut Core, node: &str) {
    if core.link.presence.remove(node).is_some() {
        shown(core);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A peer's presence naming other servers than its `hello` held here:
    /// `hello` is asked again, at most once a minute; the same, or nothing
    /// said (an older build), never.
    #[test]
    fn a_peer_naming_other_servers_is_asked_hello_again() {
        let mut core = crate::hub::test_core();
        let peer = super::super::store::Peer { node: "studio".into(), url: "http://127.0.0.1:9".into(), hello: Some(json!({ "servers_v": "aa" })), ..Default::default() };
        super::super::store::peer_put(core.store.conn(), &peer).unwrap();
        assert!(!stale_hello(&mut core, "studio", None));
        assert!(!stale_hello(&mut core, "studio", Some("aa")));
        assert!(stale_hello(&mut core, "studio", Some("bb")));
        assert!(!stale_hello(&mut core, "studio", Some("bb")), "once a minute");
        core.link.presence.get_mut("studio").unwrap().rehello_at = Some(link::now_ms() - 61_000);
        assert!(stale_hello(&mut core, "studio", Some("bb")));
    }

    /// Its servers changed again within the minute (its Rex read a moment
    /// after its own names): that's asked about at once, not a minute
    /// later, so this hub keeps off the peer's Rex as soon as it says so
    /// (the fleet e2e's "mbp still follows the studio's Rex", M1-F).
    #[test]
    fn a_mark_said_since_the_last_ask_is_asked_about_at_once() {
        let mut core = crate::hub::test_core();
        let peer = super::super::store::Peer { node: "studio".into(), url: "http://127.0.0.1:9".into(), hello: Some(json!({ "servers_v": "aa" })), ..Default::default() };
        super::super::store::peer_put(core.store.conn(), &peer).unwrap();
        assert!(stale_hello(&mut core, "studio", Some("bb")));
        // Its hello answered "bb"; then it names its Rex too: "cc".
        let peer = super::super::store::Peer { hello: Some(json!({ "servers_v": "bb" })), ..peer };
        super::super::store::peer_put(core.store.conn(), &peer).unwrap();
        assert!(stale_hello(&mut core, "studio", Some("cc")), "a new mark, at once");
        assert!(!stale_hello(&mut core, "studio", Some("cc")), "the same one again, once a minute");
    }

    #[test]
    fn a_peer_unheard_for_thirty_seconds_is_asleep() {
        let p = Presence { last_heard: Some(1_000_000), ..Default::default() };
        assert!(awake_at(&p, 1_000_000));
        assert!(awake_at(&p, 1_030_000), "the edge");
        assert!(!awake_at(&p, 1_030_001));
        assert!(awake_at(&p, 999_000), "a clock that went back a little");
        assert!(!awake_at(&Presence::default(), 0), "never heard");
        assert!(!awake_at(&Presence { last_heard: Some(i64::MIN), ..Default::default() }, i64::MAX));
    }

    #[test]
    fn how_long_ago_in_words() {
        assert_eq!(ago(0), "0 s");
        assert_eq!(ago(42_000), "42 s");
        assert_eq!(ago(240_000), "4 min");
        assert_eq!(ago(3 * 3_600_000), "3 h");
        assert_eq!(ago(-5), "0 s");
    }
}
