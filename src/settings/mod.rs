//! Settings you change in the apps (Settings, on the web and in
//! Wheelhouse.app), through `wh settings`, or by editing the files on disk.
//!
//! - **Registry** (`registry.rs`): one static table describing every setting,
//!   its store (`settings.json`, DB `meta`, or Markdown doc family), its type
//!   and bounds, label, help, and access.
//! - **Values** go in `~/.config/wheelhouse/settings.json`, shaped like the
//!   Lua configs (`{ "build": {…}, "review": {…} }`) and laid over them as
//!   they're read: a value set here wins over `build.lua` or `review.lua`,
//!   and `null` removes one. Every change is checked against the registry's
//!   types/ranges and then by the Lua config loader before writing.
//! - **Guides and briefs** are Markdown under `~/.config/wheelhouse/`
//!   (`briefs/review/`, `briefs/build/`, `guides/`).
//! - **History** (`history.rs`): whatever a save replaces is kept in
//!   `~/.config/wheelhouse/.history/`, with the time, and can be listed, read,
//!   and restored through the API.

pub mod history;
pub mod registry;

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::Digest;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::hub::Shared;
use registry::{REGISTRY, Setting, Store};

/// A single key that changed between a client's read and its save.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Conflict {
    pub key: String,
    pub now: Value,
}

/// Typed errors from settings operations, mapped directly to HTTP status codes
/// and structured JSON payloads by the server.
#[derive(Debug)]
pub enum SettingsError {
    Bad { error: String, key: Option<String> },
    Conflict { error: String, conflicts: Vec<Conflict>, version: u64 },
    DocConflict { error: String, hash: String, text: String },
    RuntimeConflict(String),
    Broken { error: String, line: usize, column: usize },
    NotFound(String),
    Internal(anyhow::Error),
}

impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SettingsError::Bad { error, .. }
            | SettingsError::Conflict { error, .. }
            | SettingsError::DocConflict { error, .. }
            | SettingsError::RuntimeConflict(error)
            | SettingsError::Broken { error, .. }
            | SettingsError::NotFound(error) => f.write_str(error),
            SettingsError::Internal(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for SettingsError {}

pub fn dir() -> PathBuf {
    crate::review::config::dir()
}

/// `$WH_SETTINGS`, or `~/.config/wheelhouse/settings.json`.
pub fn path() -> PathBuf {
    std::env::var_os("WH_SETTINGS").map(PathBuf::from).unwrap_or_else(|| dir().join("settings.json"))
}

pub fn mtime() -> Option<std::time::SystemTime> {
    std::fs::metadata(path()).and_then(|m| m.modified()).ok()
}

pub fn sha256_hex(text: &str) -> String {
    let sum = sha2::Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(sum.len() * 2);
    for b in sum {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Parse settings.json text into a JSON object, preserving line and column on
/// syntax errors for 422 responses and the schema's `broken` banner.
pub fn parse_settings_json(s: &str) -> Result<Value, SettingsError> {
    match serde_json::from_str::<Value>(s) {
        Ok(Value::Object(m)) => Ok(Value::Object(m)),
        Ok(_) => Err(SettingsError::Broken { error: "settings.json must be a JSON object".into(), line: 1, column: 1 }),
        Err(e) => Err(SettingsError::Broken { error: format!("settings.json doesn't parse: {e}"), line: e.line(), column: e.column() }),
    }
}

/// Read and parse `settings.json`, returning `{}` when missing or
/// [`SettingsError::Broken`] when the file exists and doesn't parse.
pub fn load_checked() -> Result<Value, SettingsError> {
    match std::fs::read_to_string(path()) {
        Ok(s) => parse_settings_json(&s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(SettingsError::Internal(e.into())),
    }
}

/// What Settings set: `{}` when nothing has been.
pub fn load() -> Result<Value> {
    match std::fs::read_to_string(path()) {
        Ok(s) => {
            let v: Value = serde_json::from_str(&s).with_context(|| format!("{} isn't JSON", crate::paths::tilde(&path().to_string_lossy())))?;
            if !v.is_object() {
                bail!("{} must be an object", crate::paths::tilde(&path().to_string_lossy()));
            }
            Ok(v)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(e.into()),
    }
}

/// `over` laid on `base`: objects merge key by key, `null` removes a key,
/// anything else replaces. A Lua function (`{"$fn": …}`) is replaced whole.
pub fn merge(base: &mut Value, over: &Value) {
    match (base, over) {
        (Value::Object(b), Value::Object(o)) if !b.contains_key("$fn") => {
            for (k, v) in o {
                if v.is_null() {
                    b.remove(k);
                } else {
                    merge(b.entry(k.clone()).or_insert(Value::Null), v);
                }
            }
        }
        (b, o) => *b = strip_nulls(o),
    }
}

fn strip_nulls(v: &Value) -> Value {
    match v {
        Value::Object(o) => Value::Object(o.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), strip_nulls(v))).collect()),
        other => other.clone(),
    }
}

/// Empty objects left by removals, gone.
fn prune(v: &mut Value) {
    if let Value::Object(o) = v {
        for x in o.values_mut() {
            prune(x);
        }
        o.retain(|_, x| !(x.is_object() && x.as_object().is_some_and(Map::is_empty)));
    }
}

/// A config's raw table with Settings laid over it (`part` is `build` or
/// `review`). A broken settings.json is skipped, and its error shown in
/// Settings, so it can't stop the hub.
pub fn overlaid(mut raw: Value, part: &str) -> Value {
    if let Ok(s) = load() {
        lay(&mut raw, &s[part]);
    }
    raw
}

/// One part of settings.json over a config's raw table. Nothing set leaves
/// the table as it is.
fn lay(raw: &mut Value, part: &Value) {
    let Some(o) = part.as_object().filter(|o| !o.is_empty()) else { return };
    if !raw.is_object() {
        *raw = json!({});
    }
    whole(raw, part);
    merge(raw, &Value::Object(o.clone()));
}

/// Review's posting rule (`post`, and each repo's) is replaced whole, not
/// key by key: a rule's conditions only make sense together.
fn whole(base: &mut Value, over: &Value) {
    if over.get("post").is_some()
        && let Some(b) = base.as_object_mut()
    {
        b.remove("post");
    }
    for (slug, r) in over["repos"].as_object().into_iter().flatten() {
        if r.get("post").is_some()
            && let Some(b) = base.get_mut("repos").and_then(|x| x.get_mut(slug)).and_then(Value::as_object_mut)
        {
            b.remove("post");
        }
    }
}

/// The Lua configs' raw tables, as read now (`null` without the file).
fn lua_raw() -> Result<(Value, Value)> {
    let rp = crate::review::config::path();
    let bp = crate::build::config::path();
    let r = if rp.exists() { crate::review::lua::dump(&rp)? } else { Value::Null };
    let b = if bp.exists() { crate::review::lua::dump(&bp)? } else { json!({}) };
    Ok((r, b))
}

/// Whether `s` (all of settings.json) loads with the Lua under it.
pub fn check(s: &Value) -> Result<()> {
    if !s["runtime"].is_null() {
        let Some((rt, _)) = registry::find("runtime") else { bail!("runtime missing from registry") };
        rt.kind.validate("runtime", &s["runtime"]).map_err(|e| anyhow!("{e}"))?;
    }
    let (rraw, braw) = lua_raw()?;
    let review = if rraw.is_null() {
        if s["review"].as_object().is_some_and(|o| !o.is_empty()) {
            bail!("Review isn't set up (there's no review.lua), so its settings can't change yet");
        }
        None
    } else {
        let mut r = rraw;
        lay(&mut r, &s["review"]);
        Some(crate::review::config::from_value(crate::review::config::path(), r).context("Review's settings")?)
    };
    let mut b = braw;
    lay(&mut b, &s["build"]);
    let bp = crate::build::config::path();
    crate::build::config::from_value(bp.exists().then_some(bp), b, review.as_ref()).context("Build's settings")?;
    Ok(())
}

/// Check that any repo checkout path set in `patch` is an existing git checkout.
pub(crate) fn check_checkouts(patch: &Value) -> Result<(), SettingsError> {
    for part in ["build", "review"] {
        for (slug, r) in patch[part]["repos"].as_object().into_iter().flatten() {
            if let Some(c) = r["checkout"].as_str() {
                let p = crate::paths::expand(c);
                if !p.join(".git").exists() {
                    return Err(SettingsError::Bad { error: format!("{slug}'s checkout, {c}, isn't a git checkout"), key: Some(format!("{part}.repos.{slug}.checkout")) });
                }
            }
        }
    }
    Ok(())
}

/// Prices, when a change touches them: all of them, as they'll be saved
/// (`s`). A bad price written by hand doesn't stop a change to anything
/// else; Recap goes on saying what's wrong with it.
pub(crate) fn check_prices(patch: &Value, s: &Value) -> Result<()> {
    if patch.get("prices").is_some() {
        crate::pricing::check(&s["prices"]).map_err(|e| anyhow!("prices: {e}"))?;
    }
    Ok(())
}

/// Lay `patch` (`{ "build": {…}, "review": {…}, "runtime": …, "prices": … }`)
/// over settings.json, validate against the registry and Lua loader, and write
/// atomically. Refuses to overwrite a broken settings.json.
#[allow(dead_code)]
pub fn change(patch: &Value) -> Result<Value, SettingsError> {
    let Some(p) = patch.as_object() else {
        return Err(SettingsError::Bad { error: "a change is an object: { \"build\": {…}, \"review\": {…} }".into(), key: None });
    };
    let validated = registry::validate_patch(p)?;
    if !validated.meta_updates.is_empty() {
        return Err(SettingsError::Bad { error: "meta toggles require the hub context".into(), key: None });
    }
    let file_patch = Value::Object(validated.settings_patch);
    check_checkouts(&file_patch)?;
    let mut s = load_checked()?;
    if let (Some(r), Some(over)) = (s.get_mut("review"), file_patch.get("review")) {
        whole(r, over);
    }
    merge(&mut s, &file_patch);
    prune(&mut s);
    check_prices(&file_patch, &s).map_err(|e| SettingsError::Bad { error: format!("{e:#}"), key: Some("prices".into()) })?;
    check(&s).map_err(|e| SettingsError::Bad { error: format!("{e:#}"), key: None })?;
    keep(&path()).map_err(SettingsError::Internal)?;
    let text = serde_json::to_string_pretty(&s).map_err(|e| SettingsError::Internal(e.into()))? + "\n";
    write(&path(), &text).map_err(SettingsError::Internal)?;
    Ok(s)
}

/// DB meta toggle updates shared by `/api/build/settings`,
/// `/api/review/settings`, and `POST /api/settings`.
#[derive(Clone, Debug, Default)]
pub struct MetaChange {
    pub build_paused: Option<bool>,
    pub review_enabled: Option<bool>,
    pub review_paused: Option<bool>,
    /// `"ask"`, `"auto"`, or `"config"` (stored as `""`).
    pub review_post: Option<String>,
    /// Allow enabling Review even when `rex-reviewer` is still running.
    pub force: bool,
}

impl MetaChange {
    pub fn is_empty(&self) -> bool {
        self.build_paused.is_none() && self.review_enabled.is_none() && self.review_paused.is_none() && self.review_post.is_none()
    }
}

/// Check preconditions for `MetaChange` without taking the hub lock.
fn check_meta_preconditions(shared: &Shared, change: &MetaChange) -> Result<(), SettingsError> {
    if change.review_enabled == Some(true) {
        if crate::review::rex_reviewer_running() && !change.force {
            return Err(SettingsError::RuntimeConflict(
                "rex-reviewer's watcher is still running (paused or not): stop it first with rex-reviewer down, so two tools don't review the same PRs".into(),
            ));
        }
        crate::review::config(shared).map_err(|e| SettingsError::Bad { error: format!("{e:#}"), key: Some("review.enabled".into()) })?;
    }
    if let Some(post) = change.review_post.as_deref()
        && !matches!(post, "ask" | "auto" | "config")
    {
        return Err(SettingsError::Bad { error: format!("post is ask, auto or config, not {post}"), key: Some("review.post_override".into()) });
    }
    Ok(())
}

/// Apply DB meta toggles under `Core`'s lock, bumping `settings_version`,
/// emitting the `settings` event, and waking protocol loops. Used by
/// `/api/build/settings`, `/api/review/settings`, and `POST /api/settings`.
pub fn apply_meta(shared: &Shared, change: &MetaChange) -> Result<Vec<String>, SettingsError> {
    check_meta_preconditions(shared, change)?;
    let mut core = shared.lock();
    let changed = write_meta_locked(&mut core, change)?;
    if !changed.is_empty() {
        core.settings_changed(&changed);
        core.live_changed();
    }
    Ok(changed)
}

fn write_meta_locked(core: &mut crate::hub::Core, change: &MetaChange) -> Result<Vec<String>, SettingsError> {
    let mut changed = Vec::new();
    if let Some(p) = change.build_paused {
        core.store.meta_set("build.paused", if p { "1" } else { "0" }).map_err(SettingsError::Internal)?;
        core.build.check_now.notify_one();
        changed.push("build.paused".into());
    }
    let mut touched_review = false;
    if let Some(on) = change.review_enabled {
        if on && core.store.meta_get("review.paused").map_err(SettingsError::Internal)?.is_none() {
            core.store.meta_set("review.paused", "1").map_err(SettingsError::Internal)?;
            changed.push("review.paused".into());
        }
        core.store.meta_set("review.enabled", if on { "1" } else { "0" }).map_err(SettingsError::Internal)?;
        changed.push("review.enabled".into());
        touched_review = true;
    }
    if let Some(p) = change.review_paused {
        core.store.meta_set("review.paused", if p { "1" } else { "0" }).map_err(SettingsError::Internal)?;
        if !changed.iter().any(|k| k == "review.paused") {
            changed.push("review.paused".into());
        }
        touched_review = true;
    }
    match change.review_post.as_deref() {
        Some("ask" | "auto") => {
            core.store.meta_set("review.post", change.review_post.as_deref().unwrap_or_default()).map_err(SettingsError::Internal)?;
            changed.push("review.post_override".into());
            touched_review = true;
        }
        Some("config") => {
            core.store.meta_set("review.post", "").map_err(SettingsError::Internal)?;
            changed.push("review.post_override".into());
            touched_review = true;
        }
        Some(other) => {
            return Err(SettingsError::Bad { error: format!("post is ask, auto or config, not {other}"), key: Some("review.post_override".into()) });
        }
        None => {}
    }
    if touched_review {
        core.review.check_now.notify_one();
    }
    Ok(changed)
}

/// Snapshot of DB meta toggle values and `settings_version`, read under a brief
/// lock on `Core`.
#[derive(Clone, Debug)]
struct MetaSnap {
    version: u64,
    build_paused: Option<bool>,
    review_enabled: Option<bool>,
    review_paused: Option<bool>,
    review_post: Option<String>,
}

impl MetaSnap {
    fn read(core: &crate::hub::Core) -> Self {
        let bool_meta = |k: &str| match core.store.meta_get(k).ok().flatten().as_deref() {
            Some("1") => Some(true),
            Some("0") => Some(false),
            _ => None,
        };
        let post = match core.store.meta_get("review.post").ok().flatten().as_deref() {
            Some("ask") => Some("ask".to_string()),
            Some("auto") => Some("auto".to_string()),
            _ => None,
        };
        MetaSnap {
            version: core.settings_version,
            build_paused: bool_meta("build.paused"),
            review_enabled: bool_meta("review.enabled"),
            review_paused: bool_meta("review.paused"),
            review_post: post,
        }
    }

    fn value_and_source(&self, key: &str) -> Option<(Value, &'static str)> {
        match key {
            "build.paused" => Some(match self.build_paused {
                Some(v) => (json!(v), "db"),
                None => (json!(false), "default"),
            }),
            "review.enabled" => Some(match self.review_enabled {
                Some(v) => (json!(v), "db"),
                None => (json!(false), "default"),
            }),
            "review.paused" => Some(match self.review_paused {
                Some(v) => (json!(v), "db"),
                None => (json!(true), "default"),
            }),
            "review.post_override" => Some(match &self.review_post {
                Some(v) => (json!(v), "db"),
                None => (json!("config"), "default"),
            }),
            _ => None,
        }
    }
}

/// The outcome of a validated `POST /api/settings` write.
#[derive(Debug)]
#[allow(dead_code)]
pub struct ChangeOutcome {
    pub changed: Vec<String>,
    pub version: u64,
}

/// Apply a `POST /api/settings` request body (with optional `expect` CAS map)
/// through the registry, parse guard, compare-and-set check, file save, and
/// shared Meta toggle writer.
///
/// Serialized on `core.settings_lock` (not `Core`'s main mutex) so racing saves
/// never interleave and `Core`'s lock is never held across file I/O or Lua.
pub fn apply_change(shared: &Shared, body: &Value) -> Result<ChangeOutcome, SettingsError> {
    let io_lock = shared.lock().settings_lock.clone();
    let mut watch_state = io_lock.lock().unwrap_or_else(|e| e.into_inner());

    let Some(obj) = body.as_object() else {
        return Err(SettingsError::Bad { error: "a change is an object: { \"build\": {…}, \"review\": {…} }".into(), key: None });
    };

    // Extract optional `expect` map before validating the patch keys.
    let expect: Option<&Map<String, Value>> = match obj.get("expect") {
        None | Some(Value::Null) => None,
        Some(Value::Object(m)) => Some(m),
        Some(other) => {
            return Err(SettingsError::Bad { error: format!("expect must be an object, not {other}"), key: Some("expect".into()) });
        }
    };
    let mut patch_map = obj.clone();
    patch_map.remove("expect");

    let validated = registry::validate_patch(&patch_map)?;
    let file_patch = Value::Object(validated.settings_patch);
    let has_file_patch = file_patch.as_object().is_some_and(|m| !m.is_empty());

    // Parse guard: never save over a broken settings.json.
    let mut cur_settings = if has_file_patch || expect.is_some() { load_checked()? } else { json!({}) };

    // Build MetaChange from any `Store::Meta` keys in the patch, plus clearing
    // `review.post_override` whenever `review.post` is changed in settings.json.
    let mut meta_change = MetaChange::default();
    for (setting, val) in &validated.meta_updates {
        match setting.key {
            "build.paused" => meta_change.build_paused = Some(val.as_bool().unwrap_or(false)),
            "review.enabled" => meta_change.review_enabled = Some(val.as_bool().unwrap_or(false)),
            "review.paused" => meta_change.review_paused = Some(val.as_bool().unwrap_or(true)),
            "review.post_override" => {
                meta_change.review_post = Some(val.as_str().unwrap_or("config").to_string());
            }
            _ => {}
        }
    }
    let clears_post_override = file_patch["review"].get("post").is_some() && meta_change.review_post.is_none();
    if clears_post_override {
        meta_change.review_post = Some("config".into());
    }

    // Compare-and-set check against current effective values. Never guess when
    // Lua fails to read: surface the Lua error as 422 instead of a false 409.
    if let Some(exp) = expect
        && !exp.is_empty()
    {
        let (rraw, braw) = lua_raw().map_err(|e| SettingsError::Broken { error: format!("{e:#}"), line: 1, column: 1 })?;
        let meta = MetaSnap::read(&shared.lock());
        let mut conflicts = Vec::new();
        for (k, want) in exp {
            let now = effective_value_for_key(k, &cur_settings, &rraw, &braw, &meta);
            if !values_equal_for_cas(k, &now, want) {
                conflicts.push(Conflict { key: k.clone(), now });
            }
        }
        if !conflicts.is_empty() {
            let msg = conflicts.iter().map(|c| format!("{} changed to {} since you opened it", c.key, short_val(&c.now))).collect::<Vec<_>>().join("; ");
            return Err(SettingsError::Conflict { error: msg, conflicts, version: meta.version });
        }
    }

    // Validate preconditions for both file and meta before mutating either.
    if !meta_change.is_empty() {
        check_meta_preconditions(shared, &meta_change)?;
    }

    let mut changed = validated.touched_keys;
    if has_file_patch {
        check_checkouts(&file_patch)?;
        if let (Some(r), Some(over)) = (cur_settings.get_mut("review"), file_patch.get("review")) {
            whole(r, over);
        }
        merge(&mut cur_settings, &file_patch);
        prune(&mut cur_settings);
        check_prices(&file_patch, &cur_settings).map_err(|e| SettingsError::Bad { error: format!("{e:#}"), key: Some("prices".into()) })?;
        check(&cur_settings).map_err(|e| SettingsError::Bad { error: format!("{e:#}"), key: None })?;
        keep(&path()).map_err(SettingsError::Internal)?;
        let text = serde_json::to_string_pretty(&cur_settings).map_err(|e| SettingsError::Internal(e.into()))? + "\n";
        write(&path(), &text).map_err(SettingsError::Internal)?;
        watch_state.note_settings_written(cur_settings);
    }

    let version = {
        let mut core = shared.lock();
        if !meta_change.is_empty() {
            let meta_changed = write_meta_locked(&mut core, &meta_change)?;
            for k in meta_changed {
                if !changed.contains(&k) {
                    changed.push(k);
                }
            }
        }
        if has_file_patch {
            core.build.config = None;
            core.review.config = None;
            core.build.check_now.notify_one();
            core.review.check_now.notify_one();
        }
        if has_file_patch || !meta_change.is_empty() {
            let v = core.settings_changed(&changed);
            core.live_changed();
            v
        } else {
            core.settings_version
        }
    };

    Ok(ChangeOutcome { changed, version })
}

/// Save a guide or brief under `settings_lock`, update the watcher's known
/// stamps, and emit one `settings` event through [`Core::settings_changed`].
pub fn save_doc_with_hub(shared: &Shared, id: &str, text: &str, base: Option<&str>) -> Result<Doc, SettingsError> {
    let io_lock = shared.lock().settings_lock.clone();
    let mut watch_state = io_lock.lock().unwrap_or_else(|e| e.into_inner());
    let d = save_doc_checked(id, text, base)?;
    watch_state.note_docs_written();
    let changed = vec![format!("doc:{id}")];
    shared.lock().settings_changed(&changed);
    Ok(d)
}

/// Reset a guide or brief under `settings_lock`, update the watcher's known
/// stamps, and emit one `settings` event through [`Core::settings_changed`].
pub fn reset_doc_with_hub(shared: &Shared, id: &str) -> Result<Value, SettingsError> {
    let io_lock = shared.lock().settings_lock.clone();
    let mut watch_state = io_lock.lock().unwrap_or_else(|e| e.into_inner());
    reset_doc(id).map_err(|e| SettingsError::Bad { error: format!("{e:#}"), key: Some(id.to_string()) })?;
    watch_state.note_docs_written();
    let changed = vec![format!("doc:{id}")];
    shared.lock().settings_changed(&changed);
    Ok(doc(id).map(|d| d.json(true)).unwrap_or_else(|_| json!({ "id": id, "removed": true })))
}

/// Restore a history entry under `settings_lock`, update the watcher's known
/// stamps, clear config caches if needed, and emit one `settings` event.
pub fn restore_history_with_hub(shared: &Shared, id: &str, base: Option<&str>) -> Result<Value, SettingsError> {
    let io_lock = shared.lock().settings_lock.clone();
    let mut watch_state = io_lock.lock().unwrap_or_else(|e| e.into_inner());
    let restored = history::restore(id, base)?;
    if let Some(parsed) = restored.parsed_settings {
        watch_state.note_settings_written(parsed);
    } else {
        watch_state.note_docs_written();
    }
    let version = {
        let mut core = shared.lock();
        if restored.file == "settings.json" {
            core.build.config = None;
            core.review.config = None;
            core.build.check_now.notify_one();
            core.review.check_now.notify_one();
        }
        let v = core.settings_changed(&restored.changed);
        core.live_changed();
        v
    };
    Ok(json!({
        "file": restored.file,
        "version": version,
        "changed": restored.changed,
        "doc": restored.doc.map(|d| d.json(true)),
    }))
}

fn short_val(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn values_equal_for_cas(key: &str, now: &Value, want: &Value) -> bool {
    if now == want {
        return true;
    }
    // `build.repos.*.plan` represents "off" as `false` in Lua/settings.json and `"off"` in schema.
    if key.ends_with(".plan") && matches!((now, want), (Value::String(s), Value::Bool(false)) | (Value::Bool(false), Value::String(s)) if s == "off") {
        return true;
    }
    false
}

/// Keep a file's current text in `.history/` before it's replaced.
pub(crate) fn keep(p: &Path) -> Result<()> {
    if !p.exists() {
        return Ok(());
    }
    let rel = p.strip_prefix(dir()).unwrap_or(p.file_name().map(Path::new).unwrap_or(p));
    let stamp = crate::time::now_ms().replace([':', '.'], "-");
    let base = dir().join(".history").join(format!("{}.{stamp}", rel.display()));
    let mut to = base.clone();
    let mut n = 1usize;
    while to.exists() {
        to = dir().join(".history").join(format!("{}.{stamp}-{n}", rel.display()));
        n += 1;
    }
    if let Some(d) = to.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::copy(p, &to).with_context(|| format!("keeping {}", p.display()))?;
    Ok(())
}

pub(crate) fn write(p: &Path, text: &str) -> Result<()> {
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = p.with_extension("wh-tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, p)?;
    Ok(())
}

/// Diff two parsed `settings.json` objects and return the concrete registry
/// keys whose values changed.
pub fn diff_settings_keys(old: &Value, new: &Value) -> Vec<String> {
    let mut out = BTreeSet::new();
    diff_walk(old, new, &mut Vec::new(), &mut out);
    out.into_iter().collect()
}

fn diff_walk(old: &Value, new: &Value, at: &mut Vec<String>, out: &mut BTreeSet<String>) {
    if old == new {
        return;
    }
    if !at.is_empty() && registry::find_path(at).is_some() {
        out.insert(at.join("."));
        return;
    }
    match (old, new) {
        (Value::Object(a), Value::Object(b)) => {
            let keys: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
            for k in keys {
                at.push(k.clone());
                let av = a.get(k).unwrap_or(&Value::Null);
                let bv = b.get(k).unwrap_or(&Value::Null);
                diff_walk(av, bv, at, out);
                at.pop();
            }
        }
        (Value::Object(a), Value::Null) | (Value::Null, Value::Object(a)) => {
            if a.is_empty() {
                if !at.is_empty() {
                    out.insert(at.join("."));
                }
            } else {
                for (k, v) in a {
                    at.push(k.clone());
                    diff_walk(v, &Value::Null, at, out);
                    at.pop();
                }
            }
        }
        _ => {
            if !at.is_empty() {
                out.insert(at.join("."));
            }
        }
    }
}

// ---- Guides and briefs ----

/// A guide or brief you can read and change.
#[derive(Clone, Debug)]
pub struct Doc {
    /// `review/brief/round-1.md`, `build/brief/plan.md`, `guide/pr-style.md`.
    pub id: String,
    /// `brief` or `guide`.
    pub kind: &'static str,
    /// `review`, `build`, or `` for your own guides.
    pub protocol: &'static str,
    pub title: String,
    pub about: String,
    pub builtin: Option<&'static str>,
    /// Where yours is (or would be).
    pub path: PathBuf,
}

const BUILT_IN_GUIDES: [(&str, &str, &str, &str); 4] = [
    (
        "review-style.md",
        "Review style",
        "How a review reads: its verdict, its points, its tone. Review's `style` slot, unless review.lua points it elsewhere.",
        include_str!("../../guides/review-style.md"),
    ),
    ("merge-risk.md", "Merge-risk rubric", "How the risk of merging a PR is judged. Review's `merge_risk` slot.", include_str!("../../guides/merge-risk.md")),
    ("plan-format.md", "Plan format", "The shape of a Build plan: what it says before any code is written.", include_str!("../../guides/plan-format.md")),
    ("pr-style.md", "PR style", "How a Build's PR title and description are written.", include_str!("../../guides/pr-style.md")),
];

fn about(protocol: &str, name: &str) -> (String, String) {
    let (t, a) = match (protocol, name) {
        ("review", "ground-rules.md") => ("Ground rules", "What every reviewer is told first: who it works for, the wall, and what it never does."),
        ("review", "round-1.md") => ("First round", "A reviewer's first look at a PR."),
        ("review", "round-n.md") => ("Later rounds", "A reviewer's next round, after the author pushed."),
        ("review", "delta.md") => ("The head moved", "When the author pushes in the middle of a round."),
        ("review", "check.md") => ("The checker", "The checker that merges the reviewers' drafts into one review."),
        ("review", "merge-risk.md") => ("Merge risk", "The merge-risk assessment, run beside the review."),
        ("review", "review-draft.md") => ("The draft's format", "The shape of a reviewer's draft (`review.json`)."),
        ("review", "parts/merge-drafts.md") => ("Part: merging drafts", "How the checker merges several reviewers' drafts."),
        ("review", "parts/merge-risk-add.md") => ("Part: adding merge risk", "How the merge-risk result joins the review."),
        ("review", "parts/merge-risk-start.md") => ("Part: starting merge risk", "How the merge-risk subagent is started."),
        ("review", "parts/parallel.md") => ("Part: several reviewers", "What a reviewer is told when others review the same PR."),
        ("review", "parts/post-ask.md") => ("Part: posting, when you're asked", "The last step when you approve each post."),
        ("review", "parts/post-auto.md") => ("Part: posting on its own", "The last step when reviews post themselves."),
        ("review", "parts/push-check.md") => ("Part: push follow", "How the checker checks a follow-up push without re-running reviewers."),
        ("review", "parts/review-default.md") => ("Part: what to look for", "What a reviewer looks for, without a review guide."),
        ("build", "ground-rules.md") => ("Ground rules", "What every Build agent is told first."),
        ("build", "plan.md") => ("The plan", "The builder's brief for writing its plan."),
        ("build", "build.md") => ("Building", "The builder's brief once you approve the plan."),
        ("build", "check.md") => ("The checker", "The checker's brief: judge the branch against the intent and the plan."),
        ("build", "address.md") => ("Addressing review", "The builder's brief for a round of PR comments."),
        ("build", "prereview.md") => ("Pre-review", "The blind reviewers' brief, before the PR opens."),
        _ => ("", ""),
    };
    (if t.is_empty() { name.trim_end_matches(".md").to_string() } else { t.to_string() }, a.to_string())
}

/// Every guide and brief, built in or yours.
pub fn docs() -> Vec<Doc> {
    let d = dir();
    let mut out = Vec::new();
    for (name, title, about, text) in BUILT_IN_GUIDES {
        out.push(Doc {
            id: format!("guide/{name}"),
            kind: "guide",
            protocol: "",
            title: title.into(),
            about: about.into(),
            builtin: Some(text),
            path: d.join("guides").join(name),
        });
    }
    let mut own: Vec<PathBuf> =
        std::fs::read_dir(d.join("guides")).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "md")).collect();
    own.sort();
    for p in own {
        let name = p.file_name().unwrap_or_default().to_string_lossy().to_string();
        if BUILT_IN_GUIDES.iter().any(|(n, ..)| *n == name) {
            continue;
        }
        let title = std::fs::read_to_string(&p)
            .ok()
            .and_then(|t| t.lines().find_map(|l| l.strip_prefix("# ").map(str::to_string)))
            .unwrap_or_else(|| name.trim_end_matches(".md").to_string());
        out.push(Doc { id: format!("guide/{name}"), kind: "guide", protocol: "", title, about: String::new(), builtin: None, path: p });
    }
    for (name, text) in crate::build::steps::BRIEFS {
        let (title, about) = about("build", name);
        out.push(Doc { id: format!("build/brief/{name}"), kind: "brief", protocol: "build", title, about, builtin: Some(text), path: d.join("briefs/build").join(name) });
    }
    for (name, text) in crate::review::briefs::BUILT_IN {
        let (title, about) = about("review", name);
        out.push(Doc { id: format!("review/brief/{name}"), kind: "brief", protocol: "review", title, about, builtin: Some(text), path: d.join("briefs/review").join(name) });
    }
    out
}

pub fn doc(id: &str) -> Result<Doc> {
    docs().into_iter().find(|d| d.id == id).ok_or_else(|| anyhow!("there's no guide or brief {id}"))
}

/// A built-in guide's text, or yours when you've replaced it.
pub fn guide_text(name: &str) -> String {
    let (_, _, _, builtin) = BUILT_IN_GUIDES.iter().find(|(n, ..)| *n == name).copied().unwrap_or(("", "", "", ""));
    std::fs::read_to_string(dir().join("guides").join(name)).unwrap_or_else(|_| builtin.to_string())
}

/// Where a guide is used: the config keys that name its file.
pub fn used_by(p: &Path) -> Vec<String> {
    match lua_raw() {
        Ok((r, b)) => used_in(p, &overlaid(r, "review"), &overlaid(b, "build")),
        Err(_) => Vec::new(),
    }
}

/// `used_by`, in tables already read.
pub fn used_in(p: &Path, review: &Value, build: &Value) -> Vec<String> {
    let full = p.display().to_string();
    let short = crate::paths::tilde(&full);
    let mut out = Vec::new();
    fn walk(v: &Value, at: &mut Vec<String>, full: &str, short: &str, part: &str, out: &mut Vec<String>) {
        match v {
            Value::String(s) if s == full || s == short => out.push(format!("{part}: {}", at.join("."))),
            Value::Object(o) => {
                for (k, x) in o {
                    at.push(k.clone());
                    walk(x, at, full, short, part, out);
                    at.pop();
                }
            }
            Value::Array(a) => {
                for (i, x) in a.iter().enumerate() {
                    at.push(format!("{}", i + 1));
                    walk(x, at, full, short, part, out);
                    at.pop();
                }
            }
            _ => {}
        }
    }
    walk(review, &mut Vec::new(), &full, &short, "review", &mut out);
    walk(build, &mut Vec::new(), &full, &short, "build", &mut out);
    out
}

impl Doc {
    pub fn overridden(&self) -> bool {
        self.builtin.is_some() && self.path.exists()
    }

    pub fn text(&self) -> String {
        std::fs::read_to_string(&self.path).ok().or(self.builtin.map(str::to_string)).unwrap_or_default()
    }

    #[allow(dead_code)]
    pub fn hash(&self) -> String {
        sha256_hex(&self.text())
    }

    pub fn json(&self, with_text: bool) -> Value {
        self.json_in(with_text, None)
    }

    /// With the configs' tables already read, for a list of them.
    pub fn json_in(&self, with_text: bool, raws: Option<(&Value, &Value)>) -> Value {
        let used = match (self.kind, raws) {
            ("guide", Some((r, b))) => used_in(&self.path, r, b),
            ("guide", None) => used_by(&self.path),
            _ => Vec::new(),
        };
        let mut v = json!({
            "id": self.id, "kind": self.kind, "protocol": self.protocol, "title": self.title, "about": self.about,
            "builtin": self.builtin.is_some(), "overridden": self.overridden(), "path": crate::paths::tilde(&self.path.display().to_string()),
            "used_by": used,
        });
        if with_text {
            let text = self.text();
            v["hash"] = json!(sha256_hex(&text));
            v["text"] = json!(text);
            v["original"] = json!(self.builtin);
        }
        v
    }
}

/// Write a guide or brief with optional compare-and-set on `base` (sha256 of
/// the text the editor loaded).
pub fn save_doc_checked(id: &str, text: &str, base: Option<&str>) -> Result<Doc, SettingsError> {
    let d = match doc(id) {
        Ok(d) => d,
        Err(_) => {
            // A new guide of your own.
            let Some(name) = id.strip_prefix("guide/") else {
                return Err(SettingsError::NotFound(format!("there's no guide or brief {id}")));
            };
            let ok = name.ends_with(".md")
                && name.len() <= 64
                && name.trim_end_matches(".md").chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
                && !name.starts_with('-');
            if !ok {
                return Err(SettingsError::Bad {
                    error: "a guide's name is lowercase letters, digits and dashes, ending in .md, like `api-review.md`".into(),
                    key: Some(id.to_string()),
                });
            }
            Doc { id: id.into(), kind: "guide", protocol: "", title: name.into(), about: String::new(), builtin: None, path: dir().join("guides").join(name) }
        }
    };
    if let Some(want) = base {
        let now_text = d.text();
        let now_hash = sha256_hex(&now_text);
        if want.is_empty() {
            if d.path.exists() || d.builtin.is_some() {
                return Err(SettingsError::DocConflict { error: format!("{} already exists", d.title), hash: now_hash, text: now_text });
            }
        } else if now_hash != want {
            return Err(SettingsError::DocConflict { error: format!("{} changed on disk since you opened it", d.title), hash: now_hash, text: now_text });
        }
    }
    if text.trim().is_empty() {
        return Err(SettingsError::Bad { error: "it's empty: to go back to the built-in one, reset it".into(), key: Some(id.to_string()) });
    }
    if text.len() > 256 * 1024 {
        return Err(SettingsError::Bad { error: "that's over 256 KB".into(), key: Some(id.to_string()) });
    }
    keep(&d.path).map_err(SettingsError::Internal)?;
    write(&d.path, text).map_err(SettingsError::Internal)?;
    doc(id).map_err(SettingsError::Internal)
}

/// Write a guide or brief without a `base` check.
#[allow(dead_code)]
pub fn save_doc(id: &str, text: &str) -> Result<Doc> {
    save_doc_checked(id, text, None).map_err(|e| anyhow!("{e}"))
}

/// Back to the built-in text (yours is kept in `.history/`), or, for a
/// guide of your own, set aside, unless a config still names it.
pub fn reset_doc(id: &str) -> Result<()> {
    let d = doc(id)?;
    if !d.path.exists() {
        bail!("{} is already the built-in one", d.title);
    }
    if d.builtin.is_none() {
        let used = used_by(&d.path);
        if !used.is_empty() {
            bail!("{} is still used by {}: point those elsewhere first", d.title, used.join(", "));
        }
    }
    keep(&d.path)?;
    std::fs::remove_file(&d.path)?;
    Ok(())
}

// ---- Schema (`GET /api/settings/schema`) ----

/// Build the `GET /api/settings/schema` response: every registry entry with its
/// current effective value and source (`settings`, `lua`, `default`, or `db`),
/// expanding pattern entries for each configured repo/team.
pub fn schema(shared: &Shared) -> Value {
    let (set, mut broken) = match load_checked() {
        Ok(s) => (s, None),
        Err(SettingsError::Broken { error, line, column }) => (json!({}), Some(json!({ "file": "settings.json", "error": error, "line": line, "column": column }))),
        Err(e) => (json!({}), Some(json!({ "file": "settings.json", "error": format!("can't read settings.json: {e}"), "line": 0, "column": 0 }))),
    };
    let rp = crate::review::config::path();
    let bp = crate::build::config::path();
    let rraw = if rp.exists() {
        match crate::review::lua::dump(&rp) {
            Ok(v) => v,
            Err(e) => {
                if broken.is_none() {
                    broken = Some(json!({ "file": "review.lua", "error": format!("{e:#}") }));
                }
                Value::Null
            }
        }
    } else {
        Value::Null
    };
    let braw = if bp.exists() {
        match crate::review::lua::dump(&bp) {
            Ok(v) => v,
            Err(e) => {
                if broken.is_none() {
                    broken = Some(json!({ "file": "build.lua", "error": format!("{e:#}") }));
                }
                json!({})
            }
        }
    } else {
        json!({})
    };
    if broken.is_none()
        && rp.exists()
        && let Err(e) = crate::review::config::load()
    {
        broken = Some(json!({ "file": "review.lua", "error": format!("{e:#}") }));
    }
    if broken.is_none()
        && bp.exists()
        && let Err(e) = crate::build::config::load()
    {
        broken = Some(json!({ "file": "build.lua", "error": format!("{e:#}") }));
    }
    let meta = MetaSnap::read(&shared.lock());
    let all_docs = docs();

    // Collect configured repo slugs and Linear team keys across Lua and settings.json.
    let mut review_repos = BTreeSet::new();
    let mut build_repos = BTreeSet::new();
    for slug in rraw["repos"].as_object().into_iter().flatten().map(|(k, _)| k) {
        review_repos.insert(slug.clone());
        build_repos.insert(slug.clone());
    }
    for slug in set["review"]["repos"].as_object().into_iter().flatten().map(|(k, _)| k) {
        review_repos.insert(slug.clone());
        build_repos.insert(slug.clone());
    }
    for slug in braw["repos"].as_object().into_iter().flatten().map(|(k, _)| k) {
        build_repos.insert(slug.clone());
    }
    for slug in set["build"]["repos"].as_object().into_iter().flatten().map(|(k, _)| k) {
        build_repos.insert(slug.clone());
    }
    let mut linear_teams = BTreeSet::new();
    for team in braw["sources"]["linear"]["teams"].as_object().into_iter().flatten().map(|(k, _)| k) {
        linear_teams.insert(team.clone());
    }
    for team in set["build"]["sources"]["linear"]["teams"].as_object().into_iter().flatten().map(|(k, _)| k) {
        linear_teams.insert(team.clone());
    }

    let mut entries = Vec::new();
    for s in REGISTRY {
        if s.is_pattern() {
            // Pattern entry itself, without `value` or `source`.
            entries.push(schema_meta_entry(s, s.key, None));
            let targets: Vec<String> = if s.key.starts_with("build.repos.") {
                build_repos.iter().cloned().collect()
            } else if s.key.starts_with("review.repos.") {
                review_repos.iter().cloned().collect()
            } else if s.key.starts_with("build.sources.linear.teams.") {
                linear_teams.iter().cloned().collect()
            } else {
                Vec::new()
            };
            for arg in targets {
                let concrete = s.expand(&arg);
                let (val, src) = value_and_source_for_setting(s, Some(&arg), &set, &rraw, &braw, &meta, &all_docs);
                let mut e = schema_meta_entry(s, &concrete, None);
                e["value"] = val;
                e["source"] = json!(src);
                entries.push(e);
            }
        } else {
            let dyn_default = (s.key == "runtime").then(|| json!(crate::runtime::default_spawn_kind().name()));
            let (val, src) = value_and_source_for_setting(s, None, &set, &rraw, &braw, &meta, &all_docs);
            let mut e = schema_meta_entry(s, s.key, dyn_default);
            e["value"] = val;
            e["source"] = json!(src);
            entries.push(e);
        }
    }

    let mut out = json!({
        "version": meta.version,
        "settings": entries,
    });
    if let Some(b) = broken {
        out["broken"] = b;
    }
    out
}

fn schema_meta_entry(s: &Setting, key: &str, default_override: Option<Value>) -> Value {
    json!({
        "key": key,
        "section": s.section,
        "label": s.label,
        "help": s.help,
        "type": s.kind.type_json(),
        "default": default_override.or_else(|| s.default_value()).unwrap_or(Value::Null),
        "access": s.access.as_str(),
        "restart": s.restart,
    })
}

fn value_and_source_for_setting(s: &Setting, cap: Option<&str>, set: &Value, rraw: &Value, braw: &Value, meta: &MetaSnap, all_docs: &[Doc]) -> (Value, &'static str) {
    match s.store {
        Store::Meta(_) => meta.value_and_source(s.key).unwrap_or((Value::Null, "default")),
        Store::Doc => {
            let family: Vec<&Doc> = all_docs
                .iter()
                .filter(|d| match s.key {
                    "docs.guides" => d.kind == "guide",
                    "docs.briefs.build" => d.kind == "brief" && d.protocol == "build",
                    "docs.briefs.review" => d.kind == "brief" && d.protocol == "review",
                    _ => false,
                })
                .collect();
            let any_custom = family.iter().any(|d| d.path.exists());
            let ids: Vec<&str> = family.iter().map(|d| d.id.as_str()).collect();
            (json!(ids), if any_custom { "settings" } else { "default" })
        }
        Store::Settings => {
            if s.key == "runtime" {
                if let Some(r) = set["runtime"].as_str().and_then(crate::runtime::Kind::parse) {
                    return (json!(r.name()), "settings");
                }
                return (json!(crate::runtime::default_spawn_kind().name()), "default");
            }
            if s.key == "prices" {
                if let Some(o) = set.get("prices").filter(|v| !v.is_null()) {
                    return (o.clone(), "settings");
                }
                return (json!({}), "default");
            }
            let segs = setting_segments(s.key, cap);
            let set_val = lookup_segments(set, &segs);
            let lua_val = match segs.first().map(String::as_str) {
                Some("build") => {
                    let b_val = lookup_segments(braw, &segs[1..]);
                    // Build inherits `repos.<slug>.checkout` and `.notes` from review.lua.
                    if b_val.is_none() && segs.len() == 4 && segs[1] == "repos" && matches!(segs[3].as_str(), "checkout" | "notes") {
                        lookup_segments(rraw, &segs[1..])
                    } else {
                        b_val
                    }
                }
                Some("review") => lookup_segments(rraw, &segs[1..]),
                _ => None,
            };

            // Special case: `build.gates` merges partial overrides over Lua over defaults.
            if s.key == "build.gates" {
                let mut merged = s.default_value().unwrap_or_else(|| json!({}));
                if let Some(lv) = lua_val {
                    merge_gates(&mut merged, lv);
                }
                if let Some(sv) = set_val {
                    merge_gates(&mut merged, sv);
                }
                let src = if set_val.is_some() {
                    "settings"
                } else if lua_val.is_some() {
                    "lua"
                } else {
                    "default"
                };
                return (merged, src);
            }

            if let Some(sv) = set_val {
                return (normalize_schema_value(s.key, sv), "settings");
            }
            if let Some(lv) = lua_val {
                return (normalize_schema_value(s.key, lv), "lua");
            }
            (s.default_value().unwrap_or(Value::Null), "default")
        }
    }
}

fn normalize_schema_value(key: &str, v: &Value) -> Value {
    if key.ends_with(".plan") && v == &Value::Bool(false) {
        return json!("off");
    }
    v.clone()
}

fn merge_gates(base: &mut Value, over: &Value) {
    let Some(dst) = base.as_object_mut() else { return };
    for (k, v) in over.as_object().into_iter().flatten() {
        match v {
            Value::String(s) => {
                dst.insert(k.clone(), json!(s));
            }
            Value::Object(o) if k == "start" => {
                if let Some(l) = o.get("label").and_then(Value::as_str) {
                    dst.insert("start".into(), json!(l));
                }
                if let Some(c) = o.get("cycle").and_then(Value::as_str) {
                    dst.insert("start_cycle".into(), json!(c));
                }
            }
            _ => {}
        }
    }
}

fn setting_segments(pattern: &str, cap: Option<&str>) -> Vec<String> {
    pattern.split('.').map(|seg| if seg == "*" { cap.unwrap_or("*").to_string() } else { seg.to_string() }).collect()
}

fn lookup_segments<'a>(root: &'a Value, segs: &[String]) -> Option<&'a Value> {
    let mut cur = root;
    for seg in segs {
        cur = cur.as_object()?.get(seg)?;
    }
    (!cur.is_null()).then_some(cur)
}

