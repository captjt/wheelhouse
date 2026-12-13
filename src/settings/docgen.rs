//! Generate `docs/settings.md` from [`super::registry::REGISTRY`].
//!
//! Run `wh settings doc --write` whenever a setting is added or changed.
//! Parity tests fail if `docs/settings.md` drifts from the registry.

#[cfg(test)]
use std::collections::BTreeSet;

use super::registry::{Access, Kind, REGISTRY, Setting, Store};

fn kind_words(kind: &Kind) -> String {
    match kind {
        Kind::Bool => "boolean".into(),
        Kind::Int { min, max } => format!("integer ({min}..{max})"),
        Kind::Float { min_milli, max_milli } => {
            format!("number ({:.3}..{:.3})", *min_milli as f64 / 1000.0, *max_milli as f64 / 1000.0)
        }
        Kind::Choice(opts) => opts.iter().map(|o| format!("`{o}`")).collect::<Vec<_>>().join(" \\| "),
        Kind::Text { multiline: true } => "multiline text".into(),
        Kind::Text { multiline: false } => "text".into(),
        Kind::List(inner) => format!("list of {}", kind_words(inner)),
        Kind::Agent => "agent (`claude`, `codex`, `agy`, `pi`)".into(),
        Kind::AgentCfg => "agent config (`program`, `args`, `extra_args`)".into(),
        Kind::Path { dir: true } => "folder path".into(),
        Kind::Path { dir: false } => "file path".into(),
        Kind::Duration { min_s, max_s } => format!("seconds ({min_s}..{max_s})"),
        Kind::PostRule => "posting rule (`ask`, `auto`, or `{auto: {...}}`)".into(),
        Kind::EffortRule => "effort rule (level or `{by_size, default}`)".into(),
        Kind::Gates => "gate map (`ask` or `auto`)".into(),
        Kind::Checks => "witnessed check map".into(),
        Kind::Prices => "model price map (USD / 1M tokens)".into(),
        Kind::Doc => "Markdown document".into(),
        Kind::Secret => "write-only secret (Keychain)".into(),
        Kind::LuaFile => "Lua file".into(),
        Kind::SavedViews => "list of saved views".into(),
        Kind::Accounts => "list of accounts (`name`, `apps`, `workers`, `max`)".into(),
        Kind::Aging => "aging map (`normal`, `background`: a duration)".into(),
        Kind::Admission => "limit map (`submit_per_s`, `submit_burst`, `queued_max`, `queued_per_project`; 0 is off)".into(),
    }
}

fn default_words(s: &Setting) -> String {
    match s.default {
        Some(raw) => format!("`{raw}`"),
        None => match s.store {
            Store::Secret(_) => "not set".into(),
            Store::Doc => "built-in".into(),
            Store::Lua(_) => "optional".into(),
            _ => "none".into(),
        },
    }
}

fn esc_cell(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ")
}

pub const BEGIN_MARKER: &str = "<!-- BEGIN GENERATED REGISTRY -->";
pub const END_MARKER: &str = "<!-- END GENERATED REGISTRY -->";

/// Render the registry reference block placed between [`BEGIN_MARKER`] and
/// [`END_MARKER`] in `docs/settings.md`.
pub fn render_registry() -> String {
    let mut out = String::new();
    out.push_str("<!-- Generated from src/settings/registry.rs by `wh settings doc --write`. Do not edit between markers. -->\n\n");

    let mut sections: Vec<&'static str> = Vec::new();
    for s in REGISTRY {
        if s.access == Access::Hidden {
            continue;
        }
        if !sections.contains(&s.section) {
            sections.push(s.section);
        }
    }

    for sec in sections {
        out.push_str(&format!("### {sec}\n\n"));
        out.push_str("| Key | Type | Default | Env | Notes |\n");
        out.push_str("| --- | --- | --- | --- | --- |\n");
        for s in REGISTRY.iter().filter(|s| s.access != Access::Hidden && s.section == sec) {
            let env = s.env.map(|v| format!("`{v}`")).unwrap_or_else(|| "none".into());
            let mut notes = esc_cell(s.help);
            if let Some(reason) = s.readonly_reason() {
                notes.push_str(&format!(" (read-only: {reason})"));
            } else if s.access == Access::ReadOnly {
                notes.push_str(" (read-only)");
            }
            if s.restart {
                notes.push_str(" (restart required)");
            }
            out.push_str(&format!("| `{}` | {} | {} | {} | {} |\n", s.key, kind_words(&s.kind), default_words(s), env, notes));
        }
        out.push('\n');
    }

    out
}

