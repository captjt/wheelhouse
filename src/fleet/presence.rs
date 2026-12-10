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
/// The most a peer's answer to `presence` may be.
const MAX_PRESENCE: usize = 16 << 10;

/// What this hub knows of a peer's presence.
#[derive(Clone, Debug, Default)]
pub struct Presence {
    /// When it last answered anything, by this hub's clock (Unix ms).
    pub last_heard: Option<i64>,
    /// How many of its agents on the dockets it serves this Mac wait on
    /// you, as it last said.
    pub asks: Option<u64>,
    /// Whether the apps were last told it's awake: a change is said once.
    shown_awake: bool,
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
    if !p.shown_awake {
        p.shown_awake = true;
        shown(core);
    }
}

/// The apps are told presence changed.
fn shown(core: &mut Core) {
    core.live_changed();
    let _ = core.events.send(json!({ "type": "fleet" }));
}

/// Say a peer went quiet, once, when it has: called after each poll.
fn settle(core: &mut Core, node: &str) {
    let now = link::now_ms();
    let Some(p) = core.link.presence.get_mut(node) else { return };
    if p.shown_awake && !awake_at(p, now) {
        p.shown_awake = false;
        shown(core);
    }
}

/// How long ago, in words: `12 s`, `4 min`, `3 h`.
fn ago(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    match s {
        0..=89 => format!("{s} s"),
        90..=5399 => format!("{} min", (s + 30) / 60),
        _ => format!("{} h", (s + 1800) / 3600),
    }
}

/// "studio is asleep (last heard 4 min ago)": how a failed live call says
/// the peer wasn't reached. Never heard at all, it says so plainly.
pub fn asleep_words(core: &Core, node: &str) -> String {
    match core.link.presence.get(node).and_then(|p| p.last_heard) {
        Some(t) => format!("{node} is asleep, or off the network (last heard {} ago)", ago(link::now_ms().saturating_sub(t))),
        None => format!("{node} is asleep, or off the network"),
    }
}

/// Every peer's presence, for `/api/state`: awake or not, when last heard,
/// and how many asks it last said wait. Display only.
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
            json!({ "node": peer.node, "awake": awake_at(&p, now), "last_heard": p.last_heard, "asks": p.asks })
        })
        .collect()
}

/// This hub's presence, for a peer: awake (it answered), its build, and how
/// many of its agents on the dockets it serves that peer wait on you. A
/// count only: which they are goes in `/fleet/v1/agents`, served alike.
pub fn own(core: &Core) -> anyhow::Result<Value> {
    let asks = super::answer::own_agents(core)?.iter().filter(|a| matches!(a["live"]["state"].as_str(), Some("blocked" | "error"))).count();
    Ok(json!({ "node": core.fleet.node(), "time": link::now_ms(), "commit": env!("WH_COMMIT"), "live": super::answer::LIVE, "asks": asks }))
}

/// Ask a peer its presence every [`POLL`], for as long as it's a peer.
pub async fn watch(shared: Shared, node: String) {
    loop {
        let got = super::follow::call_raw(&shared, &node, "GET", "/fleet/v1/presence", None, MAX_PRESENCE).await.ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        {
            let mut core = shared.lock();
            if let Some(v) = got {
                let asks = v["asks"].as_u64().map(|n| n.min(MAX_ASKS));
                let p = core.link.presence.entry(node.clone()).or_default();
                if p.asks != asks {
                    p.asks = asks;
                    shown(&mut core);
                }
            }
            settle(&mut core, &node);
        }
        tokio::time::sleep(POLL).await;
    }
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
