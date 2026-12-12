//! The run-spec digest (docs/fleet-v2.md §3.2):
//!
//! ```text
//! spec_digest = "sha256:" + lowerhex(SHA-256("wh-run-spec/v1\n" || canonical(spec)))
//! ```
//!
//! `canonical` is the normalized spec as JSON with object keys sorted by
//! their UTF-8 bytes at every level, no whitespace, serde_json's string
//! escapes, integers only, and nones and empty collections left out (the
//! types' `skip_serializing_if`). This crate builds serde_json with
//! `preserve_order`, so serializing a spec directly would keep declaration
//! order: the writer here sorts explicitly.

use serde::Serialize;
use serde_json::Value;

use super::ids::Digest;
use super::spec::RunSpec;

/// The domain line every spec digest starts with.
pub const SPEC_DOMAIN: &str = "wh-run-spec/v1\n";

/// The spec's canonical JSON.
pub fn canonical(spec: &RunSpec) -> String {
    canonical_json(spec)
}

/// The spec's digest: SHA-256 of the domain line and the canonical JSON.
pub fn spec_digest(spec: &RunSpec) -> Digest {
    let mut bytes = SPEC_DOMAIN.as_bytes().to_vec();
    bytes.extend_from_slice(canonical(spec).as_bytes());
    Digest::of(&bytes)
}

/// Any value's canonical JSON, by the same rules: sorted keys, compact.
pub fn canonical_json<T: Serialize + ?Sized>(v: &T) -> String {
    let value = serde_json::to_value(v).expect("the execution types always serialize");
    canonical_value(&value)
}

/// A JSON value written with its object keys sorted by their UTF-8 bytes, at
/// every level, and no whitespace.
pub fn canonical_value(v: &Value) -> String {
    let mut out = String::new();
    write(v, &mut out);
    out
}