/// Resolve the current effective value for any key used in `expect`, including
/// subkeys like `build.gates.push` or `prices.anthropic.Opus`.
fn effective_value_for_key(key: &str, set: &Value, rraw: &Value, braw: &Value, meta: &MetaSnap) -> Value {
    if let Some((s, cap)) = registry::find(key) {
        let (v, _) = value_and_source_for_setting(s, cap.as_deref(), set, rraw, braw, meta, &[]);
        return v;
    }
    if let Some(gate) = key.strip_prefix("build.gates.") {
        let (s, _) = registry::find("build.gates").expect("build.gates in registry");
        let (gates, _) = value_and_source_for_setting(s, None, set, rraw, braw, meta, &[]);
        return gates.get(gate).cloned().unwrap_or(Value::Null);
    }
    let segs: Vec<String> = key.split('.').map(str::to_string).collect();
    if let Some(v) = lookup_segments(set, &segs) {
        return v.clone();
    }
    if segs.first().map(String::as_str) == Some("build")
        && let Some(v) = lookup_segments(braw, &segs[1..])
    {
        return v.clone();
    }
    if segs.first().map(String::as_str) == Some("review")
        && let Some(v) = lookup_segments(rraw, &segs[1..])
    {
        return v.clone();
    }
    Value::Null
}

