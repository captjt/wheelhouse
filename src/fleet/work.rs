//! A docket's work goes with its pen (fleet phase 6, decision 9): the
//! worktree the giving Mac worked it in, as a git bundle over signed
//! `/fleet/v1`, so the taking Mac carries on from the same commits and the
//! same uncommitted changes.
//!
//! The giver bundles only what no remote has (`--not --remotes`), with its
//! uncommitted changes as one more commit made through a temporary index
//! (its own index and files untouched), under a ref only this uses. It
//! keeps its worktree as it was, marked handed off (`fleet_work`), and
//! never deletes it. The pen entry names the bundle's hash, size, head and
//! tip, signed by the giver's hub.
//!
//! The taker treats every byte of it as a peer's: it fetches the bundle
//! only for a pen passed to it, checks its hash against the record, runs
//! `git bundle verify` in a bare temp repo of its own (borrowing its own
//! clone's objects), takes only the one ref this uses, and makes a fresh
//! worktree beside its own clone on a branch it names itself (`wh/D-12`).
//! No path or ref name the peer chose is ever given to git: the folders
//! are this Mac's, the names come from the docket id. An existing branch
//! is never moved. Git runs with hooks off and asks nothing.

use crate::hub::{Core, Shared};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The most a docket's bundle may be: what isn't pushed, and the changes
/// not committed. Over it, push first.
pub const BUNDLE_MAX: u64 = if cfg!(test) { 1 << 20 } else { 64 << 20 };

/// How long fetching a bundle may take, at its biggest.
const FETCH_DEADLINE: Duration = Duration::from_secs(300);

/// How long one git call may take.
const GIT_DEADLINE: Duration = Duration::from_secs(120);

/// The ref a docket's work travels under, in its bundle: only this uses it.
fn work_ref(docket: &str) -> String {
    format!("refs/wh/pen/{docket}")
}

/// The ref the taker fetches it into: its own, so taking work in never
/// meets the bundling of the same docket's work in the same repo.
fn took_ref(docket: &str) -> String {
    format!("refs/wh/took/{docket}")
}

/// The branch a taken docket's work is on: this Mac's name for it.
fn branch_for(docket: &str, n: usize) -> String {
    if n <= 1 { format!("wh/{docket}") } else { format!("wh/{docket}-{n}") }
}

fn pen_dir() -> PathBuf {
    // Tests run side by side in one process, and some point WH_STATE at a
    // folder of their own for a moment, then remove it: the pen's files
    // keep to one folder of the process's.
    if cfg!(test) {
        return std::env::temp_dir().join(format!("wh-test-pen-{}", std::process::id()));
    }
    crate::paths::state_dir().join("pen")
}

/// Where this hub keeps the bundle of a docket it handed off, to serve:
/// named by its hash, so a bundle made for a give that lost a race never
/// stands in for the one the pen entry names.
pub fn bundle_path(docket: &str, sha256: &str) -> PathBuf {
    pen_dir().join(format!("{docket}.{sha256}.bundle"))
}

/// A name no other bundling or check running now has: for a scratch file.
fn scratch(docket: &str, what: &str) -> PathBuf {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    pen_dir().join(format!("{docket}.{}-{n}.{what}", std::process::id()))
}

/// The bundles packed for a give or an ask not written or dropped yet, by
/// file, with how many hold each: two packings of the same work make the
/// same file, and one dropped never takes it from under the other.
static HELD: std::sync::Mutex<std::collections::BTreeMap<PathBuf, u32>> = std::sync::Mutex::new(std::collections::BTreeMap::new());

fn held() -> std::sync::MutexGuard<'static, std::collections::BTreeMap<PathBuf, u32>> {
    HELD.lock().unwrap_or_else(|e| e.into_inner())
}

/// Let go of a bundle `pack` made once its pen is written: kept, served
/// while that pen is the last.
pub fn release(docket: &str, m: &Meta) {
    if let Some(sha) = m.sha256.as_deref() {
        let mut h = held();
        let file = bundle_path(docket, sha);
        if let Some(n) = h.get_mut(&file) {
            *n -= 1;
            if *n == 0 {
                h.remove(&file);
            }
        }
    }
}

/// Forget the bundles of `docket` this hub handed off before, all but
/// `keep`'s: only the last pen's is ever served. By the hashes its own pen
/// entries name, so nothing another hub keeps beside it is touched, and
/// never one a give or an ask holds now.
pub fn forget_bundles(core: &Core, docket: &str, keep: Option<&str>) {
    let Some(me) = core.fleet.node() else { return };
    let seqs: Vec<i64> = core
        .store
        .conn()
        .prepare("SELECT seq FROM entries WHERE docket = ?1 AND node = ?2 AND kind = ?3")
        .and_then(|mut st| st.query_map(rusqlite::params![docket, me, crate::record::fold::PEN], |r| r.get(0))?.collect())
        .unwrap_or_default();
    for seq in seqs {
        if let Some(sha) = pen_work(core, docket, seq).and_then(|m| m.sha256)
            && Some(sha.as_str()) != keep
        {
            let h = held();
            let file = bundle_path(docket, &sha);
            if !h.contains_key(&file) {
                let _ = std::fs::remove_file(file);
            }
        }
    }
}

/// At start: what a hub stopped mid-give or mid-take-in left in the pen
/// folder. Only the bundle a docket's last pen of this hub's names is ever
/// served, so any other bundle goes (unless a give holds it now), and so
/// does each scratch file an earlier run of the hub made.
pub fn sweep(core: &Core) {
    sweep_in(core, &pen_dir());
}

pub(crate) fn sweep_in(core: &Core, dir: &Path) {
    let Ok(list) = std::fs::read_dir(dir) else { return };
    let me = core.fleet.node().unwrap_or_default();
    let pid = std::process::id().to_string();
    for e in list.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Some((docket, rest)) = name.split_once('.') else { continue };
        if !crate::fleet::is_fleet(docket) {
            continue;
        }
        let path = e.path();
        let gone = if let Some(sha) = rest.strip_suffix(".bundle").filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())) {
            let last = core.store.state(docket).ok().flatten().and_then(|st| st.pen).filter(|p| p.from == me).and_then(|p| pen_work(core, docket, p.seq)).and_then(|m| m.sha256);
            last.as_deref() != Some(sha) && !held().contains_key(&path)
        } else if let Some((run, _)) = rest.split_once('-').filter(|(run, _)| !run.is_empty() && run.bytes().all(|b| b.is_ascii_digit())) {
            run != pid
        } else {
            false
        };
        if gone {
            let _ = if path.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
        }
    }
}

/// A bundle made for a pen that wasn't written (refused, or the pen moved
/// meanwhile): let go, and gone unless another give or ask still holds
/// the same bytes, or a pen of this hub's names them.
pub fn discard(core: &Core, docket: &str, m: &Meta) {
    let Some(sha) = m.sha256.as_deref() else { return };
    let mut h = held();
    let file = bundle_path(docket, sha);
    match h.get_mut(&file) {
        Some(n) if *n > 1 => {
            *n -= 1;
            return;
        }
        Some(_) => {
            h.remove(&file);
        }
        None => {}
    }
    let me = core.fleet.node().unwrap_or_default();
    let named = core
        .store
        .conn()
        .prepare("SELECT seq FROM entries WHERE docket = ?1 AND node = ?2 AND kind = ?3")
        .and_then(|mut st| st.query_map(rusqlite::params![docket, me, crate::record::fold::PEN], |r| r.get::<_, i64>(0))?.collect::<Result<Vec<_>, _>>())
        .unwrap_or_default()
        .into_iter()
        .any(|seq| pen_work(core, docket, seq).and_then(|w| w.sha256).as_deref() == Some(sha));
    if !named {
        let _ = std::fs::remove_file(file);
    }
}

