//! Polling watcher for Wheelhouse's config files and guides/briefs.
//!
//! Polls a fixed set of paths every 500 ms using `(mtime, size)` comparisons
//! (no FSEvents dependency; survives atomic renames). All filesystem I/O runs
//! on a blocking worker under `Core.settings_lock`, never holding the hub's
//! main lock across I/O.
//!
//! Lock order: always acquire `settings_lock` BEFORE `Shared::lock()`, never
//! the reverse.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::hub::Shared;
use crate::settings::{SettingsError, diff_settings_keys, dir, parse_settings_json, path as settings_path};

const POLL_EVERY: Duration = Duration::from_millis(500);
const FLUSH_EVERY: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    mtime: Option<SystemTime>,
    size: u64,
}

fn stamp(p: &Path) -> Option<FileStamp> {
    let m = std::fs::metadata(p).ok()?;
    if !m.is_file() {
        return None;
    }
    Some(FileStamp { mtime: m.modified().ok(), size: m.len() })
}

fn dir_stamps(root: &Path) -> BTreeMap<String, FileStamp> {
    let mut out = BTreeMap::new();
    if root.is_dir() {
        walk_dir(root, root, &mut out);
    }
    out
}

fn walk_dir(root: &Path, cur: &Path, out: &mut BTreeMap<String, FileStamp>) {
    let Ok(rd) = std::fs::read_dir(cur) else { return };
    for entry in rd.flatten() {
        let p = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        // Skip Wheelhouse's own atomic-write temp files and hidden metadata.
        if name_str.ends_with(".wh-tmp") || name_str.starts_with('.') {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&p) else { continue };
        if meta.is_dir() {
            walk_dir(root, &p, out);
        } else if meta.is_file()
            && let Ok(rel) = p.strip_prefix(root)
        {
            let key = rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
            out.insert(key, FileStamp { mtime: meta.modified().ok(), size: meta.len() });
        }
    }
}

/// Snapshot of the watched files, kept inside `Core.settings_lock` so API
/// writes update the watcher's known stamps before releasing the lock and the
/// next 500 ms poll stays quiet.
#[derive(Debug, Default)]
pub struct State {
    initialized: bool,
    settings_stamp: Option<FileStamp>,
    settings_parsed: Value,
    /// First poll that saw unparseable `settings.json`: wait one more poll
    /// before reporting `broken` so a mid-write file doesn't false-alarm.
    pending_broken: Option<Option<FileStamp>>,
    /// Stamp for which a `broken` event was already emitted (prevents spam).
    reported_broken: Option<Option<FileStamp>>,
    review_lua: Option<FileStamp>,
    build_lua: Option<FileStamp>,
    guides: BTreeMap<String, FileStamp>,
    briefs_build: BTreeMap<String, FileStamp>,
    briefs_review: BTreeMap<String, FileStamp>,
}

impl State {
    fn snapshot_all(&mut self) {
        let sp = settings_path();
        self.settings_stamp = stamp(&sp);
        self.settings_parsed = match std::fs::read_to_string(&sp) {
            Ok(text) => parse_settings_json(&text).unwrap_or_else(|_| json!({})),
            Err(_) => json!({}),
        };
        self.pending_broken = None;
        self.reported_broken = None;
        self.review_lua = stamp(&crate::review::config::path());
        self.build_lua = stamp(&crate::build::config::path());
        let d = dir();
        self.guides = dir_stamps(&d.join("guides"));
        self.briefs_build = dir_stamps(&d.join("briefs/build"));
        self.briefs_review = dir_stamps(&d.join("briefs/review"));
        self.initialized = true;
    }

    /// Record a `settings.json` write made through the API so the next poll
    /// sees the known stamp and stays quiet.
    pub fn note_settings_written(&mut self, parsed: Value) {
        if !self.initialized {
            self.snapshot_all();
        }
        self.settings_stamp = stamp(&settings_path());
        self.settings_parsed = parsed;
        self.pending_broken = None;
        self.reported_broken = None;
    }