// ---- What Settings shows (`GET /api/settings`) ----

fn app(agent: &str) -> &'static str {
    match agent {
        "codex" => "Codex",
        "agy" => "Antigravity",
        "pi" => "Pi",
        _ => "Claude Code",
    }
}

fn and(items: &[String]) -> String {
    match items.len() {
        0 => String::new(),
        1 => items[0].clone(),
        2 => format!("{} and {}", items[0], items[1]),
        n => format!("{}, and {}", items[..n - 1].join(", "), items[n - 1]),
    }
}

fn or(items: &[String]) -> String {
    match items.len() {
        0 => String::new(),
        1 => items[0].clone(),
        n => format!("{} or {}", items[..n - 1].join(", "), items[n - 1]),
    }
}

/// What each gate means, asked and not.
pub const GATES: [(&str, &str, &str, &str); 7] = [
    ("start", "Start", "Ask before a labeled issue starts a Build", "Start a Build when an issue gets the label"),
    ("start_cycle", "Active cycle", "Ask whether to Build an issue that enters your active cycle", "Build issues that enter your active cycle"),
    ("plan", "Plan", "Ask you to approve the plan before building", "Build as soon as the plan is written"),
    ("preview", "Preview", "Ask you to look at a running preview before the PR opens", "Skip the preview"),
    ("open", "Open PR", "Ask before opening the PR", "Open the PR when the checks pass"),
    ("address", "Address", "Ask before addressing new review comments", "Address new review comments as they come"),
    ("push", "Push", "Ask before pushing a round and posting its replies", "Push rounds and post replies when they're checked"),
];

