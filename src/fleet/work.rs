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

/// The ref a docket's work travels under, on both Macs: only this uses it.
fn work_ref(docket: &str) -> String {
    format!("refs/wh/pen/{docket}")
}

/// The branch a taken docket's work is on: this Mac's name for it.
fn branch_for(docket: &str, n: usize) -> String {
    if n <= 1 { format!("wh/{docket}") } else { format!("wh/{docket}-{n}") }
}

fn pen_dir() -> PathBuf {
    crate::paths::state_dir().join("pen")
}

/// Where this hub keeps the bundle of a docket it handed off, to serve.
pub fn bundle_path(docket: &str) -> PathBuf {
    pen_dir().join(format!("{docket}.bundle"))
}

/// Run git in `dir`, hooks off, asking nothing, with `env`: its output, or
/// what it said when it failed.
async fn git_env(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<String> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-C").arg(dir).args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false", "-c", "advice.detachedHead=false"]).args(args);
    cmd.env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0").stdin(std::process::Stdio::null()).kill_on_drop(true);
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
    st.agents.iter().filter(|a| mine(a)).find_map(|a| a.agent.cwd.as_deref()).map(PathBuf::from).filter(|p| p.is_absolute() && p.is_dir())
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
    let index = pen_dir().join(format!("{docket}.index"));
    let _ = std::fs::remove_file(&index);
    let idx = index.to_string_lossy().to_string();
    let env = [("GIT_INDEX_FILE", idx.as_str())];
    let snap = async {
        git_env(&top, &["read-tree", "HEAD"], &env).await?;
        git_env(&top, &["add", "-A"], &env).await?;
        git_env(&top, &["write-tree"], &env).await
    }
    .await;
    let _ = std::fs::remove_file(&index);
    let tree = snap.context("reading the changes not committed")?;
    let head_tree = git(&top, &["rev-parse", "HEAD^{tree}"]).await?;
    let ident =
        [("GIT_AUTHOR_NAME", "Wheelhouse"), ("GIT_AUTHOR_EMAIL", "wheelhouse@localhost"), ("GIT_COMMITTER_NAME", "Wheelhouse"), ("GIT_COMMITTER_EMAIL", "wheelhouse@localhost")];
    let tip = if tree == head_tree {
        head.clone()
    } else {
        git_env(&top, &["commit-tree", "--no-gpg-sign", &tree, "-p", &head, "-m", &format!("{docket}: changes not committed, handed over with the pen")], &ident).await?
    };
    let r = work_ref(docket);
    let file = bundle_path(docket);
    let _ = std::fs::remove_file(&file);
    git(&top, &["update-ref", &r, &tip]).await?;
    let made = git(&top, &["bundle", "create", "-q", &file.to_string_lossy(), &r, "--not", "--remotes"]).await;
    let _ = git(&top, &["update-ref", "-d", &r]).await;
    let (sha256, bytes) = match made {
        Ok(_) if file.is_file() => {
            let bytes = std::fs::metadata(&file)?.len();
            if bytes > BUNDLE_MAX {
                let _ = std::fs::remove_file(&file);
                bail!("{docket}'s work not pushed is {} MB, over {} MB: push its branch first, then pass the pen", bytes >> 20, BUNDLE_MAX >> 20);
            }
            use sha2::Digest;
            (Some(crate::record::hex::encode(&sha2::Sha256::digest(std::fs::read(&file)?))), bytes)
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
        let dir = PathBuf::from(&cwd);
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

/// Take a docket's work in, its pen passed here by `from`: fetch the
/// bundle (when there is one) and make a fresh worktree of it beside this
/// Mac's own clone. What became of it, in words.
pub async fn receive(shared: &Shared, from: &str, docket: &str, m: &Meta) -> Result<String> {
    ensure!(crate::fleet::is_fleet(docket), "{docket:?} isn't a fleet docket");
    let clone = clone_of(shared, &m.repo).await.ok_or_else(|| anyhow!("this Mac has no clone of {} it knows of: open it here once, then ask for the pen again", m.repo))?;
    std::fs::create_dir_all(pen_dir())?;
    let file = pen_dir().join(format!("{docket}.from-{from}.bundle"));
    let _ = std::fs::remove_file(&file);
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
    let r = take_in(&clone, docket, &file, m).await;
    let _ = std::fs::remove_file(&file);
    let (path, branch) = r?;
    note(&shared.lock(), docket, "took", &path, &branch, from, m)?;
    let was = m.branch.as_deref().map(|b| format!(" ({b} on {from})")).unwrap_or_default();
    Ok(format!("{docket}'s work is in {} on {branch}{was}", path.display()))
}

/// The git half of [`receive`], on this Mac's own clone: verify the
/// bundle in a bare temp repo borrowing the clone's objects, take only the
/// docket's ref, and make a fresh worktree on a branch of this Mac's own.
async fn take_in(clone: &Path, docket: &str, file: &Path, m: &Meta) -> Result<(PathBuf, String)> {
    let r = work_ref(docket);
    let common = PathBuf::from(git(clone, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).await?);
    if m.sha256.is_some() {
        let tmp = pen_dir().join(format!("{docket}.tmp.git"));
        let _ = std::fs::remove_dir_all(&tmp);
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
            git(clone, &["fetch", "--no-tags", "-q", &tmp.to_string_lossy(), &format!("+{r}:{r}")]).await
        }
        .await;
        let _ = std::fs::remove_dir_all(&tmp);
        checked?;
    } else {
        // All on a remote: this clone has it, or fetches its own remote.
        if git(clone, &["cat-file", "-e", &format!("{}^{{commit}}", m.tip)]).await.is_err() {
            git(clone, &["fetch", "--no-tags", "-q", "origin"]).await.context("its commits are pushed, and this clone couldn't fetch them")?;
        }
        git(clone, &["update-ref", &r, &m.tip]).await?;
    }
    let placed = async {
        ensure!(git(clone, &["rev-parse", "--verify", &format!("{r}^{{commit}}")]).await? == m.tip, "the work's tip isn't the one its pen entry names");
        if m.snapshot {
            let parents = git(clone, &["rev-list", "--parents", "-n", "1", &m.tip]).await?;
            ensure!(parents.split_whitespace().skip(1).collect::<Vec<_>>() == [m.head.as_str()], "the uncommitted changes aren't on the head its pen entry names");
        }
        // A branch of this Mac's own naming, never one that's there: an
        // existing one (unpushed work on it, perhaps) is never moved.
        let mut n = 1;
        let branch = loop {
            let b = branch_for(docket, n);
            if git(clone, &["rev-parse", "--verify", "-q", &format!("refs/heads/{b}")]).await.is_err() {
                break b;
            }
            n += 1;
            ensure!(n <= 20, "twenty branches for {docket} here already: clear some first");
        };
        // A fresh folder beside the clone, never one that's there.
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
            git(&path, &["read-tree", "-m", "-u", "HEAD", &m.tip]).await?;
            git(&path, &["reset", "-q"]).await?;
        }
        Ok((path, branch))
    }
    .await;
    let _ = git(clone, &["update-ref", "-d", &r]).await;
    placed
}

