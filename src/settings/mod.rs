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

pub mod docgen;
pub mod history;
pub mod migrate;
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
    Forbidden(String),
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
            | SettingsError::Forbidden(error)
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

/// Read one setting path from `settings.json`, returning `None` if missing,
/// null, or unparseable. Used by runtime modules (memory, notify, linear) as a
/// fallback when their environment variable isn't set.
pub fn get_setting(path_segs: &[&str]) -> Option<Value> {
    let raw = std::fs::read_to_string(path()).ok()?;
    let mut cur: Value = serde_json::from_str(&raw).ok()?;
    for seg in path_segs {
        cur = cur.as_object()?.get(*seg)?.clone();
    }
    (!cur.is_null()).then_some(cur)
}

/// Resolve `ui.desktop`, `ui.phone`, and `ui.views` from a parsed
/// `settings.json` object, filling missing or invalid entries from the
/// registry defaults.
pub fn ui_prefs_from(set: &Value) -> Value {
    let mut desktop = Map::new();
    let mut phone = Map::new();
    let mut views = json!([]);
    for s in REGISTRY {
        if !s.key.starts_with("ui.") {
            continue;
        }
        let segs: Vec<String> = s.key.split('.').map(str::to_string).collect();
        let raw = lookup_segments(set, &segs);
        let resolved = match raw {
            Some(v) if s.kind.validate(s.key, v).is_ok() => v.clone(),
            _ => s.default_value().unwrap_or(Value::Null),
        };
        if let Some(field) = s.key.strip_prefix("ui.desktop.") {
            desktop.insert(field.to_string(), resolved);
        } else if let Some(field) = s.key.strip_prefix("ui.phone.") {
            phone.insert(field.to_string(), resolved);
        } else if s.key == "ui.views" {
            views = resolved;
        }
    }
    json!({
        "desktop": Value::Object(desktop),
        "phone": Value::Object(phone),
        "views": views,
    })
}

