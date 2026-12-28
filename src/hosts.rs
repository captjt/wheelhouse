//! Where an agent can start: this Mac or a Rex host (`rex hosts`),
//! and the folders on one, for New docket's picker. A host's id says which:
//! `local` or `rex:<label>`.
//!
//! Folders are listed, never read: names of the folders in one folder, and
//! whether each is a git checkout. Hidden ones (`.git`, `.cache`) aren't.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::Path;

/// At most this many folders from one folder; `more` says there were others.
const MAX_DIRS: usize = 400;

/// A place to start an agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Host {
    /// This Mac.
    Local,
    /// Another Rex server, by its label in `rex hosts`.
    Rex(String),
}

impl Host {
    /// `local` (or nothing) or `rex:<label>`.
    pub fn parse(id: &str) -> Result<Host> {
        let id = id.trim();
        if id.is_empty() || id == "local" {
            return Ok(Host::Local);
        }
        let (kind, name) = id.split_once(':').with_context(|| format!("{id} isn't a host (local or rex:<host>)"))?;
        if !valid_name(name) {
            bail!("{name:?} isn't a host's name");
        }
        match kind {
            "rex" => Ok(Host::Rex(name.to_string())),
            _ => bail!("{id} isn't a host (local or rex:<host>)"),
        }
    }

    pub fn id(&self) -> String {
        match self {
            Host::Local => "local".into(),
            Host::Rex(h) => format!("rex:{h}"),
        }
    }

    /// The server Rex is told to open the pane on: none for this Mac.
    pub fn on(&self) -> Option<&str> {
        match self {
            Host::Local => None,
            Host::Rex(m) => Some(m),
        }
    }
}

/// A machine's or host's name, as it goes after `--on` or `-S`: never a flag,
/// never a path or anything a shell would read.
fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 64 && !n.starts_with('-') && n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// A folder as asked for: absolute, or under the home folder (`~`, `~/x`).
/// Nothing relative, which would be relative to wherever the hub runs.
pub(crate) fn check_path(path: &str) -> Result<&str> {
    let p = path.trim();
    if p.len() > 4096 || p.contains('\0') {
        bail!("that's not a folder");
    }
    if !(p.is_empty() || p == "~" || p.starts_with("~/") || p.starts_with('/')) {
        bail!("a folder starts with / or ~/");
    }
    Ok(p)
}

/// Every host, this Mac first, then Rex's hosts:
/// `{id, kind, name, title, state, ready, note}`.
/// `ready`: an agent can start there now. When Rex isn't installed it
/// adds none; when it doesn't answer it says so in `note` on its own row.
pub async fn list(shared: &crate::hub::Shared) -> Value {
    let mut out = vec![json!({ "id": "local", "kind": "local", "name": "This Mac", "title": "This Mac", "state": "connected", "ready": true })];
    // Another fleet Mac's servers, with its own hub: not this hub's to start
    // agents on.
    let (rex_links, their_rex) = {
        let core = shared.lock();
        (core.mirror.host_links.clone(), core.link.foreign("rex"))
    };
    let rex = crate::runtime::rex::Rex::default().hosts().await;
    match rex {
        Ok(hs) => {
            for h in hs {
                if crate::runtime::rex::entry_hosts(&h).iter().any(|e| their_rex.contains(e)) {
                    continue;
                }
                let Some(label) = crate::runtime::rex::host_label(&h).filter(|n| valid_name(n)) else { continue };
                // Ready once its follower has it: then its panes are followed too.
                let link = rex_links.get(label);
                let ready = link.is_some_and(|l| l.connected);
                let note = match link {
                    None => Some("connecting".to_string()),
                    Some(l) if !l.connected => Some(l.error.clone().unwrap_or_else(|| "not reached".into())),
                    // Followed, but read in part (`Mirror::settle_coverage`): ready, and says so.
                    Some(l) => l.error.clone(),
                };
                out.push(json!({ "id": format!("rex:{label}"), "kind": "rex", "name": label, "title": label, "state": if ready { "connected" } else { "unreachable" }, "ready": ready, "note": note }));
            }
        }
        Err(e) if crate::runtime::rex::installed() => {
            out.push(json!({ "id": "rex", "kind": "rex", "name": "Rex", "title": "Rex", "state": "error", "ready": false, "note": format!("{e:#}") }))
        }
        Err(_) => {}
    }
    Value::Array(out)
}

