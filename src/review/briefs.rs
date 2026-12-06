//! The briefs review agents get. A file of the same name in
//! `~/.config/wheelhouse/briefs/review/` replaces the built-in one.

use std::collections::BTreeMap;

pub(crate) const BUILT_IN: [(&str, &str); 15] = [
    ("ground-rules.md", include_str!("../../briefs/review/ground-rules.md")),
    ("round-1.md", include_str!("../../briefs/review/round-1.md")),
    ("round-n.md", include_str!("../../briefs/review/round-n.md")),
    ("delta.md", include_str!("../../briefs/review/delta.md")),
    ("check.md", include_str!("../../briefs/review/check.md")),
    ("merge-risk.md", include_str!("../../briefs/review/merge-risk.md")),
    ("parts/merge-drafts.md", include_str!("../../briefs/review/parts/merge-drafts.md")),
    ("parts/merge-risk-add.md", include_str!("../../briefs/review/parts/merge-risk-add.md")),
    ("parts/merge-risk-start.md", include_str!("../../briefs/review/parts/merge-risk-start.md")),
    ("parts/parallel.md", include_str!("../../briefs/review/parts/parallel.md")),
    ("parts/post-ask.md", include_str!("../../briefs/review/parts/post-ask.md")),
    ("parts/post-auto.md", include_str!("../../briefs/review/parts/post-auto.md")),
    ("parts/push-check.md", include_str!("../../briefs/review/parts/push-check.md")),
    ("parts/review-default.md", include_str!("../../briefs/review/parts/review-default.md")),
    ("review-draft.md", include_str!("../../briefs/review/review-draft.md")),
];

pub fn brief(name: &str) -> String {
    if let Ok(s) = std::fs::read_to_string(crate::settings::dir().join("briefs/review").join(name)) {
        return s;
    }
    BUILT_IN.iter().find(|(n, _)| *n == name).map(|(_, s)| s.to_string()).unwrap_or_else(|| panic!("no brief {name}"))
}

pub type Vars = BTreeMap<&'static str, String>;

/// `{{NAME}}` → its value, in one pass; unknown names stay as they are.
pub fn render(tpl: &str, vars: &Vars) -> String {
    let mut out = String::with_capacity(tpl.len());
    let mut rest = tpl;
    while let Some(i) = rest.find("{{") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        let name_len = after.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(after.len());
        let name = &after[..name_len];
        if name_len > 0 && after[name_len..].starts_with("}}") {
            match vars.get(name) {
                Some(v) => out.push_str(v),
                None => {
                    out.push_str("{{");
                    out.push_str(name);
                    out.push_str("}}");
                }
            }
            rest = &after[name_len + 2..];
        } else {
            out.push_str("{{");
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_fill_and_unknown_ones_stay() {
        let mut v = Vars::new();
        v.insert("PR", "7".into());
        v.insert("X", "{{PR}}".into());
        assert_eq!(render("#{{PR}} {{NOPE}} {{X}} {{ PR }} {{", &v), "#7 {{NOPE}} {{PR}} {{ PR }} {{");
        for (name, _) in BUILT_IN {
            assert!(!brief(name).is_empty());
        }
    }

    #[test]
    fn brief_follows_wh_config() {
        let _lock = crate::settings::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-briefs-cfg-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let override_dir = dir.0.join("briefs/review");
        std::fs::create_dir_all(&override_dir).unwrap();
        std::fs::write(override_dir.join("round-1.md"), "# Custom round 1 from WH_CONFIG\n").unwrap();

        let prev = std::env::var_os("WH_CONFIG");
        // SAFETY: serialized under `crate::settings::ENV_LOCK`.
        unsafe { std::env::set_var("WH_CONFIG", &dir.0) };
        let got = brief("round-1.md");
        unsafe {
            match prev {
                Some(v) => std::env::set_var("WH_CONFIG", v),
                None => std::env::remove_var("WH_CONFIG"),
            }
        }
        assert_eq!(got, "# Custom round 1 from WH_CONFIG\n");
    }
}
