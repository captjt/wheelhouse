//! `wh settings`: inspect, change, edit, and restore Wheelhouse settings
//! through the running hub so every write goes through validation,
//! compare-and-set, history, and live events.

use anyhow::{Context, Result};
use clap::Subcommand;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use crate::{client, complete};

const TIMEOUT: Duration = Duration::from_secs(30);

/// Error carrying an explicit CLI exit code (409 -> 1, 400/422 -> 2).
#[derive(Debug)]
pub struct CliExit(pub i32, pub String);

impl std::fmt::Display for CliExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}

impl std::error::Error for CliExit {}

#[derive(Subcommand)]
pub enum SettingsCmd {
    /// List settings with their values and where each came from.
    List {
        /// Filter to one section (Review, Build, Agents, Costs, Guides).
        #[arg(long, add = complete::setting_sections())]
        section: Option<String>,
        /// Output JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show one setting's value (or a guide/brief's text).
    Get {
        #[arg(add = complete::setting_keys())]
        key: String,
        /// Output JSON.
        #[arg(long)]
        json: bool,
    },
    /// Set one setting with compare-and-set (`expect` from the value read).
    Set {
        #[arg(add = complete::setting_keys())]
        key: String,
        /// Parsed as JSON when valid, otherwise taken as a string.
        value: String,
    },
    /// Open $EDITOR on a copy of settings.json (or a guide/brief id) and save through the API.
    Edit {
        /// `settings.json` (default), or a guide/brief id like `guide/pr-style.md`.
        #[arg(add = complete::setting_targets())]
        target: Option<String>,
    },
    /// List saved backups in .history/.
    History {
        /// Optional file name or doc id (e.g. `settings.json`, `guide/pr-style.md`).
        #[arg(add = complete::setting_targets())]
        file: Option<String>,
        /// Output JSON.
        #[arg(long)]
        json: bool,
    },
    /// Restore a backup from .history/ through the hub's checks.
    Restore {
        #[arg(add = complete::history_ids())]
        id: String,
        /// Target file SHA-256 from `wh settings history` (empty string when restoring a deleted file).
        #[arg(long)]
        base: String,
    },
    /// Preview or apply the one-time move of review.lua data into settings.json.
    Migrate {
        /// Write the changes (without --apply, prints a dry-run preview).
        #[arg(long)]
        apply: bool,
        /// Output JSON.
        #[arg(long)]
        json: bool,
    },
    /// Generate docs/settings.md from the settings registry.
    Doc {
        /// Write docs/settings.md in place (default prints to stdout).
        #[arg(long)]
        write: bool,
    },
}

pub fn run(cmd: SettingsCmd) -> Result<()> {
    match cmd {
        SettingsCmd::List { section, json } => list(section.as_deref(), json),
        SettingsCmd::Get { key, json } => get(&key, json),
        SettingsCmd::Set { key, value } => set(&key, &value),
        SettingsCmd::Edit { target } => edit(target.as_deref()),
        SettingsCmd::History { file, json } => history(file.as_deref(), json),
        SettingsCmd::Restore { id, base } => restore(&id, &base),
        SettingsCmd::Migrate { apply, json } => migrate(apply, json),
        SettingsCmd::Doc { write } => doc_cmd(write),
    }
}

fn api_call(method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value)> {
    let (status, bytes) = client::call(method, path, body, TIMEOUT)?;
    let v: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    Ok((status, v))
}

fn status_err(status: u16, v: &Value) -> anyhow::Error {
    let msg = v["error"].as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
    let code = match status {
        409 => 1,
        400 | 422 => 2,
        _ => 1,
    };
    CliExit(code, msg).into()
}

fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => out.push(b as char),
            _ => {
                use std::fmt::Write;
                let _ = write!(&mut out, "%{b:02X}");
            }
        }
    }
    out
}

fn is_doc_id(key: &str) -> bool {
    key.starts_with("guide/") || key.starts_with("build/brief/") || key.starts_with("review/brief/")
}

