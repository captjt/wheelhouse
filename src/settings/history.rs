//! Settings backup history under `~/.config/wheelhouse/.history/`:
//! listing, safe reading, and validated restore.

use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};

use super::{Doc, SettingsError, dir, keep, path as settings_path, sha256_bytes, sha256_hex, write};

#[derive(Clone, Debug)]
pub struct HistoryEntry {
    pub id: String,
    pub file: String,
    pub at: String,
    pub bytes: u64,
    pub target_hash: String,
}

impl HistoryEntry {
    pub fn json(&self) -> Value {
        json!({
            "id": self.id,
            "file": self.file,
            "at": self.at,
            "bytes": self.bytes,
            "target_hash": self.target_hash,
        })
    }
}

/// SHA-256 of the current target file on disk (raw bytes for `settings.json`,
/// including when broken; effective text for docs) for restore CAS checks.
pub fn target_hash_for_file(file: &str) -> String {
    if file == "settings.json" {
        let bytes = std::fs::read(settings_path()).unwrap_or_default();
        return sha256_bytes(&bytes);
    }
    if let Some(doc_id) = doc_id_for_rel(file)
        && let Ok(d) = super::doc(&doc_id)
    {
        return sha256_hex(&d.text());
    }
    if file == "review.lua" {
        return std::fs::read(crate::review::config::path()).map(|b| sha256_bytes(&b)).unwrap_or_default();
    }
    if file == "build.lua" {
        return std::fs::read(crate::build::config::path()).map(|b| sha256_bytes(&b)).unwrap_or_default();
    }
    String::new()
}

pub fn history_dir() -> PathBuf {
    dir().join(".history")
}

/// Normalize a `?file=` query parameter (accepting relative paths like
/// `settings.json`, `guides/pr-style.md`, `briefs/review/round-1.md`, or doc
/// ids like `guide/pr-style.md`, `review/brief/round-1.md`).
pub fn normalize_file_filter(file: &str) -> Result<String, SettingsError> {
    let f = file.trim();
    if f.is_empty() {
        return Ok(String::new());
    }
    validate_rel_id(f)?;
    if let Some(name) = f.strip_prefix("guide/") {
        return Ok(format!("guides/{name}"));
    }
    if let Some(name) = f.strip_prefix("build/brief/") {
        return Ok(format!("briefs/build/{name}"));
    }
    if let Some(name) = f.strip_prefix("review/brief/") {
        return Ok(format!("briefs/review/{name}"));
    }
    Ok(f.to_string())
}

/// Reject any history id or relative file name containing traversal (`..`),
/// leading `/`, backslashes, NUL bytes, or non-normal path components.
pub fn validate_rel_id(id: &str) -> Result<(), SettingsError> {
    let bad = |msg: &str| SettingsError::Bad { error: msg.to_string(), key: None };
    if id.is_empty() || id.starts_with('/') || id.contains('\\') || id.contains('\0') {
        return Err(bad("invalid history id"));
    }
    let mut count = 0usize;
    for comp in Path::new(id).components() {
        match comp {
            Component::Normal(_) => count += 1,
            _ => return Err(bad("invalid history id: path traversal isn't allowed")),
        }
    }
    if count == 0 {
        return Err(bad("invalid history id"));
    }
    Ok(())
}

/// Resolve `id` to an existing file strictly inside `.history/`.
pub fn resolve(id: &str) -> Result<PathBuf, SettingsError> {
    validate_rel_id(id)?;
    let root = history_dir();
    let candidate = root.join(id);
    if !candidate.exists() {
        return Err(SettingsError::NotFound(format!("no history entry {id}")));
    }
    let map_io = |e: std::io::Error| {
        if e.kind() == std::io::ErrorKind::NotFound { SettingsError::NotFound(format!("no history entry {id}")) } else { SettingsError::Internal(e.into()) }
    };
    let root_canon = std::fs::canonicalize(&root).map_err(map_io)?;
    let file_canon = std::fs::canonicalize(&candidate).map_err(map_io)?;
    if !file_canon.starts_with(&root_canon) || !file_canon.is_file() {
        return Err(SettingsError::Bad { error: "invalid history id: outside .history/".into(), key: None });
    }
    Ok(file_canon)
}