/// Run git in `dir`, hooks off, asking nothing, with `env`: its output, or
/// what it said when it failed.
async fn git_env(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<String> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-C").arg(dir).args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false", "-c", "advice.detachedHead=false"]).args(args);
    cmd.env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0").envs(crate::paths::test_git_env()).stdin(std::process::Stdio::null()).kill_on_drop(true);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = tokio::time::timeout(GIT_DEADLINE, cmd.output()).await.map_err(|_| anyhow!("git {} took too long", args.first().unwrap_or(&"")))??;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("git {}: {}", args.first().unwrap_or(&""), err.trim().lines().last().unwrap_or("failed"));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

async fn git(dir: &Path, args: &[&str]) -> Result<String> {
    git_env(dir, args, &[]).await
}

fn hex_ok(s: &str, lens: &[usize]) -> bool {
    lens.contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// What a bundle carries, as the pen entry says it (`data.work`).
#[derive(Clone, Debug, PartialEq)]
pub struct Meta {
    /// The bundle's sha256 and size; none when everything is pushed.
    pub sha256: Option<String>,
    pub bytes: u64,
    /// The last commit, and what the bundle's ref points at: the same, or
    /// a commit of the uncommitted changes on top of it.
    pub head: String,
    pub tip: String,
    pub snapshot: bool,
    /// Its repo (`owner/name`), to find this Mac's own clone of it.
    pub repo: String,
    /// The giver's branch: shown, never given to git.
    pub branch: Option<String>,
}

impl Meta {
    pub fn json(&self) -> Value {
        json!({ "sha256": self.sha256, "bytes": self.bytes, "head": self.head, "tip": self.tip, "snapshot": self.snapshot, "repo": self.repo, "branch": self.branch })
    }

    /// A peer's word, checked for shape: every field, before anything is used.
    pub fn from_peer(v: &Value) -> Result<Meta> {
        let sha256 = match &v["sha256"] {
            Value::Null => None,
            s => Some(s.as_str().filter(|s| hex_ok(s, &[64])).ok_or_else(|| anyhow!("a bundle's sha256 out of shape"))?.to_string()),
        };
        let bytes = v["bytes"].as_u64().unwrap_or(0);
        ensure!(bytes <= BUNDLE_MAX, "a bundle of {bytes} bytes: at most {BUNDLE_MAX}");
        ensure!(sha256.is_some() == (bytes > 0), "a bundle's size and hash don't go together");
        let commit = |k: &str| v[k].as_str().filter(|s| hex_ok(s, &[40, 64])).map(str::to_string).ok_or_else(|| anyhow!("a bundle's {k} isn't a commit id"));
        let (head, tip) = (commit("head")?, commit("tip")?);
        let snapshot = v["snapshot"].as_bool().unwrap_or(false);
        ensure!(snapshot != (head == tip), "a bundle's snapshot doesn't match its head and tip");
        let repo = v["repo"].as_str().filter(|r| crate::memory::valid_repo(r)).ok_or_else(|| anyhow!("a bundle's repo out of shape"))?.to_string();
        let branch = v["branch"].as_str().filter(|b| b.len() <= 200 && crate::approve::plain(Some(b))).map(str::to_string);
        Ok(Meta { sha256, bytes, head, tip, snapshot, repo, branch })
    }
}

/// This Mac's own folder for `docket`: a worktree it took in for it, else
/// the folder of the first agent this hub put on it. None: no work here.
pub fn folder(core: &Core, docket: &str) -> Option<PathBuf> {
    if let Some(p) = taken_path(core, docket)
        && p.is_dir()
    {
        return Some(p);
    }
    let st = core.store.state(docket).ok().flatten()?;
    let own = core.store.own();
    let mine = |a: &crate::record::fold::DocketAgent| a.member.is_none() && a.node.as_deref().is_none_or(|n| n == own) && a.agent.host == "local";
    // Kept as `~/…` (`paths::tilde`): this Mac's home, as it is here.
    st.agents.iter().filter(|a| mine(a)).find_map(|a| a.agent.cwd.as_deref()).map(crate::paths::expand).filter(|p| p.is_absolute() && p.is_dir())
}

/// The dockets being bundled now: one at a time each, so two passes of
/// one pen never write one file.
static PACKING: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

struct Packing(String);

impl Packing {
    fn start(docket: &str) -> Result<Packing> {
        let mut p = PACKING.lock().map_err(|_| anyhow!("bundling broke"))?;
        ensure!(!p.iter().any(|d| d == docket), "{docket}'s work is being bundled already");
        p.push(docket.to_string());
        Ok(Packing(docket.to_string()))
    }
}

impl Drop for Packing {
    fn drop(&mut self) {
        if let Ok(mut p) = PACKING.lock() {
            p.retain(|d| d != &self.0);
        }
    }
}

/// Bundle the work in `dir` for `docket`, off the hub's lock: the bundle
/// at [`bundle_path`] (none when everything is pushed), and what the pen
/// entry says of it. None: `dir` isn't a git worktree with a commit.
pub async fn pack(docket: &str, dir: &Path) -> Result<Option<Meta>> {
    let _one = Packing::start(docket)?;
    let Ok(top) = git(dir, &["rev-parse", "--show-toplevel"]).await else { return Ok(None) };
    let top = PathBuf::from(top);
    let Ok(head) = git(&top, &["rev-parse", "--verify", "HEAD^{commit}"]).await else { return Ok(None) };
    let repo = crate::memory::repo_of_dir_now(&top).ok_or_else(|| anyhow!("{} has no repo this Mac can name", top.display()))?;
    let branch = git(&top, &["symbolic-ref", "--short", "-q", "HEAD"]).await.ok().filter(|b| !b.is_empty());
    std::fs::create_dir_all(pen_dir())?;
    // The changes not committed, as a commit on top of HEAD, through an
    // index of its own: the worktree's own index and files stay as they are.
    let tree = tree_now(&top, &scratch(docket, "index")).await.context("reading the changes not committed")?;
    let head_tree = git(&top, &["rev-parse", "HEAD^{tree}"]).await?;
    let ident =
        [("GIT_AUTHOR_NAME", "Wheelhouse"), ("GIT_AUTHOR_EMAIL", "wheelhouse@localhost"), ("GIT_COMMITTER_NAME", "Wheelhouse"), ("GIT_COMMITTER_EMAIL", "wheelhouse@localhost")];
    let tip = if tree == head_tree {
        head.clone()
    } else {
        git_env(&top, &["commit-tree", "--no-gpg-sign", &tree, "-p", &head, "-m", &format!("{docket}: changes not committed, handed over with the pen")], &ident).await?
    };
    let r = work_ref(docket);
    let file = scratch(docket, "bundle.tmp");
    git(&top, &["update-ref", &r, &tip]).await?;
    let made = git(&top, &["bundle", "create", "-q", &file.to_string_lossy(), &r, "--not", "--remotes"]).await;
    let _ = git(&top, &["update-ref", "-d", &r]).await;
    let (sha256, bytes) = match made {
        Ok(_) if file.is_file() => {
            let kept = (|| {
                let bytes = std::fs::metadata(&file)?.len();
                if bytes > BUNDLE_MAX {
                    bail!("{docket}'s work not pushed is {} MB, over {} MB: push its branch first, then pass the pen", bytes >> 20, BUNDLE_MAX >> 20);
                }
                use sha2::Digest;
                let sha = crate::record::hex::encode(&sha2::Sha256::digest(std::fs::read(&file)?));
                // Held from its rename on: a give or ask dropped now
                // never deletes it from under this one.
                let mut h = held();
                let kept = bundle_path(docket, &sha);
                std::fs::rename(&file, &kept)?;
                *h.entry(kept).or_default() += 1;
                Ok((Some(sha), bytes))
            })();
            if kept.is_err() {
                let _ = std::fs::remove_file(&file);
            }
            kept?
        }
        // Everything is on a remote already: nothing to carry but where it is.
        Err(e) if format!("{e:#}").contains("empty bundle") => (None, 0),
        Ok(_) => (None, 0),
        Err(e) => return Err(e.context(format!("bundling {docket}'s work"))),
    };
    let snapshot = tip != head;
    Ok(Some(Meta { sha256, bytes, head, tip, snapshot, repo, branch }))
}

/// Where this Mac took a docket's work in, last.
fn taken_path(core: &Core, docket: &str) -> Option<PathBuf> {
    core.store
        .conn()
        .query_row("SELECT path FROM fleet_work WHERE docket = ?1 AND way = 'took' ORDER BY at DESC LIMIT 1", [docket], |r| r.get::<_, String>(0))
        .ok()
        .map(PathBuf::from)
}

/// Keep what happened to a docket's work here: `gave` (the worktree,
/// kept as it was, handed off) or `took` (the fresh worktree made of it).
pub fn note(core: &Core, docket: &str, way: &str, path: &Path, branch: &str, node: &str, m: &Meta) -> Result<()> {
    core.store.conn().execute(
        "INSERT INTO fleet_work (docket, way, path, branch, node, head, tip, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        rusqlite::params![docket, way, path.to_string_lossy(), branch, node, m.head, m.tip, crate::time::now_ms()],
    )?;
    Ok(())
}

/// This Mac's own clone of `repo`: the main checkout of a folder one of
/// its dockets was worked in. None: it has none it knows of.
async fn clone_of(shared: &Shared, repo: &str) -> Option<PathBuf> {
    let folders: Vec<String> = shared.lock().link.repos.folders.iter().filter(|(_, f)| f.repo.as_deref() == Some(repo)).map(|(cwd, _)| cwd.clone()).collect();
    for cwd in folders {
        let dir = crate::paths::expand(&cwd);
        if !dir.is_absolute() || !dir.is_dir() {
            continue;
        }
        let Ok(common) = git(&dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).await else { continue };
        let common = PathBuf::from(common);
        let top = if common.file_name().is_some_and(|n| n == ".git") { common.parent().map(Path::to_path_buf) } else { None };
        if let Some(top) = top.filter(|t| t.is_dir()) {
            return Some(top);
        }
    }
    None
}

/// What this Mac noted of a docket's work: a worktree it gave or took.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Noted {
    pub way: String,
    pub path: String,
    pub branch: String,
    pub node: String,
    pub head: String,
    pub tip: String,
    pub at: String,
}