/// The bundle this hub handed `to` with `docket`'s pen: only when its last
/// pen entry is this hub's, passing the pen to `to`, with work. Its file
/// and the hash the entry names.
pub fn handed(core: &Core, docket: &str, to: &str) -> Option<(PathBuf, String, u64)> {
    let me = core.fleet.node()?;
    let st = core.store.state(docket).ok().flatten()?;
    let pen = st.pen.as_ref().filter(|p| p.to == to && p.from == me)?;
    let m = pen_work(core, docket, pen.seq)?;
    Some((bundle_path(docket), m.sha256?, m.bytes))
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
fn took(core: &Core, docket: &str, tip: &str) -> bool {
    core.store.conn().query_row("SELECT 1 FROM fleet_work WHERE docket = ?1 AND way = 'took' AND tip = ?2", [docket, tip], |_| Ok(())).is_ok()
}

/// A pen passed here by `from` with work, just taken in: take its work in
/// too, once, and say on the docket where it is, or why it isn't.
pub async fn arrived(shared: Shared, from: String, docket: String, seq: i64) {
    let m = {
        let core = shared.lock();
        let mine = core.store.state(&docket).ok().flatten().and_then(|st| st.pen).is_some_and(|p| p.seq == seq && Some(p.to.as_str()) == core.fleet.node());
        match pen_work(&core, &docket, seq) {
            Some(m) if mine && !took(&core, &docket, &m.tip) => m,
            _ => return,
        }
    };
    let said = match receive(&shared, &from, &docket, &m).await {
        Ok(w) => w,
        Err(e) => format!("{docket}'s work from {from} didn't come with its pen: {e:#}. It's still on {from}, kept as it was"),
    };
    say!("fleet: {said}");
    let mut core = shared.lock();
    if core.writable(&docket)
        && let Err(e) = core.append(&docket, "note", &crate::hub::Who::Hub, Some(said), json!({ "via": "pen" }))
    {
        say!("fleet: couldn't note {docket}'s work: {e:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main"])
            .args(args)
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
        let (path, branch) = take_in(&b, d, &bundle_path(d), &meta(&m)).await.unwrap();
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
        let file = bundle_path(d);
        let heads = |b: &Path| sh(b, &["for-each-ref", "--format=%(refname)"]);
        let before = heads(&b);
        // Another tip than the record's: refused, nothing made.
        let mut wrong = meta(&m);
        wrong.tip = "0".repeat(40);
        wrong.head = wrong.tip.clone();
        assert!(take_in(&b, d, &file, &wrong).await.is_err());
        // Bytes that aren't a bundle: refused.
        let junk = root.join("junk.bundle");
        std::fs::write(&junk, b"# v2 git bundle\nnot one\n").unwrap();
        assert!(take_in(&b, d, &junk, &meta(&m)).await.is_err());
        assert!(!root.join(format!("b-{d}")).exists());
        assert_eq!(heads(&b), before);
        // A bundle with more in it than the docket's ref: only that is taken.
        let r = work_ref(d);
        sh(&a, &["update-ref", &r, &m.tip]);
        sh(&a, &["branch", "evil"]);
        let extra = root.join("extra.bundle");
        sh(&a, &["bundle", "create", "-q", &extra.to_string_lossy(), &r, "refs/heads/evil", "--not", "--remotes"]);
        let (path, branch) = take_in(&b, d, &extra, &meta(&m)).await.unwrap();
        assert_eq!(branch, "wh/D-9002");
        assert_eq!(sh(&path, &["rev-parse", "HEAD"]), m.tip);
        assert!(sh(&b, &["for-each-ref", "refs/heads/evil"]).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn work_all_pushed_carries_no_bundle_and_too_much_stays() {
        let (root, a, b) = repos("pushed");
        let d = "D-9003";
        let m = pack(d, &a).await.unwrap().unwrap();
        assert_eq!((m.sha256.is_none(), m.bytes, m.snapshot), (true, 0, false));
        let (path, _) = take_in(&b, d, &bundle_path(d), &meta(&m)).await.unwrap();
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
        assert!(!bundle_path("D-9004").exists());
        // Not a repo: no work to carry.
        assert!(pack("D-9005", &root).await.unwrap().is_none());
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