/// Split `<file>.<stamp>` back into `(file, iso_timestamp)`.
fn parse_entry_id(id: &str) -> Option<(String, String)> {
    let (file, raw_stamp) = id.rsplit_once('.')?;
    if file.is_empty() || raw_stamp.is_empty() {
        return None;
    }
    let at = decode_stamp(raw_stamp);
    Some((file.to_string(), at))
}

/// Convert `keep()`'s filename-safe timestamp (`2026-12-06T12-30-00-123Z` or
/// `2026-12-06T12-30-00-123Z-1`) back into an RFC 3339 timestamp when possible.
fn decode_stamp(raw: &str) -> String {
    let core = raw.split_once('Z').map(|(head, _)| head).unwrap_or(raw);
    let Some((date, time_part)) = core.split_once('T') else {
        return raw.to_string();
    };
    let parts: Vec<&str> = time_part.split('-').collect();
    if parts.len() == 4 {
        format!("{date}T{}:{}:{}.{}Z", parts[0], parts[1], parts[2], parts[3])
    } else if parts.len() == 3 {
        format!("{date}T{}:{}:{}Z", parts[0], parts[1], parts[2])
    } else {
        raw.to_string()
    }
}

/// List history entries, optionally filtered by `file`, newest first.
pub fn list(file: Option<&str>) -> Result<Vec<HistoryEntry>, SettingsError> {
    let filter = match file {
        Some(f) if !f.trim().is_empty() => Some(normalize_file_filter(f)?),
        _ => None,
    };
    let root = history_dir();
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    collect(&root, &root, &mut out).map_err(SettingsError::Internal)?;
    if let Some(f) = filter {
        out.retain(|e| e.file == f);
    }
    let mut hashes = std::collections::BTreeMap::<String, String>::new();
    for e in &mut out {
        e.target_hash = hashes.entry(e.file.clone()).or_insert_with(|| target_hash_for_file(&e.file)).clone();
    }
    out.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| b.id.cmp(&a.id)));
    Ok(out)
}

fn collect(root: &Path, cur: &Path, out: &mut Vec<HistoryEntry>) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(cur)? {
        let entry = entry?;
        let p = entry.path();
        let meta = std::fs::symlink_metadata(&p)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect(root, &p, out)?;
        } else if meta.is_file() {
            let Ok(rel) = p.strip_prefix(root) else { continue };
            let id = rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
            let (file, at) = parse_entry_id(&id).unwrap_or_else(|| (id.clone(), String::new()));
            out.push(HistoryEntry { id, file, at, bytes: meta.len(), target_hash: String::new() });
        }
    }
    Ok(())
}

/// Read the raw text of a history entry.
/// Whether a history entry is a version of settings.json.
pub fn is_settings(id: &str) -> bool {
    parse_entry_id(id).is_some_and(|(file, _)| file == "settings.json")
}

pub fn read(id: &str) -> Result<String, SettingsError> {
    let p = resolve(id)?;
    std::fs::read_to_string(&p).map_err(|e| SettingsError::Internal(e.into()))
}

#[derive(Debug)]
pub struct Restored {
    pub file: String,
    pub doc: Option<Doc>,
    pub changed: Vec<String>,
    pub parsed_settings: Option<Value>,
}

/// Restore a history entry through the same validation checks as a save,
/// enforcing `base` CAS (and re-reading `settings.json` right before writing
/// to catch mid-validation hand edits), keeping the current file in `.history/`
/// first.
pub fn restore(id: &str, base: &str) -> Result<Restored, SettingsError> {
    restore_with_hook(id, base, None)
}