/// The standing orders, as sentences: what starts a protocol, and how it runs.
pub fn orders(core: &crate::hub::Core, b: Option<&crate::build::config::Config>, r: Option<&crate::review::config::Config>) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(r) = r {
        let repos: Vec<String> = r.repos.keys().cloned().collect();
        let reviewers: Vec<String> = {
            let mut v: Vec<String> = Vec::new();
            for x in &r.reviewers {
                let a = app(&x.agent).to_string();
                if !v.contains(&a) {
                    v.push(a);
                }
            }
            v
        };
        let post = crate::review::post_for(core, r, None);
        let on = crate::review::enabled(core);
        out.push(json!({
            "protocol": "review", "on": on, "paused": on && crate::review::paused(core),
            "text": format!(
                "When a PR in {} requests you, Review it with {}{}, check with {}, and {}.",
                or(&repos),
                and(&reviewers),
                if r.reviewers.len() > reviewers.len() { format!(" ({} reviewers)", r.reviewers.len()) } else { String::new() },
                app(&r.checker),
                post.order()
            ),
        }));
        // A repo that posts its own way, unless `wh review post-mode` set one way for all.
        if crate::review::post_override(core).is_none() {
            for (slug, p) in r.repos.iter().filter_map(|(slug, x)| x.post.as_ref().filter(|p| **p != r.post).map(|p| (slug, p))) {
                out.push(json!({ "protocol": "review", "on": on, "paused": on && crate::review::paused(core), "text": format!("In {slug}, a checked review {}.", p.outcome()) }));
            }
        }
    }
    if let Some(b) = b {
        let asked: Vec<String> = ["plan", "preview", "open", "address", "push"].iter().filter(|g| b.gate(g) == "ask").map(|g| g.to_string()).collect();
        let how = format!(
            "Build it with {}, check with {}{}, and {}",
            app(&b.builder.agent),
            app(&b.checker.agent),
            if b.prereview.is_empty() {
                String::new()
            } else {
                format!(", have {} review it blind first", and(&b.prereview.iter().map(|p| app(&p.agent).to_string()).collect::<Vec<_>>()))
            },
            if asked.is_empty() { "never stop to ask you".to_string() } else { format!("ask you at {}", and(&asked)) }
        );
        let paused = core.store.meta_get("build.paused").ok().flatten().as_deref() == Some("1");
        if let Some(l) = &b.github_label {
            let repos: Vec<String> = b.repos.keys().cloned().collect();
            out.push(json!({ "protocol": "build", "on": true, "paused": paused, "text": format!("When an issue in {} assigned to you is labeled `{l}`, {}.", or(&repos), how) }));
        }
        if let Some(l) = &b.linear {
            let teams: Vec<String> = l.teams.iter().map(|(t, r)| format!("{t} (into {r})")).collect();
            if let Some(label) = &l.label {
                let start = if b.gate("start") == "ask" { "ask whether to start it, then " } else { "" };
                out.push(json!({ "protocol": "build", "on": true, "paused": paused, "text": format!("When a {} issue assigned to you is labeled `{label}`, {start}{}.", or(&teams), how.replacen("Build", "build", 1)) }));
            }
            if l.cycle {
                let start = if b.gate("start_cycle") == "ask" { "ask you whether to start it" } else { "Build it" };
                out.push(
                    json!({ "protocol": "build", "on": true, "paused": paused, "text": format!("When a {} issue assigned to you enters your active cycle, {start}.", or(&teams)) }),
                );
            }
        }
        out.push(json!({ "protocol": "build", "on": true, "paused": paused, "text": format!("When you start a Build, {}.", how.replacen("Build", "build", 1)) }));
        for (slug, repo) in &b.repos {
            if repo.checks.is_empty() {
                continue;
            }
            let req: Vec<String> = repo.checks.iter().filter(|c| c.required).map(|c| format!("`{}`", c.name)).collect();
            let opt: Vec<String> = repo.checks.iter().filter(|c| !c.required).map(|c| format!("`{}`", c.name)).collect();
            let mut text = format!(
                "Before a PR in {slug} opens or a round pushes, run {} at that commit myself",
                and(&repo.checks.iter().map(|c| format!("`{}`", c.name)).collect::<Vec<_>>())
            );
            if !req.is_empty() {
                text.push_str(&format!(", and hold it until {} pass{}", and(&req), if req.len() == 1 { "es" } else { "" }));
            }
            if !opt.is_empty() {
                text.push_str(&format!(" ({} only inform)", and(&opt)));
            }
            text.push('.');
            out.push(json!({ "protocol": "verify", "on": true, "paused": false, "text": text }));
        }
    }
    out
}