    /// Record a guide or brief write/reset made through the API so the next
    /// poll sees the known stamp and stays quiet.
    pub fn note_docs_written(&mut self) {
        if !self.initialized {
            self.snapshot_all();
            return;
        }
        let d = dir();
        self.guides = dir_stamps(&d.join("guides"));
        self.briefs_build = dir_stamps(&d.join("briefs/build"));
        self.briefs_review = dir_stamps(&d.join("briefs/review"));
    }
}

/// Initialize the watcher's baseline snapshot without emitting an event.
pub fn init(shared: &Shared) {
    let lock = shared.lock().settings_lock.clone();
    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
    if !st.initialized {
        st.snapshot_all();
    }
}

/// Run one poll pass. Reads files under `settings_lock` off the hub lock, then
/// takes the hub lock briefly only when something changed.
pub fn poll_once(shared: &Shared) -> Vec<String> {
    let lock = shared.lock().settings_lock.clone();
    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
    if !st.initialized {
        st.snapshot_all();
        return Vec::new();
    }

    let mut changed: Vec<String> = Vec::new();
    let mut clear_caches = false;
    let mut broken_event: Option<Value> = None;

    // 1. settings.json (uses parse guard; retries once on broken JSON)
    let sp = settings_path();
    let cur_stamp = stamp(&sp);
    if cur_stamp != st.settings_stamp || st.pending_broken.is_some() {
        match std::fs::read_to_string(&sp) {
            Ok(text) => match parse_settings_json(&text) {
                Ok(parsed) => {
                    let was_broken = st.reported_broken.is_some();
                    let diff = diff_settings_keys(&st.settings_parsed, &parsed);
                    if !diff.is_empty() || was_broken {
                        if diff.is_empty() {
                            changed.push("file:settings.json".into());
                        } else {
                            changed.extend(diff);
                        }
                        clear_caches = true;
                    }
                    st.settings_parsed = parsed;
                    st.settings_stamp = cur_stamp;
                    st.pending_broken = None;
                    st.reported_broken = None;
                }
                Err(SettingsError::Broken { error, line, column }) => {
                    if st.pending_broken.is_none() && st.reported_broken != Some(cur_stamp) {
                        // Mid-write guard: wait one more poll before emitting broken or touching caches.
                        st.pending_broken = Some(cur_stamp);
                    } else {
                        st.pending_broken = None;
                        if st.reported_broken != Some(cur_stamp) {
                            st.reported_broken = Some(cur_stamp);
                            st.settings_stamp = cur_stamp;
                            broken_event = Some(json!({ "error": error, "line": line, "column": column }));
                            changed.push("file:settings.json".into());
                        }
                    }
                }
                Err(_) => {}
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let empty = json!({});
                let diff = diff_settings_keys(&st.settings_parsed, &empty);
                let was_broken = st.reported_broken.is_some();
                if !diff.is_empty() || was_broken {
                    if diff.is_empty() {
                        changed.push("file:settings.json".into());
                    } else {
                        changed.extend(diff);
                    }
                    clear_caches = true;
                }
                st.settings_parsed = empty;
                st.settings_stamp = None;
                st.pending_broken = None;
                st.reported_broken = None;
            }
            Err(_) => {}
        }
    }

    // 2. review.lua and build.lua
    let rl = stamp(&crate::review::config::path());
    if rl != st.review_lua {
        st.review_lua = rl;
        changed.push("file:review.lua".into());
        clear_caches = true;
    }
    let bl = stamp(&crate::build::config::path());
    if bl != st.build_lua {
        st.build_lua = bl;
        changed.push("file:build.lua".into());
        clear_caches = true;
    }

    // 3. guides/ and briefs/{build,review}/
    let d: PathBuf = dir();
    diff_dir(&d.join("guides"), "doc:guide/", &mut st.guides, &mut changed);
    diff_dir(&d.join("briefs/build"), "doc:build/brief/", &mut st.briefs_build, &mut changed);
    diff_dir(&d.join("briefs/review"), "doc:review/brief/", &mut st.briefs_review, &mut changed);

    if !changed.is_empty() {
        // Lock order: `settings_lock` is already held; take `Core` briefly (< 1 ms).
        let mut core = shared.lock();
        if clear_caches {
            core.build.config = None;
            core.review.config = None;
            core.build.check_now.notify_one();
            core.review.check_now.notify_one();
        }
        core.settings_changed_with_broken(&changed, broken_event);
    }

    changed
}