/// Every worktree this Mac gave or took for `docket`, latest first.
pub fn noted(core: &Core, docket: &str) -> Vec<Noted> {
    let Ok(mut st) = core.store.conn().prepare("SELECT way, path, branch, node, head, tip, at FROM fleet_work WHERE docket = ?1 ORDER BY rowid DESC LIMIT 20") else {
        return Vec::new();
    };
    st.query_map([docket], |r| Ok(Noted { way: r.get(0)?, path: r.get(1)?, branch: r.get(2)?, node: r.get(3)?, head: r.get(4)?, tip: r.get(5)?, at: r.get(6)? }))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

/// The main checkout of the repo `dir` is a worktree of.
async fn main_checkout(dir: &Path) -> Option<PathBuf> {
    let common = PathBuf::from(git(dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).await.ok()?);
    let top = if common.file_name().is_some_and(|n| n == ".git") { common.parent().map(Path::to_path_buf) } else { None };
    top.filter(|t| t.is_dir())
}

/// Take a docket's work in, its pen passed here by `from`: fetch the
/// bundle (when there is one) and put it in this Mac's worktree it handed
/// off, when that's exactly as it left it, else a fresh one beside its own
/// clone. What became of it, in words.
pub async fn receive(shared: &Shared, from: &str, docket: &str, m: &Meta) -> Result<String> {
    ensure!(crate::fleet::is_fleet(docket), "{docket:?} isn't a fleet docket");
    // The worktree this Mac handed off with the docket, if it's still there.
    let kept = {
        let core = shared.lock();
        noted(&core, docket).into_iter().find(|n| n.way == "gave")
    }
    .filter(|g| Path::new(&g.path).is_absolute() && Path::new(&g.path).is_dir());
    let kept = match kept {
        Some(g) if crate::memory::repo_of_dir_now(Path::new(&g.path)).as_deref() == Some(m.repo.as_str()) => Some(g),
        _ => None,
    };
    let clone = match &kept {
        Some(g) => main_checkout(Path::new(&g.path)).await,
        None => None,
    };
    let clone = match clone {
        Some(c) => c,
        None => clone_of(shared, &m.repo).await.ok_or_else(|| anyhow!("this Mac has no clone of {} it knows of: open it here once, then wh pen work {docket} --retry", m.repo))?,
    };
    std::fs::create_dir_all(pen_dir())?;
    let file = scratch(docket, &format!("from-{from}.bundle"));
    if let Some(sha) = &m.sha256 {
        let req = super::follow::request(shared, from, "GET", &format!("/fleet/v1/pen/{docket}/work"), None)?.timeout(FETCH_DEADLINE);
        let resp = req.send().await.with_context(|| format!("fetching {docket}'s work from {from}"))?;
        ensure!(resp.status().is_success(), "{from} didn't hand over {docket}'s work: {}", resp.status());
        let bytes = super::follow::read_capped(resp, BUNDLE_MAX as usize).await?;
        use sha2::Digest;
        ensure!(
            bytes.len() as u64 == m.bytes && &crate::record::hex::encode(&sha2::Sha256::digest(&bytes)) == sha,
            "{from}'s bundle of {docket} isn't the one its pen entry names"
        );
        std::fs::write(&file, &bytes)?;
    }
    let r = take_in(&clone, docket, &file, m, kept.as_ref()).await;
    let _ = std::fs::remove_file(&file);
    let (path, branch, back) = r?;
    note(&shared.lock(), docket, "took", &path, &branch, from, m)?;
    Ok(taken_words(docket, &path, &branch, from, m.branch.as_deref(), back, &crate::paths::home().to_string_lossy()))
}

/// Where a docket's work went in, said on its record: the worktree as
/// `~/…` under `home` (this Mac's), as the record keeps agents' folders,
/// never the account's name. `back`: into the worktree this Mac handed off.
fn taken_words(docket: &str, path: &Path, branch: &str, from: &str, was: Option<&str>, back: bool, home: &str) -> String {
    let path = crate::paths::tilde_in_home(&path.to_string_lossy(), home);
    let was = was.map(|b| format!(" ({b} on {from})")).unwrap_or_default();
    let on = if branch.is_empty() { "detached".to_string() } else { format!("on {branch}") };
    if back { format!("{docket}'s work is back in {path}, {on}, brought up to {from}'s{was}") } else { format!("{docket}'s work is in {path} {on}{was}") }
}

/// The git half of [`receive`], on this Mac's own clone: the bundle's one
/// ref fetched in ([`fetch_in`]), then put in the worktree handed off
/// (`kept`) when it's exactly as it left, else a fresh worktree on a
/// branch of this Mac's own. The worktree, its branch, and whether it was
/// the one kept.
async fn take_in(clone: &Path, docket: &str, file: &Path, m: &Meta, kept: Option<&Noted>) -> Result<(PathBuf, String, bool)> {
    let r = took_ref(docket);
    let done = async {
        fetch_in(clone, docket, file, m).await?;
        if let Some(g) = kept
            && let Some(b) = put_back(Path::new(&g.path), docket, g, m).await?
        {
            return Ok((PathBuf::from(&g.path), b, true));
        }
        let (p, b) = place_fresh(clone, docket, m).await?;
        Ok((p, b, false))
    }
    .await;
    let _ = git(clone, &["update-ref", "-d", &r]).await;
    done
}

/// The bundle's one ref, into `clone`'s repo, checked: verified in a bare
/// temp repo borrowing the clone's objects, only the docket's ref taken,
/// at the tip the pen entry names, the changes on the head it names.
async fn fetch_in(clone: &Path, docket: &str, file: &Path, m: &Meta) -> Result<()> {
    let r = work_ref(docket);
    let mine = took_ref(docket);
    let common = PathBuf::from(git(clone, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).await?);
    if m.sha256.is_some() {
        let tmp = scratch(docket, "tmp.git");
        std::fs::create_dir_all(&tmp)?;
        let checked = async {
            git(&tmp, &["init", "--bare", "-q"]).await?;
            std::fs::write(tmp.join("objects/info/alternates"), format!("{}\n", common.join("objects").display()))?;
            let f = file.to_string_lossy();
            if git(&tmp, &["bundle", "verify", "-q", &f]).await.is_err() {
                // What it rests on may be on this clone's own remote, not
                // fetched yet: fetch that (this Mac's origin, never the peer's word), then again.
                let _ = git(clone, &["fetch", "--no-tags", "-q", "origin"]).await;
                git(&tmp, &["bundle", "verify", "-q", &f]).await.context("the bundle doesn't verify")?;
            }
            // Only the one ref this uses: anything else in it is left out.
            let heads = git(&tmp, &["bundle", "list-heads", &f, &r]).await?;
            ensure!(heads.lines().count() == 1 && heads.split_whitespace().next() == Some(m.tip.as_str()), "the bundle's {r} isn't the tip its pen entry names");
            git(&tmp, &["fetch", "--no-tags", "-q", &f, &format!("+{r}:{r}")]).await?;
            git(clone, &["fetch", "--no-tags", "-q", &tmp.to_string_lossy(), &format!("+{r}:{mine}")]).await
        }
        .await;
        let _ = std::fs::remove_dir_all(&tmp);
        checked?;
    } else {
        // All on a remote: this clone has it, or fetches its own remote.
        if git(clone, &["cat-file", "-e", &format!("{}^{{commit}}", m.tip)]).await.is_err() {
            git(clone, &["fetch", "--no-tags", "-q", "origin"]).await.context("its commits are pushed, and this clone couldn't fetch them")?;
        }
        git(clone, &["update-ref", &mine, &m.tip]).await?;
    }
    ensure!(git(clone, &["rev-parse", "--verify", &format!("{mine}^{{commit}}")]).await? == m.tip, "the work's tip isn't the one its pen entry names");
    if m.snapshot {
        let parents = git(clone, &["rev-list", "--parents", "-n", "1", &m.tip]).await?;
        ensure!(parents.split_whitespace().skip(1).collect::<Vec<_>>() == [m.head.as_str()], "the uncommitted changes aren't on the head its pen entry names");
    }
    Ok(())
}

/// The tree a worktree's files make now, tracked or not (ignored files
/// left out), through an index of its own: its own index untouched.
async fn tree_now(top: &Path, index: &Path) -> Result<String> {
    let _ = std::fs::remove_file(index);
    let idx = index.to_string_lossy().to_string();
    let env = [("GIT_INDEX_FILE", idx.as_str())];
    let t = async {
        git_env(top, &["read-tree", "HEAD"], &env).await?;
        git_env(top, &["add", "-A"], &env).await?;
        git_env(top, &["write-tree"], &env).await
    }
    .await;
    let _ = std::fs::remove_file(index);
    t
}

/// The worktree this Mac handed off with `docket`, brought up to the work
/// coming back, in place: only when it's exactly as it left (its HEAD and
/// branch, and its files, tracked or not, as they were bundled) and the
/// work coming back follows on from it. Its branch, or None when it isn't
/// (then a fresh one is made, and this is left alone).
async fn put_back(w: &Path, docket: &str, g: &Noted, m: &Meta) -> Result<Option<String>> {
    let Ok(head) = git(w, &["rev-parse", "--verify", "HEAD^{commit}"]).await else { return Ok(None) };
    let branch = git(w, &["symbolic-ref", "--short", "-q", "HEAD"]).await.unwrap_or_default();
    if head != g.head || branch != g.branch {
        return Ok(None);
    }
    let Ok(was) = git(w, &["rev-parse", "--verify", &format!("{}^{{tree}}", g.tip)]).await else { return Ok(None) };
    // Only forward: the work coming back is on top of what left.
    if git(w, &["merge-base", "--is-ancestor", &g.head, &m.head]).await.is_err() {
        return Ok(None);
    }
    // As it left, looked at last, just before it's written: an edit made
    // in a worktree handed off in the moment between this and the next
    // git call would be written over (it's said handed off, so none is
    // expected; git has no compare-and-swap for a worktree's files).
    if tree_now(w, &scratch(docket, "index")).await? != was {
        return Ok(None);
    }
    // The index at what was handed off (the files are, so they're
    // written back as they are), then both moved to the tip coming back,
    // then the branch (only from where it was), then the index at the new
    // HEAD: the changes not committed stay changes.
    git(w, &["read-tree", "--reset", "-u", &g.tip]).await?;
    git(w, &["read-tree", "-m", "-u", &g.tip, &m.tip]).await?;
    if branch.is_empty() {
        git(w, &["update-ref", "--no-deref", "HEAD", &m.head, &g.head]).await?;
    } else {
        git(w, &["update-ref", &format!("refs/heads/{branch}"), &m.head, &g.head]).await?;
    }
    git(w, &["reset", "-q"]).await?;
    Ok(Some(branch))
}

/// A fresh worktree beside `clone` for the work fetched in, on a branch
/// of this Mac's own naming: never a folder or a branch that's there (an
/// existing one, unpushed work on it perhaps, is never moved).
async fn place_fresh(clone: &Path, docket: &str, m: &Meta) -> Result<(PathBuf, String)> {
    if let Some(found) = made_before(clone, docket, m).await {
        return Ok(found);
    }
    let mut n = 1;
    let branch = loop {
        let b = branch_for(docket, n);
        if git(clone, &["rev-parse", "--verify", "-q", &format!("refs/heads/{b}")]).await.is_err() {
            break b;
        }
        n += 1;
        ensure!(n <= 20, "twenty branches for {docket} here already: clear some first");
    };
    let name = clone.file_name().and_then(|n| n.to_str()).ok_or_else(|| anyhow!("a clone with no folder name"))?;
    let parent = clone.parent().ok_or_else(|| anyhow!("a clone at the root"))?;
    let path = (1..=20)
        .map(|i| parent.join(if i == 1 { format!("{name}-{docket}") } else { format!("{name}-{docket}-{i}") }))
        .find(|p| !p.exists())
        .ok_or_else(|| anyhow!("no free folder for {docket}'s work beside {}", clone.display()))?;
    git(clone, &["worktree", "add", "-q", "-b", &branch, &path.to_string_lossy(), &m.head]).await?;
    if m.snapshot {
        // The changes not committed, back as changes: files as they
        // were, the index at HEAD.
        let back = async {
            git(&path, &["read-tree", "-m", "-u", "HEAD", &m.tip]).await?;
            git(&path, &["reset", "-q"]).await
        }
        .await;
        if let Err(e) = back {
            // Half made: the worktree and branch just made go, so the next
            // try makes them again by the same names. (A hub stopped right
            // here leaves them: the next try takes them as they are when
            // they're the work, `made_before`, or makes the next names.)
            let _ = git(clone, &["worktree", "remove", "--force", &path.to_string_lossy()]).await;
            let _ = git(clone, &["branch", "-D", &branch]).await;
            return Err(e);
        }
    }
    Ok((path, branch))
}

/// A worktree a try before this one made for exactly this work, then
/// stopped before keeping where (the hub stopped, say): beside `clone`,
/// named for `docket`, on one of its `wh/` branches, at the head the work
/// names, its files exactly the work's. Taken as it is, so no second one
/// is made. Anything else of that name is left alone.
async fn made_before(clone: &Path, docket: &str, m: &Meta) -> Option<(PathBuf, String)> {
    let name = clone.file_name()?.to_str()?;
    let parent = clone.parent()?.canonicalize().ok()?;
    let tip_tree = git(clone, &["rev-parse", "--verify", &format!("{}^{{tree}}", m.tip)]).await.ok()?;
    let list = git(clone, &["worktree", "list", "--porcelain"]).await.ok()?;
    for block in list.split("\n\n") {
        let field = |k: &str| block.lines().find_map(|l| l.strip_prefix(k)).map(str::to_string);
        let (Some(path), Some(head), Some(branch)) = (field("worktree "), field("HEAD "), field("branch refs/heads/")) else { continue };
        let Ok(path) = PathBuf::from(path).canonicalize() else { continue };
        let ours = (1..=20).any(|n| branch == branch_for(docket, n))
            && (1..=20).any(|i| path == parent.join(if i == 1 { format!("{name}-{docket}") } else { format!("{name}-{docket}-{i}") }));
        if ours && head == m.head && tree_now(&path, &scratch(docket, "index")).await.ok().as_deref() == Some(tip_tree.as_str()) {
            // Its changes not committed come back as changes, not staged:
            // a hub stopped between the two steps above left them staged.
            // Files stay as they are.
            git(&path, &["reset", "-q"]).await.ok()?;
            return Some((path, branch));
        }
    }
    None
}

/// The bundle this hub handed `to` with `docket`'s pen: only when its last
/// pen entry is this hub's, passing the pen to `to`, with work. Its file
/// and the hash the entry names.
pub fn handed(core: &Core, docket: &str, to: &str) -> Option<(PathBuf, String, u64)> {
    let me = core.fleet.node()?;
    let st = core.store.state(docket).ok().flatten()?;
    let pen = st.pen.as_ref().filter(|p| p.to == to && p.from == me)?;
    let m = pen_work(core, docket, pen.seq)?;
    let sha = m.sha256?;
    Some((bundle_path(docket, &sha), sha, m.bytes))
}

/// The bundle at `file`, only when it's the one its pen entry names.
pub fn read_handed((file, sha, bytes): &(PathBuf, String, u64)) -> Option<Vec<u8>> {
    use sha2::Digest;
    let b = std::fs::read(file).ok()?;
    (b.len() as u64 == *bytes && &crate::record::hex::encode(&sha2::Sha256::digest(&b)) == sha).then_some(b)
}

/// The work a docket's `pen` entry at `seq` hands over, as the record says.
pub fn pen_work(core: &Core, docket: &str, seq: i64) -> Option<Meta> {
    let env: String = core.store.conn().query_row("SELECT envelope FROM entries WHERE docket = ?1 AND seq = ?2", rusqlite::params![docket, seq], |r| r.get(0)).ok()?;
    let (e, _) = crate::team::roster::open_envelope(&env).ok()?;
    (e.kind == crate::record::fold::PEN && !e.data["work"].is_null()).then(|| Meta::from_peer(&e.data["work"]).ok()).flatten()
}

/// Whether this Mac took `docket`'s work at `tip` in already.
/// Whether this Mac took this work in already, since it last gave the
/// docket away. A tip taken before a later give doesn't count: the same
/// commit can come back with the pen (nothing changed, or recommitted in the
/// same second, so the same SHA), and that's a new hand-over to take in.
fn took(core: &Core, docket: &str, tip: &str) -> bool {
    core.store
        .conn()
        .query_row(
            "SELECT 1 FROM fleet_work t WHERE t.docket = ?1 AND t.way = 'took' AND t.tip = ?2
               AND t.rowid > COALESCE((SELECT MAX(g.rowid) FROM fleet_work g WHERE g.docket = ?1 AND g.way = 'gave'), 0)",
            [docket, tip],
            |_| Ok(()),
        )
        .is_ok()
}

/// A take-in that didn't come off yet, kept on the hub (`Core::work_tries`):
/// tried again at start and on follow passes, waiting longer each time.
#[derive(Clone, Debug, Default)]
pub struct Try {
    pub tip: String,
    pub tries: u32,
    pub why: String,
    pub next: Option<std::time::Instant>,
    pub running: bool,
}

/// How long to wait after `tries` failures: a minute, doubling, at most 30.
fn wait_after(tries: u32) -> Duration {
    Duration::from_secs((60u64 << tries.saturating_sub(1).min(5)).min(30 * 60))
}

/// A docket whose last pen came here, with work, not taken in yet.
#[derive(Clone, Debug)]
pub struct Pending {
    pub docket: String,
    pub from: String,
    pub seq: i64,
    pub work: Meta,
}

/// Every docket whose last pen a peer passed here with work this Mac
/// hasn't taken in: what's still to come.
pub fn pending(core: &Core) -> Vec<Pending> {
    let Some(me) = core.fleet.node() else { return Vec::new() };
    let rows: Vec<(String, i64, String)> = core
        .store
        .conn()
        .prepare(
            "SELECT e.docket, e.seq, e.node FROM entries e WHERE e.pen = ?1 AND e.node != ''
             AND e.seq = (SELECT MAX(x.seq) FROM entries x WHERE x.docket = e.docket AND x.pen IS NOT NULL)",
        )
        .and_then(|mut st| st.query_map([me], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect())
        .unwrap_or_default();
    rows.into_iter()
        .filter_map(|(docket, seq, from)| {
            let work = pen_work(core, &docket, seq)?;
            (!took(core, &docket, &work.tip)).then_some(Pending { docket, from, seq, work })
        })
        .collect()
}

/// When the work `docket`'s pen brought here isn't here yet: in words,
/// with why. Its pen doesn't go on from here meanwhile, unless you give it
/// anyway, without work: what's here is older than what the other Mac
/// handed over, and bundling it would undo that there.
pub fn waiting(core: &Core, docket: &str) -> Option<String> {
    let p = pending(core).into_iter().find(|p| p.docket == docket)?;
    let t = core.work_tries.get(docket);
    let why = match t {
        Some(t) if t.running => "being taken in now".to_string(),
        Some(t) if !t.why.is_empty() => t.why.clone(),
        _ => "not taken in yet".to_string(),
    };
    Some(format!("{docket}'s work from {} isn't on this Mac yet ({why})", p.from))
}

/// Try each take-in still to come whose wait is over (none twice at once).
/// Called at start, on each follow pass, and when a pen with work arrives.
pub fn retry_pending(shared: &Shared) {
    let due: Vec<Pending> = {
        let mut core = shared.lock();
        let now = std::time::Instant::now();
        let mut due = Vec::new();
        for p in pending(&core) {
            let t = core.work_tries.entry(p.docket.clone()).or_default();
            if t.tip != p.work.tip {
                *t = Try { tip: p.work.tip.clone(), ..Default::default() };
            }
            if t.running || t.next.is_some_and(|n| now < n) {
                continue;
            }
            t.running = true;
            due.push(p);
        }
        due
    };
    for p in due {
        tokio::spawn(arrived(shared.clone(), p));
    }
}

/// A take-in under way (`Try::running`): one that ends without an answer
/// (its task dropped, or a panic) is no longer under way, so the next
/// pass, or a retry, tries again. `done` once its answer is kept.
pub(crate) struct Running {
    pub shared: Shared,
    pub docket: String,
    pub done: bool,
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.done
            && let Some(t) = self.shared.lock().work_tries.get_mut(&self.docket)
        {
            t.running = false;
        }
    }
}

/// Take a pending docket's work in, now, and say on the docket where it
/// is, or (the first time only) why it isn't. Its words.
pub async fn arrived(shared: Shared, p: Pending) -> String {
    let Pending { docket, from, work: m, .. } = p;
    let mut running = Running { shared: shared.clone(), docket: docket.clone(), done: false };
    let r = receive(&shared, &from, &docket, &m).await;
    let mut core = shared.lock();
    running.done = true;
    let (said, tell) = match r {
        Ok(w) => {
            core.work_tries.remove(&docket);
            (w, true)
        }
        Err(e) => {
            let t = core.work_tries.entry(docket.clone()).or_default();
            t.tip = m.tip.clone();
            t.tries += 1;
            t.running = false;
            t.why = format!("{e:#}");
            t.next = Some(std::time::Instant::now() + wait_after(t.tries));
            let again = wait_after(t.tries).as_secs() / 60;
            (
                format!(
                    "{docket}'s work from {from} isn't here yet: {e:#}. It's still on {from}, kept as it was; tried again in {again} min, or now with wh pen work {docket} --retry"
                ),
                t.tries == 1,
            )
        }
    };
    say!("fleet: {said}");
    if tell
        && core.writable(&docket)
        // Why it failed may name a folder (git says where): `~/…` on the record.
        && let Err(e) = core.append(&docket, "note", &crate::hub::Who::Hub, Some(crate::paths::tilde_in(&said)), json!({ "via": "pen" }))
    {
        say!("fleet: couldn't note {docket}'s work: {e:#}");
    }
    said
}

/// Where `docket`'s work is on this Mac: the worktrees it gave and took,
/// and what's still to come (with why it hasn't).
pub fn status(core: &Core, docket: &str) -> Value {
    let pend = pending(core).into_iter().find(|p| p.docket == docket).map(|p| {
        let t = core.work_tries.get(docket);
        let wait = t.and_then(|t| t.next).map(|n| n.saturating_duration_since(std::time::Instant::now()).as_secs());
        json!({
            "from": p.from, "seq": p.seq, "work": p.work.json(),
            "tries": t.map(|t| t.tries).unwrap_or(0), "why": t.map(|t| t.why.clone()).filter(|w| !w.is_empty()),
            "running": t.is_some_and(|t| t.running), "again_in_s": wait,
        })
    });
    json!({ "docket": docket, "noted": noted(core, docket), "pending": pend })
}

/// Take `docket`'s pending work in now, whatever the wait: its words, or
/// None when nothing's to come (or a try is under way).
pub async fn retry_now(shared: &Shared, docket: &str) -> Option<String> {
    let p = {
        let mut core = shared.lock();
        let p = pending(&core).into_iter().find(|p| p.docket == docket)?;
        let t = core.work_tries.entry(docket.to_string()).or_default();
        if t.running {
            return None;
        }
        t.running = true;
        p
    };
    Some(arrived(shared.clone(), p).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_given_away_again_is_taken_again_even_at_the_same_tip() {
        // A docket's work can come back with the very commit it left with:
        // nothing changed, or a commit made in the same second as before.
        // What was taken before doesn't count once the docket was given
        // away again since: that's a new hand-over.
        let core = crate::hub::test_core();
        let d = "D-9020";
        let m = Meta { sha256: None, bytes: 0, head: "a".repeat(40), tip: "b".repeat(40), snapshot: false, repo: "acme/api".into(), branch: None };
        let at = Path::new("/tmp/wh-work-took");
        note(&core, d, "took", at, "wh/D-9020", "studio", &m).unwrap();
        assert!(took(&core, d, &m.tip), "taken, and not given away since");
        note(&core, d, "gave", at, "wh/D-9020", "studio", &m).unwrap();
        assert!(!took(&core, d, &m.tip), "given away again since: the same tip coming back is a new take-in");
        note(&core, d, "took", at, "wh/D-9020", "studio", &m).unwrap();
        assert!(took(&core, d, &m.tip), "taken again");
    }

    #[test]
    fn the_note_names_the_worktree_from_home_never_the_account() {
        let home = "/Users/you";
        let fresh = taken_words("D-12", Path::new("/Users/you/code/api-D-12"), "wh/D-12", "mbp", Some("feat/retries"), false, home);
        assert_eq!(fresh, "D-12's work is in ~/code/api-D-12 on wh/D-12 (feat/retries on mbp)");
        let back = taken_words("D-12", Path::new("/Users/you/code/api"), "feat/retries", "studio", Some("wh/D-12"), true, home);
        assert_eq!(back, "D-12's work is back in ~/code/api, on feat/retries, brought up to studio's (wh/D-12 on studio)");
        // Outside the home folder, a path is as it is; detached, it says so.
        let elsewhere = taken_words("S-3", Path::new("/Volumes/work/api-S-3"), "", "mbp", None, false, home);
        assert_eq!(elsewhere, "S-3's work is in /Volumes/work/api-S-3 detached");
        for said in [&fresh, &back] {
            assert!(!said.contains("/Users/"), "{said}");
        }
    }

    /// Where the bundle `m` names is kept (none, when there's nothing to carry).
    fn file_of(d: &str, m: &Meta) -> PathBuf {
        bundle_path(d, m.sha256.as_deref().unwrap_or("none"))
    }

    fn sh(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main"])
            .args(args)
            .envs(crate::paths::test_git_env())
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim_end().to_string()
    }

    /// An origin, a clone that worked a docket (`a`) and another Mac's
    /// clone of it (`b`), with a hook that marks any run.
    fn repos(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("wh-work-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        sh(&root, &["init", "-q", "--bare", "origin.git"]);
        sh(&root, &["clone", "-q", "origin.git", "a"]);
        let a = root.join("a");
        std::fs::write(a.join("x"), "1\n").unwrap();
        std::fs::write(a.join("gone"), "g\n").unwrap();
        sh(&a, &["add", "."]);
        sh(&a, &["commit", "-q", "-m", "one"]);
        sh(&a, &["push", "-q", "origin", "HEAD:main"]);
        sh(&root, &["clone", "-q", "origin.git", "b"]);
        let b = root.join("b");
        let hook = b.join(".git/hooks/post-checkout");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", root.join("hook-ran").display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        (root, a, b)
    }

    fn meta(m: &Meta) -> Meta {
        // What the taker reads is the record's word, checked again.
        Meta::from_peer(&m.json()).unwrap()
    }

    #[tokio::test]
    async fn a_dockets_work_goes_with_its_pen_commits_and_changes_and_nothing_else() {
        let (root, a, b) = repos("whole");
        let d = "D-9001";
        // Work not pushed, and changes not committed: staged, unstaged, new, deleted.
        sh(&a, &["checkout", "-q", "-b", "feat/x"]);
        std::fs::write(a.join("y"), "unpushed\n").unwrap();
        sh(&a, &["add", "y"]);
        sh(&a, &["commit", "-q", "-m", "two"]);
        std::fs::write(a.join("x"), "1\nchanged\n").unwrap();
        std::fs::write(a.join("staged"), "s\n").unwrap();
        sh(&a, &["add", "staged"]);
        std::fs::write(a.join("new"), "n\n").unwrap();
        std::fs::remove_file(a.join("gone")).unwrap();
        let before = sh(&a, &["status", "--porcelain"]);
        let m = pack(d, &a).await.unwrap().unwrap();
        assert!(m.snapshot && m.sha256.is_some() && m.bytes > 0);
        assert_eq!(m.head, sh(&a, &["rev-parse", "HEAD"]));
        assert_eq!(m.branch.as_deref(), Some("feat/x"));
        // The giver's worktree is as it was: its index, its files, no ref left behind.
        assert_eq!(sh(&a, &["status", "--porcelain"]), before);
        assert_eq!(sh(&a, &["for-each-ref", "refs/wh"]), "");
        // A branch of that name with work of its own on the taker: never moved.
        sh(&b, &["branch", "wh/D-9001"]);
        let kept = sh(&b, &["rev-parse", "wh/D-9001"]);
        let (path, branch, _) = take_in(&b, d, &file_of(d, &m), &meta(&m), None).await.unwrap();
        assert_eq!(branch, "wh/D-9001-2");
        assert_eq!(sh(&b, &["rev-parse", "wh/D-9001"]), kept);
        assert_eq!(path, root.join(format!("b-{d}")));
        assert_eq!(sh(&path, &["rev-parse", "HEAD"]), m.head);
        assert_eq!(std::fs::read_to_string(path.join("x")).unwrap(), "1\nchanged\n");
        assert_eq!(std::fs::read_to_string(path.join("y")).unwrap(), "unpushed\n");
        assert!(path.join("new").is_file() && path.join("staged").is_file() && !path.join("gone").exists());
        let st = sh(&path, &["status", "--porcelain"]);
        for want in [" M x", " D gone", "?? new", "?? staged"] {
            assert!(st.lines().any(|l| l == want), "{want} in {st}");
        }
        // No hook ran, nothing of the peer's but the one ref, and that gone after.
        assert!(!root.join("hook-ran").exists());
        assert_eq!(sh(&b, &["for-each-ref", "refs/wh"]), "");
        assert_eq!(sh(&b, &["remote"]), "origin");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_bundle_is_taken_only_as_its_pen_entry_names_it() {
        let (root, a, b) = repos("names");
        let d = "D-9002";
        std::fs::write(a.join("y"), "unpushed\n").unwrap();
        sh(&a, &["add", "y"]);
        sh(&a, &["commit", "-q", "-m", "two"]);
        let m = pack(d, &a).await.unwrap().unwrap();
        assert!(!m.snapshot && m.head == m.tip);
        let file = file_of(d, &m);
        let heads = |b: &Path| sh(b, &["for-each-ref", "--format=%(refname)"]);
        let before = heads(&b);
        // Another tip than the record's: refused, nothing made.
        let mut wrong = meta(&m);
        wrong.tip = "0".repeat(40);
        wrong.head = wrong.tip.clone();
        assert!(take_in(&b, d, &file, &wrong, None).await.is_err());
        // Bytes that aren't a bundle: refused.
        let junk = root.join("junk.bundle");
        std::fs::write(&junk, b"# v2 git bundle\nnot one\n").unwrap();
        assert!(take_in(&b, d, &junk, &meta(&m), None).await.is_err());
        assert!(!root.join(format!("b-{d}")).exists());
        assert_eq!(heads(&b), before);
        // A bundle with more in it than the docket's ref: only that is taken.
        let r = work_ref(d);
        sh(&a, &["update-ref", &r, &m.tip]);
        sh(&a, &["branch", "evil"]);
        let extra = root.join("extra.bundle");
        sh(&a, &["bundle", "create", "-q", &extra.to_string_lossy(), &r, "refs/heads/evil", "--not", "--remotes"]);
        let (path, branch, _) = take_in(&b, d, &extra, &meta(&m), None).await.unwrap();
        assert_eq!(branch, "wh/D-9002");
        assert_eq!(sh(&path, &["rev-parse", "HEAD"]), m.tip);
        assert!(sh(&b, &["for-each-ref", "refs/heads/evil"]).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_worktree_a_stopped_try_made_is_taken_as_it_is() {
        // A try made the worktree, then the hub stopped before keeping
        // where: the next try takes that one, exactly the work, and makes
        // no second; touched since, it's left alone and a fresh one made.
        let (root, a, b) = repos("again");
        let d = "D-9008";
        std::fs::write(a.join("x"), "1\nnot committed\n").unwrap();
        let m = pack(d, &a).await.unwrap().unwrap();
        let (p1, b1, _) = take_in(&b, d, &file_of(d, &m), &meta(&m), None).await.unwrap();
        // Stopped between its two steps: the changes left staged.
        sh(&p1, &["add", "-A"]);
        let (p2, b2, _) = take_in(&b, d, &file_of(d, &m), &meta(&m), None).await.unwrap();
        assert_eq!(sh(&p2, &["status", "--porcelain"]), " M x", "changes, not staged");
        assert_eq!((p2.canonicalize().unwrap(), b2.as_str()), (p1.canonicalize().unwrap(), b1.as_str()), "taken as it is");
        assert_eq!(sh(&b, &["worktree", "list", "--porcelain"]).matches("\nworktree ").count(), 1, "no second worktree");
        std::fs::write(p1.join("x"), "1\nworked on since\n").unwrap();
        let (p3, b3, _) = take_in(&b, d, &file_of(d, &m), &meta(&m), None).await.unwrap();
        assert!(p3 != p1 && b3 == format!("wh/{d}-2"), "{p3:?} {b3}");
        assert_eq!(std::fs::read_to_string(p1.join("x")).unwrap(), "1\nworked on since\n", "left alone");
        let _ = std::fs::remove_file(file_of(d, &m));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn two_bundlings_of_one_docket_keep_each_its_own_file() {
        // A give and an ask bundling at once: each file is the one its hash
        // names, so whichever pen is written serves its own bundle.
        let (root, a, _b) = repos("twice");
        let d = "D-9007";
        std::fs::write(a.join("x"), "1\none\n").unwrap();
        let (one, two) = {
            let one = pack(d, &a).await.unwrap().unwrap();
            std::fs::write(a.join("x"), "1\ntwo\n").unwrap();
            (one, pack(d, &a).await.unwrap().unwrap())
        };
        assert_ne!(one.sha256, two.sha256);
        for m in [&one, &two] {
            let sha = m.sha256.clone().unwrap();
            assert!(read_handed(&(bundle_path(d, &sha), sha, m.bytes)).is_some(), "each bundle is as its hash says");
        }
        for m in [&one, &two] {
            let _ = std::fs::remove_file(file_of(d, m));
        }
        // No scratch index or bundle is left behind.
        let left: Vec<String> = std::fs::read_dir(pen_dir()).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).filter(|n| n.starts_with("D-9007.")).collect();
        assert!(left.is_empty(), "{left:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_dropped_give_never_takes_the_bundle_another_still_holds() {
        // Work all committed packs to the same bytes, so a give and an ask
        // one after the other hold one file: the one dropped (refused, or
        // its offer failed) leaves it to the other; the last one dropped
        // takes it.
        let (root, a, _b) = repos("held");
        let d = "D-9010";
        sh(&a, &["commit", "-q", "--allow-empty", "-m", "not pushed"]);
        let core = crate::hub::test_core();
        let one = pack(d, &a).await.unwrap().unwrap();
        let two = pack(d, &a).await.unwrap().unwrap();
        assert_eq!(one.sha256, two.sha256, "the same work, the same file");
        let file = file_of(d, &one);
        discard(&core, d, &one);
        assert!(file.is_file(), "the other still holds it");
        forget_bundles(&core, d, None);
        assert!(file.is_file());
        discard(&core, d, &two);
        assert!(!file.is_file(), "the last one dropped takes it");
        // Written, it's let go and stays, served.
        let three = pack(d, &a).await.unwrap().unwrap();
        release(d, &three);
        assert!(file.is_file() && !held().contains_key(&file));
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn at_start_only_what_a_last_pen_names_or_a_give_holds_stays() {
        let dir = std::env::temp_dir().join(format!("wh-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("D-1.1-0.tmp.git")).unwrap();
        let pid = std::process::id();
        let held_one = format!("D-3.{}.bundle", "b".repeat(64));
        let names =
            [format!("D-1.{}.bundle", "a".repeat(64)), held_one.clone(), "D-2.1-4.index".to_string(), format!("D-2.{pid}-4.index"), "notes.txt".into(), "D-2.short.bundle".into()];
        for n in &names {
            std::fs::write(dir.join(n), "x").unwrap();
        }
        *held().entry(dir.join(&held_one)).or_default() += 1;
        sweep_in(&crate::hub::test_core(), &dir);
        let mut left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        left.sort();
        let mut want = vec!["D-2.short.bundle".to_string(), held_one.clone(), format!("D-2.{pid}-4.index"), "notes.txt".into()];
        want.sort();
        assert_eq!(left, want, "an old run's scratch, and a bundle no last pen names, gone");
        held().remove(&dir.join(&held_one));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn work_all_pushed_carries_no_bundle_and_too_much_stays() {
        let (root, a, b) = repos("pushed");
        let d = "D-9003";
        let m = pack(d, &a).await.unwrap().unwrap();
        assert_eq!((m.sha256.is_none(), m.bytes, m.snapshot), (true, 0, false));
        let (path, _, _) = take_in(&b, d, &file_of(d, &m), &meta(&m), None).await.unwrap();
        assert_eq!(sh(&path, &["rev-parse", "HEAD"]), m.head);
        // Over the cap: the pen stays, and says to push.
        let mut x: Vec<u8> = Vec::new();
        let mut h = [7u8; 32];
        use sha2::Digest;
        while x.len() < (BUNDLE_MAX as usize) * 2 {
            h = sha2::Sha256::digest(h).into();
            x.extend_from_slice(&h);
        }
        std::fs::write(a.join("big"), &x).unwrap();
        let e = pack("D-9004", &a).await.unwrap_err();
        assert!(format!("{e:#}").contains("push its branch first"), "{e:#}");
        assert!(
            std::fs::read_dir(pen_dir()).map(|d| d.flatten().all(|e| !e.file_name().to_string_lossy().starts_with("D-9004."))).unwrap_or(true),
            "nothing of the bundle over the cap is kept"
        );
        // Not a repo: no work to carry.
        assert!(pack("D-9005", &root).await.unwrap().is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A pen coming back: the worktree handed off is brought up in place
    /// when it's exactly as it left; touched since, or the work coming
    /// back not on top of it, it's left alone and a fresh one is made.
    #[tokio::test]
    async fn work_coming_back_goes_into_the_worktree_it_left_only_as_it_was() {
        let (root, a, b) = repos("back");
        let d = "D-9006";
        sh(&a, &["checkout", "-q", "-b", "feat/x"]);
        std::fs::write(a.join("y"), "unpushed\n").unwrap();
        sh(&a, &["add", "y"]);
        sh(&a, &["commit", "-q", "-m", "two"]);
        std::fs::write(a.join("x"), "1\nchanged on a\n").unwrap();
        std::fs::write(a.join("new"), "n\n").unwrap();
        let ignored = a.join("target");
        std::fs::write(a.join(".git/info/exclude"), "target\n").unwrap();
        std::fs::write(&ignored, "built\n").unwrap();
        let gave_m = pack(d, &a).await.unwrap().unwrap();
        let gave = |m: &Meta, path: &Path| Noted {
            way: "gave".into(),
            path: path.to_string_lossy().into(),
            branch: m.branch.clone().unwrap_or_default(),
            node: "studio".into(),
            head: m.head.clone(),
            tip: m.tip.clone(),
            at: String::new(),
        };
        let g = gave(&gave_m, &a);
        // On b: taken in, worked on (a commit, a change, a file gone), given back.
        let (bw, _, _) = take_in(&b, d, &file_of(d, &gave_m), &meta(&gave_m), None).await.unwrap();
        sh(&bw, &["add", "-A"]);
        sh(&bw, &["commit", "-q", "-m", "three"]);
        std::fs::write(bw.join("x"), "1\nchanged on b\n").unwrap();
        std::fs::remove_file(bw.join("y")).unwrap();
        let back_m = pack(d, &bw).await.unwrap().unwrap();
        let file = file_of(d, &back_m);
        // a, touched since it left: left alone, and a fresh one made.
        std::fs::write(a.join("x"), "1\nchanged on a, again\n").unwrap();
        let (p, _, inplace) = take_in(&a, d, &file, &meta(&back_m), Some(&g)).await.unwrap();
        assert!(!inplace && p == root.join(format!("a-{d}")));
        assert_eq!(std::fs::read_to_string(a.join("x")).unwrap(), "1\nchanged on a, again\n");
        // As it left: brought up in place, on its own branch, the changes
        // not committed still changes, its ignored files untouched.
        std::fs::write(a.join("x"), "1\nchanged on a\n").unwrap();
        let (p, branch, inplace) = take_in(&a, d, &file, &meta(&back_m), Some(&g)).await.unwrap();
        assert!(inplace && p == a && branch == "feat/x");
        assert_eq!(sh(&a, &["rev-parse", "feat/x"]), back_m.head);
        assert_eq!(std::fs::read_to_string(a.join("x")).unwrap(), "1\nchanged on b\n");
        assert!(!a.join("y").exists() && a.join("new").is_file());
        assert_eq!(std::fs::read_to_string(&ignored).unwrap(), "built\n");
        let st = sh(&a, &["status", "--porcelain"]);
        assert!(st.lines().any(|l| l == " M x") && st.lines().any(|l| l == " D y"), "{st}");
        // Work coming back that isn't on top of what left: a fresh one.
        let mut g2 = gave(&back_m, &a);
        sh(&a, &["checkout", "-q", "-f", "-B", "other", "main"]);
        sh(&a, &["commit", "-q", "--allow-empty", "-m", "a side of its own"]);
        g2.branch = "other".into();
        g2.head = sh(&a, &["rev-parse", "HEAD"]);
        g2.tip = g2.head.clone();
        sh(&a, &["clean", "-q", "-fd"]);
        let (p, _, inplace) = take_in(&a, d, &file, &meta(&back_m), Some(&g2)).await.unwrap();
        assert!(!inplace && p != a, "{}", p.display());
        assert_eq!(sh(&a, &["rev-parse", "other"]), g2.head);
        assert!(!root.join("hook-ran").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_peers_word_on_a_bundle_is_checked_whole() {
        let c = "a".repeat(40);
        let good = json!({ "sha256": "b".repeat(64), "bytes": 10, "head": c, "tip": c, "snapshot": false, "repo": "o/r", "branch": "feat/x" });
        assert!(Meta::from_peer(&good).is_ok());
        let with = |k: &str, v: Value| {
            let mut g = good.clone();
            g[k] = v;
            g
        };
        for bad in [
            with("sha256", json!("B".repeat(64))),
            with("sha256", json!("b".repeat(63))),
            with("sha256", Value::Null),
            with("bytes", json!(BUNDLE_MAX + 1)),
            with("bytes", json!(0)),
            with("head", json!("HEAD")),
            with("head", json!("--upload-pack=x")),
            with("tip", json!(format!("{c}:refs/heads/main"))),
            with("snapshot", json!(true)),
            with("repo", json!("../../etc")),
            with("repo", Value::Null),
        ] {
            assert!(Meta::from_peer(&bad).is_err(), "{bad}");
        }
        // A branch is shown, never used: one out of shape is just left out.
        assert_eq!(Meta::from_peer(&with("branch", json!("a\u{1b}[31m"))).unwrap().branch, None);
    }
}
