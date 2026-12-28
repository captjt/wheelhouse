//! One app on the phone (fleet phase 8, docs/fleet.md "One app on the
//! phone"). The phone keeps the phone origin's app; that app reads each
//! Mac's own hub for that Mac's dockets, at the Mac's own address. So a hub
//! answers a browser from another address, but only from a fleet member's
//! app address, as that member's `hello` names it (`web`), and only on the
//! routes a docket's page and the Inbox need. Everything else from another
//! address is refused as it always was.
//!
//! What a browser from a member's address gets:
//!
//! - a preflight answered for that exact origin (never `*`), with only the
//!   methods and headers the app sends;
//! - `Access-Control-Allow-Origin` naming that one origin, `Vary: Origin`,
//!   never `Allow-Credentials`;
//! - the owner check unchanged (on the tailnet listener it runs before
//!   anything here), and a write still needs `x-wheelhouse`.

use serde_json::Value;

use crate::hub::Core;

/// The sealed push relay's version, said in `hello` (`relay`): a Mac that
/// says it seals its pushes for the phone, and the origin passes them on
/// unread (`super::relay`).
pub const RELAY: u64 = 1;

/// The longest app address taken.
const MAX_ORIGIN: usize = 200;

/// For tests only: `WH_FLEET_WEB`, read from the environment and never
/// from settings, names a stand-in hub's app address (`http://127.0.0.1:PORT`).
/// A hub with it set also takes a loopback address from its peers; a hub
/// without it never does.
fn test_web() -> Option<String> {
    std::env::var("WH_FLEET_WEB").ok().filter(|v| origin_ok(v, true))
}

/// For tests only: `WH_MAC_NAME`, the Mac's name a stand-in hub (one with
/// `WH_FLEET_WEB`) gives in place of this Mac's own, so nothing a test
/// prints carries it. Ignored on any other hub.
pub fn test_mac_name() -> Option<String> {
    test_web()?;
    std::env::var("WH_MAC_NAME").ok().map(|v| super::link::clean_name(&v)).filter(|n| !n.is_empty())
}

/// Whether this is a stand-in hub that takes loopback app addresses.
pub fn loopback_ok() -> bool {
    test_web().is_some()
}

/// This hub's own app address, as its `hello` says it: the tailnet
/// listener's, `https://<mac>.<tailnet>.ts.net:7500`. None before
/// Tailscale says the Mac's name.
pub fn own_web(core: &Core) -> Option<String> {
    if let Some(v) = test_web() {
        return Some(v);
    }
    let host = core.tailnet_host.as_deref()?.to_ascii_lowercase();
    Some(format!("https://{host}:{}", crate::tailnet::TAILNET_PORT)).filter(|o| origin_ok(o, false))
}

/// An app address as a browser sends it in `Origin`, exactly: a scheme,
/// a host and a port, nothing else, in lower case. `https` on a tailnet
/// name (`<mac>.<tailnet>.ts.net`, as `host_ok` takes); `http` on a loopback name with a
/// port only when `loopback` (a stand-in hub's). A port a browser leaves
/// out (443 for https) is never written.
pub fn origin_ok(o: &str, loopback: bool) -> bool {
    if o.is_empty() || o.len() > MAX_ORIGIN || !o.is_ascii() {
        return false;
    }
    let Some((scheme, rest)) = o.split_once("://") else { return false };
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (rest, None),
    };
    let port_ok = |p: &str| !p.is_empty() && p.len() <= 5 && !p.starts_with('0') && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u32>().is_ok_and(|n| n <= 65_535);
    if let Some(p) = port
        && !port_ok(p)
    {
        return false;
    }
    let label_ok =
        |l: &str| !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-') && l.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    let name_ok = host.len() <= 253 && host.split('.').all(label_ok);
    match scheme {
        "https" => name_ok && port != Some("443") && host.ends_with(".ts.net") && host.split('.').count() >= 4,
        "http" => loopback && port.is_some() && port != Some("80") && matches!(host, "127.0.0.1" | "localhost"),
        _ => false,
    }
}