fn list(section: Option<&str>, as_json: bool) -> Result<()> {
    let (st, schema) = api_call("GET", "/api/settings/schema", None)?;
    if !(200..300).contains(&st) {
        return Err(status_err(st, &schema));
    }
    let items: Vec<&Value> = schema["settings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e.get("value").is_some())
        .filter(|e| e["access"].as_str() != Some("hidden"))
        .filter(|e| match section {
            Some(sec) => e["section"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(sec)),
            None => true,
        })
        .collect();

    if as_json {
        println!("{}", serde_json::to_string_pretty(&items)?);
        return Ok(());
    }
    if let Some(arr) = schema.get("broken").and_then(Value::as_array) {
        for b in arr {
            let file = b["file"].as_str().unwrap_or("settings.json");
            let err = b["error"].as_str().unwrap_or("broken config");
            eprintln!("warning: {file}: {err}");
        }
    } else if let Some(b) = schema.get("broken").filter(|v| v.is_object()) {
        let file = b["file"].as_str().unwrap_or("settings.json");
        let err = b["error"].as_str().unwrap_or("broken config");
        eprintln!("warning: {file}: {err}");
    }
    if items.is_empty() {
        println!("No matching settings.");
        return Ok(());
    }
    let key_w = items.iter().filter_map(|e| e["key"].as_str()).map(str::len).max().unwrap_or(12).clamp(12, 42);
    for e in items {
        let k = e["key"].as_str().unwrap_or("");
        let src = e["source"].as_str().unwrap_or("");
        let val = format_short(&e["value"]);
        println!("{k:<key_w$}  {val:<32}  {src}");
    }
    Ok(())
}

fn get(key: &str, as_json: bool) -> Result<()> {
    if is_doc_id(key) {
        let (st, v) = api_call("GET", &format!("/api/settings/doc?id={}", enc(key)), None)?;
        if !(200..300).contains(&st) {
            return Err(status_err(st, &v));
        }
        if as_json {
            println!("{}", serde_json::to_string_pretty(&v)?);
        } else {
            print!("{}", v["text"].as_str().unwrap_or(""));
        }
        return Ok(());
    }

    let (st, schema) = api_call("GET", "/api/settings/schema", None)?;
    if !(200..300).contains(&st) {
        return Err(status_err(st, &schema));
    }
    if let Some(entry) = find_schema_entry(&schema, key) {
        if entry["access"].as_str() == Some("hidden") {
            return Err(CliExit(2, format!("unknown setting {key}")).into());
        }
        if as_json {
            println!("{}", serde_json::to_string_pretty(&entry)?);
        } else {
            println!("{}", format_value(&entry["value"]));
        }
        return Ok(());
    }
    Err(CliExit(2, format!("unknown setting {key}")).into())
}

fn find_schema_entry(schema: &Value, key: &str) -> Option<Value> {
    if let Some(e) = schema["settings"].as_array()?.iter().find(|e| e["key"].as_str() == Some(key) && e.get("value").is_some()) {
        return Some(e.clone());
    }
    // Support reading individual Build gates like `build.gates.push`.
    if let Some(gate) = key.strip_prefix("build.gates.")
        && let Some(gates) = schema["settings"].as_array()?.iter().find(|e| e["key"].as_str() == Some("build.gates"))
        && let Some(gv) = gates["value"].get(gate)
    {
        return Some(json!({
            "key": key,
            "section": gates["section"],
            "value": gv,
            "source": gates["source"],
        }));
    }
    None
}

fn set(key: &str, raw: &str) -> Result<()> {
    let (st, schema) = api_call("GET", "/api/settings/schema", None)?;
    if !(200..300).contains(&st) {
        return Err(status_err(st, &schema));
    }
    let current = find_schema_entry(&schema, key).map(|e| e["value"].clone()).unwrap_or(Value::Null);
    let parsed = parse_cli_value(raw);
    let segs = key_to_segments(key);
    let mut body = Map::new();
    insert_path(&mut body, &segs, parsed.clone());
    body.insert("expect".into(), json!({ key: current }));

    let (st, resp) = api_call("POST", "/api/settings", Some(&Value::Object(body)))?;
    if !(200..300).contains(&st) {
        return Err(status_err(st, &resp));
    }
    if parsed.is_null() {
        println!("{key} reset");
    } else {
        println!("{key} = {}", format_value(&parsed));
    }
    Ok(())
}

fn edit(target: Option<&str>) -> Result<()> {
    let target = target.unwrap_or("settings.json");
    if target == "settings.json" {
        return edit_settings_json();
    }
    if target == "review.lua" || target == "build.lua" {
        return edit_lua(target);
    }
    edit_doc(target)
}

fn edit_settings_json() -> Result<()> {
    // Single atomic snapshot: `set`, effective values for `expect`, and `version`
    // come from one schema response so `expect` always matches what the user saw.
    let (st, schema) = api_call("GET", "/api/settings/schema", None)?;
    if !(200..300).contains(&st) {
        return Err(status_err(st, &schema));
    }
    let orig_val = schema.get("set").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}));
    let orig_text = serde_json::to_string_pretty(&orig_val)? + "\n";
    let tmp = create_private_temp("settings", "json", &orig_text)?;

    run_editor(&tmp)?;
    let edited_text = std::fs::read_to_string(&tmp).with_context(|| format!("reading {}", tmp.display()))?;
    if edited_text == orig_text {
        let _ = std::fs::remove_file(&tmp);
        println!("no changes");
        return Ok(());
    }
    let edited_val: Value = match serde_json::from_str::<Value>(&edited_text) {
        Ok(v) if v.is_object() => v,
        Ok(_) => {
            return Err(CliExit(2, format!("settings.json must be a JSON object\nyour edits are kept at {}", tmp.display())).into());
        }
        Err(e) => {
            return Err(CliExit(2, format!("settings.json doesn't parse: {e}\nyour edits are kept at {}", tmp.display())).into());
        }
    };
    let (patch, expect) = build_edit_patch(&orig_val, &edited_val, &schema);
    if patch.is_empty() {
        let _ = std::fs::remove_file(&tmp);
        println!("no changes");
        return Ok(());
    }
    let mut body = patch;
    body.insert("expect".into(), Value::Object(expect));
    let (st, resp) = api_call("POST", "/api/settings", Some(&Value::Object(body)))?;
    if !(200..300).contains(&st) {
        let msg = resp["error"].as_str().map(str::to_string).unwrap_or_else(|| resp.to_string());
        let code = if st == 400 || st == 422 { 2 } else { 1 };
        return Err(CliExit(code, format!("{msg}\nyour edits are kept at {}", tmp.display())).into());
    }
    let _ = std::fs::remove_file(&tmp);
    println!("saved settings.json");
    Ok(())
}

