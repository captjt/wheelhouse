//! One-time migration of data from `review.lua` into `settings.json`
//! (decision 1).
//!
//! Pure data moves into `settings.json` (without clobbering values already set
//! there). Lua functions (`{"$fn": …}`) stay in `review.lua`. Values in
//! `review.lua` stay in place behind a `-- moved to settings.json on <date>`
//! header comment so rollback to an older hub still works. Before writing,
//! Review is paused, both files are backed up to `.history/`, `base` hashes
//! are checked for both files, and the merged config is validated through the
//! real loaders.

use serde_json::{Map, Value, json};

use crate::hub::Shared;

use super::{Conflict, SettingsError, check, check_checkouts, keep, load_checked, merge, path as settings_path, prune, sha256_bytes, whole, write};

const MOVED_HEADER_PREFIX: &str = "-- moved to settings.json on ";

#[derive(Debug)]
struct Plan {
    keys: Vec<String>,
    functions: Vec<String>,
    kept_in_lua: Vec<String>,
    review_patch: Map<String, Value>,
    cur_settings: Value,
    settings_base: String,
    lua_base: String,
    lua_text: Option<String>,
    lua_exists: bool,
    lua_annotated: bool,
}

fn raw_hash_and_text(path: &std::path::Path) -> Result<(String, Option<String>), SettingsError> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let h = sha256_bytes(&bytes);
            let t = String::from_utf8(bytes).map_err(|e| SettingsError::Internal(e.into()))?;
            Ok((h, Some(t)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((String::new(), None)),
        Err(e) => Err(SettingsError::Internal(e.into())),
    }
}

fn contains_fn(v: &Value) -> bool {
    match v {
        Value::Object(o) => o.contains_key("$fn") || o.values().any(contains_fn),
        Value::Array(a) => a.iter().any(contains_fn),
        _ => false,
    }
}

fn collect_data(
    lua_val: &Value,
    set_val: Option<&Value>,
    path: &mut Vec<String>,
    out: &mut Map<String, Value>,
    keys: &mut Vec<String>,
    functions: &mut Vec<String>,
    kept_in_lua: &mut Vec<String>,
) {
    let Some(obj) = lua_val.as_object() else { return };
    for (k, v) in obj {
        if v.is_null() {
            continue;
        }
        // Normalize legacy `reviewer = "claude"` -> `reviewers = ["claude"]` (global or per-repo).
        let is_repo_level = path.len() == 2 && path[0] == "repos";
        if (path.is_empty() || is_repo_level) && k == "reviewer" {
            if obj.contains_key("reviewers") {
                continue;
            }
            if let Some(s) = v.as_str() {
                let already = set_val.and_then(|sv| sv.get("reviewers")).is_some_and(|x| !x.is_null());
                if !already {
                    out.insert("reviewers".into(), json!([s]));
                    let target = if is_repo_level { format!("review.repos.{}.reviewers", path[1]) } else { "review.reviewers".into() };
                    keys.push(target);
                }
            }
            continue;
        }

        path.push(k.clone());
        let dotted = format!("review.{}", path.join("."));
        let cur_set = set_val.and_then(|sv| sv.get(k)).filter(|x| !x.is_null());

        if v.as_object().is_some_and(|o| o.contains_key("$fn")) {
            functions.push(dotted);
            path.pop();
            continue;
        }

        // Leaf registry settings (including structured objects like post rules,
        // effort rules, and reviewers list). Outward settings (agents.*, path,
        // caches, extra_caches) are read-only over the API and stay in review.lua.
        let full_segs: Vec<String> = std::iter::once("review".to_string()).chain(path.iter().cloned()).collect();
        if let Some((setting, _)) = super::registry::find_path(&full_segs) {
            if setting.access != super::registry::Access::Edit {
                kept_in_lua.push(dotted);
            } else if contains_fn(v) {
                functions.push(dotted);
            } else if cur_set.is_none() {
                out.insert(k.clone(), v.clone());
                keys.push(dotted);
            }
            path.pop();
            continue;
        }

        // Container node (`repos`, `repos.<slug>`, `effort`, `guides`, `agents`,
        // `repos.<slug>.effort`, `repos.<slug>.guides`).
        if v.is_object() {
            // Skip any container whose settings.json entry is present but not an
            // object (e.g. `review.repos["o/a"]: false` hiding a Lua repo).
            if cur_set.is_some_and(|sv| !sv.is_object()) {
                path.pop();
                continue;
            }
            let mut child_out = Map::new();
            collect_data(v, cur_set, path, &mut child_out, keys, functions, kept_in_lua);
            if !child_out.is_empty() {
                out.insert(k.clone(), Value::Object(child_out));
            }
        }
        path.pop();
    }
}