fn write(v: &Value, out: &mut String) {
    match v {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            // serde_json's own writer: its escapes are the canonical ones.
            out.push_str(&serde_json::to_string(v).expect("a scalar always serializes"));
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).expect("a key always serializes"));
                out.push(':');
                write(&map[k], out);
            }
            out.push('}');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::ids::{GitOid, WorkerId};
    use super::super::spec::*;
    use super::*;
    use serde_json::json;
    use std::collections::BTreeSet;

    const WORKER: &str = "5f0c2a9be1d84f7aa0c3e6d1b2f49a77";

    fn vector_a() -> RunSpec {
        RunSpec {
            v: SPEC_VERSION,
            target: Target::NewDocket,
            role: RoleSpec { kind: RoleKind::Agent, instance: None, label: None, round: None },
            agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
            prompt: Some(PromptSpec { text: "Fix the flaky retry test".into(), images: vec![] }),
            workspace: WorkspaceSpec::Folder { path: "/Users/you/git/api".into() },
            placement: Placement::Pin { worker: WorkerId::parse(WORKER).unwrap(), requires: BTreeSet::new() },
            resources: Resources { slots: 1 },
            priority: Priority::Interactive,
            title: None,
        }
    }

    fn vector_b() -> RunSpec {
        RunSpec {
            v: SPEC_VERSION,
            target: Target::Docket { docket: "D-42".into() },
            role: RoleSpec { kind: RoleKind::Reviewer, instance: Some("review:captjt/wheelhouse#61/r1/claude".into()), label: None, round: None },
            agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: Some("high".into()) },
            prompt: Some(PromptSpec { text: "Review PR 61 at its head.".into(), images: vec![] }),
            workspace: WorkspaceSpec::Git {
                repo: "captjt/wheelhouse".into(),
                base: Some(GitOid::parse(&"1".repeat(40)).unwrap()),
                head: GitOid::parse(&"2".repeat(40)).unwrap(),
                mode: IsolationMode::Isolated,
                lineage: None,
            },
            placement: Placement::Auto { requires: ["rust", "git"].into_iter().map(String::from).collect() },
            resources: Resources { slots: 1 },
            priority: Priority::Normal,
            title: None,
        }
    }

    // §3.2's vectors, typed here by hand; tests/fixtures checks the same
    // from the fixture file.
    #[test]
    fn vector_a_digests_as_section_3_2_says() {
        let canon = r#"{"agent":{"app":"claude-code"},"placement":{"mode":"pin","worker":"5f0c2a9be1d84f7aa0c3e6d1b2f49a77"},"priority":"interactive","prompt":{"text":"Fix the flaky retry test"},"resources":{"slots":1},"role":{"kind":"agent"},"target":{"kind":"new_docket"},"v":1,"workspace":{"kind":"folder","path":"/Users/you/git/api"}}"#;
        assert_eq!(canonical(&vector_a()), canon);
        assert_eq!(spec_digest(&vector_a()).as_str(), "sha256:a4b08cf76bb7ac6416ee804bd00fe495fb8f5f01e58cab76627b818a7361949d");
    }

    #[test]
    fn vector_b_digests_as_section_3_2_says() {
        let canon = r#"{"agent":{"app":"claude-code","effort":"high"},"placement":{"mode":"auto","requires":["git","rust"]},"priority":"normal","prompt":{"text":"Review PR 61 at its head."},"resources":{"slots":1},"role":{"instance":"review:captjt/wheelhouse#61/r1/claude","kind":"reviewer"},"target":{"docket":"D-42","kind":"docket"},"v":1,"workspace":{"base":"1111111111111111111111111111111111111111","head":"2222222222222222222222222222222222222222","kind":"git","mode":"isolated","repo":"captjt/wheelhouse"}}"#;
        assert_eq!(canonical(&vector_b()), canon);
        assert_eq!(spec_digest(&vector_b()).as_str(), "sha256:0ceb28fbb60f97cd921f8ee147bf30f34656270564dd2ce469374577cdc94269");
    }

    #[test]
    fn declaration_order_isnt_canonical_order() {
        // preserve_order is on: a plain to_string keeps declaration order,
        // which is why the writer sorts.
        let plain = serde_json::to_string(&vector_a()).unwrap();
        assert!(plain.starts_with(r#"{"v":1,"target""#), "{plain}");
        assert_ne!(plain, canonical(&vector_a()));
    }

    #[test]
    fn a_spec_decoded_in_any_order_digests_the_same() {
        let shuffled = json!({"workspace": {"path": "/Users/you/git/api", "kind": "folder"}, "v": 1, "target": {"kind": "new_docket"},
            "resources": {"slots": 1}, "role": {"kind": "agent"}, "prompt": {"text": "Fix the flaky retry test"}, "priority": "interactive",
            "placement": {"worker": WORKER, "mode": "pin", "requires": []}, "agent": {"app": "claude-code"}});
        let spec: RunSpec = serde_json::from_value(shuffled).unwrap();
        assert_eq!(spec_digest(&spec), spec_digest(&vector_a()));
    }

    #[test]
    fn keys_sort_by_bytes_and_strings_escape_as_serde_json_does() {
        let v = json!({"b": 1, "a": {"z": [3, {"y": null, "x": true}], "Z": "q"}, "é": "\u{1}\"\\\n\t\u{7f}é", "_": -2});
        // 'Z' (0x5a) < '_' (0x5f) < 'a' < 'b' < 'é' (0xc3 0xa9).
        assert_eq!(canonical_value(&v), "{\"_\":-2,\"a\":{\"Z\":\"q\",\"z\":[3,{\"x\":true,\"y\":null}]},\"b\":1,\"é\":\"\\u0001\\\"\\\\\\n\\t\u{7f}é\"}");
    }

    #[test]
    fn the_domain_line_is_part_of_the_digest() {
        let bare = Digest::of(canonical(&vector_a()).as_bytes());
        assert_ne!(bare, spec_digest(&vector_a()));
    }
}