/// The app address this hub answers a browser from, other than its own:
/// the phone origin's (`fleet.phone_origin`), as its last `hello` named
/// it, while it's a live node on the fleet log, and only on this Mac's own
/// tailnet. None when this hub is the origin, or has none: no other Mac's
/// app answers for this one's agents but the one the phone keeps (that
/// app answers them as this Mac's own does: `fleet.answer` is about
/// another hub, not a page). A peer that left or was revoked is gone from
/// it at once: it's read anew each time, never kept.
pub fn allowed(core: &Core) -> Vec<String> {
    let Some(r) = core.link.roster.as_ref() else { return Vec::new() };
    let Some(origin) = core.link.phone_origin.as_deref().filter(|o| Some(*o) != core.fleet.node()) else { return Vec::new() };
    if !r.nodes.get(origin).is_some_and(|n| n.revoked_at.is_none()) {
        return Vec::new();
    }
    let loopback = loopback_ok();
    let own = own_web(core);
    // Only a name on this Mac's tailnet: never a host on another (a Funnel's).
    let tailnet = |o: &str| loopback || own.as_deref().and_then(domain).is_some_and(|d| domain(o) == Some(d));
    super::store::peers(core.store.conn())
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p.node == origin)
        .filter_map(|p| p.hello.as_ref()?["web"].as_str().map(str::to_string))
        .filter(|o| origin_ok(o, loopback) && Some(o) != own.as_ref() && tailnet(o))
        .take(1)
        .collect()
}

/// An app address's tailnet (`tail1234.ts.net` of `https://mbp.tail1234.ts.net:7500`).
fn domain(o: &str) -> Option<&str> {
    let host = o.split_once("://")?.1;
    let host = host.rsplit_once(':').map_or(host, |(h, _)| h);
    host.split_once('.').map(|(_, d)| d).filter(|d| d.ends_with(".ts.net"))
}

/// A peer's app address, as its last `hello` named it, for this hub's own
/// app to read: only on the phone's origin, for a live member that says it
/// pushes through this hub, on this Mac's tailnet (`csp`, `mac`).
pub fn peer_web(core: &Core, node: &str) -> Option<String> {
    // Only the phone's origin reads the others, and only one that answers it:
    // it names this hub its origin too (its `allowed` is this hub's app).
    let me = core.fleet.node()?;
    if core.link.phone_origin.as_deref() != Some(me) || node == me || super::link::peer_phone_origin(core, node).as_deref() != Some(me) {
        return None;
    }
    core.link.roster.as_ref()?.nodes.get(node).filter(|n| n.revoked_at.is_none())?;
    let said = super::store::peers(core.store.conn()).ok()?.into_iter().find(|p| p.node == node)?.hello?;
    let web = said["web"].as_str()?.to_string();
    let loopback = loopback_ok();
    let own = own_web(core);
    let tailnet = loopback || own.as_deref().and_then(domain).is_some_and(|d| domain(&web) == Some(d));
    (origin_ok(&web, loopback) && Some(&web) != own.as_ref() && tailnet).then_some(web)
}

/// Whether `origin` passes this Mac's pushes on sealed: it speaks the
/// relay, and says it's the phone's origin. Until it says both (set on
/// this Mac first, or not heard yet), pushes go as before.
pub fn origin_relays(core: &Core, origin: &str) -> bool {
    peer_relays(core, origin) && super::link::peer_phone_origin(core, origin).as_deref() == Some(origin)
}

/// Whether a peer said it speaks the sealed push relay.
pub fn peer_relays(core: &Core, node: &str) -> bool {
    super::store::peers(core.store.conn()).ok().and_then(|ps| ps.into_iter().find(|p| p.node == node)).and_then(|p| p.hello).is_some_and(|h| h["relay"].as_u64() == Some(RELAY))
}

