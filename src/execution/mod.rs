//! Fleet v2's execution contracts (docs/fleet-v2.md §3, §4): the types runs,
//! attempts, bindings, workers and their wire messages share, the run-spec
//! digest, and the pure state machine.
//!
//! This module holds types, the digest and the transition table only. It
//! imports `std`, `serde`, `serde_json` and `sha2`, never another module of
//! this crate, so it can become a crate of its own (shared with `yard-types`)
//! [Yard 4]. A test below holds it to that. Code that does I/O lives in
//! `src/control/`, `src/scheduler/` and `src/worker/`.

pub mod binding;
pub mod codes;
pub mod digest;
pub mod effect;
pub mod feed;
pub mod ids;
pub mod input;
pub mod journal;
pub mod placement;
pub mod receipt;
pub mod spec;
pub mod state;
pub mod transition;
pub mod views;
pub mod wire;
pub mod worker;
pub mod workspace;

#[cfg(test)]
mod fixtures;

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    /// What the module's own code may name, besides `std`, `core`, `self`,
    /// `super` and `crate::execution`.
    const ALLOWED: &[&str] = &["serde", "serde_json", "sha2"];
    /// What its tests may add: the extracted crate's dev-dependencies.
    const ALLOWED_IN_TESTS: &[&str] = &["ed25519_compact", "base64"];

    fn files(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                files(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }

    /// The crate's dependencies, as Rust names, from Cargo.toml.
    fn dependencies(root: &Path) -> Vec<String> {
        let toml = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
        let mut out = Vec::new();
        let mut on = false;
        for line in toml.lines().map(str::trim) {
            if line.starts_with('[') {
                on = line == "[dependencies]" || line == "[dev-dependencies]";
            } else if on && let Some((name, _)) = line.split_once('=') {
                out.push(name.trim().replace('-', "_"));
            }
        }
        out
    }

    /// The text before a file's `#[cfg(test)]` module, or the whole file.
    fn non_test(text: &str) -> &str {
        text.find("#[cfg(test)]").map_or(text, |i| &text[..i])
    }

    /// Whether `text` names `name::` as a path root (not as the tail of `x_name::`).
    fn names(text: &str, name: &str) -> bool {
        let pat = format!("{name}::");
        text.match_indices(&pat).any(|(i, _)| !text[..i].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_' || c == ':'))
    }

    #[test]
    fn the_module_imports_only_std_serde_serde_json_and_sha2() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut all = Vec::new();
        files(&root.join("src/execution"), &mut all);
        assert!(all.len() >= 13, "found {} files", all.len());
        let deps = dependencies(root);
        assert!(deps.iter().any(|d| d == "tokio") && deps.iter().any(|d| d == "rusqlite"), "read Cargo.toml's dependencies: {deps:?}");
        for path in &all {
            let text = std::fs::read_to_string(path).unwrap();
            let shown = path.strip_prefix(root).unwrap().display();
            // A test-only file is declared under #[cfg(test)]; fixtures.rs is one.
            let test_only = path.file_name().is_some_and(|n| n == "fixtures.rs" || n == "tests.rs");
            let code = if test_only { "" } else { non_test(&text) };
            // Never another module of this crate, in code or tests.
            let krate = format!("{}::", "crate");
            for (i, _) in text.match_indices(&krate) {
                assert!(text[i + krate.len()..].starts_with("execution"), "{shown} names {}", &text[i..(i + 40).min(text.len())]);
            }
            for dep in &deps {
                if ALLOWED.contains(&dep.as_str()) {
                    continue;
                }
                assert!(!names(code, dep), "{shown} uses {dep}");
                if !ALLOWED_IN_TESTS.contains(&dep.as_str()) {
                    assert!(!names(&text, dep), "{shown}'s tests use {dep}");
                }
            }
            for line in code.lines().map(str::trim_start).filter(|l| l.starts_with("use ") || l.starts_with("pub use ")) {
                let path = line.trim_start_matches("pub ").trim_start_matches("use ").trim_start_matches("::");
                let root_name = path.split([':', ';', ' ', '{']).next().unwrap_or("");
                let ok = ["std", "core", "self", "super", "crate"].contains(&root_name) || ALLOWED.contains(&root_name) || path.starts_with(|c: char| c.is_ascii_uppercase());
                assert!(ok, "{shown}: {line}");
            }
        }
    }

    #[test]
    fn the_whitelist_test_would_catch_an_import() {
        // Built at run time, so this file doesn't name them itself.
        let (tokio, rusqlite) = ("tok".to_string() + "io", "rusq".to_string() + "lite");
        assert!(names(&format!("use {tokio}::sync::Mutex;"), &tokio));
        assert!(names(&format!("let x = {rusqlite}::Connection::open(p);"), &rusqlite));
        assert!(!names(&format!("use my_{tokio}::x;"), &tokio));
        assert!(!names("serde_json::to_string(x)", "serde"));
        assert_eq!(non_test("a\n#[cfg(test)]\nmod tests {}"), "a\n");
    }
}
