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
    mode: u32,
}

fn file_mode(m: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        m.mode()
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        0
    }
}

fn stamp(p: &Path) -> Option<FileStamp> {
    let m = std::fs::metadata(p).ok()?;
    if !m.is_file() {
        return None;
    }
    Some(FileStamp { mtime: m.modified().ok(), size: m.len(), mode: file_mode(&m) })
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
            out.insert(key, FileStamp { mtime: meta.modified().ok(), size: meta.len(), mode: file_mode(&meta) });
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
    /// Last non-NotFound read error on `settings.json` (logged/sent once per transition).
    reported_read_err: Option<String>,
    worker_json: Option<FileStamp>,
    review_lua: Option<FileStamp>,
    build_lua: Option<FileStamp>,
    broken_review_lua: Option<String>,
    broken_build_lua: Option<String>,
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
        self.reported_read_err = None;
        self.worker_json = stamp(&crate::worker::config::worker_config_path());
        self.review_lua = stamp(&crate::review::config::path());
        self.build_lua = stamp(&crate::build::config::path());
        self.broken_review_lua = None;
        self.broken_build_lua = None;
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
        self.reported_read_err = None;
    }

    /// Record a single guide or brief write/reset made through the API so the
    /// next poll stays quiet for that file without hiding hand edits to others.
    pub fn note_doc_written(&mut self, p: &Path) {
        if !self.initialized {
            self.snapshot_all();
            return;
        }
        let d = dir();
        let update_in = |root: PathBuf, map: &mut BTreeMap<String, FileStamp>| {
            if let Ok(rel) = p.strip_prefix(&root) {
                let key = rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
                match stamp(p) {
                    Some(st) => {
                        map.insert(key, st);
                    }
                    None => {
                        map.remove(&key);
                    }
                }
                return true;
            }
            false
        };
        if !update_in(d.join("guides"), &mut self.guides) && !update_in(d.join("briefs/build"), &mut self.briefs_build) {
            let _ = update_in(d.join("briefs/review"), &mut self.briefs_review);
        }
    }

    /// Record a `review.lua` or `build.lua` write made through the API so the
    /// next poll sees the known stamp and stays quiet.
    pub fn note_lua_written(&mut self) {
        if !self.initialized {
            self.snapshot_all();
            return;
        }
        self.review_lua = stamp(&crate::review::config::path());
        self.build_lua = stamp(&crate::build::config::path());
        self.broken_review_lua = None;
        self.broken_build_lua = None;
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
    let mut clear_review_cache = false;
    let mut clear_build_cache = false;
    let mut broken_event: Option<Value> = None;
    let mut control_transition: Option<(Value, Value)> = None;

    // 1. settings.json (uses parse guard; retries once on broken JSON; reports read errors)
    let sp = settings_path();
    let cur_stamp = stamp(&sp);
    if cur_stamp != st.settings_stamp || st.pending_broken.is_some() || st.reported_read_err.is_some() {
        match std::fs::read_to_string(&sp) {
            Ok(text) => match parse_settings_json(&text) {
                Ok(parsed) => {
                    let was_broken = st.reported_broken.is_some() || st.reported_read_err.is_some();
                    let diff = diff_settings_keys(&st.settings_parsed, &parsed);
                    if crate::settings::registry::control_from(&st.settings_parsed) != crate::settings::registry::control_from(&parsed) {
                        control_transition = Some((st.settings_parsed.clone(), parsed.clone()));
                    }
                    if !diff.is_empty() || was_broken {
                        if diff.is_empty() {
                            changed.push("file:settings.json".into());
                        } else {
                            changed.extend(diff);
                        }
                        clear_review_cache = true;
                        clear_build_cache = true;
                    }
                    st.settings_parsed = parsed;
                    st.settings_stamp = cur_stamp;
                    st.pending_broken = None;
                    st.reported_broken = None;
                    st.reported_read_err = None;
                }
                Err(SettingsError::Broken { error, line, column }) => {
                    st.reported_read_err = None;
                    if st.pending_broken.is_none() && st.reported_broken != Some(cur_stamp) {
                        // Mid-write guard: wait one more poll before emitting broken or touching caches.
                        st.pending_broken = Some(cur_stamp);
                    } else {
                        st.pending_broken = None;
                        if st.reported_broken != Some(cur_stamp) {
                            st.reported_broken = Some(cur_stamp);
                            st.settings_stamp = cur_stamp;
                            broken_event = Some(json!({ "file": "settings.json", "error": error, "line": line, "column": column }));
                            changed.push("file:settings.json".into());
                        }
                    }
                }
                Err(_) => {}
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let empty = json!({});
                let diff = diff_settings_keys(&st.settings_parsed, &empty);
                let was_broken = st.reported_broken.is_some() || st.reported_read_err.is_some();
                if crate::settings::registry::control_from(&st.settings_parsed) != crate::settings::registry::control_from(&empty) {
                    control_transition = Some((st.settings_parsed.clone(), empty.clone()));
                }
                if !diff.is_empty() || was_broken {
                    if diff.is_empty() {
                        changed.push("file:settings.json".into());
                    } else {
                        changed.extend(diff);
                    }
                    clear_review_cache = true;
                    clear_build_cache = true;
                }
                st.settings_parsed = empty;
                st.settings_stamp = None;
                st.pending_broken = None;
                st.reported_broken = None;
                st.reported_read_err = None;
            }
            Err(e) => {
                let msg = format!("can't read settings.json: {e}");
                if st.reported_read_err.as_deref() != Some(msg.as_str()) {
                    say!("{msg}");
                    st.reported_read_err = Some(msg.clone());
                    st.pending_broken = None;
                    st.reported_broken = None;
                    st.settings_stamp = cur_stamp;
                    broken_event = Some(json!({ "file": "settings.json", "error": msg, "line": 0, "column": 0 }));
                    changed.push("file:settings.json".into());
                }
            }
        }
    }

    // 2. review.lua and build.lua (test-load off the hub lock; keep cached config when broken)
    let rl = stamp(&crate::review::config::path());
    if rl != st.review_lua {
        st.review_lua = rl;
        if rl.is_some() {
            match crate::review::config::load() {
                Ok(_) => {
                    st.broken_review_lua = None;
                    changed.push("file:review.lua".into());
                    clear_review_cache = true;
                    clear_build_cache = true;
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    st.broken_review_lua = Some(msg.clone());
                    changed.push("file:review.lua".into());
                    if broken_event.is_none() {
                        broken_event = Some(json!({ "file": "review.lua", "error": msg }));
                    }
                }
            }
        } else {
            st.broken_review_lua = None;
            changed.push("file:review.lua".into());
            clear_review_cache = true;
            clear_build_cache = true;
        }
    }
    let bl = stamp(&crate::build::config::path());
    if bl != st.build_lua {
        st.build_lua = bl;
        if bl.is_some() {
            match crate::build::config::load() {
                Ok(_) => {
                    st.broken_build_lua = None;
                    changed.push("file:build.lua".into());
                    clear_build_cache = true;
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    st.broken_build_lua = Some(msg.clone());
                    changed.push("file:build.lua".into());
                    if broken_event.is_none() {
                        broken_event = Some(json!({ "file": "build.lua", "error": msg }));
                    }
                }
            }
        } else {
            st.broken_build_lua = None;
            changed.push("file:build.lua".into());
            clear_build_cache = true;
        }
    }

    // 2b. worker.json (hot-reloads local worker config without restart)
    let mut worker_config_changed = changed.iter().any(|k| k == "file:settings.json" || k.starts_with("execution.") || k.starts_with("power."));
    let wp = crate::worker::config::worker_config_path();
    let cur_worker = stamp(&wp);
    if cur_worker != st.worker_json {
        st.worker_json = cur_worker;
        worker_config_changed = true;
    }

    // 3. guides/ and briefs/{build,review}/
    let d: PathBuf = dir();
    diff_dir(&d.join("guides"), "doc:guide/", &mut st.guides, &mut changed);
    diff_dir(&d.join("briefs/build"), "doc:build/brief/", &mut st.briefs_build, &mut changed);
    diff_dir(&d.join("briefs/review"), "doc:review/brief/", &mut st.briefs_review, &mut changed);

    if worker_config_changed && let Some(w) = crate::worker::installed() {
        w.reload_local_config();
    }
    if changed.iter().any(|k| k == "file:settings.json" || k.starts_with("hub.")) {
        shared.reload_auth_cfg(&st.settings_parsed);
    }

    if !changed.is_empty() {
        // Lock order: `settings_lock` is already held; take `Core` briefly (< 1 ms).
        let hand_edit_warn = {
            let mut core = shared.lock();
            let warn = control_transition.as_ref().and_then(|(before, after)| crate::control::role::control_change_hand_edit_warning(&core, before, after));
            if clear_review_cache {
                core.review.config = None;
                core.review.check_now.notify_one();
            }
            if clear_build_cache {
                core.build.config = None;
                core.build.check_now.notify_one();
            }
            core.settings_changed_with_broken(&changed, broken_event);
            warn
        };
        if let Some(warn) = hand_edit_warn {
            say!("{warn}");
        }
        if control_transition.is_some() {
            crate::control::effects::wake_publisher();
        }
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
        let _lock = crate::settings::ENV_LOCK.blocking_lock();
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
        let _lock = crate::settings::ENV_LOCK.blocking_lock();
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

    #[cfg(unix)]
    #[test]
    fn watcher_reports_unreadable_settings_json_once_and_recovers() {
        use std::os::unix::fs::PermissionsExt;
        let _lock = crate::settings::ENV_LOCK.blocking_lock();
        let (_dir, shared, _env) = setup("unreadable");
        crate::settings::apply_change(&shared, &json!({ "review": { "max_rounds": 4 } })).unwrap();
        init(&shared);
        let sp = settings_path();

        struct RestorePerm(PathBuf);
        impl Drop for RestorePerm {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o644));
            }
        }
        let _perm = RestorePerm(sp.clone());

        std::thread::sleep(Duration::from_millis(220));
        let mut rx = shared.lock().events.subscribe();

        std::fs::set_permissions(&sp, std::fs::Permissions::from_mode(0o000)).unwrap();
        let changed = poll_once(&shared);
        assert_eq!(changed, vec!["file:settings.json"]);
        let ev = rx.try_recv().expect("permission denied must emit broken settings event");
        assert_eq!(ev["broken"]["line"], json!(0));
        assert_eq!(ev["broken"]["column"], json!(0));
        assert!(ev["broken"]["error"].as_str().unwrap().starts_with("can't read settings.json:"));

        // Schema also shows broken with line 0, column 0.
        let sch = crate::settings::schema(&shared);
        assert_eq!(sch["broken"][0]["line"], json!(0));
        assert_eq!(sch["broken"][0]["column"], json!(0));
        assert!(sch["broken"][0]["error"].as_str().unwrap().starts_with("can't read settings.json:"));

        // Second poll stays quiet while still unreadable.
        std::thread::sleep(Duration::from_millis(220));
        assert!(poll_once(&shared).is_empty());
        assert!(rx.try_recv().is_err());

        // Restore readability -> emits recovery event and clears schema.broken.
        std::fs::set_permissions(&sp, std::fs::Permissions::from_mode(0o644)).unwrap();
        let changed = poll_once(&shared);
        assert_eq!(changed, vec!["file:settings.json"]);
        let ev = rx.try_recv().expect("recovery must emit settings event");
        assert!(ev.get("broken").is_none());
        let sch = crate::settings::schema(&shared);
        assert!(sch.get("broken").is_none(), "schema must clear broken on recovery: {sch}");
    }

    #[test]
    fn watcher_reports_broken_review_lua_keeps_cache_and_recovers() {
        let _lock = crate::settings::ENV_LOCK.blocking_lock();
        let (_dir, shared, _env) = setup("broken-lua");
        init(&shared);
        // Prime cached Review config.
        let _ = crate::review::config(&shared).unwrap();
        assert!(shared.lock().review.config.is_some());

        std::thread::sleep(Duration::from_millis(220));
        let mut rx = shared.lock().events.subscribe();
        let rl_path = crate::review::config::path();
        let good_lua = std::fs::read_to_string(&rl_path).unwrap();

        // Break review.lua -> emits broken event, keeps cached config, schema shows broken.
        std::fs::write(&rl_path, "return { broken = [[\n").unwrap();
        let changed = poll_once(&shared);
        assert_eq!(changed, vec!["file:review.lua"]);
        let ev = rx.try_recv().expect("broken review.lua must emit settings event");
        assert_eq!(ev["changed"], json!(["file:review.lua"]));
        assert_eq!(ev["broken"]["file"], json!("review.lua"));
        assert!(!ev["broken"]["error"].as_str().unwrap_or("").is_empty());
        assert!(shared.lock().review.config.is_some(), "cached review config must stay when review.lua fails to load");

        let sch = crate::settings::schema(&shared);
        assert_eq!(sch["broken"][0]["file"], json!("review.lua"));

        // Fix review.lua -> emits recovery event without broken, clears cache, clears schema.broken.
        std::thread::sleep(Duration::from_millis(220));
        std::fs::write(&rl_path, format!("{good_lua}\n-- fixed\n")).unwrap();
        let changed = poll_once(&shared);
        assert_eq!(changed, vec!["file:review.lua"]);
        let ev = rx.try_recv().expect("fixed review.lua must emit recovery event");
        assert!(ev.get("broken").is_none(), "recovery event must not carry broken: {ev}");
        assert!(shared.lock().review.config.is_none(), "fixed review.lua must clear cache");
        let sch = crate::settings::schema(&shared);
        assert!(sch.get("broken").is_none(), "schema must clear broken when review.lua is fixed: {sch}");
    }

    #[test]
    fn saving_one_doc_does_not_hide_another_docs_hand_edit() {
        let _lock = crate::settings::ENV_LOCK.blocking_lock();
        let (_dir, shared, _env) = setup("doc-stamp");
        init(&shared);

        let guides = crate::settings::dir().join("guides");
        std::fs::create_dir_all(&guides).unwrap();

        // Hand-edit doc B on disk, then save doc A via the hub API before the next poll.
        std::fs::write(guides.join("doc-b.md"), "# Doc B hand edit\n").unwrap();
        crate::settings::save_doc_with_hub(&shared, "guide/doc-a.md", "# Doc A api save\n", None).unwrap();

        let changed = poll_once(&shared);
        assert!(changed.contains(&"doc:guide/doc-b.md".to_string()), "doc B hand edit must still be reported: {changed:?}");
        assert!(!changed.contains(&"doc:guide/doc-a.md".to_string()), "doc A api save must stay quiet: {changed:?}");
    }

    #[test]
    fn r3_3_watcher_warns_when_hand_edit_changes_execution_control_with_live_v2_rounds() {
        let _lock = crate::settings::ENV_LOCK.blocking_lock();
        let (_dir, shared, _env) = setup("v22-hand-edit");
        init(&shared);

        // Seed a live v2 Review round.
        shared
            .lock()
            .store
            .conn()
            .execute(
                "INSERT INTO review_prs (key, repo, pr, docket, body, updated_at) VALUES ('acme/api#91', 'acme/api', 91, 'D-91', ?1, '2026-12-16T12:00:00Z')",
                [json!({ "engine": "v2", "state": "reviewing" }).to_string()],
            )
            .unwrap();

        let before = json!({});
        let after = json!({ "execution": { "control": "https://studio.ts.net" } });
        let warn = crate::control::role::control_change_hand_edit_warning(&shared.lock(), &before, &after).expect("hand edit with live v2 rounds must warn");
        assert!(warn.contains("acme/api#91") && warn.contains("execution.control"), "{warn}");
        assert!(crate::control::role::control_change_hand_edit_warning(&shared.lock(), &after, &after).is_none());

        // Hand-edit settings.json on disk and run poll_once: watcher detects execution.control.
        std::thread::sleep(Duration::from_millis(220));
        std::fs::write(settings_path(), serde_json::to_string_pretty(&after).unwrap()).unwrap();
        let changed = poll_once(&shared);
        assert!(changed.contains(&"execution.control".to_string()), "watcher must detect hand-edited execution.control: {changed:?}");
    }
}