fn build_plan() -> Result<Plan, SettingsError> {
    let sp = settings_path();
    let rp = crate::review::config::path();
    let (settings_base, _) = raw_hash_and_text(&sp)?;
    let (lua_base, lua_text) = raw_hash_and_text(&rp)?;
    let cur_settings = load_checked()?;
    if lua_text.is_none() {
        return Ok(Plan {
            keys: Vec::new(),
            functions: Vec::new(),
            kept_in_lua: Vec::new(),
            review_patch: Map::new(),
            cur_settings,
            settings_base,
            lua_base,
            lua_text,
            lua_exists: false,
            lua_annotated: false,
        });
    }
    let raw = crate::review::lua::dump(&rp).map_err(|e| SettingsError::Broken { error: format!("review.lua won't load: {e:#}"), line: 1, column: 1 })?;
    let mut review_patch = Map::new();
    let mut keys = Vec::new();
    let mut functions = Vec::new();
    let mut kept_in_lua = Vec::new();
    let mut path = Vec::new();
    collect_data(&raw, cur_settings.get("review"), &mut path, &mut review_patch, &mut keys, &mut functions, &mut kept_in_lua);
    let already_annotated = lua_text.as_deref().is_some_and(|t| t.starts_with(MOVED_HEADER_PREFIX));
    let lua_annotated = !keys.is_empty() && !already_annotated;
    Ok(Plan { keys, functions, kept_in_lua, review_patch, cur_settings, settings_base, lua_base, lua_text, lua_exists: true, lua_annotated })
}

/// Dry-run preview of moving `review.lua` data into `settings.json`.
pub fn preview() -> Result<Value, SettingsError> {
    let plan = build_plan()?;
    let has_functions = !plan.functions.is_empty();
    let nothing_to_move = plan.keys.is_empty();
    Ok(json!({
        "lua_exists": plan.lua_exists,
        "settings_base": plan.settings_base,
        "lua_base": plan.lua_base,
        "keys": plan.keys,
        "functions": plan.functions,
        "kept_in_lua": plan.kept_in_lua,
        "has_functions": has_functions,
        "lua_annotated": plan.lua_annotated,
        "nothing_to_move": nothing_to_move,
        "settings_patch": if plan.review_patch.is_empty() { json!({}) } else { json!({ "review": Value::Object(plan.review_patch) }) },
    }))
}

/// RAII guard that pauses Review while migration runs and restores the prior
/// `review.paused` state on every exit path (including `?` errors).
struct PauseGuard<'a> {
    shared: &'a Shared,
    prior: Option<String>,
    active: bool,
}

impl<'a> PauseGuard<'a> {
    fn acquire(shared: &'a Shared) -> Result<Self, SettingsError> {
        let mut core = shared.lock();
        let prior = core.store.meta_get("review.paused").map_err(SettingsError::Internal)?;
        let active = prior.as_deref() != Some("1");
        if active {
            core.store.meta_set("review.paused", "1").map_err(SettingsError::Internal)?;
        }
        Ok(Self { shared, prior, active })
    }

    fn restore_locked(&mut self, core: &mut crate::hub::Core) {
        if self.active {
            let val = self.prior.as_deref().unwrap_or("0");
            let _ = core.store.meta_set("review.paused", val);
            self.active = false;
        }
    }
}

impl Drop for PauseGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut core = self.shared.lock();
            self.restore_locked(&mut core);
        }
    }
}

/// Move data from `review.lua` into `settings.json`, verifying `settings_base`
/// and `lua_base` from the preview, pausing Review during the write, backing
/// up both files to `.history/`, and validating before writing. Moved values
/// stay in `review.lua` behind a header comment so rollback to an older hub
/// still works.
pub fn apply(shared: &Shared, settings_base: Option<&str>, lua_base: Option<&str>) -> Result<Value, SettingsError> {
    apply_with_writer(shared, settings_base, lua_base, write)
}

