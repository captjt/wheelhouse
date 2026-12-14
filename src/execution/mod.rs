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

    // ---- §3 and §4, item for item ----------------------------------------------
    //
    // Every struct, enum, type alias and constant the doc's Rust blocks in §3
    // and §4 define is here with the same attributes and members, token for
    // token (comments and trailing commas aside), and every `pub fn` signature
    // the doc gives is here too. Bodies aren't compared.

    /// Rust source with its comments removed (string-aware).
    fn strip_comments(src: &str) -> String {
        let (mut out, mut chars) = (String::new(), src.chars().peekable());
        let mut in_str = false;
        while let Some(c) = chars.next() {
            if in_str {
                out.push(c);
                if c == '\\' {
                    out.extend(chars.next());
                } else if c == '"' {
                    in_str = false;
                }
            } else if c == '"' {
                in_str = true;
                out.push(c);
            } else if c == '/' && chars.peek() == Some(&'/') {
                while chars.peek().is_some_and(|&n| n != '\n') {
                    chars.next();
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    /// Identifiers, string literals and single punctuation marks.
    fn tokens(src: &str) -> Vec<String> {
        let (mut out, mut chars) = (Vec::new(), src.chars().peekable());
        while let Some(c) = chars.next() {
            if c.is_whitespace() {
                continue;
            }
            let mut t = c.to_string();
            if c == '"' {
                while let Some(n) = chars.next() {
                    t.push(n);
                    if n == '\\' {
                        t.extend(chars.next());
                    } else if n == '"' {
                        break;
                    }
                }
            } else if c.is_alphanumeric() || c == '_' {
                while chars.peek().is_some_and(|n| n.is_alphanumeric() || *n == '_') {
                    t.extend(chars.next());
                }
            }
            out.push(t);
        }
        // A trailing comma is formatting, not shape.
        let mut kept: Vec<String> = Vec::with_capacity(out.len());
        for (i, t) in out.iter().enumerate() {
            if t == "," && out.get(i + 1).is_some_and(|n| n == "}" || n == ")" || n == "]") {
                continue;
            }
            kept.push(t.clone());
        }
        kept
    }

    /// The end of the item at `i` (exclusive): a struct's or enum's matching
    /// brace (or a tuple struct's `;`), or a type's or constant's `;` at depth 0.
    fn item_end(t: &[String], i: usize) -> usize {
        let braced = (t[i + 1] == "struct" || t[i + 1] == "enum") && t.get(i + 3).is_some_and(|x| x == "{");
        let mut depth = 0i32;
        for (j, tok) in t.iter().enumerate().skip(i) {
            match tok.as_str() {
                "{" | "(" | "[" => depth += 1,
                "}" | ")" | "]" => {
                    depth -= 1;
                    if braced && depth == 0 {
                        return j + 1;
                    }
                }
                ";" if depth == 0 => return j + 1,
                _ => {}
            }
        }
        t.len()
    }

    /// Items by name: `struct`, `enum`, `type` and `const` with the attributes
    /// before them; and every `pub fn` signature, up to its body or `;`.
    fn items(t: &[String]) -> (std::collections::BTreeMap<String, Vec<String>>, Vec<Vec<String>>) {
        let mut found = std::collections::BTreeMap::new();
        let mut sigs = Vec::new();
        let mut i = 0;
        while i + 2 < t.len() {
            if t[i] == "pub" && ["struct", "enum", "type", "const"].contains(&t[i + 1].as_str()) && t[i + 2].starts_with(|c: char| c.is_alphabetic()) {
                // The attributes just before: `# [ … ]` groups.
                let mut start = i;
                while start >= 1 && t[start - 1] == "]" {
                    let mut depth = 0;
                    let mut k = start - 1;
                    loop {
                        match t[k].as_str() {
                            "]" => depth += 1,
                            "[" => depth -= 1,
                            _ => {}
                        }
                        if depth == 0 {
                            break;
                        }
                        k -= 1;
                    }
                    if k >= 1 && t[k - 1] == "#" {
                        start = k - 1;
                    } else {
                        break;
                    }
                }
                let end = item_end(t, i);
                found.entry(t[i + 2].clone()).or_insert_with(|| t[start..end].to_vec());
                i = end;
                continue;
            }
            if t[i] == "pub" && t[i + 1] == "fn" {
                let mut depth = 0;
                let mut j = i;
                while j < t.len() {
                    match t[j].as_str() {
                        "(" | "[" | "<" => depth += 1,
                        ")" | "]" => depth -= 1,
                        ">" if t[j - 1] != "-" => depth -= 1,
                        "{" | ";" if depth == 0 => break,
                        _ => {}
                    }
                    j += 1;
                }
                sigs.push(t[i..j].to_vec());
            }
            i += 1;
        }
        (found, sigs)
    }

    #[test]
    fn types_match_sections_3_and_4_item_for_item() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let doc = std::fs::read_to_string(root.join("docs/fleet-v2.md")).unwrap();
        let (a, b) = (doc.find("\n## 3. ").unwrap(), doc.find("\n## 5. ").unwrap());
        let mut doc_code = String::new();
        for block in doc[a..b].split("```rust").skip(1) {
            doc_code.push_str(block.split("```").next().unwrap());
            doc_code.push('\n');
        }
        let (want, want_sigs) = items(&tokens(&strip_comments(&doc_code)));
        assert!(want.len() >= 150 && want_sigs.len() >= 18, "read {} items and {} signatures from the doc", want.len(), want_sigs.len());
        eprintln!("{} items and {} signatures checked against the doc", want.len(), want_sigs.len());

        let mut all = Vec::new();
        files(&root.join("src/execution"), &mut all);
        let mut ours = String::new();
        for path in all.iter().filter(|p| !p.file_name().is_some_and(|n| n == "fixtures.rs" || n == "tests.rs")) {
            let text = std::fs::read_to_string(path).unwrap();
            ours.push_str(non_test(&text));
            ours.push('\n');
        }
        let our_tokens = tokens(&strip_comments(&ours));
        let (have, _) = items(&our_tokens);

        let mut wrong = Vec::new();
        for (name, doc_item) in &want {
            match have.get(name) {
                None => wrong.push(format!("{name}: missing")),
                Some(item) if item != doc_item => wrong.push(format!("{name}:\n  doc:  {}\n  code: {}", doc_item.join(" "), item.join(" "))),
                Some(_) => {}
            }
        }
        let joined = format!(" {} ", our_tokens.join(" "));
        for sig in &want_sigs {
            if !joined.contains(&format!(" {} ", sig.join(" "))) {
                wrong.push(format!("signature missing: {}", sig.join(" ")));
            }
        }
        assert!(wrong.is_empty(), "{} differences from docs/fleet-v2.md:\n{}", wrong.len(), wrong.join("\n"));
    }

    /// The Rust blocks between two headings.
    fn blocks(doc: &str, from: &str, to: &str) -> String {
        let (a, b) = (doc.find(from).unwrap_or_else(|| panic!("{from}")), doc.find(to).unwrap_or_else(|| panic!("{to}")));
        let mut out = String::new();
        for block in doc[a..b].split("```rust").skip(1) {
            out.push_str(block.split("```").next().unwrap());
            out.push('\n');
        }
        out
    }

    /// An item's tokens without the attributes before it.
    fn without_attributes(item: &[String]) -> Vec<String> {
        let start = item.iter().position(|t| t == "pub").unwrap_or(0);
        item[start..].to_vec()
    }

    /// M3's types in `src/execution/` (§18.10's `placement.rs`, §21.2's
    /// `feed.rs`, §23.2's `views.rs`) are the doc's, item for item. §23.2
    /// gives `RuntimeView`, `LinkView` and `AttemptBrief` without their
    /// derives, so their members are compared, not their attributes.
    #[test]
    fn m3_types_match_sections_18_10_21_2_and_23_2() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let doc = std::fs::read_to_string(root.join("docs/fleet-v2.md")).unwrap();
        // (file, from heading, to heading, items compared whole, items compared by members)
        type Case<'a> = (&'a str, &'a str, &'a str, &'a [&'a str], &'a [&'a str]);
        let cases: &[Case] = &[
            (
                "src/execution/placement.rs",
                "### 18.10 Explain",
                "### 18.11 ",
                &["Explanation", "Stage", "QueueView", "CandidateView", "PermitView", "Rank", "PlacementTarget", "TargetKind", "PlacementTargets", "PlacementDefault"],
                &[],
            ),
            ("src/execution/feed.rs", "### 21.2 Types", "### 21.3 ", &["Cursor", "Subject", "ChangeOp", "Change", "SnapshotPage", "ChangesPage"], &[]),
            ("src/execution/views.rs", "### 23.2 `WorkerView`, complete", "### 23.3 ", &["WorkerView"], &["RuntimeView", "LinkView", "AttemptBrief"]),
        ];
        let mut wrong = Vec::new();
        for (file, from, to, whole, members) in cases {
            let (want, want_sigs) = items(&tokens(&strip_comments(&blocks(&doc, from, to))));
            let text = std::fs::read_to_string(root.join(file)).unwrap();
            let ours = tokens(&strip_comments(non_test(&text)));
            let (have, _) = items(&ours);
            for name in whole.iter().chain(members.iter()) {
                let (Some(d), Some(h)) = (want.get(*name), have.get(*name)) else {
                    wrong.push(format!("{file}: {name} missing (doc {}, code {})", want.contains_key(*name), have.contains_key(*name)));
                    continue;
                };
                let (d, h) = if members.contains(name) { (without_attributes(d), without_attributes(h)) } else { (d.clone(), h.clone()) };
                if d != h {
                    wrong.push(format!("{file}: {name}:\n  doc:  {}\n  code: {}", d.join(" "), h.join(" ")));
                }
            }
            let joined = format!(" {} ", ours.join(" "));
            for sig in &want_sigs {
                if !joined.contains(&format!(" {} ", sig.join(" "))) {
                    wrong.push(format!("{file}: signature missing: {}", sig.join(" ")));
                }
            }
        }
        assert!(wrong.is_empty(), "{} differences from docs/fleet-v2.md:\n{}", wrong.len(), wrong.join("\n"));
    }

    /// M4's types in `src/execution/` (§25.3's `effect.rs`, §26.5's
    /// `workspace.rs`, §26.6's `spec.rs`, and §28.1's `wire.rs` structs) are
    /// the doc's, item for item. §28.1 gives its new wire structs without
    /// derives, so their members are compared, not their attributes.
    #[test]
    fn m4_types_match_sections_25_3_26_5_26_6_and_28_1() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let doc = std::fs::read_to_string(root.join("docs/fleet-v2.md")).unwrap();
        type Case<'a> = (&'a str, &'a str, &'a str, &'a [&'a str], &'a [&'a str]);
        let cases: &[Case] = &[
            (
                "src/execution/effect.rs",
                "### 25.3 The effect ledger",
                "### 25.4 ",
                &[
                    "EffectKind", "EffectState", "Payload", "PrRef", "ParentRef", "ParentField", "Basis", "BasisKind", "ProviderReceipt", "Lookup", "EffectView", "MAX_SENDS",
                    "ABSENCE_AFTER_MS", "ABSENCE_GAP_MS",
                ],
                &[],
            ),
            ("src/execution/workspace.rs", "### 26.5 The writable lineage", "### 26.6 ", &["CHECKPOINT_VERSION", "Checkpoint", "FileChange", "Excluded", "ExcludeWhy"], &[]),
            ("src/execution/spec.rs", "### 26.6 Results", "### 26.7 ", &["ResultSpec", "Marker"], &[]),
            ("src/execution/wire.rs", "### 28.1 Protocol minor 1", "### 28.2 ", &[], &["ReleaseLineage", "Finish", "Refresh", "RunChecks", "CheckDef", "FileRef", "CheckReport"]),
        ];
        let mut wrong = Vec::new();
        for (file, from, to, whole, members) in cases {
            let (want, want_sigs) = items(&tokens(&strip_comments(&blocks(&doc, from, to))));
            let text = std::fs::read_to_string(root.join(file)).unwrap();
            let ours = tokens(&strip_comments(non_test(&text)));
            let (have, _) = items(&ours);
            for name in whole.iter().chain(members.iter()) {
                let (Some(d), Some(h)) = (want.get(*name), have.get(*name)) else {
                    wrong.push(format!("{file}: {name} missing (doc {}, code {})", want.contains_key(*name), have.contains_key(*name)));
                    continue;
                };
                let (d, h) = if members.contains(name) { (without_attributes(d), without_attributes(h)) } else { (d.clone(), h.clone()) };
                if d != h {
                    wrong.push(format!("{file}: {name}:\n  doc:  {}\n  code: {}", d.join(" "), h.join(" ")));
                }
            }
            let joined = format!(" {} ", ours.join(" "));
            for sig in &want_sigs {
                if !joined.contains(&format!(" {} ", sig.join(" "))) {
                    wrong.push(format!("{file}: signature missing: {}", sig.join(" ")));
                }
            }
        }
        assert!(wrong.is_empty(), "{} differences from docs/fleet-v2.md:\n{}", wrong.len(), wrong.join("\n"));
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