fn edit_doc(id: &str) -> Result<()> {
    let (st, doc) = api_call("GET", &format!("/api/settings/doc?id={}", enc(id)), None)?;
    let (orig_text, base) = if (200..300).contains(&st) {
        (doc["text"].as_str().unwrap_or("").to_string(), doc["hash"].as_str().map(str::to_string))
    } else if st == 404 && id.starts_with("guide/") {
        // `base: ""` tells the hub this guide must not exist yet (409 on race).
        (String::new(), Some(String::new()))
    } else {
        return Err(status_err(st, &doc));
    };

    let safe_name: String = id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    let tmp = create_private_temp(&safe_name, "md", &orig_text)?;

    run_editor(&tmp)?;
    let edited = std::fs::read_to_string(&tmp).with_context(|| format!("reading {}", tmp.display()))?;
    if edited == orig_text {
        let _ = std::fs::remove_file(&tmp);
        println!("no changes");
        return Ok(());
    }
    let mut body = json!({ "id": id, "text": edited });
    if let Some(h) = base {
        body["base"] = json!(h);
    }
    let (st, resp) = api_call("POST", "/api/settings/doc", Some(&body))?;
    if !(200..300).contains(&st) {
        let msg = resp["error"].as_str().map(str::to_string).unwrap_or_else(|| resp.to_string());
        let code = if st == 400 || st == 422 { 2 } else { 1 };
        return Err(CliExit(code, format!("{msg}\nyour edits are kept at {}", tmp.display())).into());
    }
    let _ = std::fs::remove_file(&tmp);
    println!("saved {id}");
    Ok(())
}