/// The routes another member's app may call here, in one table: what a
/// docket's page, the lists and the Inbox read, and what answers an agent
/// there. `{id}` is a fleet docket id, `{n}` a number.
/// Never Settings, a share, a push subscription, memory, starting
/// an agent, the pen, a call's proposals or the hub itself: those are done
/// in this Mac's own app. A test holds the app to it: every docket or
/// message route the app calls is here or in `OWN_ONLY`.
///
/// A preflight's answer is kept by the browser for 10 minutes
/// (`Access-Control-Max-Age: 600`), so a member revoked meanwhile may still
/// get its preflight's yes from the cache; the request itself is checked
/// here again, and refused.
pub const CROSS: &[(&str, &str)] = &[
    ("GET", "/api/state"),
    ("GET", "/api/events"),
    ("GET", "/api/dockets/{id}"),
    ("GET", "/api/dockets/{id}/screen"),
    ("GET", "/api/dockets/{id}/terminal/stream"),
    ("GET", "/api/dockets/{id}/subagents"),
    ("GET", "/api/dockets/{id}/record"),
    ("GET", "/api/dockets/{id}/record/{n}"),
    ("GET", "/api/dockets/{id}/picker"),
    ("GET", "/api/dockets/{id}/diff"),
    ("POST", "/api/dockets/{id}/note"),
    ("POST", "/api/dockets/{id}/compose"),
    ("POST", "/api/dockets/{id}/send"),
    ("POST", "/api/dockets/{id}/keys"),
    ("POST", "/api/dockets/{id}/terminal/input"),
    ("POST", "/api/dockets/{id}/approve"),
    ("POST", "/api/dockets/{id}/deny"),
    ("POST", "/api/dockets/{id}/pick"),
    ("POST", "/api/dockets/{id}/standing"),
    ("POST", "/api/dockets/{id}/set"),
    ("POST", "/api/dockets/{id}/hold"),
    ("POST", "/api/dockets/{id}/open"),
    ("POST", "/api/dockets/{id}/intent"),
    ("POST", "/api/dockets/{id}/queue/{n}/cancel"),
    ("POST", "/api/messages/{n}/reply"),
    ("POST", "/api/messages/{n}/done"),
];

/// The docket and message routes the app calls only on its own hub, never
/// at another Mac's address: what moves work, runs a repo's checks, writes
/// to GitHub or Linear, isn't an answer, or is a link (the record's export).
#[cfg(test)]
const OWN_ONLY: &[&str] = &["pen", "linear", "calls", "proposals", "check", "comments", "export"];

/// Whether another member's app may call `method path` here (`CROSS`).
pub fn cross_ok(method: &axum::http::Method, path: &str) -> bool {
    let m = if method == axum::http::Method::HEAD { "GET" } else { method.as_str() };
    let segs: Vec<&str> = path.split('/').collect();
    CROSS.iter().any(|(cm, pat)| {
        let pat: Vec<&str> = pat.split('/').collect();
        *cm == m
            && pat.len() == segs.len()
            && pat.iter().zip(&segs).all(|(p, s)| match *p {
                "{id}" => crate::fleet::is_fleet(s),
                "{n}" => !s.is_empty() && s.len() <= 12 && s.bytes().all(|b| b.is_ascii_digit()),
                lit => lit == *s,
            })
    })
}