/// The folders in `path` on `host` (its home folder when empty):
/// `{host, path, parent, home, dirs: [{name, path, repo}], more}`, with
/// paths under the host's home shown as `~/…`.
pub async fn browse(host: &Host, path: &str) -> Result<Value> {
    let path = check_path(path)?.to_string();
    let listing = match host {
        Host::Local => tokio::task::spawn_blocking(move || list_local(&path)).await.context("listing the folder")??,
        Host::Rex(h) => crate::runtime::rex::Rex::default().list_dirs(h, &path).await?,
    };
    Ok(listing.json(&host.id()))
}

/// Where a folder resolves to on `host`, and that it's a folder there: the
/// path an agent starts in. `~/x` becomes the host's own home's `x`.
pub async fn resolve(host: &Host, path: &str) -> Result<String> {
    // A Rex host lists folders only through a terminal there: with none, a
    // full path is taken as it is. Rex doesn't refuse one that isn't there:
    // its terminal starts in the home folder instead.
    if let Host::Rex(h) = host
        && !crate::runtime::rex::Rex::has_terminal(h)
    {
        let p = check_path(path)?;
        if !p.starts_with('/') {
            bail!("{h} has no terminal for Wheelhouse to read its folders from: give the folder's full path, from /");
        }
        let t = p.trim_end_matches('/');
        return Ok(if t.is_empty() { "/".to_string() } else { t.to_string() });
    }
    let v = browse(host, path).await.with_context(|| format!("{} isn't a folder on {}", path.trim(), host_name(host)))?;
    Ok(v["abs"].as_str().context("no folder")?.to_string())
}

/// The machine an agent's pane is on, when it isn't this Mac: a Rex host's
/// label. Such an agent has no `wh` there.
pub fn elsewhere(core: &crate::hub::Core, block: &str) -> Option<String> {
    if let Some(p) = core.mirror.panes.get(block) {
        return p.host.clone();
    }
    crate::runtime::rex::host_of(block)
}

pub fn host_name(host: &Host) -> String {
    match host {
        Host::Local => "this Mac".into(),
        Host::Rex(m) => m.clone(),
    }
}

/// One folder's listing, as any host gives it.
#[derive(Debug, Default, PartialEq)]
pub struct Listing {
    /// The folder, absolute, as its host sees it.
    pub abs: String,
    pub home: String,
    /// Its folders: name, and whether it's a git checkout.
    pub dirs: Vec<(String, bool)>,
    pub more: bool,
}

impl Listing {
    pub(crate) fn json(mut self, host: &str) -> Value {
        self.dirs.sort_by_key(|(n, _)| n.to_lowercase());
        let shown = |p: &str| tilde_in(&self.home, p);
        let parent = Path::new(&self.abs).parent().map(|p| shown(&p.to_string_lossy()));
        let join = |n: &str| if self.abs == "/" { format!("/{n}") } else { format!("{}/{n}", self.abs) };
        json!({
            "host": host,
            "abs": self.abs,
            "path": shown(&self.abs),
            "parent": parent,
            "home": self.home,
            "dirs": self.dirs.iter().map(|(n, repo)| json!({ "name": n, "path": shown(&join(n)), "repo": repo })).collect::<Vec<_>>(),
            "more": self.more,
        })
    }
}

/// `path` under `home` as `~/…`.
fn tilde_in(home: &str, path: &str) -> String {
    let home = home.trim_end_matches('/');
    if home.is_empty() {
        return path.to_string();
    }
    match path.strip_prefix(home) {
        Some("") => "~".into(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_string(),
    }
}

pub(crate) fn list_local(path: &str) -> Result<Listing> {
    let home = crate::paths::home();
    let asked = if path.is_empty() { home.clone() } else { crate::paths::expand(path) };
    let abs = std::fs::canonicalize(&asked).with_context(|| format!("no folder {path}"))?;
    if !abs.is_dir() {
        bail!("{path} isn't a folder");
    }
    let mut dirs = Vec::new();
    let mut more = false;
    for e in std::fs::read_dir(&abs).with_context(|| format!("reading {path}"))?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        // A link to a folder is a folder (std::fs::metadata follows it).
        let p = e.path();
        if !std::fs::metadata(&p).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        if dirs.len() >= MAX_DIRS {
            more = true;
            break;
        }
        dirs.push((name, p.join(".git").exists()));
    }
    let home = std::fs::canonicalize(&home).unwrap_or(home);
    Ok(Listing { abs: abs.to_string_lossy().into_owned(), home: home.to_string_lossy().into_owned(), dirs, more })
}