fn edit_lua(file: &str) -> Result<()> {
    let (st, doc) = api_call("GET", &format!("/api/settings/lua?file={}", enc(file)), None)?;
    if !(200..300).contains(&st) {
        return Err(status_err(st, &doc));
    }
    let orig_text = doc["text"].as_str().unwrap_or("").to_string();
    let base = doc["hash"].as_str().map(str::to_string);
    let safe_name = file.trim_end_matches(".lua");
    let tmp = create_private_temp(safe_name, "lua", &orig_text)?;

    run_editor(&tmp)?;
    let edited = std::fs::read_to_string(&tmp).with_context(|| format!("reading {}", tmp.display()))?;
    if edited == orig_text {
        let _ = std::fs::remove_file(&tmp);
        println!("no changes");
        return Ok(());
    }
    let mut body = json!({ "file": file, "text": edited });
    if let Some(h) = base {
        body["base"] = json!(h);
    }
    let (st, resp) = api_call("POST", "/api/settings/lua", Some(&body))?;
    if !(200..300).contains(&st) {
        let msg = resp["error"].as_str().map(str::to_string).unwrap_or_else(|| resp.to_string());
        let code = if st == 400 || st == 422 { 2 } else { 1 };
        return Err(CliExit(code, format!("{msg}\nyour edits are kept at {}", tmp.display())).into());
    }
    let _ = std::fs::remove_file(&tmp);
    println!("saved {file}");
    Ok(())
}