/// The app's content security policy: its own scripts only, as ever, and
/// it may connect to its own hub and, on the phone's origin, each other
/// Mac's app address it reads (`peer_web`), exactly.
pub fn csp(core: &Core) -> String {
    let mut others: Vec<String> = super::store::peers(core.store.conn()).unwrap_or_default().iter().filter_map(|p| peer_web(core, &p.node)).collect();
    others.sort();
    others.dedup();
    let connect = if others.is_empty() { "'self'".to_string() } else { format!("'self' {}", others.join(" ")) };
    format!(
        "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; \
         font-src 'self' data:; connect-src {connect}; frame-src 'self'; worker-src 'self'; manifest-src 'self'; \
         object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    )
}

/// Each other Mac as the phone's app needs it: its node, prefix and name,
/// its app address when it says one this hub answers, whether it relays
/// pushes, and how many of its open dockets it doesn't serve this Mac (a
/// count only, as it last said). Joined to `presence` in `/api/state`.
pub fn mac(core: &Core, node: &str) -> Value {
    let unserved = core.link.presence.get(node).and_then(|p| p.unserved);
    serde_json::json!({ "name": super::link::peer_name(core, node), "web": peer_web(core, node), "relay": peer_relays(core, node), "unserved": unserved })
}

/// How many of this hub's own open dockets it doesn't serve its peers:
/// said in presence as a number, never which (the phone's app says
/// "MacBook Pro asleep: 4 dockets not shown").
pub fn unserved(core: &Core) -> anyhow::Result<u64> {
    let served = super::link::served(core)?;
    let memory: std::collections::HashSet<String> = core.store.meta_like("memory.docket.")?.into_iter().map(|(_, d)| d).collect();
    Ok(core.store.states()?.iter().filter(|st| st.is_open() && core.fleet.owns(&st.id) && !served.has(&st.id) && !memory.contains(&st.id)).count() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Method;

    #[test]
    fn only_an_exact_tailnet_origin_is_one() {
        for good in ["https://studio.tail1234.ts.net:7500", "https://mbp.tail-x.ts.net", "https://a1.b.ts.net:1", "https://a.b.c.ts.net"] {
            assert!(origin_ok(good, false), "{good}");
        }
        for bad in [
            "",
            "null",
            "https://studio.tail1234.ts.net.evil.example",
            "https://studio.tail1234.ts.net.evil.example:7500",
            "https://studio.tail1234.ts.net:7500/",
            "https://studio.tail1234.ts.net:7500/x",
            "https://user@studio.tail1234.ts.net:7500",
            "https://Studio.tail1234.ts.net:7500",
            "https://studio.tail1234.ts.net:443",
            "https://studio.tail1234.ts.net:07500",
            "https://studio.tail1234.ts.net:75000",
            "https://studio.tail1234.ts.net:",
            "https://ts.net:7500",
            "https://.ts.net",
            "https://x.ts.net",
            "https://-a.b.ts.net",
            "https://a..b.ts.net",
            "http://studio.tail1234.ts.net:7500",
            "wss://studio.tail1234.ts.net:7500",
            "https://studio.tail1234.ts.net:7500?x",
            "https://studio.tail1234.ts.net:7500#x",
            "https://stüdio.tail1234.ts.net",
            "https://studio tail.ts.net",
            "http://127.0.0.1:7500",
        ] {
            assert!(!origin_ok(bad, false), "{bad}");
        }
        assert!(!origin_ok(&format!("https://{}.b.ts.net", "a".repeat(200)), false), "too long");
    }

    #[test]
    fn a_loopback_origin_only_on_a_stand_in() {
        assert!(origin_ok("http://127.0.0.1:7741", true));
        assert!(origin_ok("http://localhost:7741", true));
        for bad in ["http://127.0.0.1", "http://127.0.0.1:80", "http://10.0.0.1:7741", "https://127.0.0.1:7741", "http://127.0.0.1:7741/", "http://127.0.0.2:7741"] {
            assert!(!origin_ok(bad, true), "{bad}");
        }
    }

    /// Every docket or message route the app calls, by its last word:
    /// each is one another Mac's app may call (`CROSS`) or one it never
    /// does (`OWN_ONLY`), so a new call can't fail at another Mac unseen.
    #[test]
    fn every_route_the_app_calls_on_a_docket_is_classed() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("web/src");
        let mut words = std::collections::BTreeSet::new();
        let mut files = vec![dir];
        while let Some(f) = files.pop() {
            if f.is_dir() {
                files.extend(std::fs::read_dir(&f).unwrap().map(|e| e.unwrap().path()));
                continue;
            }
            if !f.extension().is_some_and(|x| x == "ts" || x == "tsx") {
                continue;
            }
            let text = std::fs::read_to_string(&f).unwrap();
            for base in ["/api/dockets/${", "/api/messages/${"] {
                for (i, _) in text.match_indices(base) {
                    // Past the id's `${…}`, the next path word, if any.
                    let rest = &text[i + base.len()..];
                    let Some(close) = rest.find('}') else { continue };
                    let after = &rest[close + 1..];
                    let Some(path) = after.strip_prefix('/') else { continue };
                    let word: String = path.chars().take_while(char::is_ascii_alphanumeric).collect();
                    // `${approve ? "approve" : "deny"}`: both are on the table.
                    if !word.is_empty() {
                        words.insert((base, word));
                    }
                }
            }
        }
        assert!(words.len() > 10, "the app's calls weren't found: {words:?}");
        // The app's copy of the table (web/src/hubs.ts), which it routes by, is this one.
        let hubs = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("web/src/hubs.ts")).unwrap();
        let table = &hubs[hubs.find("export const CROSS").expect("hubs.ts has no CROSS")..];
        let table = &table[..table.find("];").unwrap()];
        let theirs: Vec<(String, String)> = table
            .lines()
            .filter_map(|l| {
                let l = l.trim().strip_prefix("[\"")?.strip_suffix("\"],")?;
                let (m, p) = l.split_once("\", \"")?;
                Some((m.to_string(), p.to_string()))
            })
            .collect();
        let ours: Vec<(String, String)> = CROSS.iter().map(|(m, p)| (m.to_string(), p.to_string())).collect();
        assert_eq!(theirs, ours, "web/src/hubs.ts's CROSS isn't src/fleet/web.rs's");
        let crossable: std::collections::BTreeSet<&str> = CROSS.iter().filter_map(|(_, p)| p.split('/').nth(4)).collect();
        for (base, word) in &words {
            assert!(crossable.contains(word.as_str()) || OWN_ONLY.contains(&word.as_str()), "{base}…}}/{word}: add it to CROSS or OWN_ONLY");
        }
    }

    #[test]
    fn another_app_reaches_only_a_dockets_reads_and_answers() {
        let get = Method::GET;
        let post = Method::POST;
        for (m, p) in [
            (&get, "/api/state"),
            (&get, "/api/events"),
            (&get, "/api/dockets/D-12"),
            (&get, "/api/dockets/D-12/screen"),
            (&get, "/api/dockets/D-12/record/3"),
            (&post, "/api/dockets/D-12/approve"),
            (&post, "/api/dockets/D-12/deny"),
            (&post, "/api/dockets/D-12/compose"),
            (&post, "/api/dockets/D-12/queue/4/cancel"),
            (&post, "/api/messages/12/reply"),
        ] {
            assert!(cross_ok(m, p), "{m} {p}");
        }
        for (m, p) in [
            (&get, "/api/settings"),
            (&get, "/api/dockets/D-12/brief"),
            (&get, "/api/dockets/D-12/record/x"),
            (&post, "/api/dockets/D-12/calls/1/listen"),
            (&post, "/api/dockets/D-12/linear"),
            (&get, "/api/dockets/ACME-1"),
            (&get, "/api/dockets/F-0"),
            (&get, "/api/blobs/abc"),
            // Files and the record's export load as links from the app's own hub, never another's.
            (&get, &format!("/api/blobs/{}", "a".repeat(64))),
            (&get, "/api/dockets/D-12/export"),
            (&get, "/api/status"),
            (&get, "/fleet/v1/hello"),
            (&get, "/"),
            (&get, "/api/dockets//x"),
            (&get, "/api/dockets/D-12/../../settings"),
            (&post, "/api/settings"),
            (&post, "/api/share"),
            (&post, "/api/push/subscribe"),
            (&post, "/api/memory/forget"),
            (&post, "/api/agents/start"),
            (&post, "/api/hub/stop"),
            (&post, "/api/dockets/D-12/pen"),
            (&post, "/api/dockets/D-12/images"),
            (&post, "/api/dockets/D-12/approve/x"),
            (&post, "/api/dockets"),
            (&post, "/api/messages/x/reply"),
            (&post, "/api/hook"),
            (&Method::DELETE, "/api/dockets/D-12"),
            (&Method::PUT, "/api/dockets/D-12/note"),
        ] {
            assert!(!cross_ok(m, p), "{m} {p}");
        }
    }
}