/// Everything Settings shows (`GET /api/settings`, keeping its existing shape
/// plus `version`).
pub fn view(
    core: &crate::hub::Core,
    b: std::result::Result<std::sync::Arc<crate::build::config::Config>, String>,
    r: std::result::Result<std::sync::Arc<crate::review::config::Config>, String>,
) -> Value {
    let (set, set_error) = match load() {
        Ok(s) => (s, None),
        Err(e) => (json!({}), Some(format!("{e:#}"))),
    };
    let build = match &b {
        Ok(c) => json!({
            "gates": GATES.iter().map(|(k, label, ask, auto)| json!({ "key": k, "label": label, "value": c.gate(k), "ask": ask, "auto": auto })).collect::<Vec<_>>(),
            "builder": c.builder.agent, "checker": c.checker.agent,
            "prereview": c.prereview.iter().map(|p| p.agent.clone()).collect::<Vec<_>>(), "prereview_loops": c.prereview_loops,
            "fix_loops": c.fix_loops, "max_tasks": c.max_tasks, "update": c.update,
            "pr": { "draft": c.pr_draft, "reviewers": c.pr_reviewers },
            "github_label": c.github_label,
            "linear": c.linear.as_ref().map(|l| json!({ "teams": l.teams, "label": l.label, "cycle": l.cycle, "skip_label": l.skip_label })),
            "guides": { "plan_format": c.raw["guides"]["plan_format"], "pr_style": c.raw["guides"]["pr_style"] },
            "repos": c.repos.iter().map(|(slug, r)| (slug.clone(), json!({
                "checkout": crate::paths::tilde(&r.checkout.display().to_string()), "notes": r.notes, "base": r.base, "plan": r.plan,
                "checks": r.checks.iter().map(|k| json!({ "name": k.name, "run": k.run, "required": k.required, "timeout": k.timeout })).collect::<Vec<_>>(),
            }))).collect::<Map<String, Value>>(),
        }),
        Err(_) => Value::Null,
    };
    let review = match &r {
        Ok(c) => json!({
            "reviewers": c.reviewers.iter().map(|x| json!({ "name": x.name, "agent": x.agent })).collect::<Vec<_>>(),
            "checker": c.checker, "post": crate::review::post_mode(core, c, None), "max_rounds": c.max_rounds,
            "post_rule": c.post.json(), "post_override": crate::review::post_override(core).map(|p| p.kind()),
            "enabled": crate::review::enabled(core),
            "guides": c.raw["guides"].clone(),
            "repos": c.repos.iter().map(|(slug, x)| (slug.clone(), json!({
                "checkout": crate::paths::tilde(&x.checkout.display().to_string()), "notes": x.notes, "guides": c.raw["repos"][slug]["guides"].clone(),
                "post": x.post.as_ref().map(|p| p.json()),
            }))).collect::<Map<String, Value>>(),
        }),
        Err(_) => Value::Null,
    };
    let tilde = |p: PathBuf| crate::paths::tilde(&p.display().to_string());
    // The configs as loaded (Settings laid over the Lua), read once for
    // every guide's "used by".
    let rr = r.as_ref().map(|c| c.raw.clone()).unwrap_or_default();
    let br = b.as_ref().map(|c| c.raw.clone()).unwrap_or_default();
    let doc_list: Vec<Value> = docs().iter().map(|d| d.json_in(false, Some((&rr, &br)))).collect();
    json!({
        "version": core.settings_version,
        "file": tilde(path()),
        "set": set,
        "set_error": set_error,
        "build": { "lua": tilde(crate::build::config::path()), "lua_exists": crate::build::config::path().exists(), "error": b.as_ref().err(), "config": build },
        "review": { "lua": tilde(crate::review::config::path()), "lua_exists": crate::review::config::path().exists(), "error": r.as_ref().err(), "config": review },
        "orders": orders(core, b.as_deref().ok(), r.as_deref().ok()),
        // Where new agents open, and every runtime with whether it's followed.
        "runtime": { "value": crate::runtime::spawn_kind(), "env": std::env::var("WH_RUNTIME").ok(), "runtimes": crate::runtime::status(&core.mirror) },
        "docs": doc_list,
        "history": tilde(dir().join(".history")),
    })
}