fn migrate(apply: bool, as_json: bool) -> Result<()> {
    let (st, v) = if apply {
        let (pst, pv) = api_call("POST", "/api/settings/migrate", Some(&json!({ "apply": false })))?;
        if !(200..300).contains(&pst) {
            return Err(status_err(pst, &pv));
        }
        let body = json!({
            "apply": true,
            "settings_base": pv["settings_base"].as_str().unwrap_or(""),
            "lua_base": pv["lua_base"].as_str().unwrap_or(""),
        });
        api_call("POST", "/api/settings/migrate", Some(&body))?
    } else {
        api_call("POST", "/api/settings/migrate", Some(&json!({ "apply": false })))?
    };
    if !(200..300).contains(&st) {
        return Err(status_err(st, &v));
    }
    if as_json {
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    let keys: Vec<&str> = v["keys"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let fns: Vec<&str> = v["functions"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if v["nothing_to_move"].as_bool() == Some(true) {
        println!("Nothing to move from review.lua.");
    } else if apply {
        println!("Moved {} setting(s) into settings.json (backups saved in .history/).", keys.len());
        if v["lua_annotated"].as_bool() == Some(true) {
            println!("Marked review.lua with a moved-to-settings.json header (original values kept for rollback).");
        }
    } else {
        println!("Would move {} setting(s) into settings.json:", keys.len());
        for k in &keys {
            println!("  {k}");
        }
        println!("Run `wh settings migrate --apply` to write.");
    }
    if !fns.is_empty() {
        println!("Lua functions kept in review.lua: {}", fns.join(", "));
    }
    Ok(())
}

fn doc_cmd(write_file: bool) -> Result<()> {
    let path = std::path::Path::new("docs/settings.md");
    let text = if path.exists() {
        let existing = std::fs::read_to_string(path)?;
        crate::settings::docgen::splice(&existing)?
    } else {
        crate::settings::docgen::render_registry()
    };
    if write_file {
        std::fs::write(path, &text)?;
        println!("wrote docs/settings.md");
    } else {
        print!("{text}");
    }
    Ok(())
}

fn history(file: Option<&str>, as_json: bool) -> Result<()> {
    let path = match file {
        Some(f) => format!("/api/settings/history?file={}", enc(f)),
        None => "/api/settings/history".to_string(),
    };
    let (st, v) = api_call("GET", &path, None)?;
    if !(200..300).contains(&st) {
        return Err(status_err(st, &v));
    }
    if as_json {
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    let list = v.as_array().map(Vec::as_slice).unwrap_or(&[]);
    if list.is_empty() {
        println!("No history entries.");
        return Ok(());
    }
    for e in list {
        let id = e["id"].as_str().unwrap_or("");
        let at = e["at"].as_str().unwrap_or("");
        let bytes = e["bytes"].as_u64().unwrap_or(0);
        let base = e["target_hash"].as_str().unwrap_or("");
        println!("{id}  {at}  {bytes}B  base={base}");
    }
    Ok(())
}

fn restore(id: &str, base: &str) -> Result<()> {
    let body = json!({ "id": id, "base": base });
    let (st, v) = api_call("POST", "/api/settings/history/restore", Some(&body))?;
    if !(200..300).contains(&st) {
        return Err(status_err(st, &v));
    }
    let file = v["file"].as_str().unwrap_or(id);
    println!("restored {file} from {id}");
    Ok(())
}

/// Create a brand-new, owner-only (`0o600`) temp file for `$EDITOR`, retrying
/// on name collisions so drafts never follow symlinks or reuse existing paths.
fn create_private_temp(stem: &str, ext: &str, contents: &str) -> Result<PathBuf> {
    create_private_temp_in(&std::env::temp_dir(), stem, ext, contents)
}

fn create_private_temp_in(dir: &std::path::Path, stem: &str, ext: &str, contents: &str) -> Result<PathBuf> {
    use std::io::Write;
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let pid = std::process::id();
    for attempt in 0u32..64 {
        let name = if attempt == 0 { format!("wh-{stem}-{pid}-{ms}.{ext}") } else { format!("wh-{stem}-{pid}-{ms}-{attempt}.{ext}") };
        let path = dir.join(name);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(mut file) => {
                file.write_all(contents.as_bytes()).with_context(|| format!("writing {}", path.display()))?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(anyhow::Error::from(e)).with_context(|| format!("creating {}", path.display())),
        }
    }
    anyhow::bail!("couldn't allocate a temp file in {}", dir.display())
}

fn run_editor(path: &std::path::Path) -> Result<()> {
    let editor =
        std::env::var("VISUAL").ok().filter(|s| !s.trim().is_empty()).or_else(|| std::env::var("EDITOR").ok().filter(|s| !s.trim().is_empty())).unwrap_or_else(|| "vi".to_string());
    // Run via `sh -c` following git's convention so `EDITOR="code --wait"` works.
    let status = Command::new("/bin/sh").arg("-c").arg(format!("{editor} \"$1\"")).arg("--").arg(path).status().with_context(|| format!("starting editor `{editor}`"))?;
    if !status.success() {
        return Err(CliExit(1, format!("editor `{editor}` exited with {status}\nyour edits are kept at {}", path.display())).into());
    }
    Ok(())
}

/// Parse a CLI setting value as JSON when valid, otherwise keep as a string.
pub(crate) fn parse_cli_value(raw: &str) -> Value {
    serde_json::from_str::<Value>(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
}

/// Split a dotted setting key into JSON object path segments, keeping captured
/// repo slugs (which may contain dots) as a single segment.
pub(crate) fn key_to_segments(key: &str) -> Vec<String> {
    if let Some((setting, cap)) = crate::settings::registry::find(key) {
        return setting.key.split('.').map(|seg| if seg == "*" { cap.clone().unwrap_or_else(|| "*".into()) } else { seg.to_string() }).collect();
    }
    key.split('.').map(str::to_string).collect()
}

fn insert_path(root: &mut Map<String, Value>, path: &[String], val: Value) {
    let Some((first, rest)) = path.split_first() else { return };
    if rest.is_empty() {
        root.insert(first.clone(), val);
        return;
    }
    let entry = root.entry(first.clone()).or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    if let Value::Object(map) = entry {
        insert_path(map, rest, val);
    }
}

/// Recursively diff two JSON objects for settings merged key-by-key
/// (`build.gates`, `checks`, `prices`), emitting explicit `null` for any member
/// deleted in `edited` so recursive `settings::merge` removes it.
fn object_patch_with_nulls(orig: &Value, edited: &Value) -> Value {
    match (orig, edited) {
        (Value::Object(o), Value::Object(e)) => {
            let mut out = Map::new();
            for (k, ev) in e {
                match o.get(k) {
                    Some(ov) if ov == ev => {}
                    Some(ov) if ov.is_object() && ev.is_object() => {
                        let sub = object_patch_with_nulls(ov, ev);
                        if sub.as_object().is_some_and(|m| !m.is_empty()) {
                            out.insert(k.clone(), sub);
                        }
                    }
                    _ => {
                        out.insert(k.clone(), ev.clone());
                    }
                }
            }
            for k in o.keys() {
                if !e.contains_key(k) {
                    out.insert(k.clone(), Value::Null);
                }
            }
            Value::Object(out)
        }
        _ => edited.clone(),
    }
}

fn is_merged_object_setting(key: &str) -> bool {
    matches!(
        crate::settings::registry::find(key).map(|(s, _)| s.kind),
        Some(crate::settings::registry::Kind::Checks | crate::settings::registry::Kind::Gates | crate::settings::registry::Kind::Prices)
    )
}

/// Compute a minimal patch (with `null` for removed keys and removed object
/// members) and a matching `expect` CAS map from `schema` for every changed key
/// in an edited copy of `settings.json`.
pub(crate) fn build_edit_patch(orig: &Value, edited: &Value, schema: &Value) -> (Map<String, Value>, Map<String, Value>) {
    let mut patch = Map::new();
    let mut expect = Map::new();
    let keys = crate::settings::diff_settings_keys(orig, edited);
    for key in keys {
        let segs = key_to_segments(&key);
        let old_val = lookup_path(orig, &segs).cloned().unwrap_or(Value::Null);
        let new_val = match lookup_path(edited, &segs) {
            Some(ev) if is_merged_object_setting(&key) && old_val.is_object() && ev.is_object() => object_patch_with_nulls(&old_val, ev),
            Some(ev) => ev.clone(),
            None => Value::Null,
        };
        insert_path(&mut patch, &segs, new_val);
        let cur_val = find_schema_entry(schema, &key).map(|e| e["value"].clone()).unwrap_or(old_val);
        expect.insert(key, cur_val);
    }
    // Also detect keys removed from `orig` that might be nested containers.
    let mut orig_keys = BTreeSet::new();
    collect_leaf_keys(orig, &mut Vec::new(), &mut orig_keys);
    for key in orig_keys {
        if expect.contains_key(&key) {
            continue;
        }
        let segs = key_to_segments(&key);
        if lookup_path(edited, &segs).is_none() {
            insert_path(&mut patch, &segs, Value::Null);
            let cur_val = find_schema_entry(schema, &key).map(|e| e["value"].clone()).unwrap_or_else(|| lookup_path(orig, &segs).cloned().unwrap_or(Value::Null));
            expect.insert(key, cur_val);
        }
    }
    (patch, expect)
}

fn lookup_path<'a>(root: &'a Value, segs: &[String]) -> Option<&'a Value> {
    let mut cur = root;
    for s in segs {
        cur = cur.as_object()?.get(s)?;
    }
    Some(cur)
}

fn collect_leaf_keys(v: &Value, at: &mut Vec<String>, out: &mut BTreeSet<String>) {
    if !at.is_empty() && crate::settings::registry::find_path(at).is_some() {
        out.insert(at.join("."));
        return;
    }
    if let Value::Object(m) = v {
        for (k, val) in m {
            at.push(k.clone());
            collect_leaf_keys(val, at, out);
            at.pop();
        }
    }
}

fn format_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn format_short(v: &Value) -> String {
    let s = format_value(v).replace('\n', " ");
    if s.chars().count() > 32 { format!("{}…", s.chars().take(31).collect::<String>()) } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_value_parses_json_or_falls_back_to_string() {
        assert_eq!(parse_cli_value("5"), json!(5));
        assert_eq!(parse_cli_value("true"), json!(true));
        assert_eq!(parse_cli_value("null"), Value::Null);
        assert_eq!(parse_cli_value("[\"claude\",\"codex\"]"), json!(["claude", "codex"]));
        assert_eq!(parse_cli_value("herdr"), json!("herdr"));
        assert_eq!(parse_cli_value("hello world"), json!("hello world"));
    }

    #[test]
    fn key_to_segments_preserves_dotted_repo_slug() {
        assert_eq!(key_to_segments("build.repos.acme/my.repo.notes"), vec!["build", "repos", "acme/my.repo", "notes"]);
        assert_eq!(key_to_segments("review.max_rounds"), vec!["review", "max_rounds"]);
        assert_eq!(key_to_segments("build.gates.push"), vec!["build", "gates", "push"]);
    }

    #[test]
    fn build_edit_patch_computes_added_changed_and_removed_keys_with_expect() {
        let orig = json!({ "review": { "max_rounds": 4 }, "build": { "fix_loops": 2 } });
        let edited = json!({ "review": { "max_rounds": 6 }, "runtime": "herdr" });
        let schema = json!({
            "settings": [
                { "key": "review.max_rounds", "value": 4 },
                { "key": "build.fix_loops", "value": 2 },
                { "key": "runtime", "value": "rex" },
            ]
        });
        let (patch, expect) = build_edit_patch(&orig, &edited, &schema);
        assert_eq!(patch["review"]["max_rounds"], json!(6));
        assert_eq!(patch["build"]["fix_loops"], Value::Null);
        assert_eq!(patch["runtime"], json!("herdr"));
        assert_eq!(expect["review.max_rounds"], json!(4));
        assert_eq!(expect["build.fix_loops"], json!(2));
        assert_eq!(expect["runtime"], json!("rex"));
    }

    #[cfg(unix)]
    #[test]
    fn edit_temp_draft_is_0600_and_never_overwrites_existing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-edit-mode-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        std::fs::create_dir_all(&dir.0).unwrap();

        let p1 = create_private_temp_in(&dir.0, "settings", "json", "{}\n").unwrap();
        let mode = std::fs::metadata(&p1).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "edit draft must be 0600, got {:o}", mode);
        assert_eq!(std::fs::read_to_string(&p1).unwrap(), "{}\n");

        // Creating another in the same millisecond retries and produces a distinct 0600 file.
        let p2 = create_private_temp_in(&dir.0, "settings", "json", "{\"a\":1}\n").unwrap();
        assert_ne!(p1, p2);
        assert_eq!(std::fs::metadata(&p2).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&p1).unwrap(), "{}\n");
        assert_eq!(std::fs::read_to_string(&p2).unwrap(), "{\"a\":1}\n");
    }

    #[test]
    fn build_edit_patch_emits_null_for_deleted_check_and_deleted_gate() {
        let orig = json!({
            "build": {
                "gates": { "open": "auto", "push": "auto" },
                "repos": {
                    "acme/api": {
                        "checks": { "test": "cargo test", "lint": "cargo clippy" }
                    }
                }
            }
        });
        let edited = json!({
            "build": {
                "gates": { "open": "auto" },
                "repos": {
                    "acme/api": {
                        "checks": { "test": "cargo test" }
                    }
                }
            }
        });
        let schema = json!({
            "settings": [
                { "key": "build.gates", "value": { "open": "auto", "push": "auto" } },
                { "key": "build.repos.acme/api.checks", "value": { "test": "cargo test", "lint": "cargo clippy" } },
            ]
        });
        let (patch, _expect) = build_edit_patch(&orig, &edited, &schema);
        assert_eq!(patch["build"]["gates"]["push"], Value::Null, "removed gate must emit null: {patch:?}");
        assert_eq!(patch["build"]["repos"]["acme/api"]["checks"]["lint"], Value::Null, "removed check must emit null: {patch:?}");

        // Applying that patch via settings::merge actually removes both deleted members.
        let mut merged = orig.clone();
        crate::settings::merge(&mut merged, &Value::Object(patch));
        assert!(merged["build"]["gates"].get("push").is_none());
        assert_eq!(merged["build"]["gates"]["open"], json!("auto"));
        assert!(merged["build"]["repos"]["acme/api"]["checks"].get("lint").is_none());
        assert_eq!(merged["build"]["repos"]["acme/api"]["checks"]["test"], json!("cargo test"));
    }
}