fn diff_dir(path: &Path, prefix: &str, prev: &mut BTreeMap<String, FileStamp>, changed: &mut Vec<String>) {
    let now = dir_stamps(path);
    if now == *prev {
        return;
    }
    for (k, v) in &now {
        if prev.get(k) != Some(v) {
            changed.push(format!("{prefix}{k}"));
        }
    }
    for k in prev.keys() {
        if !now.contains_key(k) {
            changed.push(format!("{prefix}{k}"));
        }
    }
    *prev = now;
}

/// Background task spawned by `wh serve`: polls config files every 500 ms and
/// flushes debounced `settings` events every 100 ms (at most one event per 200 ms).
pub async fn run(shared: Shared) {
    let init_shared = shared.clone();
    let _ = tokio::task::spawn_blocking(move || init(&init_shared)).await;

    let mut poll_tick = tokio::time::interval(POLL_EVERY);
    poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    poll_tick.tick().await; // consume immediate first tick

    let mut flush_tick = tokio::time::interval(FLUSH_EVERY);
    flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = poll_tick.tick() => {
                let s = shared.clone();
                let _ = tokio::task::spawn_blocking(move || poll_once(&s)).await;
            }
            _ = flush_tick.tick() => {
                shared.lock().flush_settings_event();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in self.0.drain(..).rev() {
                unsafe {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
    }

    fn setup(name: &str) -> (crate::hub::TestDir, Shared, EnvGuard) {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-watch-{name}-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let cfg = dir.0.join("cfg");
        let repo = dir.0.join("repo");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let review_lua = cfg.join("review.lua");
        let build_lua = cfg.join("build.lua");
        let settings_file = cfg.join("settings.json");
        std::fs::write(&review_lua, format!("return {{ repos = {{ [\"acme/api\"] = {{ checkout = {:?} }} }}, max_rounds = 3 }}\n", repo.display().to_string())).unwrap();
        let vars: [(&'static str, &Path); 4] = [("WH_CONFIG", &cfg), ("WH_SETTINGS", &settings_file), ("WH_REVIEW_CONFIG", &review_lua), ("WH_BUILD_CONFIG", &build_lua)];
        let mut prev = Vec::new();
        for (k, p) in vars {
            prev.push((k, std::env::var_os(k)));
            unsafe { std::env::set_var(k, p) };
        }
        let shared = Shared::new(crate::hub::test_core());
        (dir, shared, EnvGuard(prev))
    }

    #[test]
    fn watcher_detects_hand_edits_docs_lua_and_stays_quiet_after_api_save() {
        let _lock = crate::settings::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (_dir, shared, _env) = setup("basic");
        init(&shared);
        let mut rx = shared.lock().events.subscribe();

        // API save sends an event immediately; next poll stays quiet.
        crate::settings::apply_change(&shared, &json!({ "review": { "max_rounds": 4 } })).unwrap();
        let ev = rx.try_recv().expect("API save must send settings event immediately");
        assert_eq!(ev["type"], json!("settings"));
        assert_eq!(ev["version"], json!(2));
        assert_eq!(ev["changed"], json!(["review.max_rounds"]));
        assert!(poll_once(&shared).is_empty(), "poll after API save must stay quiet");
        assert!(rx.try_recv().is_err());

        // Wait past debounce window, then hand-edit settings.json via atomic rename.
        std::thread::sleep(Duration::from_millis(220));
        let tmp = settings_path().with_extension("tmp");
        std::fs::write(&tmp, "{\n  \"review\": { \"max_rounds\": 7 }\n}\n").unwrap();
        std::fs::rename(&tmp, settings_path()).unwrap();
        let changed = poll_once(&shared);
        assert_eq!(changed, vec!["review.max_rounds"]);
        let ev = rx.try_recv().expect("hand-edit must emit settings event");
        assert_eq!(ev["type"], json!("settings"));
        assert_eq!(ev["version"], json!(3));
        assert_eq!(ev["changed"], json!(["review.max_rounds"]));

        // Hand-edit a guide doc.
        std::thread::sleep(Duration::from_millis(220));
        let guides = dir().join("guides");
        std::fs::create_dir_all(&guides).unwrap();
        std::fs::write(guides.join("custom.md"), "# Custom\n").unwrap();
        let changed = poll_once(&shared);
        assert_eq!(changed, vec!["doc:guide/custom.md"]);
        let ev = rx.try_recv().expect("guide edit must emit settings event");
        assert_eq!(ev["changed"], json!(["doc:guide/custom.md"]));

        // Hand-edit review.lua.
        std::thread::sleep(Duration::from_millis(220));
        let mut lua = std::fs::read_to_string(crate::review::config::path()).unwrap();
        lua.push_str("-- touch\n");
        std::fs::write(crate::review::config::path(), lua).unwrap();
        let changed = poll_once(&shared);
        assert_eq!(changed, vec!["file:review.lua"]);
        let ev = rx.try_recv().expect("review.lua edit must emit settings event");
        assert_eq!(ev["changed"], json!(["file:review.lua"]));
    }

    #[test]
    fn watcher_waits_one_poll_on_broken_json_then_emits_once_and_recovers() {
        let _lock = crate::settings::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (_dir, shared, _env) = setup("broken");
        crate::settings::apply_change(&shared, &json!({ "review": { "max_rounds": 4 } })).unwrap();
        init(&shared);
        // Load config cache so we can prove a mid-write broken file does NOT clear it.
        let _ = crate::review::config(&shared).unwrap();
        assert!(shared.lock().review.config.is_some());

        std::thread::sleep(Duration::from_millis(220));
        let mut rx = shared.lock().events.subscribe();

        // Write broken JSON: first poll must stay quiet and keep cached config.
        std::fs::write(settings_path(), "{\n  \"review\": { \"max_rounds\": 4\n").unwrap();
        assert!(poll_once(&shared).is_empty(), "first broken poll must wait one poll");
        assert!(rx.try_recv().is_err(), "no event on first broken poll");
        assert!(shared.lock().review.config.is_some(), "cached config must stay on first broken poll");

        // Second poll still broken: emits ONE broken event (and keeps cached config).
        let changed = poll_once(&shared);
        assert_eq!(changed, vec!["file:settings.json"]);
        let ev = rx.try_recv().expect("second broken poll must emit broken settings event");
        assert_eq!(ev["type"], json!("settings"));
        assert_eq!(ev["changed"], json!(["file:settings.json"]));
        assert!(ev["broken"]["error"].as_str().unwrap().contains("settings.json doesn't parse"));
        assert!(ev["broken"]["line"].as_u64().unwrap() >= 1);
        assert!(shared.lock().review.config.is_some(), "cached config stays while broken");

        // Third poll with same broken file: stays quiet (no spam).
        std::thread::sleep(Duration::from_millis(220));
        assert!(poll_once(&shared).is_empty(), "repeated poll of same broken file must stay quiet");
        assert!(rx.try_recv().is_err());

        // Fix the file: emits recovery event without `broken`, and clears config caches.
        std::fs::write(settings_path(), "{\n  \"review\": { \"max_rounds\": 6 }\n}\n").unwrap();
        let changed = poll_once(&shared);
        assert_eq!(changed, vec!["review.max_rounds"]);
        let ev = rx.try_recv().expect("fixing file must emit settings event");
        assert_eq!(ev["changed"], json!(["review.max_rounds"]));
        assert!(ev.get("broken").is_none());
        assert!(shared.lock().review.config.is_none(), "recovery must invalidate config cache");
    }
}
