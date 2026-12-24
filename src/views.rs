//! Saved views and resolved UI preferences (`GET /api/views`).
//!
//! Preferences live in `settings.json` under `ui.desktop`, `ui.phone`, and
//! `ui.views` (validated through [`crate::settings::registry`]). `GET /api/views`
//! returns the resolved `desktop` and `phone` profiles with defaults applied,
//! plus the five built-in starter views followed by any user-created views.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

use crate::hub::Shared;
use crate::settings::SettingsError;

pub const DENSITIES: &[&str] = &["compact", "default", "comfortable"];
pub const FONT_SIZES: &[&str] = &["small", "default", "large"];
pub const LANDINGS: &[&str] = &["inbox", "active", "reviews", "builds", "agents"];
pub const LIST_LAYOUTS: &[&str] = &["list", "board"];
pub const GROUP_BYS: &[&str] = &["attention", "status", "session", "repo", "none"];
pub const ORDER_BYS: &[&str] = &["updated", "created", "priority", "title"];
pub const ROW_FIELDS: &[&str] = &["id", "status", "session", "agent", "turns", "age", "repo", "path", "note"];
pub const SIDEBAR_VIEWS: &[&str] = &["inbox", "reviews", "builds", "active", "all", "done", "agents", "traffic", "effects", "team", "memory", "recap"];
pub const DOCKET_TABS: &[&str] = &["activity", "intent", "calls", "decisions", "verify", "artifacts"];
pub const PHONE_TABS: &[&str] = &["inbox", "active", "reviews", "builds", "agents", "traffic", "effects", "memory", "recap"];

pub const FILTER_RUNTIMES: &[&str] = &["rex", "herdr"];
pub const FILTER_PROTOCOLS: &[&str] = &["agent", "build", "review", "call", "none"];
pub const FILTER_STATUSES: &[&str] = &["todo", "in_progress", "done", "dropped"];