/// A folder's name from another machine: one name, nothing that moves out
/// of its folder, and nothing that hides or reorders what's shown.
pub(crate) fn ok_name(n: &str) -> bool {
    !n.is_empty() && n != "." && n != ".." && !n.contains('/') && !n.chars().any(hides)
}

/// A character that's never shown as itself: a control character, or one
/// that reorders or hides text (direction marks and overrides, zero-width
/// spaces), so a name with one could pass for another.
pub(crate) fn hides(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200C}' | '\u{200E}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}' | '\u{E0000}'..='\u{E007F}'
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_is_named_by_its_runtime_and_never_a_flag() {
        assert_eq!(Host::parse("").unwrap(), Host::Local);
        assert_eq!(Host::parse("local").unwrap(), Host::Local);
        assert_eq!(Host::parse("rex:studio-2").unwrap(), Host::Rex("studio-2".into()));
        for bad in ["dgx", "herdr:dgx", "rex:", "rex:-x", "rex:a b", "rex:a/b", "rex:$(x)", "tmux:x", "rex:../x"] {
            assert!(Host::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(Host::parse("rex:studio-2").unwrap().id(), "rex:studio-2");
        assert_eq!(Host::Rex("s".into()).on(), Some("s"));
        assert_eq!(Host::Local.on(), None);
    }

    #[test]
    fn a_folder_is_absolute_or_under_home() {
        for ok in ["", "~", "~/git", "/srv/app"] {
            assert!(check_path(ok).is_ok(), "{ok}");
        }
        for bad in ["git", "./x", "-rf", "a\0b", "~root"] {
            assert!(check_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn listing_json_and_name_guards_work() {
        let l = Listing { abs: "/home/jt/git".into(), home: "/home/jt".into(), dirs: vec![("wheelhouse".into(), true), ("notes".into(), false)], more: true };
        let v = l.json("rex:studio");
        assert_eq!(v["path"], "~/git");
        assert_eq!(v["parent"], "~");
        assert_eq!(v["dirs"][1]["path"], "~/git/wheelhouse", "sorted by name");
        // A name that would show as another (a direction override, a zero-width
        // space) is rejected; an emoji's joiner is a name's own.
        assert!(ok_name("good"));
        assert!(ok_name("\u{1F468}\u{200D}\u{1F4BB}"));
        assert!(!ok_name(".."));
        assert!(!ok_name("x/y"));
        assert!(!ok_name("line\nbreak"));
        assert!(!ok_name("cod\u{202E}gnp.exe"));
        assert!(!ok_name("zero\u{200B}width"));
        for c in ['\u{00AD}', '\u{2028}', '\u{FFF9}', '\u{E0041}', '\u{2066}'] {
            assert!(!ok_name(&format!("a{c}b")), "{c:?}");
        }
        let root = Listing { abs: "/".into(), home: "/home/jt".into(), dirs: vec![("srv".into(), false)], more: false }.json("rex:studio");
        assert_eq!((root["path"].as_str(), root["dirs"][0]["path"].as_str(), root["parent"].is_null()), (Some("/"), Some("/srv"), true));
    }

    #[test]
    fn this_mac_s_folders_are_listed_without_hidden_ones() {
        let tmp = std::env::temp_dir().join(format!("wh-hosts-local-{}", std::process::id()));
        let _gone = crate::hub::TestDir(tmp.clone());
        let _ = std::fs::remove_dir_all(&tmp);
        for d in ["r/.git", "plain", ".hidden"] {
            std::fs::create_dir_all(tmp.join(d)).unwrap();
        }
        std::fs::write(tmp.join("f.txt"), "x").unwrap();
        let l = list_local(&tmp.to_string_lossy()).unwrap();
        let mut d = l.dirs.clone();
        d.sort();
        assert_eq!(d, [("plain".to_string(), false), ("r".to_string(), true)]);
        assert!(list_local(&tmp.join("f.txt").to_string_lossy()).is_err());
        assert!(list_local(&tmp.join("nope").to_string_lossy()).is_err());
    }
}