fn apply_with_writer(
    shared: &Shared,
    settings_base: Option<&str>,
    lua_base: Option<&str>,
    write_fn: impl Fn(&std::path::Path, &str) -> anyhow::Result<()>,
) -> Result<Value, SettingsError> {
    let (Some(want_settings), Some(want_lua)) = (settings_base, lua_base) else {
        return Err(SettingsError::Bad { error: "migration apply requires settings_base and lua_base from preview".into(), key: None });
    };

    let io_lock = shared.lock().settings_lock.clone();
    let mut watch_state = io_lock.lock().unwrap_or_else(|e| e.into_inner());

    let plan = build_plan()?;
    if plan.settings_base != want_settings || plan.lua_base != want_lua {
        let mut conflicts = Vec::new();
        if plan.settings_base != want_settings {
            conflicts.push(Conflict { key: "file:settings.json".into(), now: Value::String(plan.settings_base.clone()) });
        }
        if plan.lua_base != want_lua {
            conflicts.push(Conflict { key: "file:review.lua".into(), now: Value::String(plan.lua_base.clone()) });
        }
        let version = shared.lock().settings_version;
        return Err(SettingsError::Conflict { error: "settings.json or review.lua changed since preview; preview again before applying".into(), conflicts, version });
    }

    let has_functions = !plan.functions.is_empty();
    if plan.keys.is_empty() {
        return Ok(json!({
            "applied": false,
            "nothing_to_move": true,
            "keys": [],
            "functions": plan.functions,
            "kept_in_lua": plan.kept_in_lua,
            "has_functions": has_functions,
            "lua_annotated": false,
            "version": shared.lock().settings_version,
        }));
    }

    // Pause Review while migrating; PauseGuard restores prior state on every exit path.
    let mut pause_guard = PauseGuard::acquire(shared)?;

    let mut next_settings = plan.cur_settings.clone();
    let file_patch = json!({ "review": Value::Object(plan.review_patch.clone()) });
    check_checkouts(&file_patch)?;
    if let (Some(r), Some(over)) = (next_settings.get_mut("review"), file_patch.get("review")) {
        whole(r, over);
    }
    merge(&mut next_settings, &file_patch);
    prune(&mut next_settings);

    // Validate the resulting settings.json before touching any file on disk.
    if let Err(e) = check(&next_settings) {
        return Err(SettingsError::Bad { error: format!("migration check failed: {e:#}"), key: None });
    }
    if !has_functions {
        // Also ensure Review loads cleanly from settings.json alone.
        let rp = crate::review::config::path();
        if let Err(e) = crate::review::config::from_value(rp, next_settings["review"].clone()) {
            return Err(SettingsError::Bad { error: format!("standalone Review check failed: {e:#}"), key: None });
        }
    }

    // Back up both files to `.history/` before writing.
    let sp = settings_path();
    let rp = crate::review::config::path();
    keep(&sp).map_err(SettingsError::Internal)?;
    keep(&rp).map_err(SettingsError::Internal)?;

    let settings_text = serde_json::to_string_pretty(&next_settings).map_err(|e| SettingsError::Internal(e.into()))? + "\n";
    write_fn(&sp, &settings_text).map_err(SettingsError::Internal)?;
    watch_state.note_settings_written(next_settings);

    // Never empty review.lua: keep existing values in place behind a comment so
    // rolling back to an older hub still works. If this write fails after
    // settings.json has already been written, still clear caches and emit the
    // `settings` event for the written keys before returning the error (#18).
    let mut changed = plan.keys.clone();
    if plan.lua_annotated
        && let Some(existing) = plan.lua_text
    {
        let date = crate::time::now();
        let day = date.get(..10).unwrap_or(&date);
        let annotated = format!("{MOVED_HEADER_PREFIX}{day} (kept here so an older hub still works)\n{existing}");
        if let Err(e) = write_fn(&rp, &annotated) {
            let mut core = shared.lock();
            pause_guard.restore_locked(&mut core);
            core.build.config = None;
            core.review.config = None;
            core.build.check_now.notify_one();
            core.review.check_now.notify_one();
            core.settings_changed(&changed);
            core.live_changed();
            return Err(SettingsError::Internal(e));
        }
        watch_state.note_lua_written();
        changed.push("file:review.lua".into());
    }

    let version = {
        let mut core = shared.lock();
        pause_guard.restore_locked(&mut core);
        core.build.config = None;
        core.review.config = None;
        core.build.check_now.notify_one();
        core.review.check_now.notify_one();
        let v = core.settings_changed(&changed);
        core.live_changed();
        v
    };

    Ok(json!({
        "applied": true,
        "nothing_to_move": false,
        "keys": plan.keys,
        "functions": plan.functions,
        "kept_in_lua": plan.kept_in_lua,
        "has_functions": has_functions,
        "lua_annotated": plan.lua_annotated,
        "version": version,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::ENV_LOCK;
    use std::path::Path;

    struct EnvGuard {
        prev: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvGuard {
        fn set(vars: &[(&'static str, Option<&Path>)]) -> Self {
            let mut prev = Vec::new();
            for (k, v) in vars {
                prev.push((*k, std::env::var_os(k)));
                unsafe {
                    match v {
                        Some(p) => std::env::set_var(k, p),
                        None => std::env::remove_var(k),
                    }
                }
            }
            EnvGuard { prev }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in self.prev.drain(..).rev() {
                unsafe {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
    }

    #[test]
    fn migration_moves_data_checks_bases_and_keeps_lua_values_behind_comment() {
        let _lock = ENV_LOCK.blocking_lock();
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-migrate-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let cfg = dir.0.join("cfg");
        let repo = dir.0.join("repo");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let sp = cfg.join("settings.json");
        let rp = cfg.join("review.lua");
        let bp = cfg.join("build.lua");
        let _env = EnvGuard::set(&[("WH_CONFIG", Some(&cfg)), ("WH_SETTINGS", Some(&sp)), ("WH_REVIEW_CONFIG", Some(&rp)), ("WH_BUILD_CONFIG", Some(&bp))]);

        std::fs::write(
            &rp,
            format!(
                "return {{\n  repos = {{ [\"acme/api\"] = {{ checkout = {:?}, notes = \"Run cargo test.\" }} }},\n  reviewers = {{ \"claude\", \"codex\" }},\n  max_rounds = 4,\n  poll_seconds = 90,\n  agents = {{ codex = {{ extra_args = {{ \"-m\", \"gpt-5.6\" }} }} }},\n}}\n",
                repo.display().to_string()
            ),
        )
        .unwrap();
        std::fs::write(&sp, "{\n  \"review\": { \"max_rounds\": 2 }\n}\n").unwrap();

        let store = crate::store::Store::open(&dir.0.join("wh.db")).unwrap();
        let keys = crate::record::Keyring::open(&dir.0.join("keys")).unwrap();
        let mut core = crate::hub::Core::new(store, keys, "you").unwrap();
        core.store.meta_set("review.paused", "0").unwrap();
        let shared = Shared::new(core);

        let dry = preview().unwrap();
        assert_eq!(dry["has_functions"], json!(false));
        assert_eq!(dry["lua_annotated"], json!(true));
        let s_base = dry["settings_base"].as_str().unwrap().to_string();
        let l_base = dry["lua_base"].as_str().unwrap().to_string();
        assert!(!s_base.is_empty());
        assert!(!l_base.is_empty());
        // Existing settings.json override `review.max_rounds` must NOT be clobbered.
        assert!(!dry["keys"].as_array().unwrap().iter().any(|k| k == "review.max_rounds"));
        assert!(dry["keys"].as_array().unwrap().iter().any(|k| k == "review.repos.acme/api.checkout"));

        // Missing bases -> 400 Bad.
        assert!(matches!(apply(&shared, None, Some(&l_base)), Err(SettingsError::Bad { .. })));
        assert!(matches!(apply(&shared, Some(&s_base), None), Err(SettingsError::Bad { .. })));

        // Stale base -> 409 Conflict.
        assert!(matches!(apply(&shared, Some("wrong-hash"), Some(&l_base)), Err(SettingsError::Conflict { .. })));
        assert!(matches!(apply(&shared, Some(&s_base), Some("wrong-hash")), Err(SettingsError::Conflict { .. })));

        // Matching bases -> applies, annotates review.lua without emptying it, backs up both.
        let res = apply(&shared, Some(&s_base), Some(&l_base)).unwrap();
        assert_eq!(res["applied"], json!(true));
        assert_eq!(res["lua_annotated"], json!(true));
        assert_eq!(shared.lock().store.meta_get("review.paused").unwrap().as_deref(), Some("0"));

        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&sp).unwrap()).unwrap();
        assert_eq!(saved["review"]["max_rounds"], json!(2), "kept existing override");
        assert_eq!(saved["review"]["poll_seconds"], json!(90));
        // Outward settings (agents.*, path, caches, extra_caches) stay in review.lua.
        assert!(saved["review"]["agents"].is_null(), "outward agents.* must stay in review.lua: {saved}");
        assert!(dry["kept_in_lua"].as_array().unwrap().iter().any(|k| k == "review.agents.codex"));
        assert!(res["kept_in_lua"].as_array().unwrap().iter().any(|k| k == "review.agents.codex"));

        let lua_after = std::fs::read_to_string(&rp).unwrap();
        assert!(lua_after.starts_with(MOVED_HEADER_PREFIX), "expected moved header comment: {lua_after}");
        assert!(lua_after.contains("poll_seconds = 90"), "review.lua values must stay for rollback: {lua_after}");
        assert!(!lua_after.contains("return {}"), "must never empty review.lua");
        assert!(crate::review::config::load().is_ok());

        // Both files were backed up to .history/.
        let hist = crate::settings::history::list(None).unwrap();
        assert!(hist.iter().any(|h| h.file == "settings.json"));
        assert!(hist.iter().any(|h| h.file == "review.lua"));

        // Case 2: review.lua with a Lua function -> keeps function in review.lua, never writes $fn to settings.json.
        std::fs::remove_file(&sp).unwrap();
        std::fs::write(
            &rp,
            format!(
                "local function by_size(pr) return \"high\" end\nreturn {{\n  repos = {{ [\"acme/api\"] = {{ checkout = {:?} }} }},\n  effort = {{ review = by_size }},\n  poll_seconds = 120,\n}}\n",
                repo.display().to_string()
            ),
        )
        .unwrap();
        let dry2 = preview().unwrap();
        let res2 = apply(&shared, dry2["settings_base"].as_str(), dry2["lua_base"].as_str()).unwrap();
        assert_eq!(res2["has_functions"], json!(true));
        assert_eq!(res2["functions"], json!(["review.effort.review"]));
        let saved2: Value = serde_json::from_str(&std::fs::read_to_string(&sp).unwrap()).unwrap();
        assert!(saved2["review"]["effort"].is_null(), "$fn must never be written into settings.json");
        assert!(std::fs::read_to_string(&rp).unwrap().contains("by_size"), "Lua function preserved");
        assert!(crate::review::config::load().is_ok());

        // Writing $fn directly via registry validation is rejected.
        let fn_patch = json!({ "review": { "effort": { "review": { "$fn": "by_size" } } } });
        assert!(crate::settings::registry::validate_patch(fn_patch.as_object().unwrap()).is_err());
    }

    #[test]
    fn failed_writes_restore_pause_and_emit_event_for_written_settings_json() {
        let _lock = ENV_LOCK.blocking_lock();
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-migrate-fail-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let cfg = dir.0.join("cfg");
        let repo = dir.0.join("repo");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let sp = cfg.join("settings.json");
        let rp = cfg.join("review.lua");
        let bp = cfg.join("build.lua");
        let _env = EnvGuard::set(&[("WH_CONFIG", Some(&cfg)), ("WH_SETTINGS", Some(&sp)), ("WH_REVIEW_CONFIG", Some(&rp)), ("WH_BUILD_CONFIG", Some(&bp))]);

        std::fs::write(&rp, format!("return {{\n  repos = {{ [\"acme/api\"] = {{ checkout = {:?} }} }},\n  poll_seconds = 75,\n}}\n", repo.display().to_string())).unwrap();

        let store = crate::store::Store::open(&dir.0.join("wh.db")).unwrap();
        let keys = crate::record::Keyring::open(&dir.0.join("keys")).unwrap();
        let mut core = crate::hub::Core::new(store, keys, "you").unwrap();
        core.store.meta_set("review.paused", "0").unwrap();
        let shared = Shared::new(core);

        // 1. If writing settings.json fails, Review must not remain paused.
        let dry1 = preview().unwrap();
        let err1 = apply_with_writer(&shared, dry1["settings_base"].as_str(), dry1["lua_base"].as_str(), |_, _| anyhow::bail!("disk full")).unwrap_err();
        assert!(matches!(err1, SettingsError::Internal(_)));
        assert_eq!(shared.lock().store.meta_get("review.paused").unwrap().as_deref(), Some("0"), "pause must be restored after settings.json write failure");

        // 2. If settings.json succeeds and review.lua write fails, Review pause
        //    is restored AND a `settings` event is emitted for what was written.
        let mut rx = shared.lock().events.subscribe();
        let ver_before = shared.lock().settings_version;
        let dry2 = preview().unwrap();
        let sp_ref = sp.clone();
        let err2 =
            apply_with_writer(
                &shared,
                dry2["settings_base"].as_str(),
                dry2["lua_base"].as_str(),
                |p, text| {
                    if p == sp_ref { write(p, text) } else { anyhow::bail!("review.lua read-only") }
                },
            )
            .unwrap_err();
        assert!(matches!(err2, SettingsError::Internal(_)));
        assert_eq!(shared.lock().store.meta_get("review.paused").unwrap().as_deref(), Some("0"), "pause must be restored after review.lua write failure");
        assert!(shared.lock().settings_version > ver_before, "settings_version must bump for written settings.json");
        let mut saw_settings_event = false;
        while let Ok(ev) = rx.try_recv() {
            if ev["type"] == "settings" && ev["changed"].as_array().is_some_and(|a| a.iter().any(|k| k == "review.poll_seconds")) {
                saw_settings_event = true;
            }
        }
        assert!(saw_settings_event, "must emit settings event for keys written to settings.json even when review.lua write fails");
    }

    #[test]
    fn migration_skips_repo_hidden_with_false_in_settings_json() {
        let _lock = ENV_LOCK.blocking_lock();
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-migrate-m2-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let cfg = dir.0.join("cfg");
        let repo_hidden = dir.0.join("repo-hidden");
        let repo_kept = dir.0.join("repo-kept");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(repo_hidden.join(".git")).unwrap();
        std::fs::create_dir_all(repo_kept.join(".git")).unwrap();
        let sp = cfg.join("settings.json");
        let rp = cfg.join("review.lua");
        let bp = cfg.join("build.lua");
        let _env = EnvGuard::set(&[("WH_CONFIG", Some(&cfg)), ("WH_SETTINGS", Some(&sp)), ("WH_REVIEW_CONFIG", Some(&rp)), ("WH_BUILD_CONFIG", Some(&bp))]);

        std::fs::write(
            &rp,
            format!(
                "return {{\n  repos = {{\n    [\"o/a\"] = {{ checkout = {:?}, notes = \"hidden repo\" }},\n    [\"o/b\"] = {{ checkout = {:?}, notes = \"active repo\" }},\n  }},\n}}\n",
                repo_hidden.display().to_string(),
                repo_kept.display().to_string(),
            ),
        )
        .unwrap();
        std::fs::write(&sp, "{\n  \"review\": { \"repos\": { \"o/a\": false } }\n}\n").unwrap();

        let store = crate::store::Store::open(&dir.0.join("wh.db")).unwrap();
        let keys = crate::record::Keyring::open(&dir.0.join("keys")).unwrap();
        let core = crate::hub::Core::new(store, keys, "you").unwrap();
        let shared = Shared::new(core);

        let dry = preview().unwrap();
        let dry_keys: Vec<String> = dry["keys"].as_array().unwrap().iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
        assert!(!dry_keys.iter().any(|k| k.starts_with("review.repos.o/a")), "hidden repo o/a must not be migrated: {dry_keys:?}");
        assert!(dry_keys.iter().any(|k| k == "review.repos.o/b.checkout"), "active repo o/b should migrate: {dry_keys:?}");

        let res = apply(&shared, dry["settings_base"].as_str(), dry["lua_base"].as_str()).unwrap();
        assert_eq!(res["applied"], json!(true));
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&sp).unwrap()).unwrap();
        assert_eq!(saved["review"]["repos"]["o/a"], json!(false), "hidden repo o/a must remain false after migration");
        assert_eq!(saved["review"]["repos"]["o/b"]["notes"], json!("active repo"));
    }
}