pub const BUILTIN_VIEW_IDS: &[&str] = &["waiting-on-me", "building", "reviewing", "stalled", "by-repo"];
pub const MAX_CUSTOM_VIEWS: usize = 50;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedViewFilters {
    pub repo: Option<String>,
    pub session: Option<String>,
    #[serde(default)]
    pub worker: Option<String>,
    pub runtime: Option<String>,
    pub protocol: Option<String>,
    pub status: Option<Vec<String>>,
    pub needs_me: bool,
    pub stalled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedView {
    pub id: String,
    pub name: String,
    pub builtin: bool,
    pub filters: SavedViewFilters,
    pub group_by: String,
    pub order_by: String,
    pub layout: String,
}

/// The five built-in starter views from DESIGN.md.
pub fn builtin_views() -> Vec<SavedView> {
    let open = || Some(vec!["todo".to_string(), "in_progress".to_string()]);
    vec![
        SavedView {
            id: "waiting-on-me".into(),
            name: "Waiting on me".into(),
            builtin: true,
            filters: SavedViewFilters { needs_me: true, ..Default::default() },
            group_by: "attention".into(),
            order_by: "updated".into(),
            layout: "list".into(),
        },
        SavedView {
            id: "building".into(),
            name: "Building".into(),
            builtin: true,
            filters: SavedViewFilters { protocol: Some("build".into()), status: open(), ..Default::default() },
            group_by: "status".into(),
            order_by: "updated".into(),
            layout: "list".into(),
        },
        SavedView {
            id: "reviewing".into(),
            name: "Reviewing".into(),
            builtin: true,
            filters: SavedViewFilters { protocol: Some("review".into()), status: open(), ..Default::default() },
            group_by: "attention".into(),
            order_by: "updated".into(),
            layout: "list".into(),
        },
        SavedView {
            id: "stalled".into(),
            name: "Stalled".into(),
            builtin: true,
            filters: SavedViewFilters { stalled: true, status: open(), ..Default::default() },
            group_by: "attention".into(),
            order_by: "updated".into(),
            layout: "list".into(),
        },
        SavedView {
            id: "by-repo".into(),
            name: "By repo".into(),
            builtin: true,
            filters: SavedViewFilters { status: open(), ..Default::default() },
            group_by: "repo".into(),
            order_by: "updated".into(),
            layout: "list".into(),
        },
    ]
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 48 && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn validate_one_saved_view(key: &str, idx: usize, item: &Value, seen: &mut BTreeSet<String>) -> Result<(), SettingsError> {
    let err = |msg: String| SettingsError::Bad { error: msg, key: Some(key.to_string()) };
    let Some(obj) = item.as_object() else {
        return Err(err(format!("{key}[{idx}] must be a saved view object")));
    };
    const VIEW_KEYS: &[&str] = &["id", "name", "builtin", "filters", "group_by", "order_by", "layout"];
    for k in obj.keys() {
        if !VIEW_KEYS.contains(&k.as_str()) {
            return Err(err(format!("{key}[{idx}].{k} isn't a saved view field")));
        }
    }

    let Some(id) = obj.get("id").and_then(Value::as_str) else {
        return Err(err(format!("{key}[{idx}].id must be a string")));
    };
    if !valid_id(id) {
        return Err(err(format!("{key}[{idx}].id must be 1 to 48 lowercase letters, digits, or dashes")));
    }
    if BUILTIN_VIEW_IDS.contains(&id) {
        return Err(err(format!("{key}[{idx}].id {id:?} collides with a built-in view")));
    }
    if !seen.insert(id.to_string()) {
        return Err(err(format!("{key}[{idx}].id {id:?} is duplicated")));
    }

    let Some(name) = obj.get("name").and_then(Value::as_str) else {
        return Err(err(format!("{key}[{idx}].name must be a string")));
    };
    if name.trim().is_empty() || name.chars().count() > 60 || name.contains(['\n', '\r']) {
        return Err(err(format!("{key}[{idx}].name must be a non-empty single line (1 to 60 characters)")));
    }

    if let Some(b) = obj.get("builtin")
        && !b.is_null()
    {
        match b.as_bool() {
            Some(false) => {}
            Some(true) => return Err(err(format!("{key}[{idx}].builtin can't be true for custom views"))),
            None => return Err(err(format!("{key}[{idx}].builtin must be false"))),
        }
    }

    if let Some(filters) = obj.get("filters")
        && !filters.is_null()
    {
        let Some(fobj) = filters.as_object() else {
            return Err(err(format!("{key}[{idx}].filters must be an object")));
        };
        const FILTER_KEYS: &[&str] = &["repo", "session", "worker", "runtime", "protocol", "status", "needs_me", "stalled"];
        for (fk, fv) in fobj {
            if !FILTER_KEYS.contains(&fk.as_str()) {
                return Err(err(format!("{key}[{idx}].filters.{fk} isn't a filter field")));
            }
            if fv.is_null() {
                continue;
            }
            match fk.as_str() {
                "repo" | "session" | "worker" => {
                    let Some(s) = fv.as_str() else {
                        return Err(err(format!("{key}[{idx}].filters.{fk} must be text")));
                    };
                    if s.contains(['\n', '\r']) || s.chars().count() > 120 {
                        return Err(err(format!("{key}[{idx}].filters.{fk} must be a single line (at most 120 characters)")));
                    }
                }
                "runtime" => {
                    if !fv.as_str().is_some_and(|s| FILTER_RUNTIMES.contains(&s)) {
                        return Err(err(format!("{key}[{idx}].filters.runtime must be one of {}", FILTER_RUNTIMES.join(", "))));
                    }
                }
                "protocol" => {
                    if !fv.as_str().is_some_and(|s| FILTER_PROTOCOLS.contains(&s)) {
                        return Err(err(format!("{key}[{idx}].filters.protocol must be one of {}", FILTER_PROTOCOLS.join(", "))));
                    }
                }
                "status" => {
                    let Some(statuses) = fv.as_array() else {
                        return Err(err(format!("{key}[{idx}].filters.status must be a list")));
                    };
                    if statuses.is_empty() {
                        return Err(err(format!("{key}[{idx}].filters.status must be non-empty when set")));
                    }
                    for st in statuses {
                        if !st.as_str().is_some_and(|s| FILTER_STATUSES.contains(&s)) {
                            return Err(err(format!("{key}[{idx}].filters.status items must be one of {}", FILTER_STATUSES.join(", "))));
                        }
                    }
                }
                "needs_me" | "stalled" => {
                    if !fv.is_boolean() {
                        return Err(err(format!("{key}[{idx}].filters.{fk} must be true or false")));
                    }
                }
                _ => unreachable!(),
            }
        }
    }

    if let Some(gb) = obj.get("group_by")
        && !gb.is_null()
        && !gb.as_str().is_some_and(|s| GROUP_BYS.contains(&s))
    {
        return Err(err(format!("{key}[{idx}].group_by must be one of {}", GROUP_BYS.join(", "))));
    }

    if let Some(ob) = obj.get("order_by")
        && !ob.is_null()
        && !ob.as_str().is_some_and(|s| ORDER_BYS.contains(&s))
    {
        return Err(err(format!("{key}[{idx}].order_by must be one of {}", ORDER_BYS.join(", "))));
    }

    if let Some(lo) = obj.get("layout")
        && !lo.is_null()
        && !lo.as_str().is_some_and(|s| LIST_LAYOUTS.contains(&s))
    {
        return Err(err(format!("{key}[{idx}].layout must be one of {}", LIST_LAYOUTS.join(", "))));
    }

    Ok(())
}

/// Validate `ui.views` against all Phase 5 contract rules.
pub fn validate_saved_views(key: &str, v: &Value) -> Result<(), SettingsError> {
    let err = |msg: String| SettingsError::Bad { error: msg, key: Some(key.to_string()) };
    let Some(arr) = v.as_array() else {
        return Err(err(format!("{key} must be a list of saved views, not {v}")));
    };
    if arr.len() > MAX_CUSTOM_VIEWS {
        return Err(err(format!("{key} may have at most {MAX_CUSTOM_VIEWS} custom views, not {}", arr.len())));
    }
    let mut seen = BTreeSet::new();
    for (idx, item) in arr.iter().enumerate() {
        validate_one_saved_view(key, idx, item, &mut seen)?;
    }
    Ok(())
}

/// Normalize a single validated custom view JSON value into a full [`SavedView`].
fn normalize_custom_view(item: &Value) -> Option<SavedView> {
    let obj = item.as_object()?;
    let id = obj.get("id")?.as_str()?.to_string();
    let name = obj.get("name")?.as_str()?.trim().to_string();
    let fobj = obj.get("filters").and_then(Value::as_object);
    let opt_str = |k: &str| fobj.and_then(|f| f.get(k)).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let status = fobj
        .and_then(|f| f.get("status"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>())
        .filter(|v| !v.is_empty());
    let filters = SavedViewFilters {
        repo: opt_str("repo"),
        session: opt_str("session"),
        worker: opt_str("worker"),
        runtime: opt_str("runtime"),
        protocol: opt_str("protocol"),
        status,
        needs_me: fobj.and_then(|f| f.get("needs_me")).and_then(Value::as_bool).unwrap_or(false),
        stalled: fobj.and_then(|f| f.get("stalled")).and_then(Value::as_bool).unwrap_or(false),
    };
    let group_by = obj.get("group_by").and_then(Value::as_str).unwrap_or("attention").to_string();
    let order_by = obj.get("order_by").and_then(Value::as_str).unwrap_or("updated").to_string();
    let layout = obj.get("layout").and_then(Value::as_str).unwrap_or("list").to_string();
    Some(SavedView { id, name, builtin: false, filters, group_by, order_by, layout })
}

/// Extract valid custom views from a raw `ui.views` JSON array, skipping any
/// malformed hand-edited items so `GET /api/views` stays resilient.
pub fn parse_custom_views(raw: &Value) -> Vec<SavedView> {
    let Some(arr) = raw.as_array() else { return Vec::new() };
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (idx, item) in arr.iter().take(MAX_CUSTOM_VIEWS).enumerate() {
        if validate_one_saved_view("ui.views", idx, item, &mut seen).is_ok()
            && let Some(view) = normalize_custom_view(item)
        {
            out.push(view);
        }
    }
    out
}

/// Build the `GET /api/views` payload from a known `version` and parsed
/// `settings.json` object (no lock or disk I/O).
pub fn api_response_from(version: u64, settings_json: &Value) -> Value {
    let prefs = crate::settings::ui_prefs_from(settings_json);
    let mut views = builtin_views();
    views.extend(parse_custom_views(&prefs["views"]));
    json!({
        "version": version,
        "desktop": prefs["desktop"],
        "phone": prefs["phone"],
        "views": views,
    })
}

/// Lightweight `GET /api/views` response: reads `settings_version` under a
/// brief lock, then resolves `ui.desktop`, `ui.phone`, and `views` off-lock.
pub fn api_response(shared: &Shared) -> Value {
    let version = shared.lock().settings_version;
    let set = crate::settings::load().unwrap_or_else(|_| json!({}));
    api_response_from(version, &set)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{ENV_LOCK, SettingsError, apply_change};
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

    fn test_env(name: &str) -> (crate::hub::TestDir, Shared, EnvGuard) {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-views-{name}-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let cfg_dir = dir.0.join("cfg");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let settings_file = cfg_dir.join("settings.json");
        let review_lua = cfg_dir.join("review.lua");
        let build_lua = cfg_dir.join("build.lua");
        let guard =
            EnvGuard::set(&[("WH_CONFIG", Some(&cfg_dir)), ("WH_SETTINGS", Some(&settings_file)), ("WH_REVIEW_CONFIG", Some(&review_lua)), ("WH_BUILD_CONFIG", Some(&build_lua))]);
        let store = crate::store::Store::open(&dir.0.join("wh.db")).unwrap();
        let keys = crate::record::Keyring::open(&dir.0.join("keys")).unwrap();
        let core = crate::hub::Core::new(store, keys, "you").unwrap();
        (dir, Shared::new(core), guard)
    }

    #[test]
    fn builtin_views_contains_five_starter_views() {
        let views = builtin_views();
        let ids: Vec<&str> = views.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, vec!["waiting-on-me", "building", "reviewing", "stalled", "by-repo"]);
        assert!(views.iter().all(|v| v.builtin));

        assert!(views[0].filters.needs_me);
        assert_eq!(views[0].group_by, "attention");

        assert_eq!(views[1].filters.protocol.as_deref(), Some("build"));
        assert_eq!(views[1].filters.status.as_deref(), Some(&["todo".to_string(), "in_progress".to_string()][..]));
        assert_eq!(views[1].group_by, "status");

        assert_eq!(views[2].filters.protocol.as_deref(), Some("review"));
        assert_eq!(views[2].group_by, "attention");

        assert!(views[3].filters.stalled);
        assert_eq!(views[3].group_by, "attention");

        assert_eq!(views[4].filters.status.as_deref(), Some(&["todo".to_string(), "in_progress".to_string()][..]));
        assert_eq!(views[4].group_by, "repo");
    }

    #[test]
    fn validate_saved_views_accepts_valid_and_rejects_invalid() {
        let valid = json!([
            {
                "id": "my-api",
                "name": "API work",
                "builtin": false,
                "filters": {
                    "repo": "acme/api",
                    "session": null,
                    "runtime": "herdr",
                    "protocol": "build",
                    "status": ["todo", "in_progress"],
                    "needs_me": false,
                    "stalled": false
                },
                "group_by": "attention",
                "order_by": "updated",
                "layout": "list"
            },
            {
                "id": "quick-check",
                "name": "Quick check",
                "filters": { "needs_me": true }
            }
        ]);
        assert!(validate_saved_views("ui.views", &valid).is_ok());

        // > 50 views rejected
        let too_many: Vec<Value> = (0..=MAX_CUSTOM_VIEWS).map(|i| json!({ "id": format!("v-{i}"), "name": format!("View {i}") })).collect();
        assert!(matches!(validate_saved_views("ui.views", &Value::Array(too_many)), Err(SettingsError::Bad { .. })));

        // Reserved built-in ID collision rejected
        for id in BUILTIN_VIEW_IDS {
            let err = validate_saved_views("ui.views", &json!([{ "id": id, "name": "Clash" }])).unwrap_err();
            assert!(matches!(err, SettingsError::Bad { ref error, .. } if error.contains("collides")), "expected collision for {id}: {err:?}");
        }

        // Duplicate ID rejected
        let dup = json!([{ "id": "dup", "name": "One" }, { "id": "dup", "name": "Two" }]);
        assert!(matches!(validate_saved_views("ui.views", &dup), Err(SettingsError::Bad { .. })));

        // Bad IDs, empty/multiline names, bad filter enums, bad group/order/layout rejected
        for bad in [
            json!("not-a-list"),
            json!([{ "id": "Upper", "name": "Bad case" }]),
            json!([{ "id": "has space", "name": "Bad char" }]),
            json!([{ "id": "", "name": "Empty id" }]),
            json!([{ "id": "a".repeat(49), "name": "Too long id" }]),
            json!([{ "id": "ok", "name": "   " }]),
            json!([{ "id": "ok", "name": "Line1\nLine2" }]),
            json!([{ "id": "ok", "name": "x".repeat(61) }]),
            json!([{ "id": "ok", "name": "Ok", "builtin": true }]),
            json!([{ "id": "ok", "name": "Ok", "filters": { "runtime": "tmux" } }]),
            json!([{ "id": "ok", "name": "Ok", "filters": { "protocol": "magic" } }]),
            json!([{ "id": "ok", "name": "Ok", "filters": { "status": [] } }]),
            json!([{ "id": "ok", "name": "Ok", "filters": { "status": ["bogus"] } }]),
            json!([{ "id": "ok", "name": "Ok", "group_by": "author" }]),
            json!([{ "id": "ok", "name": "Ok", "order_by": "random" }]),
            json!([{ "id": "ok", "name": "Ok", "layout": "grid" }]),
        ] {
            let err = validate_saved_views("ui.views", &bad).expect_err(&format!("must reject {bad}"));
            assert!(matches!(err, SettingsError::Bad { ref key, .. } if key.as_deref() == Some("ui.views")), "{err:?}");
        }
    }

    #[test]
    fn api_response_merges_settings_over_defaults() {
        let defaults = api_response_from(1, &json!({}));
        assert_eq!(defaults["version"], json!(1));
        assert_eq!(defaults["desktop"]["density"], json!("default"));
        assert_eq!(defaults["desktop"]["inspector_open"], json!(true));
        assert_eq!(defaults["phone"]["tabs"], json!(["inbox", "active", "reviews", "builds"]));
        assert_eq!(defaults["views"].as_array().unwrap().len(), 5);

        let custom = json!({
            "ui": {
                "desktop": {
                    "density": "compact",
                    "inspector_open": false,
                    "sidebar_hidden": ["recap"]
                },
                "phone": {
                    "font_size": "large",
                    "tabs": ["inbox", "reviews", "agents"]
                },
                "views": [
                    {
                        "id": "my-api",
                        "name": "API work",
                        "filters": { "repo": "acme/api", "status": ["todo", "in_progress"] },
                        "group_by": "repo"
                    }
                ]
            }
        });
        let merged = api_response_from(7, &custom);
        assert_eq!(merged["version"], json!(7));
        assert_eq!(merged["desktop"]["density"], json!("compact"));
        assert_eq!(merged["desktop"]["font_size"], json!("default"));
        assert_eq!(merged["desktop"]["inspector_open"], json!(false));
        assert_eq!(merged["desktop"]["sidebar_hidden"], json!(["recap"]));
        assert_eq!(merged["phone"]["density"], json!("default"));
        assert_eq!(merged["phone"]["font_size"], json!("large"));
        assert_eq!(merged["phone"]["tabs"], json!(["inbox", "reviews", "agents"]));

        let views = merged["views"].as_array().unwrap();
        assert_eq!(views.len(), 6);
        assert_eq!(views[5]["id"], json!("my-api"));
        assert_eq!(views[5]["builtin"], json!(false));
        assert_eq!(views[5]["filters"]["repo"], json!("acme/api"));
        assert_eq!(views[5]["group_by"], json!("repo"));
        assert_eq!(views[5]["order_by"], json!("updated"));
        assert_eq!(views[5]["layout"], json!("list"));
    }

    #[test]
    fn post_settings_round_trip_for_ui_prefs_saved_views_and_profile_reset() {
        let _lock = ENV_LOCK.blocking_lock();
        let (_dir, shared, _env) = test_env("round-trip");

        // Break review.lua to prove UI preference saves never shell out to Lua.
        std::fs::write(crate::review::config::path(), "return { broken = [[\n").unwrap();

        let r1 = apply_change(
            &shared,
            &json!({
                "ui": {
                    "desktop": { "density": "compact", "list_layout": "board" },
                    "phone": { "tabs": ["inbox", "builds", "agents"] },
                    "views": [
                        {
                            "id": "my-api",
                            "name": "API work",
                            "filters": { "repo": "acme/api", "status": ["todo", "in_progress"] },
                            "group_by": "attention",
                            "order_by": "updated",
                            "layout": "list"
                        }
                    ]
                }
            }),
        )
        .unwrap();
        assert!(r1.version >= 2);

        let resp = api_response(&shared);
        assert_eq!(resp["version"], json!(r1.version));
        assert_eq!(resp["desktop"]["density"], json!("compact"));
        assert_eq!(resp["desktop"]["list_layout"], json!("board"));
        assert_eq!(resp["phone"]["tabs"], json!(["inbox", "builds", "agents"]));
        assert_eq!(resp["views"].as_array().unwrap().len(), 6);
        assert_eq!(resp["views"][5]["id"], json!("my-api"));

        // Invalid phone.tabs (too few, duplicate, unknown) must be rejected with 400.
        for bad_tabs in [json!(["inbox"]), json!(["inbox", "active", "reviews", "builds", "agents"]), json!(["inbox", "inbox"]), json!(["inbox", "bogus"])] {
            let err = apply_change(&shared, &json!({ "ui": { "phone": { "tabs": bad_tabs } } })).unwrap_err();
            assert!(matches!(err, SettingsError::Bad { ref key, .. } if key.as_deref() == Some("ui.phone.tabs")), "{err:?}");
        }

        // Guard: clearing whole top-level `ui` section is refused.
        let err = apply_change(&shared, &json!({ "ui": null })).unwrap_err();
        assert!(matches!(err, SettingsError::Bad { ref key, .. } if key.as_deref() == Some("ui")), "{err:?}");

        // Profile reset (`ui.desktop: null`) resets desktop back to defaults while keeping phone & views.
        let r2 = apply_change(&shared, &json!({ "ui": { "desktop": null } })).unwrap();
        let after_reset = api_response(&shared);
        assert_eq!(after_reset["version"], json!(r2.version));
        assert_eq!(after_reset["desktop"]["density"], json!("default"));
        assert_eq!(after_reset["desktop"]["list_layout"], json!("list"));
        assert_eq!(after_reset["phone"]["tabs"], json!(["inbox", "builds", "agents"]));
        assert_eq!(after_reset["views"].as_array().unwrap().len(), 6);
    }

    #[test]
    fn effects_nav_and_saved_view_worker_filter_round_trip() {
        let _lock = ENV_LOCK.blocking_lock();
        let (_dir, shared, _env) = test_env("effects-worker");

        // Validation accepts worker text or null, rejects non-string / multiline / overly long values.
        assert!(validate_saved_views("ui.views", &json!([{ "id": "on-mbp", "name": "On mbp", "filters": { "worker": "mbp" } }])).is_ok());
        assert!(validate_saved_views("ui.views", &json!([{ "id": "any-w", "name": "Any", "filters": { "worker": null } }])).is_ok());
        for bad in [
            json!([{ "id": "w-int", "name": "Bad", "filters": { "worker": 42 } }]),
            json!([{ "id": "w-nl", "name": "Bad", "filters": { "worker": "a\nb" } }]),
            json!([{ "id": "w-long", "name": "Bad", "filters": { "worker": "w".repeat(121) } }]),
        ] {
            let err = validate_saved_views("ui.views", &bad).expect_err(&format!("must reject {bad}"));
            assert!(matches!(err, SettingsError::Bad { ref key, .. } if key.as_deref() == Some("ui.views")), "{err:?}");
        }

        // Persist "effects" in sidebar_order, sidebar_hidden, and phone.tabs + saved view with worker filter.
        apply_change(
            &shared,
            &json!({
                "ui": {
                    "desktop": {
                        "sidebar_order": ["inbox", "reviews", "builds", "active", "all", "done", "agents", "traffic", "effects", "team", "memory", "recap"],
                        "sidebar_hidden": ["effects"]
                    },
                    "phone": {
                        "tabs": ["inbox", "active", "effects", "builds"]
                    },
                    "views": [
                        {
                            "id": "mbp-work",
                            "name": "On mbp",
                            "filters": { "worker": " mbp ", "needs_me": true }
                        }
                    ]
                }
            }),
        )
        .unwrap();

        let resp = api_response(&shared);
        assert_eq!(resp["desktop"]["sidebar_hidden"], json!(["effects"]));
        assert_eq!(resp["phone"]["tabs"], json!(["inbox", "active", "effects", "builds"]));
        let views = resp["views"].as_array().unwrap();
        assert_eq!(views[5]["id"], json!("mbp-work"));
        assert_eq!(views[5]["filters"]["worker"], json!("mbp"));
    }
}