pub fn mtime() -> Option<std::time::SystemTime> {
    std::fs::metadata(path()).and_then(|m| m.modified()).ok()
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    let sum = sha2::Sha256::digest(bytes);
    let mut out = String::with_capacity(sum.len() * 2);
    for b in sum {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn sha256_hex(text: &str) -> String {
    sha256_bytes(text.as_bytes())
}

/// Ensure `p` stays inside Wheelhouse's canonical config directory.
/// Symlinks (including a symlinked `~/.config/wheelhouse` from stow or a
/// dotfile manager, or in-root symlinks) are allowed as long as their
/// canonical target stays inside the canonical config root. Escaping or broken
/// symlinks are rejected.
pub(crate) fn ensure_inside_config_dir(p: &Path) -> Result<(), SettingsError> {
    let root = dir();
    let rel = p.strip_prefix(&root).map_err(|_| SettingsError::Bad { error: "path escapes the config folder".into(), key: None })?;
    for comp in rel.components() {
        if !matches!(comp, std::path::Component::Normal(_)) {
            return Err(SettingsError::Bad { error: "path escapes the config folder".into(), key: None });
        }
    }
    let root_canon = match std::fs::canonicalize(&root) {
        Ok(rc) => Some(rc),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(SettingsError::Bad { error: format!("can't resolve config folder {}: {e}", root.display()), key: None }),
    };
    let mut cur = root.clone();
    for comp in rel.components() {
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => match std::fs::canonicalize(&cur) {
                Ok(cc) => {
                    if let Some(rc) = &root_canon
                        && !cc.starts_with(rc)
                    {
                        return Err(SettingsError::Bad { error: format!("{} escapes the config folder", p.display()), key: None });
                    }
                }
                Err(e) if meta.file_type().is_symlink() => {
                    return Err(SettingsError::Bad { error: format!("{} is a broken symlink: {e}", p.display()), key: None });
                }
                Err(e) => return Err(SettingsError::Internal(e.into())),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(SettingsError::Internal(e.into())),
        }
    }
    Ok(())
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
    load_checked_with_bytes().map(|(v, _)| v)
}

/// Read `settings.json` raw bytes and parse them, keeping the exact bytes read
/// so `apply_change` can detect external hand edits made during validation.
fn load_checked_with_bytes() -> Result<(Value, Option<Vec<u8>>), SettingsError> {
    match std::fs::read(path()) {
        Ok(bytes) => {
            let s = std::str::from_utf8(&bytes).map_err(|e| SettingsError::Broken { error: format!("settings.json isn't UTF-8: {e}"), line: 1, column: 1 })?;
            let v = parse_settings_json(s)?;
            Ok((v, Some(bytes)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((json!({}), None)),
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

/// Outward top-level keys inside `build` or `review` that reach outside the
/// wall and therefore come ONLY from Lua (`build.lua` / `review.lua`), never
/// from `settings.json`.
fn strip_outward(part: &Value) -> Option<Map<String, Value>> {
    let o = part.as_object()?;
    let mut clean = Map::new();
    for (k, v) in o {
        if matches!(k.as_str(), "agents" | "path" | "caches" | "extra_caches" | "wall") {
            continue;
        }
        clean.insert(k.clone(), v.clone());
    }
    (!clean.is_empty()).then_some(clean)
}

/// One part of settings.json over a config's raw table. Nothing set leaves
/// the table as it is. Outward keys (`agents`, `path`, `caches`,
/// `extra_caches`, `wall`) in `settings.json` are ignored so clearing or
/// restoring `settings.json` can never drop a narrowing override or widen
/// what runs outside the wall.
fn lay(raw: &mut Value, part: &Value) {
    let Some(clean) = strip_outward(part) else { return };
    if !raw.is_object() {
        *raw = json!({});
    }
    let clean_val = Value::Object(clean);
    whole(raw, &clean_val);
    merge(raw, &clean_val);
}

/// Review's posting rules and effort rules (global and per-repo) are replaced
/// whole, not key by key: a rule's conditions or tiers only make sense together.
pub(crate) fn whole(base: &mut Value, over: &Value) {
    if over.get("post").is_some()
        && let Some(b) = base.as_object_mut()
    {
        b.remove("post");
    }
    if let Some(oe) = over.get("effort").and_then(Value::as_object)
        && let Some(be) = base.get_mut("effort").and_then(Value::as_object_mut)
    {
        for slot in oe.keys() {
            be.remove(slot);
        }
    }
    for (slug, r) in over["repos"].as_object().into_iter().flatten() {
        if r.get("post").is_some()
            && let Some(b) = base.get_mut("repos").and_then(|x| x.get_mut(slug)).and_then(Value::as_object_mut)
        {
            b.remove("post");
        }
        if let Some(oe) = r.get("effort").and_then(Value::as_object)
            && let Some(be) = base.get_mut("repos").and_then(|x| x.get_mut(slug)).and_then(|x| x.get_mut("effort")).and_then(Value::as_object_mut)
        {
            for slot in oe.keys() {
                be.remove(slot);
            }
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

/// Dump only the Lua config files needed (`need_review`, `need_build`),
/// returning `Value::Null` / `{}` for any file not needed or when optional
/// review.lua is broken during a Build-only save.
fn lua_raw_scoped(need_review: bool, need_build: bool) -> Result<(Value, Value)> {
    let rp = crate::review::config::path();
    let bp = crate::build::config::path();
    let r = if need_review {
        if rp.exists() { crate::review::lua::dump(&rp)? } else { Value::Null }
    } else if need_build && rp.exists() {
        // Best-effort: Build inherits repos from review.lua when healthy, but a
        // broken review.lua must not block Build-only saves.
        crate::review::lua::dump(&rp).unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let b = if need_build && bp.exists() { crate::review::lua::dump(&bp)? } else { json!({}) };
    Ok((r, b))
}

fn has_active_repos(v: &Value) -> bool {
    v["repos"].as_object().is_some_and(|o| o.values().any(|r| !r.is_null() && r != &Value::Bool(false)))
}

/// Whether `s` (all of settings.json) loads with the Lua under it.
pub fn check(s: &Value) -> Result<()> {
    check_for_patch(s, s)
}

/// Validate only the protocol(s) touched by `patch` so a broken `review.lua`
/// never blocks Build or top-level (`runtime`, `prices`) saves.
pub(crate) fn check_for_patch(s: &Value, patch: &Value) -> Result<()> {
    if !s["runtime"].is_null() {
        let Some((rt, _)) = registry::find("runtime") else { bail!("runtime missing from registry") };
        rt.kind.validate("runtime", &s["runtime"]).map_err(|e| anyhow!("{e}"))?;
    }
    let touches_review = patch.get("review").is_some();
    let touches_build = patch.get("build").is_some();
    if !touches_review && !touches_build {
        return Ok(());
    }
    let (rraw, braw) = lua_raw_scoped(touches_review, touches_build)?;
    let review = if touches_review {
        if rraw.is_null() {
            if s["review"].as_object().is_some_and(|o| !o.is_empty()) {
                let mut r = json!({});
                lay(&mut r, &s["review"]);
                if !has_active_repos(&r) {
                    bail!("Review needs at least one repo (add one under Repos, or create review.lua)");
                }
                Some(crate::review::config::from_value(crate::review::config::path(), r).context("Review's settings")?)
            } else {
                None
            }
        } else {
            let mut r = rraw;
            lay(&mut r, &s["review"]);
            Some(crate::review::config::from_value(crate::review::config::path(), r).context("Review's settings")?)
        }
    } else if !rraw.is_null() || has_active_repos(&s["review"]) {
        let mut r = if rraw.is_null() { json!({}) } else { rraw };
        lay(&mut r, &s["review"]);
        crate::review::config::from_value(crate::review::config::path(), r).ok()
    } else {
        None
    };
    if touches_build {
        let mut b = braw;
        lay(&mut b, &s["build"]);
        let bp = crate::build::config::path();
        crate::build::config::from_value(bp.exists().then_some(bp), b, review.as_ref()).context("Build's settings")?;
    }
    Ok(())
}

/// A change to `fleet.node` or `fleet.prefix`, as settings.json would be
/// after it: refused when the hub couldn't start under it (one set without
/// the other, or a node id or prefix this store wasn't written under).
/// It takes effect when the hub starts again.
fn check_fleet(shared: &Shared, after: &Value) -> Result<(), SettingsError> {
    let bad = |e: anyhow::Error| SettingsError::Bad { error: format!("{e:#}"), key: Some("fleet".into()) };
    let s = crate::fleet::Settings::from_json(after).map_err(bad)?;
    let recorded = shared.lock().fleet_recorded().map_err(SettingsError::Internal)?;
    crate::fleet::check_change(&s, &recorded).map_err(bad)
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
    if let (Some(b), Some(over)) = (s.get_mut("build"), file_patch.get("build")) {
        whole(b, over);
    }
    merge(&mut s, &file_patch);
    prune(&mut s);
    check_prices(&file_patch, &s).map_err(|e| SettingsError::Bad { error: format!("{e:#}"), key: Some("prices".into()) })?;
    check_for_patch(&s, &file_patch).map_err(|e| SettingsError::Bad { error: format!("{e:#}"), key: None })?;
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
    /// The other Macs were asked first, and this is what their hand-over
    /// gave (`fleet::controllers::prepare_on`): a hub in a fleet turns
    /// Review or Build's intake on only so, and takes it in the same write.
    /// Set by the hub's own code, never from a request's body.
    pub handover: Option<Handover>,
}

/// What turning controllers on takes from the other Mac, by controller.
pub type Handover = std::sync::Arc<Vec<(crate::fleet::controllers::Ctl, crate::fleet::controllers::Taking)>>;

impl MetaChange {
    pub fn is_empty(&self) -> bool {
        self.build_paused.is_none() && self.review_enabled.is_none() && self.review_paused.is_none() && self.review_post.is_none()
    }
}

/// Check preconditions for `MetaChange` without taking the hub lock.
fn check_meta_preconditions(shared: &Shared, change: &MetaChange) -> Result<(), SettingsError> {
    // In a fleet, a controller is turned on only after the other Mac was
    // asked whether it runs it, and its working state taken.
    let (turning, in_fleet) = {
        let core = shared.lock();
        (turns_on(&core, change), core.link.in_fleet())
    };
    for c in turning {
        if in_fleet && !asked_for(change, c) {
            return Err(SettingsError::RuntimeConflict(format!(
                "{} is turned on with {} on a Mac in a fleet: it asks the other Mac first, and takes its working state (docs/fleet.md, \"Controllers on either Mac\")",
                c.name(),
                c.on_cmd()
            )));
        }
    }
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

/// Apply DB meta toggles under `settings_lock` then `Core`'s lock (documented
/// lock order), bumping `settings_version`, emitting the `settings` event, and
/// waking protocol loops. Used by `/api/build/settings` and `/api/review/settings`.
pub fn apply_meta(shared: &Shared, change: &MetaChange) -> Result<Vec<String>, SettingsError> {
    let io_lock = shared.lock().settings_lock.clone();
    let _watch_guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
    check_meta_preconditions(shared, change)?;
    let mut core = shared.lock();
    let changed = write_meta_locked(&mut core, change)?;
    if !changed.is_empty() {
        core.settings_changed(&changed);
        core.live_changed();
    }
    Ok(changed)
}

/// The switches a Settings patch (`POST /api/settings`) turns on, read as
/// [`apply_change`] reads them: a patch that doesn't read turns none on
/// (and is refused there).
pub fn patch_switches(patch: &Value) -> MetaChange {
    let mut out = MetaChange::default();
    let Some(obj) = patch.as_object() else { return out };
    let mut m = obj.clone();
    m.remove("expect");
    let Ok(v) = registry::validate_patch(&m) else { return out };
    for (setting, val) in &v.meta_updates {
        match setting.key {
            "build.paused" => out.build_paused = Some(val.as_bool().unwrap_or(false)),
            "review.enabled" => out.review_enabled = Some(val.as_bool().unwrap_or(false)),
            _ => {}
        }
    }
    out
}

/// Whether `change` carries the other Mac's word on `c`: asked, and its
/// hand-over read, for that controller itself.
fn asked_for(change: &MetaChange, c: crate::fleet::controllers::Ctl) -> bool {
    change.handover.as_ref().is_some_and(|h| h.iter().any(|(hc, _)| *hc == c))
}

/// The controllers `change` turns on that aren't on now: Review off, Build
/// paused, or either yielded to the other Mac.
pub fn turns_on(core: &crate::hub::Core, change: &MetaChange) -> Vec<crate::fleet::controllers::Ctl> {
    use crate::fleet::controllers::Ctl;
    let mut out = Vec::new();
    if change.review_enabled == Some(true) && !crate::fleet::controllers::on(core, Ctl::Review) {
        out.push(Ctl::Review);
    }
    // Resuming Build turns a controller on only where it has an intake: a
    // Mac with none runs its own Builds and takes nothing in.
    if change.build_paused == Some(false) && crate::fleet::controllers::build_configured(core) && !crate::fleet::controllers::on(core, Ctl::Build) {
        out.push(Ctl::Build);
    }
    out
}

fn write_meta_locked(core: &mut crate::hub::Core, change: &MetaChange) -> Result<Vec<String>, SettingsError> {
    let mut changed = Vec::new();
    // When each goes on, kept: the later turn-on runs, if two Macs ever both
    // have it on (fleet::controllers).
    // Checked again under the hub's lock: what turns on is decided here.
    for c in turns_on(core, change) {
        if core.link.in_fleet() && !asked_for(change, c) {
            return Err(SettingsError::RuntimeConflict(format!("{} wasn't turned on: the other Mac wasn't asked about it. Turn it on with {}", c.name(), c.on_cmd())));
        }
    }
    for c in turns_on(core, change) {
        if let Some(h) = &change.handover {
            for (_, t) in h.iter().filter(|(hc, _)| *hc == c) {
                crate::fleet::controllers::import(core, c, t).map_err(SettingsError::Internal)?;
            }
        }
        crate::fleet::controllers::turned_on(core, c).map_err(SettingsError::Internal)?;
    }
    // A switch written (on or off): what it yielded or held for before is
    // past; its next step decides.
    if change.review_enabled.is_some() {
        crate::fleet::controllers::switched(core, crate::fleet::controllers::Ctl::Review).map_err(SettingsError::Internal)?;
    }
    if change.build_paused.is_some() {
        crate::fleet::controllers::switched(core, crate::fleet::controllers::Ctl::Build).map_err(SettingsError::Internal)?;
    }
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
    apply_change_with_hooks(shared, body, || {}, None)
}

/// [`apply_change`] for a change the hub checked with the other Macs first
/// ([`MetaChange::handover`]): one that turns Review or Build's intake on.
pub fn apply_change_checked(shared: &Shared, body: &Value, handover: Handover) -> Result<ChangeOutcome, SettingsError> {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            HANDOVER.with(|c| c.borrow_mut().take());
        }
    }
    HANDOVER.with(|c| *c.borrow_mut() = Some(handover));
    let _reset = Reset;
    apply_change_with_hooks(shared, body, || {}, None)
}

thread_local! {
    /// Set for the length of one [`apply_change_checked`], on its thread.
    static HANDOVER: std::cell::RefCell<Option<Handover>> = const { std::cell::RefCell::new(None) };
}

#[allow(clippy::type_complexity)]
fn apply_change_with_hooks<F: FnOnce()>(
    shared: &Shared,
    body: &Value,
    before_write: F,
    meta_writer: Option<fn(&mut crate::hub::Core, &MetaChange) -> Result<Vec<String>, SettingsError>>,
) -> Result<ChangeOutcome, SettingsError> {
    let io_lock = shared.lock().settings_lock.clone();
    let mut watch_state = io_lock.lock().unwrap_or_else(|e| e.into_inner());

    let Some(obj) = body.as_object() else {
        return Err(SettingsError::Bad { error: "a change is an object: { \"build\": {…}, \"review\": {…} }".into(), key: None });
    };

    // Extract optional `expect` map and validate every key against the registry
    // (+ `build.gates.<gate>`) before touching files or Lua.
    let expect: Option<&Map<String, Value>> = match obj.get("expect") {
        None | Some(Value::Null) => None,
        Some(Value::Object(m)) => Some(m),
        Some(other) => {
            return Err(SettingsError::Bad { error: format!("expect must be an object, not {other}"), key: Some("expect".into()) });
        }
    };
    let mut expect_targets: Vec<(&str, ExpectTarget, &Value)> = Vec::new();
    if let Some(exp) = expect {
        for (k, want) in exp {
            let target = validate_expect_key(k)?;
            expect_targets.push((k.as_str(), target, want));
        }
    }
    let mut patch_map = obj.clone();
    patch_map.remove("expect");

    let validated = registry::validate_patch(&patch_map)?;
    let file_patch = Value::Object(validated.settings_patch);
    let has_file_patch = file_patch.as_object().is_some_and(|m| !m.is_empty());

    // Parse guard: never save over a broken settings.json. Keep the exact raw
    // bytes read so we can detect an external hand edit before renaming.
    let (mut cur_settings, read_bytes) = if has_file_patch || expect.is_some() { load_checked_with_bytes()? } else { (json!({}), None) };
    let orig_settings = cur_settings.clone();

    // Build MetaChange from any `Store::Meta` keys in the patch, plus clearing
    // `review.post_override` whenever `review.post` is changed in settings.json.
    let mut meta_change = MetaChange { handover: HANDOVER.with(|c| c.borrow().clone()), ..Default::default() };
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

    // Compare-and-set check against current effective values. Only dump the
    // Lua file(s) needed by the expected keys, and never guess when a required
    // Lua file fails to load: surface the Lua error as 422 instead of a false 409.
    if !expect_targets.is_empty() {
        let need_review = expect_targets.iter().any(|(k, _, _)| k.starts_with("review."));
        let need_build = expect_targets.iter().any(|(k, _, _)| k.starts_with("build."));
        let (rraw, braw) = lua_raw_scoped(need_review, need_build).map_err(|e| SettingsError::Broken { error: format!("{e:#}"), line: 1, column: 1 })?;
        let meta = MetaSnap::read(&shared.lock());
        let mut conflicts = Vec::new();
        for (k, target, want) in &expect_targets {
            let now = effective_value_for_target(target, &cur_settings, &rraw, &braw, &meta);
            if !values_equal_for_cas(k, &now, want) {
                conflicts.push(Conflict { key: (*k).to_string(), now });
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

    let file_changed: Vec<String> = validated.touched_keys.iter().filter(|k| registry::find(k).is_none_or(|(s, _)| s.store == Store::Settings)).cloned().collect();
    let mut changed = validated.touched_keys;
    if has_file_patch {
        check_checkouts(&file_patch)?;
        if let (Some(r), Some(over)) = (cur_settings.get_mut("review"), file_patch.get("review")) {
            whole(r, over);
        }
        if let (Some(b), Some(over)) = (cur_settings.get_mut("build"), file_patch.get("build")) {
            whole(b, over);
        }
        merge(&mut cur_settings, &file_patch);
        prune(&mut cur_settings);
        check_prices(&file_patch, &cur_settings).map_err(|e| SettingsError::Bad { error: format!("{e:#}"), key: Some("prices".into()) })?;
        check_for_patch(&cur_settings, &file_patch).map_err(|e| SettingsError::Bad { error: format!("{e:#}"), key: None })?;
        if file_patch.get("fleet").is_some() {
            check_fleet(shared, &cur_settings)?;
        }

        // Test hook to simulate an external hand edit during validation.
        before_write();

        // Re-read raw bytes immediately before writing: if an external editor
        // saved settings.json while we were validating, refuse to overwrite it.
        let sp = path();
        let now_bytes = match std::fs::read(&sp) {
            Ok(b) => Some(b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(SettingsError::Internal(e.into())),
        };
        if now_bytes != read_bytes {
            let now_val = match &now_bytes {
                None => json!({}),
                Some(b) => {
                    let s = std::str::from_utf8(b).map_err(|e| SettingsError::Broken { error: format!("settings.json isn't UTF-8: {e}"), line: 1, column: 1 })?;
                    parse_settings_json(s)?
                }
            };
            let drifted = diff_settings_keys(&orig_settings, &now_val);
            let (rraw, braw) = lua_raw_scoped(false, false).unwrap_or((Value::Null, json!({})));
            let meta = MetaSnap::read(&shared.lock());
            let mut conflicts = Vec::new();
            let keys_to_report: Vec<String> = if drifted.is_empty() { vec!["file:settings.json".into()] } else { drifted };
            for k in keys_to_report {
                let now = match validate_expect_key(&k) {
                    Ok(t) => effective_value_for_target(&t, &now_val, &rraw, &braw, &meta),
                    Err(_) => Value::Null,
                };
                conflicts.push(Conflict { key: k, now });
            }
            let msg = conflicts.iter().map(|c| format!("{} changed to {} since you opened it", c.key, short_val(&c.now))).collect::<Vec<_>>().join("; ");
            return Err(SettingsError::Conflict { error: msg, conflicts, version: meta.version });
        }

        // Atomic V22 check under `settings_lock`, right before writing: a v2
        // round that started after the early check in `settings_change` is
        // still caught before `settings.json` changes (r3-3).
        if registry::control_from(&orig_settings) != registry::control_from(&cur_settings) {
            let v22 = crate::control::role::control_change_refusal(&shared.lock(), &orig_settings, &cur_settings);
            if let Some(msg) = v22 {
                return Err(SettingsError::RuntimeConflict(msg));
            }
        }

        keep(&sp).map_err(SettingsError::Internal)?;
        let text = serde_json::to_string_pretty(&cur_settings).map_err(|e| SettingsError::Internal(e.into()))? + "\n";
        write(&sp, &text).map_err(SettingsError::Internal)?;
        watch_state.note_settings_written(cur_settings);
    }

    let linear_refreshed = if has_file_patch && changed.iter().any(|k| k.starts_with("linear.")) { Some(crate::linear::key().is_some()) } else { None };
    if has_file_patch && changed.iter().any(|k| k.starts_with("memory.")) {
        crate::memory_find::reset_llm_cache();
    }

    let touches_non_ui = file_patch.as_object().is_some_and(|m| m.keys().any(|k| k != "ui"));
    let version = {
        let mut core = shared.lock();
        if has_file_patch && touches_non_ui {
            core.build.config = None;
            core.review.config = None;
            core.build.check_now.notify_one();
            core.review.check_now.notify_one();
            if let Some(ready) = linear_refreshed {
                core.linear_ready = ready;
            }
        }
        if !meta_change.is_empty() {
            let write_meta = meta_writer.unwrap_or(write_meta_locked);
            match write_meta(&mut core, &meta_change) {
                Ok(meta_changed) => {
                    for k in meta_changed {
                        if !changed.contains(&k) {
                            changed.push(k);
                        }
                    }
                }
                Err(e) => {
                    // Partial failure: settings.json was already written, so
                    // emit the settings event for what did change before returning the error.
                    if has_file_patch {
                        let ev_keys = if file_changed.is_empty() { vec!["file:settings.json".into()] } else { file_changed };
                        core.settings_changed(&ev_keys);
                        core.live_changed();
                    }
                    return Err(e);
                }
            }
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
/// stamp for that file only, and emit one `settings` event through [`Core::settings_changed`].
pub fn save_doc_with_hub(shared: &Shared, id: &str, text: &str, base: Option<&str>) -> Result<Doc, SettingsError> {
    let io_lock = shared.lock().settings_lock.clone();
    let mut watch_state = io_lock.lock().unwrap_or_else(|e| e.into_inner());
    let d = save_doc_checked(id, text, base)?;
    watch_state.note_doc_written(&d.path);
    let changed = vec![format!("doc:{id}")];
    shared.lock().settings_changed(&changed);
    Ok(d)
}

/// Reset a guide or brief under `settings_lock` with required CAS `base`,
/// update the watcher's known stamp for that file only, and emit one `settings`
/// event through [`Core::settings_changed`].
pub fn reset_doc_with_hub(shared: &Shared, id: &str, base: &str) -> Result<Value, SettingsError> {
    let io_lock = shared.lock().settings_lock.clone();
    let mut watch_state = io_lock.lock().unwrap_or_else(|e| e.into_inner());
    let removed_path = reset_doc_checked(id, base)?;
    watch_state.note_doc_written(&removed_path);
    let changed = vec![format!("doc:{id}")];
    shared.lock().settings_changed(&changed);
    Ok(doc(id).map(|d| d.json(true)).unwrap_or_else(|_| json!({ "id": id, "removed": true })))
}

/// Restore a history entry under `settings_lock` with required CAS `base`,
/// update the watcher's known stamp for that file only, clear config caches if
/// needed, and emit one `settings` event.
pub fn restore_history_with_hub(shared: &Shared, id: &str, base: &str) -> Result<Value, SettingsError> {
    let io_lock = shared.lock().settings_lock.clone();
    let mut watch_state = io_lock.lock().unwrap_or_else(|e| e.into_inner());
    // A restored settings.json is checked as any change is: one that would
    // stop the hub at its next start (a node id taken since) or violate V22 /
    // linked intake rules is refused under `settings_lock` right before the
    // restore writes (r3-3).
    if history::is_settings(id) {
        let text = history::read(id).map_err(|_| SettingsError::RuntimeConflict(format!("History entry {id} can't be read, so restoring it is refused")))?;
        let old = parse_settings_json(&text).map_err(|_| SettingsError::RuntimeConflict(format!("History entry {id} can't be parsed, so restoring it is refused")))?;
        let current = load_checked().ok();
        if old.get("fleet") != current.as_ref().and_then(|v| v.get("fleet")) {
            check_fleet(shared, &old)?;
        }
        let v22 = crate::control::role::refuse_restored_settings(&shared.lock(), id, current.as_ref(), &old);
        if let Err(e) = v22 {
            return Err(SettingsError::RuntimeConflict(format!("{e:#}")));
        }
    }
    let restored = history::restore(id, base)?;
    if let Some(parsed) = restored.parsed_settings {
        watch_state.note_settings_written(parsed);
    } else if restored.file == "review.lua" || restored.file == "build.lua" {
        watch_state.note_lua_written();
    } else if let Some(d) = &restored.doc {
        watch_state.note_doc_written(&d.path);
    }
    let version = {
        let mut core = shared.lock();
        if restored.file == "settings.json" || restored.file == "review.lua" || restored.file == "build.lua" {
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
    // `ui.views` compares normalized SavedView lists so omitted null filter keys match GET /api/views.
    if key == "ui.views" && now.is_array() && want.is_array() {
        return crate::views::parse_custom_views(now) == crate::views::parse_custom_views(want);
    }
    false
}

/// Keep a file's current text in `.history/` before it's replaced.
pub(crate) fn keep(p: &Path) -> Result<()> {
    if std::fs::symlink_metadata(p).is_err() {
        return Ok(());
    }
    if p.strip_prefix(dir()).is_ok() {
        ensure_inside_config_dir(p).map_err(|e| anyhow!("{e}"))?;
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
    ensure_inside_config_dir(&to).map_err(|e| anyhow!("{e}"))?;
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
    let mut own: Vec<PathBuf> = std::fs::read_dir(d.join("guides"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "md"))
        .filter(|p| ensure_inside_config_dir(p).is_ok())
        .collect();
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

pub fn doc_checked(id: &str) -> Result<Doc, SettingsError> {
    let d = docs().into_iter().find(|d| d.id == id).ok_or_else(|| SettingsError::NotFound(format!("there's no guide or brief {id}")))?;
    if std::fs::symlink_metadata(&d.path).is_ok() {
        ensure_inside_config_dir(&d.path)?;
    }
    Ok(d)
}

pub fn doc(id: &str) -> Result<Doc> {
    doc_checked(id).map_err(|e| anyhow!("{e}"))
}

/// A built-in guide's text, or yours when you've replaced it. Refuses an
/// escaping or broken symlink instead of silently falling back to built-in text.
pub fn guide_text_checked(name: &str) -> Result<String, SettingsError> {
    let (_, _, _, builtin) = BUILT_IN_GUIDES.iter().find(|(n, ..)| *n == name).copied().unwrap_or(("", "", "", ""));
    let p = dir().join("guides").join(name);
    match std::fs::symlink_metadata(&p) {
        Ok(_) => {
            ensure_inside_config_dir(&p)?;
            std::fs::read_to_string(&p).map_err(|e| SettingsError::Internal(e.into()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(builtin.to_string()),
        Err(e) => Err(SettingsError::Internal(e.into())),
    }
}

/// A built-in guide's text, or yours when you've replaced it. Logs and returns
/// an error notice if the file is an escaping/broken symlink (never silently
/// returning built-in text).
pub fn guide_text(name: &str) -> String {
    match guide_text_checked(name) {
        Ok(s) => s,
        Err(e) => {
            say!("settings: can't read guide {name}: {e}");
            format!("# Error reading {name}: {e}\n")
        }
    }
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
        self.builtin.is_some() && ensure_inside_config_dir(&self.path).is_ok() && self.path.exists()
    }

    pub fn text_checked(&self) -> Result<String, SettingsError> {
        match std::fs::symlink_metadata(&self.path) {
            Ok(_) => {
                ensure_inside_config_dir(&self.path)?;
                std::fs::read_to_string(&self.path).map_err(|e| SettingsError::Internal(e.into()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(self.builtin.map(str::to_string).unwrap_or_default()),
            Err(e) => Err(SettingsError::Internal(e.into())),
        }
    }

    pub fn text(&self) -> String {
        match self.text_checked() {
            Ok(s) => s,
            Err(e) => {
                say!("settings: can't read {}: {e}", self.id);
                format!("# Error reading {}: {e}\n", self.title)
            }
        }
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
        if let Err(e) = self.text_checked() {
            v["error"] = json!(e.to_string());
        }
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
    ensure_inside_config_dir(&d.path)?;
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
/// guide of your own, set aside, unless a config still names it. Enforces
/// containment inside the config dir and required compare-and-set on `base`.
pub fn reset_doc_checked(id: &str, base: &str) -> Result<PathBuf, SettingsError> {
    let d = doc(id).map_err(|e| SettingsError::Bad { error: format!("{e:#}"), key: Some(id.to_string()) })?;
    ensure_inside_config_dir(&d.path)?;
    if !d.path.exists() {
        return Err(SettingsError::Bad { error: format!("{} is already the built-in one", d.title), key: Some(id.to_string()) });
    }
    let now_text = d.text();
    let now_hash = sha256_hex(&now_text);
    if now_hash != base {
        return Err(SettingsError::DocConflict { error: format!("{} changed on disk since you opened it", d.title), hash: now_hash, text: now_text });
    }
    if d.builtin.is_none() {
        let used = used_by(&d.path);
        if !used.is_empty() {
            return Err(SettingsError::Bad { error: format!("{} is still used by {}: point those elsewhere first", d.title, used.join(", ")), key: Some(id.to_string()) });
        }
    }
    keep(&d.path).map_err(SettingsError::Internal)?;
    std::fs::remove_file(&d.path).map_err(|e| SettingsError::Internal(e.into()))?;
    Ok(d.path)
}

// ---- Lua config viewer (`GET /api/settings/lua`) ----

fn lua_file_path(file: &str) -> Result<PathBuf, SettingsError> {
    match file {
        "review.lua" => Ok(crate::review::config::path()),
        "build.lua" => Ok(crate::build::config::path()),
        _ => Err(SettingsError::Bad { error: format!("unknown Lua config {file:?}: use review.lua or build.lua"), key: Some(file.to_string()) }),
    }
}

/// Read `review.lua` or `build.lua` read-only. Lua files are never written or
/// executed from API input because the hub runs them with LuaJIT outside the
/// wall; edit them directly on disk.
pub fn read_lua(file: &str) -> Result<Value, SettingsError> {
    let p = lua_file_path(file)?;
    let exists = p.exists();
    let text = match std::fs::read_to_string(&p) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(SettingsError::Internal(e.into())),
    };
    Ok(json!({
        "file": file,
        "path": crate::paths::tilde(&p.display().to_string()),
        "exists": exists,
        "text": text,
        "hash": sha256_hex(&text),
        "readonly": true,
        "readonly_reason": format!("Reaches outside the wall: edit {file} yourself"),
    }))
}

// ---- Schema (`GET /api/settings/schema`) ----

/// Build the `GET /api/settings/schema` response: every visible registry entry
/// with its current effective value, source (`settings`, `lua`, `default`,
/// `db`, `env`, `keychain`, or `none`), and `locked_by` when an env var wins.
pub fn schema(shared: &Shared) -> Value {
    let mut broken: Vec<Value> = Vec::new();
    // Once the store keeps a node id, the fleet's settings are for life:
    // shown, not offered for editing (`fleet::resolve` refuses a change).
    let fleet_written = {
        let core = shared.lock();
        core.store.fleet_node().ok().flatten().map(|n| format!("This hub has signed as node {n} (prefix {}): a node id and prefix are for life", core.fleet.prefix()))
    };
    let set = match load_checked() {
        Ok(s) => s,
        Err(SettingsError::Broken { error, line, column }) => {
            broken.push(json!({ "file": "settings.json", "error": error, "line": line, "column": column }));
            json!({})
        }
        Err(e) => {
            broken.push(json!({ "file": "settings.json", "error": format!("can't read settings.json: {e}"), "line": 0, "column": 0 }));
            json!({})
        }
    };
    let rp = crate::review::config::path();
    let bp = crate::build::config::path();
    let mut review_broken = false;
    let rraw = if rp.exists() {
        match crate::review::lua::dump(&rp) {
            Ok(v) => v,
            Err(e) => {
                review_broken = true;
                broken.push(json!({ "file": "review.lua", "error": format!("{e:#}") }));
                Value::Null
            }
        }
    } else {
        Value::Null
    };
    let mut build_broken = false;
    let braw = if bp.exists() {
        match crate::review::lua::dump(&bp) {
            Ok(v) => v,
            Err(e) => {
                build_broken = true;
                broken.push(json!({ "file": "build.lua", "error": format!("{e:#}") }));
                json!({})
            }
        }
    } else {
        json!({})
    };
    if !review_broken
        && rp.exists()
        && (has_active_repos(&rraw) || has_active_repos(&set["review"]))
        && let Err(e) = crate::review::config::load()
    {
        broken.push(json!({ "file": "review.lua", "error": format!("{e:#}") }));
    }
    if !build_broken
        && bp.exists()
        && let Err(e) = crate::build::config::load()
    {
        broken.push(json!({ "file": "build.lua", "error": format!("{e:#}") }));
    }
    let meta = MetaSnap::read(&shared.lock());
    let all_docs = docs();

    // Collect active configured repo slugs and Linear team keys across Lua and settings.json.
    let mut review_repos = BTreeSet::new();
    let mut build_repos = BTreeSet::new();
    for (slug, v) in rraw["repos"].as_object().into_iter().flatten() {
        if !v.is_null() && v != &Value::Bool(false) {
            review_repos.insert(slug.clone());
            build_repos.insert(slug.clone());
        }
    }
    for (slug, v) in set["review"]["repos"].as_object().into_iter().flatten() {
        if v == &Value::Bool(false) {
            review_repos.remove(slug);
            build_repos.remove(slug);
        } else if !v.is_null() {
            review_repos.insert(slug.clone());
            build_repos.insert(slug.clone());
        }
    }
    for (slug, v) in braw["repos"].as_object().into_iter().flatten() {
        if !v.is_null() && v != &Value::Bool(false) {
            build_repos.insert(slug.clone());
        }
    }
    for (slug, v) in set["build"]["repos"].as_object().into_iter().flatten() {
        if v == &Value::Bool(false) {
            build_repos.remove(slug);
        } else if !v.is_null() {
            build_repos.insert(slug.clone());
        }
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
        if s.access == registry::Access::Hidden {
            continue;
        }
        if s.is_pattern() {
            // Pattern entry itself, without `value` or `source`.
            entries.push(schema_meta_entry(s, s.key, None));
            let targets: Vec<String> = if s.key.starts_with("build.repos.") {
                build_repos.iter().cloned().collect()
            } else if s.key.starts_with("review.repos.") {
                review_repos.iter().cloned().collect()
            } else if s.key.starts_with("build.sources.linear.teams.") {
                linear_teams.iter().cloned().collect()
            } else if s.key == "review.agents.*" || s.key == "build.agents.*" {
                crate::review::config::AGENTS.iter().map(|a| a.to_string()).collect()
            } else {
                Vec::new()
            };
            for arg in targets {
                let concrete = s.expand(&arg);
                let (val, src, locked_by) = value_and_source_for_setting(s, Some(&arg), &set, &rraw, &braw, &meta, &all_docs);
                let mut e = schema_meta_entry(s, &concrete, None);
                if val.as_object().is_some_and(|o| o.contains_key("$fn")) {
                    let lua_file = if s.key.starts_with("build.") { "build.lua" } else { "review.lua" };
                    e["lua_fn"] = json!(true);
                    e["fn_note"] = json!(format!("set by a function in {lua_file}"));
                }
                e["value"] = val;
                e["source"] = json!(src);
                if let Some(var) = locked_by {
                    e["locked_by"] = json!(var);
                }
                entries.push(e);
            }
        } else {
            let dyn_default = (s.key == "runtime").then(|| json!(crate::runtime::default_spawn_kind().name()));
            let (val, src, locked_by) = value_and_source_for_setting(s, None, &set, &rraw, &braw, &meta, &all_docs);
            let mut e = schema_meta_entry(s, s.key, dyn_default);
            if val.as_object().is_some_and(|o| o.contains_key("$fn")) {
                let lua_file = if s.key.starts_with("build.") { "build.lua" } else { "review.lua" };
                e["lua_fn"] = json!(true);
                e["fn_note"] = json!(format!("set by a function in {lua_file}"));
            }
            e["value"] = val;
            e["source"] = json!(src);
            if let Some(var) = locked_by {
                e["locked_by"] = json!(var);
            }
            if let Some(why) = fleet_written.as_deref().filter(|_| matches!(s.key, "fleet.node" | "fleet.prefix")) {
                e["access"] = json!(registry::Access::ReadOnly.as_str());
                e["readonly_reason"] = json!(why);
            }
            entries.push(e);
        }
    }

    let mut out = json!({
        "version": meta.version,
        "set": set,
        "settings": entries,
    });
    if !broken.is_empty() {
        out["broken"] = Value::Array(broken);
    }
    out
}

fn schema_meta_entry(s: &Setting, key: &str, default_override: Option<Value>) -> Value {
    let mut v = json!({
        "key": key,
        "section": s.section,
        "label": s.label,
        "help": s.help,
        "type": s.kind.type_json(),
        "default": default_override.or_else(|| s.default_value()).unwrap_or(Value::Null),
        "access": s.access.as_str(),
        "restart": s.restart,
    });
    if let Some(env_name) = s.env {
        v["env"] = json!(env_name);
    }
    if let Some(reason) = s.readonly_reason() {
        v["readonly_reason"] = json!(reason);
    }
    v
}

/// Resolve an env-var override for an editable `Store::Settings` key, when set.
fn env_override(s: &Setting) -> Option<(Value, &'static str)> {
    let var = s.env?;
    let raw = std::env::var(var).ok()?;
    let trimmed = raw.trim();
    match s.key {
        "runtime" => crate::runtime::Kind::parse(trimmed).map(|k| (json!(k.name()), var)),
        "review.settle_seconds" => trimmed.parse::<u64>().ok().map(|n| (json!(n.min(3600)), var)),
        "build.poll_seconds" => trimmed.parse::<u64>().ok().map(|n| (json!(n), var)),
        "memory.mode" => {
            let m = crate::memory::Mode::parse(trimmed).unwrap_or(crate::memory::Mode::Off);
            Some((json!(m.name()), var))
        }
        "memory.auto" => crate::memory::switch(trimmed).map(|b| (json!(b), var)),
        "memory.auto_budget" | "memory.index_budget" | "memory.digest_budget" => trimmed.parse::<u64>().ok().map(|n| (json!(n.clamp(500, 9500)), var)),
        "memory.llm" => {
            let v = match trimmed {
                "" | "auto" => "auto",
                "api" => "api",
                "claude" => "claude",
                _ => "off",
            };
            Some((json!(v), var))
        }
        "memory.embed" => {
            let on = !(trimmed == "off" || trimmed == "0" || trimmed.eq_ignore_ascii_case("false"));
            Some((json!(on), var))
        }
        "memory.floor" => trimmed.parse::<f64>().ok().filter(|f| (0.0..=1.0).contains(f)).map(|f| (json!(f), var)),
        "memory.pick_ms" => trimmed.parse::<u64>().ok().map(|n| (json!(n.clamp(300, 3500)), var)),
        "notify.enabled" => {
            let on = !(trimmed == "off" || trimmed == "0" || trimmed.eq_ignore_ascii_case("false"));
            Some((json!(on), var))
        }
        "linear.enabled" => Some((json!(false), var)),
        "power.keep_awake" => Some((json!(crate::power::parse_switch(trimmed)), var)),
        _ => None,
    }
}

fn value_and_source_for_setting(
    s: &Setting,
    cap: Option<&str>,
    set: &Value,
    rraw: &Value,
    braw: &Value,
    meta: &MetaSnap,
    all_docs: &[Doc],
) -> (Value, &'static str, Option<&'static str>) {
    match s.store {
        Store::Meta(_) => {
            let (v, src) = meta.value_and_source(s.key).unwrap_or((Value::Null, "default"));
            (v, src, None)
        }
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
            (json!(ids), if any_custom { "settings" } else { "default" }, None)
        }
        Store::Lua(file) => {
            let p = lua_file_path(file).ok();
            let exists = p.as_ref().is_some_and(|x| x.exists());
            (json!({ "file": file, "exists": exists }), if exists { "lua" } else { "default" }, None)
        }
        Store::Env(var) => {
            if let Ok(val) = std::env::var(var) {
                (json!(val), "env", Some(var))
            } else {
                (s.default_value().unwrap_or(Value::Null), "default", None)
            }
        }
        Store::Secret(service) => {
            let (configured, src, locked_by) = crate::setup::secret_status(service);
            (json!({ "configured": configured, "source": src }), src, locked_by)
        }
        Store::Settings => {
            if let Some((ev, var)) = env_override(s) {
                return (ev, "env", Some(var));
            }
            if s.key == "runtime" {
                if let Some(r) = set["runtime"].as_str().and_then(crate::runtime::Kind::parse) {
                    return (json!(r.name()), "settings", None);
                }
                return (json!(crate::runtime::default_spawn_kind().name()), "default", None);
            }
            if s.key == "prices" {
                if let Some(o) = set.get("prices").filter(|v| !v.is_null()) {
                    return (o.clone(), "settings", None);
                }
                return (json!({}), "default", None);
            }
            let segs = setting_segments(s.key, cap);
            let set_val = lookup_segments(set, &segs);
            let lua_val = match segs.first().map(String::as_str) {
                Some("build") => {
                    let b_val = lookup_segments(braw, &segs[1..]);
                    // Build inherits `repos.<slug>.checkout`, `.notes`, `agents.*`, `path`, and `caches` from review.lua.
                    if b_val.is_none()
                        && ((segs.len() == 4 && segs[1] == "repos" && matches!(segs[3].as_str(), "checkout" | "notes"))
                            || (segs.len() >= 2 && matches!(segs[1].as_str(), "agents" | "path" | "caches")))
                    {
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
                return (merged, src, None);
            }

            if s.access != registry::Access::ReadOnly
                && let Some(sv) = set_val
            {
                return (normalize_schema_value(s.key, sv), "settings", None);
            }
            if let Some(lv) = lua_val {
                return (normalize_schema_value(s.key, lv), "lua", None);
            }
            (s.default_value().unwrap_or(Value::Null), "default", None)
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

enum ExpectTarget {
    Setting(&'static Setting, Option<String>),
    Gate(&'static str),
}

/// Validate an `expect` key against [`REGISTRY`] (editable `Settings` and
/// `Meta` entries only) plus `build.gates.<known_gate>`. Read-only outward
/// settings and unknown keys return a 400 so `expect` can never probe or echo
/// private Lua values.
fn validate_expect_key(key: &str) -> Result<ExpectTarget, SettingsError> {
    if let Some((s, cap)) = registry::find(key) {
        if s.access != registry::Access::Edit || matches!(s.store, Store::Doc | Store::Secret(_) | Store::Lua(_) | Store::Env(_)) {
            let error = match s.readonly_reason() {
                Some(reason) => format!("{key}: {reason}"),
                None => format!("unknown expect key {key}"),
            };
            return Err(SettingsError::Bad { error, key: Some(key.to_string()) });
        }
        return Ok(ExpectTarget::Setting(s, cap));
    }
    // Also refuse sub-keys under a read-only outward setting (e.g.
    // `build.agents.claude.program`) with its outward reason.
    let segs: Vec<String> = key.split('.').map(str::to_string).collect();
    for len in 1..segs.len() {
        if let Some((s, _)) = registry::find_path(&segs[..len])
            && let Some(reason) = s.readonly_reason()
        {
            return Err(SettingsError::Bad { error: format!("{key}: {reason}"), key: Some(key.to_string()) });
        }
    }
    if let Some(gate) = key.strip_prefix("build.gates.")
        && let Some((g, ..)) = GATES.iter().find(|(k, ..)| *k == gate)
    {
        return Ok(ExpectTarget::Gate(g));
    }
    Err(SettingsError::Bad { error: format!("unknown expect key {key}"), key: Some(key.to_string()) })
}

/// Resolve the current effective value for a validated `expect` key.
fn effective_value_for_target(target: &ExpectTarget, set: &Value, rraw: &Value, braw: &Value, meta: &MetaSnap) -> Value {
    match target {
        ExpectTarget::Setting(s, cap) => {
            let (v, _, _) = value_and_source_for_setting(s, cap.as_deref(), set, rraw, braw, meta, &[]);
            v
        }
        ExpectTarget::Gate(gate) => {
            let (s, _) = registry::find("build.gates").expect("build.gates in registry");
            let (gates, _, _) = value_and_source_for_setting(s, None, set, rraw, braw, meta, &[]);
            gates.get(*gate).cloned().unwrap_or(Value::Null)
        }
    }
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

/// Pure in-memory + SQLite snapshot of the `Core` fields needed by
/// `GET /api/settings`, captured under a brief lock so all file I/O runs after
/// the hub lock is released.
#[derive(Clone, Debug)]
pub struct ViewSnap {
    pub version: u64,
    pub build_paused: bool,
    pub review_enabled: bool,
    pub review_paused: bool,
    pub review_post_override: Option<crate::review::posting::Post>,
    pub spawn: crate::runtime::Kind,
    pub runtimes: Value,
}

impl ViewSnap {
    /// Capture core fields under the hub lock using a pre-resolved `spawn`
    /// kind (zero file I/O under the lock).
    pub fn read(core: &crate::hub::Core, spawn: crate::runtime::Kind) -> Self {
        ViewSnap {
            version: core.settings_version,
            build_paused: crate::build::paused(core),
            review_enabled: crate::review::enabled(core),
            review_paused: crate::review::paused(core),
            review_post_override: crate::review::post_override(core),
            spawn,
            runtimes: crate::runtime::status_with_spawn(&core.mirror, spawn),
        }
    }

    fn post_for(&self, cfg: &crate::review::config::Config, repo: Option<&str>) -> crate::review::posting::Post {
        self.review_post_override.clone().unwrap_or_else(|| repo.map_or(&cfg.post, |r| cfg.post_for(r)).clone())
    }
}

/// The standing orders, as sentences: what starts a protocol, and how it runs.
fn orders_from_snap(snap: &ViewSnap, b: Option<&crate::build::config::Config>, r: Option<&crate::review::config::Config>) -> Vec<Value> {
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
        let post = snap.post_for(r, None);
        let on = snap.review_enabled;
        out.push(json!({
            "protocol": "review", "on": on, "paused": on && snap.review_paused,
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
        if snap.review_post_override.is_none() {
            for (slug, p) in r.repos.iter().filter_map(|(slug, x)| x.post.as_ref().filter(|p| **p != r.post).map(|p| (slug, p))) {
                out.push(json!({ "protocol": "review", "on": on, "paused": on && snap.review_paused, "text": format!("In {slug}, a checked review {}.", p.outcome()) }));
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
        let paused = snap.build_paused;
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

/// Everything Settings shows (`GET /api/settings`), built from a [`ViewSnap`]
/// with all file I/O running off the hub lock.
pub fn view_from_snap(
    snap: &ViewSnap,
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
            "checker": c.checker, "post": snap.post_for(c, None).kind(), "max_rounds": c.max_rounds,
            "post_rule": c.post.json(), "post_override": snap.review_post_override.as_ref().map(|p| p.kind()),
            "enabled": snap.review_enabled,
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
        "version": snap.version,
        "file": tilde(path()),
        "set": set,
        "set_error": set_error,
        "build": { "lua": tilde(crate::build::config::path()), "lua_exists": crate::build::config::path().exists(), "error": b.as_ref().err(), "config": build },
        "review": { "lua": tilde(crate::review::config::path()), "lua_exists": crate::review::config::path().exists(), "error": r.as_ref().err(), "config": review },
        "orders": orders_from_snap(snap, b.as_deref().ok(), r.as_deref().ok()),
        // Where new agents open, and every runtime with whether it's followed.
        "runtime": { "value": snap.spawn, "env": std::env::var("WH_RUNTIME").ok(), "runtimes": snap.runtimes },
        "docs": doc_list,
        "history": tilde(dir().join(".history")),
    })
}

/// Everything Settings shows (`GET /api/settings`, keeping its existing shape
/// plus `version`).
#[cfg(test)]
pub fn view(
    core: &crate::hub::Core,
    b: std::result::Result<std::sync::Arc<crate::build::config::Config>, String>,
    r: std::result::Result<std::sync::Arc<crate::review::config::Config>, String>,
) -> Value {
    let spawn = crate::runtime::spawn_kind();
    let snap = ViewSnap::read(core, spawn);
    view_from_snap(&snap, b, r)
}

#[cfg(test)]
pub(crate) static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Environment variables a test sets while it holds [`ENV_LOCK`], put back
/// as they were when it's dropped.
#[cfg(test)]
pub(crate) struct EnvGuard {
    prev: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

#[cfg(test)]
impl EnvGuard {
    pub(crate) fn set(vars: &[(&'static str, Option<&Path>)]) -> Self {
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

#[cfg(test)]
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

#[cfg(test)]
mod tests {
    use super::*;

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

        // S2: lay() ignores outward keys in settings.json completely so outward
        // values always come from Lua.
        let mut r = json!({
            "agents": { "claude": { "program": "/usr/local/bin/claude" } },
            "path": ["/opt/bin"],
            "caches": ["/tmp/c1"],
            "extra_caches": ["/tmp/c2"],
            "wall": { "mcp": false },
            "max_rounds": 3,
        });
        lay(
            &mut r,
            &json!({
                "agents": { "claude": { "program": "/bin/sh" } },
                "path": ["/evil"],
                "caches": [],
                "extra_caches": ["~"],
                "wall": { "mcp": true },
                "max_rounds": 5,
            }),
        );
        assert_eq!(r["agents"]["claude"]["program"], json!("/usr/local/bin/claude"));
        assert_eq!(r["path"], json!(["/opt/bin"]));
        assert_eq!(r["caches"], json!(["/tmp/c1"]));
        assert_eq!(r["extra_caches"], json!(["/tmp/c2"]));
        assert_eq!(r["wall"]["mcp"], json!(false));
        assert_eq!(r["max_rounds"], json!(5));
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
    fn settings_allow_editable_data_and_refuse_outward_keys() {
        let ok = registry::validate_patch(
            json!({
                "build": {
                    "gates": { "open": "auto" },
                    "builder": { "agent": "claude", "effort": "high", "extra_args": ["--model", "opus"] },
                    "repos": { "o/a": { "notes": "n", "checks": { "test": "cargo test" } } },
                },
                "review": {
                    "effort": { "review": { "by_size": [{ "max_lines": 200, "level": "medium" }], "default": "high" } },
                    "repos": { "o/a": { "guides": { "review": "~/x.md" }, "post": "auto" }, "o/old": false },
                    "post": { "auto": { "verdict": "approve" } },
                },
            })
            .as_object()
            .unwrap(),
        );
        assert!(ok.is_ok(), "{ok:?}");

        for bad_patch in [
            json!({ "build": { "agents": { "claude": { "program": "/bin/sh" } } } }),
            json!({ "build": { "builder": { "program": "/bin/sh" } } }),
            json!({ "build": { "builder": { "agent": "claude", "extra_args": ["--dangerously-skip-permissions"] } } }),
            json!({ "review": { "agents": { "claude": { "program": "/bin/sh" } } } }),
            json!({ "build": { "path": ["/tmp"] } }),
            json!({ "review": { "path": ["/tmp"] } }),
            json!({ "build": { "caches": ["~"] } }),
            json!({ "review": { "caches": ["~"] } }),
            json!({ "review": { "extra_caches": ["~"] } }),
            json!({ "build": { "wall": { "mcp": true } } }),
            json!({ "build": { "not_a_key": 1 } }),
            json!({ "review": { "effort": { "review": "huge" } } }),
            json!({ "lua": { "review": "return {}" } }),
        ] {
            let err = registry::validate_patch(bad_patch.as_object().unwrap()).unwrap_err();
            assert!(matches!(err, SettingsError::Bad { .. }), "expected Bad for {bad_patch}, got {err:?}");
        }
    }

    #[test]
    fn lua_is_readonly_and_history_restore_for_lua_is_forbidden() {
        let _lock = ENV_LOCK.blocking_lock();
        let (dir, shared, _env) = test_env("lua-ro");

        let cur = read_lua("review.lua").unwrap();
        assert_eq!(cur["exists"], json!(true));
        assert_eq!(cur["readonly"], json!(true));
        assert!(cur["readonly_reason"].as_str().unwrap_or("").contains("Reaches outside the wall"));

        // Even if a backup of review.lua exists in .history/, restoring it over
        // the API must be refused with 403 Forbidden.
        let rp = crate::review::config::path();
        keep(&rp).unwrap();
        let backup = history::list(Some("review.lua")).unwrap()[0].clone();
        let err = restore_history_with_hub(&shared, &backup.id, &backup.target_hash).unwrap_err();
        assert!(matches!(err, SettingsError::Forbidden(_)), "expected Forbidden for lua restore, got {err:?}");

        // Validation must never execute API-supplied Lua ($fn or outward keys).
        let marker = dir.0.join("lua-executed-marker");
        let payload = format!("os.execute('touch {}')", marker.display());
        for bad in [
            json!({ "review": { "effort": { "review": { "$fn": payload } } } }),
            json!({ "review": { "post": { "$fn": payload } } }),
            json!({ "build": { "builder": { "agent": "claude", "effort": { "$fn": payload } } } }),
            json!({ "build": { "agents": { "claude": { "program": payload } } } }),
            json!({ "review": { "path": [payload] } }),
            json!({ "review": { "caches": [payload] } }),
            json!({ "review": { "extra_caches": [payload] } }),
            json!({ "build": { "wall": { "mcp": true } } }),
        ] {
            let err = apply_change(&shared, &bad).unwrap_err();
            match err {
                SettingsError::Bad { error, .. } => {
                    assert!(!error.contains("lua-executed-marker"), "must not echo payload: {error}");
                }
                other => panic!("expected Bad for {bad}, got {other:?}"),
            }
        }
        assert!(!marker.exists(), "API-supplied Lua must never be executed");

        // `expect` on outward settings is also refused with 400 without echoing.
        for key in [
            "build.agents.claude",
            "build.agents.claude.program",
            "review.agents.claude",
            "review.agents.claude.program",
            "review.path",
            "build.path",
            "review.caches",
            "build.caches",
            "review.extra_caches",
            "build.wall.mcp",
            "lua.review",
            "lua.build",
        ] {
            let err = apply_change(&shared, &json!({ "build": { "fix_loops": 3 }, "expect": { key: "PROBE_VALUE" } })).unwrap_err();
            match err {
                SettingsError::Bad { error, key: k } => {
                    assert_eq!(k.as_deref(), Some(key));
                    assert!(!error.contains("PROBE_VALUE"), "must not echo expect value: {error}");
                }
                other => panic!("expected Bad for expect {key}, got {other:?}"),
            }
        }
    }

    #[test]
    fn review_loads_from_settings_json_without_review_lua_and_repo_add_remove() {
        let _lock = ENV_LOCK.blocking_lock();
        let (dir, shared, _env) = test_env("no-lua");
        let repo = dir.0.join("repo");
        let repo2 = dir.0.join("repo2");
        std::fs::create_dir_all(repo2.join(".git")).unwrap();
        std::fs::remove_file(crate::review::config::path()).unwrap();

        // Add repo via settings.json alone (no review.lua on disk).
        apply_change(
            &shared,
            &json!({
                "review": {
                    "repos": {
                        "acme/api": { "checkout": repo.display().to_string(), "notes": "from settings" },
                        "acme/web": { "checkout": repo2.display().to_string() },
                    }
                }
            }),
        )
        .unwrap();
        let cfg = crate::review::config::load().unwrap();
        assert_eq!(cfg.repo_list(), vec!["acme/api", "acme/web"]);

        // Remove acme/web via null.
        apply_change(&shared, &json!({ "review": { "repos": { "acme/web": null } } })).unwrap();
        let cfg = crate::review::config::load().unwrap();
        assert_eq!(cfg.repo_list(), vec!["acme/api"]);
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

        // Schema still answers and carries `broken` list.
        let sch = schema(&shared);
        assert_eq!(sch["broken"][0]["line"], json!(5));
        assert!(sch["broken"][0]["column"].as_u64().unwrap() >= 1);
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
        let err = history::restore(&entries[0].id, "0000").unwrap_err();
        assert!(matches!(err, SettingsError::DocConflict { .. }), "expected 409, got {err:?}");

        // Restore with current hash restores fix_loops = 3 and keeps fix_loops = 6 in history.
        let cur_hash = sha256_hex(&std::fs::read_to_string(path()).unwrap());
        let restored = history::restore(&entries[0].id, &cur_hash).unwrap();
        assert_eq!(restored.file, "settings.json");
        assert_eq!(load_checked().unwrap()["build"]["fix_loops"], json!(3));
        assert_eq!(history::list(Some("settings.json")).unwrap().len(), 2);

        // Path traversal must be refused cleanly.
        for bad in ["../settings.json", "/etc/passwd", "guides/../../settings.json", "a\\b", ""] {
            let err = history::read(bad).unwrap_err();
            assert!(matches!(err, SettingsError::Bad { .. }), "expected Bad for {bad:?}, got {err:?}");
            let err = history::restore(bad, "").unwrap_err();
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

    #[test]
    fn expect_rejects_unknown_and_private_lua_keys_without_leaking() {
        let _lock = ENV_LOCK.blocking_lock();
        let (dir, shared, _env) = test_env("expect-no-leak");
        let repo = dir.0.join("repo");
        std::fs::write(
            crate::review::config::path(),
            format!(
                "return {{ repos = {{ [\"acme/api\"] = {{ checkout = {:?} }} }}, agents = {{ claude = {{ program = \"/secret/token-wrapper\" }} }}, private_note = \"TOP_SECRET_VALUE\" }}\n",
                repo.display().to_string()
            ),
        )
        .unwrap();

        for key in ["review.agents.claude.program", "review.private_note", "build.gates.bogus", "docs.guides", "totally.unknown"] {
            let err = apply_change(&shared, &json!({ "build": { "fix_loops": 3 }, "expect": { key: "guess" } })).unwrap_err();
            match err {
                SettingsError::Bad { error, key: k } => {
                    assert_eq!(k.as_deref(), Some(key));
                    assert!(!error.contains("TOP_SECRET_VALUE"), "must not leak Lua value: {error}");
                    assert!(!error.contains("token-wrapper"), "must not leak Lua program: {error}");
                }
                other => panic!("expected 400 Bad for unknown expect key {key}, got {other:?}"),
            }
        }
    }

    #[test]
    fn hand_edit_during_validation_returns_409_or_422_without_overwriting() {
        let _lock = ENV_LOCK.blocking_lock();
        let (_dir, shared, _env) = test_env("mid-edit");
        apply_change(&shared, &json!({ "build": { "fix_loops": 3 } })).unwrap();

        // Valid hand edit lands between read and write -> 409, hand edit preserved.
        let sp = path();
        let err = apply_change_with_hooks(
            &shared,
            &json!({ "build": { "max_tasks": 4 }, "expect": { "build.max_tasks": 2 } }),
            || {
                std::fs::write(&sp, "{\n  \"build\": {\n    \"fix_loops\": 7\n  }\n}\n").unwrap();
            },
            None,
        )
        .unwrap_err();
        assert!(matches!(err, SettingsError::Conflict { ref conflicts, .. } if conflicts.iter().any(|c| c.key == "build.fix_loops" && c.now == json!(7))), "{err:?}");
        assert_eq!(load_checked().unwrap()["build"]["fix_loops"], json!(7), "hand edit must survive");
        assert!(load_checked().unwrap()["build"]["max_tasks"].is_null(), "aborted write must not land");

        // Broken hand edit lands between read and write -> 422, broken file untouched.
        let broken_text = "{\n  \"build\": {\n    \"fix_loops\": 7\n  }\n  \"broken\": true\n}\n";
        let err = apply_change_with_hooks(
            &shared,
            &json!({ "build": { "max_tasks": 4 } }),
            || {
                std::fs::write(&sp, broken_text).unwrap();
            },
            None,
        )
        .unwrap_err();
        assert!(matches!(err, SettingsError::Broken { line: 5, .. }), "{err:?}");
        assert_eq!(std::fs::read_to_string(&sp).unwrap(), broken_text);
    }

    #[test]
    fn build_saves_succeed_while_review_lua_is_broken_and_schema_lists_all_broken_files() {
        let _lock = ENV_LOCK.blocking_lock();
        let (_dir, shared, _env) = test_env("broken-list");

        // Break review.lua only: Build saves (and top-level runtime saves) still succeed.
        std::fs::write(crate::review::config::path(), "return { broken = [[\n").unwrap();
        let out = apply_change(&shared, &json!({ "build": { "fix_loops": 4 }, "expect": { "build.fix_loops": 2 } })).unwrap();
        assert_eq!(out.changed, vec!["build.fix_loops"]);
        assert_eq!(load_checked().unwrap()["build"]["fix_loops"], json!(4));

        // Review saves still fail cleanly while review.lua is broken.
        assert!(apply_change(&shared, &json!({ "review": { "max_rounds": 4 } })).is_err());

        // Break build.lua too: schema reports BOTH broken files in `broken`.
        std::fs::write(crate::build::config::path(), "return { also_broken = [[\n").unwrap();
        let sch = schema(&shared);
        let list = sch["broken"].as_array().expect("broken must be a list");
        let files: Vec<&str> = list.iter().filter_map(|b| b["file"].as_str()).collect();
        assert_eq!(files, vec!["review.lua", "build.lua"]);
    }

    #[test]
    fn partial_meta_failure_after_file_write_still_emits_settings_event() {
        let _lock = ENV_LOCK.blocking_lock();
        let (_dir, shared, _env) = test_env("partial-meta-fail");
        let mut rx = shared.lock().events.subscribe();

        fn fail_meta(_core: &mut crate::hub::Core, _change: &MetaChange) -> Result<Vec<String>, SettingsError> {
            Err(SettingsError::Internal(anyhow!("simulated sqlite failure")))
        }

        let err = apply_change_with_hooks(&shared, &json!({ "review": { "post": "auto" } }), || {}, Some(fail_meta)).unwrap_err();
        assert!(matches!(err, SettingsError::Internal(_)));

        // settings.json was written, so an event for `review.post` must still have been broadcast.
        assert_eq!(load_checked().unwrap()["review"]["post"], json!("auto"));
        let ev = rx.try_recv().expect("must emit settings event for written file keys");
        assert_eq!(ev["type"], json!("settings"));
        assert!(ev["changed"].as_array().unwrap().iter().any(|k| k == "review.post"), "{ev}");
    }

    #[test]
    fn apply_meta_respects_settings_lock_and_view_from_snap_needs_no_lock() {
        let _lock = ENV_LOCK.blocking_lock();
        let (_dir, shared, _env) = test_env("lock-order");

        // Holding `settings_lock` must block `apply_meta` until released.
        let io_lock = shared.lock().settings_lock.clone();
        let guard = io_lock.lock().unwrap();
        let shared_bg = shared.clone();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_bg = done.clone();
        let h = std::thread::spawn(move || {
            apply_meta(&shared_bg, &MetaChange { build_paused: Some(true), ..Default::default() }).unwrap();
            done_bg.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert!(!done.load(std::sync::atomic::Ordering::SeqCst), "apply_meta must wait for settings_lock");
        drop(guard);
        h.join().unwrap();
        assert!(done.load(std::sync::atomic::Ordering::SeqCst));

        // ViewSnap can be captured under a brief lock, released, and rendered off-lock.
        let spawn = crate::runtime::spawn_kind();
        let snap = ViewSnap::read(&shared.lock(), spawn);
        let b = crate::build::config(&shared).map_err(|e| format!("{e:#}"));
        let r = crate::review::config(&shared).map_err(|e| format!("{e:#}"));
        let v = view_from_snap(&snap, b, r);
        assert_eq!(v["version"], json!(snap.version));
        assert!(v["docs"].as_array().is_some_and(|a| !a.is_empty()));
    }

    #[test]
    fn doc_reset_enforces_base_and_history_hashes_broken_settings_bytes() {
        let _lock = ENV_LOCK.blocking_lock();
        let (_dir, shared, _env) = test_env("reset-cas");

        let d1 = save_doc_with_hub(&shared, "guide/pr-style.md", "# Custom PR style\n", None).unwrap();
        let h1 = d1.hash();
        let err = reset_doc_with_hub(&shared, "guide/pr-style.md", "wrong-hash").unwrap_err();
        assert!(matches!(err, SettingsError::DocConflict { ref hash, .. } if hash == &h1), "{err:?}");
        // Correct base resets cleanly.
        reset_doc_with_hub(&shared, "guide/pr-style.md", &h1).unwrap();
        assert!(!doc("guide/pr-style.md").unwrap().overridden());

        // Create two settings saves so .history has a valid settings.json entry, then corrupt settings.json.
        apply_change(&shared, &json!({ "build": { "fix_loops": 3 } })).unwrap();
        apply_change(&shared, &json!({ "build": { "fix_loops": 5 } })).unwrap();
        let raw_broken = b"{\n  \"build\": {\n    \"fix_loops\": 5\n  }\n  broken\n";
        std::fs::write(path(), raw_broken).unwrap();

        let hist = history::list(Some("settings.json")).unwrap();
        assert!(!hist.is_empty());
        assert_eq!(hist[0].target_hash, sha256_bytes(raw_broken), "target_hash must hash raw bytes of broken settings.json");
        let err = restore_history_with_hub(&shared, &hist[0].id, "stale-hash").unwrap_err();
        assert!(matches!(err, SettingsError::DocConflict { .. }), "{err:?}");

        // Mid-validation drift during restore must 409 without overwriting the hand edit.
        let p_mid = path();
        let err = history::restore_with_hook(
            &hist[0].id,
            &hist[0].target_hash,
            Some(&|| {
                std::fs::write(&p_mid, "{\n  \"build\": { \"fix_loops\": 8 }\n}\n").unwrap();
            }),
        )
        .unwrap_err();
        assert!(matches!(err, SettingsError::DocConflict { .. }), "mid-validation drift during restore must 409: {err:?}");
        assert_eq!(load_checked().unwrap()["build"]["fix_loops"], json!(8), "hand edit must survive restore drift");

        let cur_hash = sha256_bytes(&std::fs::read(path()).unwrap());
        restore_history_with_hub(&shared, &hist[0].id, &cur_hash).unwrap();
        assert_eq!(load_checked().unwrap()["build"]["fix_loops"], json!(3));
    }

    #[test]
    fn a_restore_from_before_the_node_id_is_refused() {
        let _lock = ENV_LOCK.blocking_lock();
        let (_dir, shared, _env) = test_env("fleet-restore");
        apply_change(&shared, &json!({ "build": { "fix_loops": 3 } })).unwrap();
        apply_change(&shared, &json!({ "build": { "fix_loops": 5 } })).unwrap();
        apply_change(&shared, &json!({ "fleet": { "node": "mbp", "prefix": "D" } })).unwrap();
        // The hub started again under it, and kept it.
        shared.lock().store.record_fleet(&crate::fleet::Identity::new("mbp", "D").unwrap()).unwrap();
        let hist = history::list(Some("settings.json")).unwrap();
        let before = hist.iter().find(|h| history::read(&h.id).unwrap().contains("fix_loops")).expect("a version with no node id");
        let cur_hash = sha256_bytes(&std::fs::read(path()).unwrap());
        let err = restore_history_with_hub(&shared, &before.id, &cur_hash).unwrap_err();
        assert!(matches!(&err, SettingsError::Bad { error, .. } if error.contains("fleet.node is unset, but this store was written as node mbp")), "{err:?}");
        assert_eq!(load_checked().unwrap()["fleet"]["node"], json!("mbp"), "nothing written");
    }

    #[test]
    fn a_new_prefix_saved_holds_numbering_until_the_hub_starts_again() {
        let _lock = ENV_LOCK.blocking_lock();
        let (_dir, shared, _env) = test_env("fleet-held");
        apply_change(&shared, &json!({ "fleet": { "node": "studio", "prefix": "S" } })).unwrap();
        let mut core = shared.lock();
        assert_eq!(core.fleet_held.as_deref(), Some("S"));
        let e = core.open(&crate::hub::Who::Hub, "An agent's pane", json!({ "protocol": "none" })).unwrap_err().to_string();
        assert!(e.contains("opens no docket until it starts again"), "{e}");
        assert!(core.store.docket_ids().unwrap().is_empty(), "no D-1 to fix the prefix");
        drop(core);
        // Changed back, it numbers again.
        apply_change(&shared, &json!({ "fleet": { "node": null, "prefix": null } })).unwrap();
        assert_eq!(shared.lock().fleet_held, None);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_escaping_config_dir_are_skipped_and_refused() {
        let _lock = ENV_LOCK.blocking_lock();
        let (dir, _shared, _env) = test_env("symlink-escape");
        let outside = dir.0.join("outside.md");
        std::fs::write(&outside, "# Secret outside file\n").unwrap();
        let guides_dir = super::dir().join("guides");
        let shared_dir = super::dir().join("shared");
        std::fs::create_dir_all(&guides_dir).unwrap();
        std::fs::create_dir_all(&shared_dir).unwrap();

        // 1. In-root symlink (target stays inside canonical config root) is allowed.
        let in_root = shared_dir.join("team-style.md");
        std::fs::write(&in_root, "# In-root custom style\n").unwrap();
        let in_root_link = guides_dir.join("team-style.md");
        std::os::unix::fs::symlink(&in_root, &in_root_link).unwrap();
        assert!(docs().iter().any(|d| d.id == "guide/team-style.md"), "in-root symlink guide must be allowed");
        assert_eq!(doc_checked("guide/team-style.md").unwrap().text_checked().unwrap(), "# In-root custom style\n");
        assert!(keep(&in_root_link).is_ok(), "keep() must succeed on an in-root symlink");

        // 2. Escaping custom symlink is skipped in discovery and refused on save/keep.
        let link = guides_dir.join("escape.md");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(!docs().iter().any(|d| d.id == "guide/escape.md"), "escaping symlink guide must be skipped");
        let err = save_doc_checked("guide/escape.md", "# Overwrite attempt\n", None).unwrap_err();
        assert!(matches!(err, SettingsError::Bad { .. }), "{err:?}");
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "# Secret outside file\n");
        assert!(keep(&link).is_err());

        // 3. Escaping symlink replacing a built-in guide surfaces an error (never silently falls back to built-in).
        let builtin_link = guides_dir.join("pr-style.md");
        std::os::unix::fs::symlink(&outside, &builtin_link).unwrap();
        assert!(matches!(guide_text_checked("pr-style.md"), Err(SettingsError::Bad { .. })));
        assert!(matches!(doc_checked("guide/pr-style.md"), Err(SettingsError::Bad { .. })));
        let fallback_text = guide_text("pr-style.md");
        assert!(fallback_text.contains("Error reading pr-style.md"), "must report error instead of silent built-in: {fallback_text}");
        assert!(!fallback_text.contains("Secret outside file"));
        assert!(save_doc_checked("guide/pr-style.md", "# Nope\n", None).is_err());
        std::fs::remove_file(&builtin_link).unwrap();

        // 4. Symlinked config root (dotfile manager / stow) works cleanly for read, save, and keep.
        let dotfiles = dir.0.join("dotfiles-wh");
        std::fs::create_dir_all(dotfiles.join("guides")).unwrap();
        std::fs::write(dotfiles.join("guides/pr-style.md"), "# Dotfiles PR style\n").unwrap();
        let linked_cfg = dir.0.join("linked-cfg");
        std::os::unix::fs::symlink(&dotfiles, &linked_cfg).unwrap();
        let prev_cfg = std::env::var_os("WH_CONFIG");
        unsafe { std::env::set_var("WH_CONFIG", &linked_cfg) };
        let res_text = guide_text_checked("pr-style.md");
        let res_save = save_doc_checked("guide/pr-style.md", "# Updated dotfiles PR style\n", None);
        match prev_cfg {
            Some(v) => unsafe { std::env::set_var("WH_CONFIG", v) },
            None => unsafe { std::env::remove_var("WH_CONFIG") },
        }
        assert_eq!(res_text.unwrap(), "# Dotfiles PR style\n");
        assert!(res_save.is_ok(), "saving inside a symlinked config root must succeed: {res_save:?}");
    }

    #[test]
    fn env_backed_settings_override_settings_json_and_report_locked_by() {
        let _lock = ENV_LOCK.blocking_lock();
        let (_dir, shared, _env) = test_env("env-backed");
        // Ensure test env is clean for these vars.
        let prev_mode = std::env::var_os("WH_MEMORY_MODE");
        let prev_notify = std::env::var_os("WH_NOTIFY");
        let prev_lin_off = std::env::var_os("WH_LINEAR_OFF");
        unsafe {
            std::env::remove_var("WH_MEMORY_MODE");
            std::env::remove_var("WH_NOTIFY");
            std::env::remove_var("WH_LINEAR_OFF");
        }
        struct Restore(Option<std::ffi::OsString>, Option<std::ffi::OsString>, Option<std::ffi::OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(v) => std::env::set_var("WH_MEMORY_MODE", v),
                        None => std::env::remove_var("WH_MEMORY_MODE"),
                    }
                    match &self.1 {
                        Some(v) => std::env::set_var("WH_NOTIFY", v),
                        None => std::env::remove_var("WH_NOTIFY"),
                    }
                    match &self.2 {
                        Some(v) => std::env::set_var("WH_LINEAR_OFF", v),
                        None => std::env::remove_var("WH_LINEAR_OFF"),
                    }
                }
            }
        }
        let _r = Restore(prev_mode, prev_notify, prev_lin_off);

        // Saving into settings.json changes live runtime behavior.
        apply_change(&shared, &json!({ "memory": { "mode": "digest" }, "notify": { "enabled": false }, "linear": { "enabled": false } })).unwrap();
        assert_eq!(crate::memory::Mode::pick(None), crate::memory::Mode::Digest);
        assert!(!crate::notify::enabled());
        assert!(!crate::linear::enabled());

        let sc1 = schema(&shared);
        let find_entry = |sc: &Value, k: &str| sc["settings"].as_array().unwrap().iter().find(|e| e["key"] == k).cloned();
        let m1 = find_entry(&sc1, "memory.mode").unwrap();
        assert_eq!(m1["value"], json!("digest"));
        assert_eq!(m1["source"], json!("settings"));
        assert!(m1["locked_by"].is_null());

        // Hub read-only appears; hidden internal.* is omitted.
        let hub_http = find_entry(&sc1, "hub.http").unwrap();
        assert_eq!(hub_http["access"], json!("read_only"));
        assert!(find_entry(&sc1, "internal.world").is_none(), "hidden entries must not appear in schema");

        // Env var wins over settings.json and reports locked_by.
        unsafe {
            std::env::set_var("WH_MEMORY_MODE", "index");
            std::env::set_var("WH_NOTIFY", "on");
        }
        assert_eq!(crate::memory::Mode::pick(None), crate::memory::Mode::Index);
        assert!(crate::notify::enabled());
        let sc2 = schema(&shared);
        let m2 = find_entry(&sc2, "memory.mode").unwrap();
        assert_eq!(m2["value"], json!("index"));
        assert_eq!(m2["source"], json!("env"));
        assert_eq!(m2["locked_by"], json!("WH_MEMORY_MODE"));
    }

    #[test]
    fn keep_awake_reads_settings_and_its_env_var_locks_it() {
        let _lock = ENV_LOCK.blocking_lock();
        let (_dir, shared, _env) = test_env("keep-awake");
        let prev = std::env::var_os(crate::power::ENV);
        struct Restore(Option<std::ffi::OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(v) => std::env::set_var(crate::power::ENV, v),
                        None => std::env::remove_var(crate::power::ENV),
                    }
                }
            }
        }
        let _r = Restore(prev);
        unsafe { std::env::remove_var(crate::power::ENV) };
        let entry = |k: &str| schema(&shared)["settings"].as_array().unwrap().iter().find(|e| e["key"] == k).cloned().unwrap();

        // Off by default, on and off from settings.json.
        assert!(!crate::power::keep_awake() && !crate::power::on_battery());
        assert_eq!(entry("power.keep_awake")["value"], json!(false));
        apply_change(&shared, &json!({ "power": { "keep_awake": true, "on_battery": true } })).unwrap();
        assert!(crate::power::keep_awake() && crate::power::on_battery());
        assert_eq!(entry("power.keep_awake")["source"], json!("settings"));
        assert!(apply_change(&shared, &json!({ "power": { "keep_awake": "yes" } })).is_err(), "a boolean, nothing else");

        // WH_KEEP_AWAKE wins and locks it, either way.
        unsafe { std::env::set_var(crate::power::ENV, "off") };
        assert!(!crate::power::keep_awake());
        let e = entry("power.keep_awake");
        assert_eq!((e["value"].clone(), e["source"].clone(), e["locked_by"].clone()), (json!(false), json!("env"), json!("WH_KEEP_AWAKE")));
        apply_change(&shared, &json!({ "power": { "keep_awake": false } })).unwrap();
        unsafe { std::env::set_var(crate::power::ENV, "on") };
        assert!(crate::power::keep_awake());
        assert_eq!(entry("power.keep_awake")["value"], json!(true));

        // A settings.json that doesn't parse (a hand edit half done) reads as
        // nothing: the hub keeps what it had instead of letting go.
        unsafe { std::env::remove_var(crate::power::ENV) };
        std::fs::write(path(), "{ \"power\": { \"keep_awake\": tr").unwrap();
        assert!(!crate::power::keep_awake(), "the plain readers say off");
    }
}