pub(crate) fn restore_with_hook(id: &str, base: &str, before_write: Option<&dyn Fn()>) -> Result<Restored, SettingsError> {
    let p = resolve(id)?;
    let (file, _) = parse_entry_id(id).ok_or_else(|| SettingsError::Bad { error: format!("can't tell which file {id} belongs to"), key: None })?;
    let text = std::fs::read_to_string(&p).map_err(|e| SettingsError::Internal(e.into()))?;

    if file == "settings.json" {
        let target = settings_path();
        let read_raw = |path: &Path| -> Result<Vec<u8>, SettingsError> {
            match std::fs::read(path) {
                Ok(b) => Ok(b),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
                Err(e) => Err(SettingsError::Internal(e.into())),
            }
        };
        let cur_bytes = read_raw(&target)?;
        let cur_text = String::from_utf8_lossy(&cur_bytes).into_owned();
        let now_hash = sha256_bytes(&cur_bytes);
        if now_hash != base {
            return Err(SettingsError::DocConflict { error: "settings.json changed on disk since you opened it".into(), hash: now_hash, text: cur_text });
        }
        let parsed = super::parse_settings_json(&text)?;
        let Some(obj) = parsed.as_object() else {
            return Err(SettingsError::Broken { error: "settings.json must be a JSON object".into(), line: 1, column: 1 });
        };
        let validated = super::registry::validate_patch(obj)?;
        if !validated.meta_updates.is_empty() {
            return Err(SettingsError::Bad { error: "history entry contains non-file settings keys".into(), key: None });
        }
        super::check_checkouts(&parsed)?;
        super::check_prices(&parsed, &parsed).map_err(|e| SettingsError::Bad { error: format!("{e:#}"), key: Some("prices".into()) })?;
        super::check(&parsed).map_err(|e| SettingsError::Bad { error: format!("{e:#}"), key: None })?;
        if let Some(hook) = before_write {
            hook();
        }
        // Re-read raw bytes right before backup/write so a hand edit made while
        // Lua validation ran is never overwritten.
        let latest_bytes = read_raw(&target)?;
        if latest_bytes != cur_bytes {
            let latest_hash = sha256_bytes(&latest_bytes);
            let latest_text = String::from_utf8_lossy(&latest_bytes).into_owned();
            return Err(SettingsError::DocConflict { error: "settings.json changed on disk while validating".into(), hash: latest_hash, text: latest_text });
        }
        let old_val = serde_json::from_str::<Value>(&cur_text).unwrap_or_else(|_| json!({}));
        let changed = super::diff_settings_keys(&old_val, &parsed);
        keep(&target).map_err(SettingsError::Internal)?;
        let out_text = serde_json::to_string_pretty(&parsed).map_err(|e| SettingsError::Internal(e.into()))? + "\n";
        write(&target, &out_text).map_err(SettingsError::Internal)?;
        return Ok(Restored { file, doc: None, changed: if changed.is_empty() { vec!["file:settings.json".into()] } else { changed }, parsed_settings: Some(parsed) });
    }

    if let Some(doc_id) = doc_id_for_rel(&file) {
        let doc = super::save_doc_checked(&doc_id, &text, Some(base))?;
        return Ok(Restored { file, doc: Some(doc), changed: vec![format!("doc:{doc_id}")], parsed_settings: None });
    }

    if file == "review.lua" || file == "build.lua" {
        return Err(SettingsError::Forbidden(format!("restoring {file} over the API is refused: reaches outside the wall; copy it from ~/.config/wheelhouse/.history/ yourself")));
    }

    Err(SettingsError::Bad { error: format!("restoring {file} isn't supported"), key: None })
}

fn doc_id_for_rel(file: &str) -> Option<String> {
    if let Some(name) = file.strip_prefix("guides/") {
        return Some(format!("guide/{name}"));
    }
    if let Some(name) = file.strip_prefix("briefs/build/") {
        return Some(format!("build/brief/{name}"));
    }
    if let Some(name) = file.strip_prefix("briefs/review/") {
        return Some(format!("review/brief/{name}"));
    }
    None
}
