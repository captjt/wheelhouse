//! Where an agent can start: this Mac, a Herdr machine (`hc machine ls`) or
//! a Rex host (`rex hosts`), and the folders on one, for New docket's
//! picker. A host's id says which: `local`, `herdr:<machine>`, `rex:<label>`.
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
    /// A machine herdr-core reaches over ssh: `dgx` in `dgx/t7`.
    Herdr(String),
    /// Another Rex server, by its label in `rex hosts`.
    Rex(String),
}

impl Host {
    /// `local` (or nothing), `herdr:<machine>`, `rex:<label>`.
    pub fn parse(id: &str) -> Result<Host> {
        let id = id.trim();
        if id.is_empty() || id == "local" {
            return Ok(Host::Local);
        }
        let (kind, name) = id.split_once(':').with_context(|| format!("{id} isn't a host (local, herdr:<machine> or rex:<host>)"))?;
        if !valid_name(name) {
            bail!("{name:?} isn't a host's name");
        }
        match kind {
            "herdr" => Ok(Host::Herdr(name.to_string())),
            "rex" => Ok(Host::Rex(name.to_string())),
            _ => bail!("{id} isn't a host (local, herdr:<machine> or rex:<host>)"),
        }
    }

    pub fn id(&self) -> String {
        match self {
            Host::Local => "local".into(),
            Host::Herdr(m) => format!("herdr:{m}"),
            Host::Rex(h) => format!("rex:{h}"),
        }
    }