#[cfg(test)]
pub(crate) static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod tests {
    use super::*;

    struct EnvGuard {
        prev: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvGuard {
        fn set(vars: &[(&'static str, Option<&Path>)]) -> Self {
            let mut prev = Vec::new();
            for (k, v) in vars {
                prev.push((*k, std::env::var_os(k)));
                // SAFETY: guarded by `ENV_LOCK` across every test that reads/writes these vars.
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
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-set-{name}-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        std::fs::create_dir_all(dir.0.join("cfg")).unwrap();
        std::fs::create_dir_all(dir.0.join("repo/.git")).unwrap();
        let cfg_dir = dir.0.join("cfg");
        let settings_file = cfg_dir.join("settings.json");
        let review_lua = cfg_dir.join("review.lua");
        let build_lua = cfg_dir.join("build.lua");
        let repo_path = dir.0.join("repo");
        std::fs::write(
            &review_lua,
            format!("return {{ repos = {{ [\"acme/api\"] = {{ checkout = {:?}, notes = \"from lua\" }} }}, max_rounds = 3, post = \"ask\" }}\n", repo_path.display().to_string()),
        )
        .unwrap();
        let guard =
            EnvGuard::set(&[("WH_CONFIG", Some(&cfg_dir)), ("WH_SETTINGS", Some(&settings_file)), ("WH_REVIEW_CONFIG", Some(&review_lua)), ("WH_BUILD_CONFIG", Some(&build_lua))]);
        let store = crate::store::Store::open(&dir.0.join("wh.db")).unwrap();
        let keys = crate::record::Keyring::open(&dir.0.join("keys")).unwrap();
        let core = crate::hub::Core::new(store, keys, "you").unwrap();
        (dir, Shared::new(core), guard)
    }

    #[test]
    fn settings_lay_over_lua_and_null_removes() {
        let mut raw = json!({ "gates": { "plan": "ask", "open": "ask" }, "repos": { "o/a": { "notes": "x", "checkout": "/c" } }, "effort": { "$fn": "f" } });
        merge(&mut raw, &json!({ "gates": { "open": "auto" }, "repos": { "o/a": { "notes": null } }, "effort": { "plan": "high" } }));
        assert_eq!(raw["gates"], json!({ "plan": "ask", "open": "auto" }));
        assert_eq!(raw["repos"]["o/a"], json!({ "checkout": "/c" }));
        assert_eq!(raw["effort"], json!({ "plan": "high" }), "a function is replaced whole");
        let mut lua = json!({ "repos": { "o/a": { "checkout": "/c" } } });
        lay(&mut lua, &Value::Null);
        lay(&mut lua, &json!({}));
        assert_eq!(lua, json!({ "repos": { "o/a": { "checkout": "/c" } } }));
        let mut t = json!({ "build": { "repos": { "o/a": {} } } });
        prune(&mut t);
        assert_eq!(t, json!({}));
    }

    #[test]
    fn prices_are_checked_only_when_a_change_touches_them() {
        let bad = json!({ "prices": { "anthropic": { "Opus 5.5": { "input": -1 } } }, "runtime": "rex" });
        assert!(check_prices(&json!({ "runtime": "herdr" }), &bad).is_ok());
        let err = check_prices(&json!({ "prices": { "anthropic": { "Sonnet 5.5": { "input": 2 } } } }), &bad).unwrap_err().to_string();
        assert!(err.starts_with("prices: prices.anthropic[\"Opus 5.5\"].input is dollars per million tokens"), "{err}");
        let fine = json!({ "prices": { "anthropic": { "Opus 5.5": { "cache_write_1h": 8 } } } });
        assert!(check_prices(&fine, &fine).is_ok());
        assert!(check_prices(&json!({ "prices": { "anthropic": { "Opus 5.5": null } } }), &json!({})).is_ok());
    }

    #[test]
    fn settings_change_only_what_isnt_code() {
        let ok = registry::validate_patch(
            json!({
                "build": { "gates": { "open": "auto" }, "repos": { "o/a": { "notes": "n", "checks": { "test": "cargo test" } } } },
                "review": { "repos": { "o/a": { "guides": { "review": "~/x.md" }, "post": "auto" } }, "post": { "auto": { "verdict": "approve" } } },
            })
            .as_object()
            .unwrap(),
        );
        assert!(ok.is_ok(), "{ok:?}");

        for bad_patch in [
            json!({ "build": { "agents": { "claude": { "program": "/bin/sh" } } } }),
            json!({ "build": { "path": ["/tmp"] } }),
            json!({ "build": { "wall": { "mcp": true } } }),
            json!({ "review": { "effort": { "review": "high" } } }),
        ] {
            let err = registry::validate_patch(bad_patch.as_object().unwrap()).unwrap_err();
            assert!(matches!(err, SettingsError::Bad { .. }), "expected Bad for {bad_patch}, got {err:?}");
        }
    }

    #[test]
    fn a_posting_rule_is_replaced_whole() {
        let mut raw =
            json!({ "post": { "auto": { "merge_risk": "low", "max_lines": 400 } }, "repos": { "o/a": { "checkout": "/c", "post": { "auto": { "verdict": "approve" } } } } });
        lay(&mut raw, &json!({ "post": { "auto": { "verdict": "approve" } }, "repos": { "o/a": { "post": { "auto": { "labels": ["safe"] } } } } }));
        assert_eq!(raw["post"], json!({ "auto": { "verdict": "approve" } }));
        assert_eq!(raw["repos"]["o/a"], json!({ "checkout": "/c", "post": { "auto": { "labels": ["safe"] } } }));
        let mut raw = json!({ "post": { "auto": { "verdict": "approve" } } });
        lay(&mut raw, &json!({ "max_rounds": 2 }));
        assert_eq!(raw["post"], json!({ "auto": { "verdict": "approve" } }));
    }

    #[test]
    fn broken_settings_json_is_never_overwritten_and_schema_reports_line_column() {
        let _lock = ENV_LOCK.blocking_lock();
        let (_dir, shared, _env) = test_env("parse-guard");
        let broken_text = "{\n  \"review\": {\n    \"max_rounds\": 4\n  }\n  \"build\": {}\n}\n";
        std::fs::write(path(), broken_text).unwrap();

        let err = apply_change(&shared, &json!({ "build": { "fix_loops": 3 } })).unwrap_err();
        match err {
            SettingsError::Broken { error, line, column } => {
                assert!(error.contains("settings.json doesn't parse"), "{error}");
                assert_eq!(line, 5, "expected error on line 5, got {line} ({error})");
                assert!(column >= 1, "expected column >= 1, got {column}");
            }
            other => panic!("expected Broken 422, got {other:?}"),
        }
        // The broken file must be completely untouched.
        assert_eq!(std::fs::read_to_string(path()).unwrap(), broken_text);

        // Schema still answers and carries `broken`.
        let sch = schema(&shared);
        assert_eq!(sch["broken"]["line"], json!(5));
        assert!(sch["broken"]["column"].as_u64().unwrap() >= 1);
        assert!(sch["settings"].as_array().is_some_and(|a| !a.is_empty()));
    }

    #[test]
    fn compare_and_set_allows_distinct_keys_and_rejects_conflicting_key() {
        let _lock = ENV_LOCK.blocking_lock();
        let (_dir, shared, _env) = test_env("cas");

        // Initial effective values: review.max_rounds = 3 (lua), build.fix_loops = 2 (default).
        let r1 = apply_change(&shared, &json!({ "review": { "max_rounds": 5 }, "expect": { "review.max_rounds": 3 } })).unwrap();
        assert_eq!(r1.version, 2);

        // Different key with its own expect succeeds without conflict.
        let r2 = apply_change(&shared, &json!({ "build": { "fix_loops": 4 }, "expect": { "build.fix_loops": 2 } })).unwrap();
        assert_eq!(r2.version, 3);

        // Same key with stale expect (3 instead of 5) fails with 409 carrying `now: 5` and `version: 3`.
        let err = apply_change(&shared, &json!({ "review": { "max_rounds": 6 }, "expect": { "review.max_rounds": 3 } })).unwrap_err();
        match err {
            SettingsError::Conflict { error, conflicts, version } => {
                assert!(error.contains("review.max_rounds changed to 5"), "{error}");
                assert_eq!(conflicts, vec![Conflict { key: "review.max_rounds".into(), now: json!(5) }]);
                assert_eq!(version, 3);
            }
            other => panic!("expected Conflict 409, got {other:?}"),
        }

        // Value on disk is still 5 (not 6).
        let saved = load_checked().unwrap();
        assert_eq!(saved["review"]["max_rounds"], json!(5));
        assert_eq!(saved["build"]["fix_loops"], json!(4));
    }

    #[test]
    fn doc_save_enforces_base_sha256_and_returns_current_on_conflict() {
        let _lock = ENV_LOCK.blocking_lock();
        let (_dir, _shared, _env) = test_env("doc-cas");

        let d0 = doc("guide/pr-style.md").unwrap();
        let h0 = d0.hash();
        let d1 = save_doc_checked("guide/pr-style.md", "# PR style\n\nFirst edit.\n", Some(&h0)).unwrap();
        let h1 = d1.hash();
        assert_ne!(h0, h1);
        assert_eq!(d1.json(true)["hash"], json!(h1));

        // Saving again with the stale hash `h0` must 409 with `hash: h1` and the current text.
        let err = save_doc_checked("guide/pr-style.md", "# PR style\n\nStale edit.\n", Some(&h0)).unwrap_err();
        match err {
            SettingsError::DocConflict { hash, text, .. } => {
                assert_eq!(hash, h1);
                assert_eq!(text, "# PR style\n\nFirst edit.\n");
            }
            other => panic!("expected DocConflict 409, got {other:?}"),
        }

        // Creating a brand-new guide with `base: ""` succeeds once, then 409s with the existing text.
        let g1 = save_doc_checked("guide/new-rules.md", "# New rules\n", Some("")).unwrap();
        let gh = g1.hash();
        let err = save_doc_checked("guide/new-rules.md", "# Racing rules\n", Some("")).unwrap_err();
        match err {
            SettingsError::DocConflict { hash, text, .. } => {
                assert_eq!(hash, gh);
                assert_eq!(text, "# New rules\n");
            }
            other => panic!("expected DocConflict 409 on duplicate create, got {other:?}"),
        }
    }

    #[test]
    fn history_lists_reads_restores_and_refuses_traversal() {
        let _lock = ENV_LOCK.blocking_lock();
        let (_dir, shared, _env) = test_env("history");

        // First save creates settings.json; second save backs up the first in .history/.
        apply_change(&shared, &json!({ "build": { "fix_loops": 3 } })).unwrap();
        apply_change(&shared, &json!({ "build": { "fix_loops": 6 } })).unwrap();

        let entries = history::list(Some("settings.json")).unwrap();
        assert_eq!(entries.len(), 1, "expected 1 backup, got {entries:?}");
        assert_eq!(entries[0].file, "settings.json");
        let old_text = history::read(&entries[0].id).unwrap();
        assert!(old_text.contains("\"fix_loops\": 3"), "{old_text}");

        // Restore with wrong base must 409.
        let err = history::restore(&entries[0].id, Some("0000")).unwrap_err();
        assert!(matches!(err, SettingsError::DocConflict { .. }), "expected 409, got {err:?}");

        // Restore with current hash restores fix_loops = 3 and keeps fix_loops = 6 in history.
        let cur_hash = sha256_hex(&std::fs::read_to_string(path()).unwrap());
        let restored = history::restore(&entries[0].id, Some(&cur_hash)).unwrap();
        assert_eq!(restored.file, "settings.json");
        assert_eq!(load_checked().unwrap()["build"]["fix_loops"], json!(3));
        assert_eq!(history::list(Some("settings.json")).unwrap().len(), 2);

        // Path traversal must be refused cleanly.
        for bad in ["../settings.json", "/etc/passwd", "guides/../../settings.json", "a\\b", ""] {
            let err = history::read(bad).unwrap_err();
            assert!(matches!(err, SettingsError::Bad { .. }), "expected Bad for {bad:?}, got {err:?}");
            let err = history::restore(bad, None).unwrap_err();
            assert!(matches!(err, SettingsError::Bad { .. }), "expected Bad restore for {bad:?}, got {err:?}");
        }
    }

    #[test]
    fn meta_toggles_work_through_settings_and_direct_helper_equally() {
        let _lock = ENV_LOCK.blocking_lock();
        let (_dir, shared, _env) = test_env("meta");

        // Pause via POST /api/settings path.
        let out = apply_change(&shared, &json!({ "build": { "paused": true }, "expect": { "build.paused": false } })).unwrap();
        assert_eq!(out.changed, vec!["build.paused"]);
        assert_eq!(shared.lock().store.meta_get("build.paused").unwrap().as_deref(), Some("1"));
        assert!(!path().exists(), "meta toggle must not write settings.json");

        // Unpause via shared apply_meta (what /api/build/settings calls).
        let changed = apply_meta(&shared, &MetaChange { build_paused: Some(false), ..Default::default() }).unwrap();
        assert_eq!(changed, vec!["build.paused"]);
        assert_eq!(shared.lock().store.meta_get("build.paused").unwrap().as_deref(), Some("0"));

        // Setting review.post_override to "ask", then saving review.post clears the override.
        apply_change(&shared, &json!({ "review": { "post_override": "ask" } })).unwrap();
        assert_eq!(shared.lock().store.meta_get("review.post").unwrap().as_deref(), Some("ask"));
        let out = apply_change(&shared, &json!({ "review": { "post": "auto" } })).unwrap();
        assert!(out.changed.contains(&"review.post".to_string()));
        assert!(out.changed.contains(&"review.post_override".to_string()));
        assert_eq!(shared.lock().store.meta_get("review.post").unwrap().as_deref(), Some(""));
    }

    #[test]
    fn schema_expands_patterns_and_reports_sources() {
        let _lock = ENV_LOCK.blocking_lock();
        let (_dir, shared, _env) = test_env("schema");

        apply_change(&shared, &json!({ "review": { "max_rounds": 4 } })).unwrap();
        let sch = schema(&shared);
        let list = sch["settings"].as_array().unwrap();

        let mr = list.iter().find(|x| x["key"] == "review.max_rounds").unwrap();
        assert_eq!(mr["value"], json!(4));
        assert_eq!(mr["source"], json!("settings"));
        assert_eq!(mr["type"], json!({ "kind": "int", "min": 1, "max": 10 }));

        // Pattern entry has no value; expanded entry has value from lua.
        let pat = list.iter().find(|x| x["key"] == "review.repos.*.notes").unwrap();
        assert!(pat.get("value").is_none());
        let concrete = list.iter().find(|x| x["key"] == "review.repos.acme/api.notes").unwrap();
        assert_eq!(concrete["value"], json!("from lua"));
        assert_eq!(concrete["source"], json!("lua"));
    }
}