/// Splice the generated registry block between [`BEGIN_MARKER`] and
/// [`END_MARKER`] in an existing `docs/settings.md`, preserving all prose
/// outside the markers verbatim.
pub fn splice(existing: &str) -> anyhow::Result<String> {
    let start = existing.find(BEGIN_MARKER).ok_or_else(|| anyhow::anyhow!("missing {BEGIN_MARKER} in docs/settings.md"))?;
    let after_begin = start + BEGIN_MARKER.len();
    let end = existing[after_begin..].find(END_MARKER).map(|i| after_begin + i).ok_or_else(|| anyhow::anyhow!("missing {END_MARKER} in docs/settings.md"))?;
    let mut out = String::with_capacity(existing.len() + 2048);
    out.push_str(&existing[..after_begin]);
    out.push('\n');
    out.push_str(&render_registry());
    out.push_str(&existing[end..]);
    Ok(out)
}

/// Collect every `WH_[A-Z0-9_]+` token referenced in `src/` (used by parity tests).
#[cfg(test)]
fn scan_wh_env_vars(root: &std::path::Path) -> BTreeSet<String> {
    let mut vars = BTreeSet::new();
    fn walk(dir: &std::path::Path, out: &mut BTreeSet<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|e| e == "rs")
                && let Ok(text) = std::fs::read_to_string(&p)
            {
                let bytes = text.as_bytes();
                let mut i = 0;
                while i + 3 < bytes.len() {
                    if &bytes[i..i + 3] == b"WH_" && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_')) {
                        let mut j = i + 3;
                        while j < bytes.len() && (bytes[j].is_ascii_uppercase() || bytes[j].is_ascii_digit() || bytes[j] == b'_') {
                            j += 1;
                        }
                        if j > i + 3 {
                            let tok = &text[i..j];
                            if !tok.starts_with("WH__") {
                                out.insert(tok.to_string());
                            }
                        }
                        i = j;
                        continue;
                    }
                    i += 1;
                }
            }
        }
    }
    walk(root, &mut vars);
    vars
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn docs_settings_md_matches_registry() {
        let doc_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/settings.md");
        let actual = std::fs::read_to_string(&doc_path).expect("read docs/settings.md");
        let expected = splice(&actual).expect("docs/settings.md missing generated markers");
        assert_eq!(actual, expected, "docs/settings.md is out of date; run `wh settings doc --write`");
    }

    #[test]
    fn every_wh_env_var_in_src_is_registered() {
        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let found = scan_wh_env_vars(&src_dir);
        let mut registered = BTreeSet::new();
        for s in REGISTRY {
            if let Some(v) = s.env {
                registered.insert(v.to_string());
            }
            if let Store::Env(v) = s.store {
                registered.insert(v.to_string());
            }
        }
        let missing: Vec<String> = found.difference(&registered).cloned().collect();
        assert!(missing.is_empty(), "WH_* env vars in src/ missing from REGISTRY: {missing:?}");
    }

    /// Fleet v2's object settings (docs/fleet-v2.md §18.13) that the web and
    /// Mac apps don't render yet: both hide a setting whose kind they don't
    /// know (`canRenderSchemaEntry`), and `wh settings` edits it. M3-G and
    /// M3-H render them; each leaves this list as it lands.
    const APP_PENDING_KINDS: &[&str] = &["accounts", "aging", "admission"];

    #[test]
    fn web_and_mac_renderers_support_every_registry_kind() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let web_api = std::fs::read_to_string(root.join("web/src/settings/api.ts")).expect("read web/src/settings/api.ts");
        let mac_model = std::fs::read_to_string(root.join("mac/Sources/Wheelhouse/SettingsModel.swift")).expect("read SettingsModel.swift");

        let mut kinds = BTreeSet::new();
        for s in REGISTRY {
            if let Some(k) = s.kind.type_json()["kind"].as_str() {
                kinds.insert(k.to_string());
            }
        }
        for k in kinds.iter().filter(|k| !APP_PENDING_KINDS.contains(&k.as_str())) {
            let quoted = format!("\"{k}\"");
            assert!(web_api.contains(&quoted), "web/src/settings/api.ts missing registry kind {quoted}");
            assert!(mac_model.contains(&quoted), "mac/Sources/Wheelhouse/SettingsModel.swift missing registry kind {quoted}");
        }
    }
}