    /// The machine or server the runtime is told to open the pane on: none for this Mac.
    pub fn on(&self) -> Option<&str> {
        match self {
            Host::Local => None,
            Host::Herdr(m) | Host::Rex(m) => Some(m),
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

/// Every host, this Mac first, then Rex's hosts, then Herdr's machines:
/// `{id, kind, name, title, state, ready, note}`.
/// `ready`: an agent can start there now. A runtime that isn't installed
/// adds none; one that doesn't answer says so in `note` on its own row.
pub async fn list(shared: &crate::hub::Shared) -> Value {
    let mut out = vec![json!({ "id": "local", "kind": "local", "name": "This Mac", "title": "This Mac", "state": "connected", "ready": true })];
    // Another fleet Mac's servers, with its own hub: not this hub's to start
    // agents on.
    let (herdr_on, rex_links, their_rex, their_herdr) = {
        let core = shared.lock();
        (core.mirror.link(crate::runtime::Kind::Herdr).connected, core.mirror.host_links.clone(), core.link.foreign("rex"), core.link.foreign("herdr"))
    };
    let rex = crate::runtime::rex::Rex::default();
    let (herdr, rex) = tokio::join!(crate::runtime::herdr::Herdr.machines(), rex.hosts());
    // Herdr's rows go after Rex's, the runtime listed first everywhere.
    let mut herdr_rows = Vec::new();
    match herdr {
        Ok(ms) => {
            for m in ms {
                let Some(name) = m["name"].as_str().filter(|n| valid_name(n) && !their_herdr.contains(*n)) else { continue };
                let state = m["state"].as_str().unwrap_or("connected");
                let ready = herdr_on && state == "connected";
                let note = (!herdr_on).then(|| "Herdr isn't followed".to_string()).or_else(|| (state != "connected").then(|| state.replace('_', " ")));
                herdr_rows.push(json!({ "id": format!("herdr:{name}"), "kind": "herdr", "name": name, "title": m["host"].as_str().filter(|h| !h.is_empty() && *h != name).map_or(name.to_string(), |h| format!("{name} ({h})")), "state": state, "ready": ready, "note": note }));
            }
        }
        Err(e) if crate::runtime::herdr::installed() => {
            herdr_rows.push(json!({ "id": "herdr", "kind": "herdr", "name": "Herdr", "title": "Herdr", "state": "error", "ready": false, "note": format!("{e:#}") }))
        }
        Err(_) => {}
    }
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
    out.extend(herdr_rows);
    Value::Array(out)
}

/// The folders in `path` on `host` (its home folder when empty):
/// `{host, path, parent, home, dirs: [{name, path, repo}], more}`, with
/// paths under the host's home shown as `~/…`.
pub async fn browse(host: &Host, path: &str) -> Result<Value> {
    let path = check_path(path)?.to_string();
    let listing = match host {
        Host::Local => tokio::task::spawn_blocking(move || list_local(&path)).await.context("listing the folder")??,
        Host::Herdr(m) => {
            let out = crate::runtime::herdr::Herdr.exec_on(m, &["sh", "-c", LIST_SH, "sh", &path]).await?;
            parse_listing(&out)?
        }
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
/// label or a Herdr machine's name. Such an agent has no `wh` there.
pub fn elsewhere(core: &crate::hub::Core, block: &str) -> Option<String> {
    if let Some(p) = core.mirror.panes.get(block) {
        return p.host.clone();
    }
    match crate::runtime::of(block) {
        crate::runtime::Kind::Rex => crate::runtime::rex::host_of(block),
        crate::runtime::Kind::Herdr => crate::runtime::herdr::machine_of(block).map(str::to_string),
    }
}

pub fn host_name(host: &Host) -> String {
    match host {
        Host::Local => "this Mac".into(),
        Host::Herdr(m) | Host::Rex(m) => m.clone(),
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

/// Lists a folder on another machine, run there as `sh -c LIST_SH sh PATH`:
/// the path is an argument, never part of the script. It prints, each ended
/// by a NUL: the folder (`pwd -P`), the home folder, then `g<name>` for a
/// git checkout or `d<name>` for any other folder, and `+` when it stopped
/// short. Hidden folders aren't listed.
pub const LIST_SH: &str = r#"p=$1
case $p in ""|"~") p=$HOME ;; "~/"*) p=$HOME/${p#"~/"} ;; esac
cd -- "$p" 2>/dev/null || { printf 'no folder %s\n' "$1" >&2; exit 3; }
h=$(cd -- "$HOME" 2>/dev/null && pwd -P) || h=$HOME
printf '%s\0%s\0' "$(pwd -P)" "$h"
n=0
for d in *; do
  [ -d "$d" ] || continue
  n=$((n + 1))
  if [ "$n" -gt 400 ]; then printf '+\0'; break; fi
  if [ -e "$d/.git" ]; then printf 'g%s\0' "$d"; else printf 'd%s\0' "$d"; fi
done
"#;

/// What [`LIST_SH`] printed.
pub fn parse_listing(out: &[u8]) -> Result<Listing> {
    let text = String::from_utf8_lossy(out);
    let mut parts = text.split('\0');
    let abs = parts.next().filter(|p| p.starts_with('/') && !p.chars().any(hides)).context("the machine didn't say which folder")?.to_string();
    let home = parts.next().filter(|h| !h.chars().any(hides)).unwrap_or_default().to_string();
    let mut l = Listing { abs, home, ..Default::default() };
    for p in parts {
        match p.split_at_checked(1) {
            Some(("+", _)) => l.more = true,
            Some(("g", n)) if ok_name(n) => l.dirs.push((n.to_string(), true)),
            Some(("d", n)) if ok_name(n) => l.dirs.push((n.to_string(), false)),
            _ => {}
        }
        if l.dirs.len() >= MAX_DIRS {
            l.more = true;
            break;
        }
    }
    Ok(l)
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
        assert_eq!(Host::parse("herdr:dgx").unwrap(), Host::Herdr("dgx".into()));
        assert_eq!(Host::parse("rex:studio-2").unwrap(), Host::Rex("studio-2".into()));
        for bad in ["dgx", "herdr:", "herdr:-x", "herdr:a b", "rex:a/b", "rex:$(x)", "tmux:x", "herdr:../x"] {
            assert!(Host::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(Host::parse("herdr:dgx").unwrap().id(), "herdr:dgx");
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
    fn another_machine_s_listing_is_read_by_its_nuls() {
        let out = b"/home/jt/git\0/home/jt\0gwheelhouse\0dnotes\0d..\0dx/y\0dline\nbreak\0+\0";
        let l = parse_listing(out).unwrap();
        assert_eq!(l.abs, "/home/jt/git");
        assert_eq!(l.dirs, vec![("wheelhouse".to_string(), true), ("notes".to_string(), false)], "no .., no slash, no control characters");
        assert!(l.more);
        let v = l.json("herdr:dgx");
        assert_eq!(v["path"], "~/git");
        assert_eq!(v["parent"], "~");
        assert_eq!(v["dirs"][1]["path"], "~/git/wheelhouse", "sorted by name");
        assert!(parse_listing(b"").is_err());
        assert!(parse_listing(b"relative\0/h\0").is_err());
        // A name that would show as another (a direction override, a zero-width
        // space) is left out; an emoji's joiner is a name's own.
        let l = parse_listing("/h\0/h\0dgood\0dcod\u{202E}gnp.exe\0dzero\u{200B}width\0d\u{1F468}\u{200D}\u{1F4BB}\0".as_bytes()).unwrap();
        assert_eq!(l.dirs, vec![("good".to_string(), false), ("\u{1F468}\u{200D}\u{1F4BB}".to_string(), false)]);
        assert!(parse_listing("/h\nx\0/h\0".as_bytes()).is_err(), "a folder with a line break isn't one");
        for c in ['\u{00AD}', '\u{2028}', '\u{FFF9}', '\u{E0041}', '\u{2066}'] {
            assert!(!ok_name(&format!("a{c}b")), "{c:?}");
        }
        let root = parse_listing(b"/\0/home/jt\0dsrv\0").unwrap().json("herdr:dgx");
        assert_eq!((root["path"].as_str(), root["dirs"][0]["path"].as_str(), root["parent"].is_null()), (Some("/"), Some("/srv"), true));
    }

    #[tokio::test]
    async fn the_script_lists_a_folder_and_takes_its_path_as_an_argument() {
        let tmp = std::env::temp_dir().join(format!("wh-hosts-{}", std::process::id()));
        let _gone = crate::hub::TestDir(tmp.clone());
        let _ = std::fs::remove_dir_all(&tmp);
        for d in ["home/git/app/.git", "home/git/notes", "home/git/.hidden", "home/git/a b", "home/git/$(touch pwned)"] {
            std::fs::create_dir_all(tmp.join(d)).unwrap();
        }
        std::fs::write(tmp.join("home/git/file.txt"), "x").unwrap();
        let run = |p: &str| std::process::Command::new("sh").args(["-c", LIST_SH, "sh", p]).env("HOME", tmp.join("home")).current_dir(&tmp).output().unwrap();
        let out = run("~/git");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let l = parse_listing(&out.stdout).unwrap();
        let mut names: Vec<_> = l.dirs.iter().map(|(n, r)| (n.as_str(), *r)).collect();
        names.sort();
        assert_eq!(names, [("$(touch pwned)", false), ("a b", false), ("app", true), ("notes", false)]);
        assert!(!tmp.join("home/git/pwned").exists() && !tmp.join("pwned").exists(), "a name is never run");
        assert!(l.abs.ends_with("/home/git"));
        assert!(!run("~/nope").status.success());
        assert!(!run("/etc/hosts").status.success(), "a file isn't a folder");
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
