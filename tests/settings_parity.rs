//! Integration parity test: `wh settings doc` output matches committed
//! `docs/settings.md` byte-for-byte.

use std::path::Path;
use std::process::Command;

#[test]
fn wh_settings_doc_matches_committed_docs_settings_md() {
    let wh = env!("CARGO_BIN_EXE_wh");
    let out = Command::new(wh).args(["settings", "doc"]).output().expect("run wh settings doc");
    assert!(out.status.success(), "wh settings doc failed: {}", String::from_utf8_lossy(&out.stderr));
    let generated = String::from_utf8(out.stdout).expect("utf-8 output");
    let committed = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/settings.md")).expect("read docs/settings.md");
    assert_eq!(committed, generated, "docs/settings.md is out of date; run `wh settings doc --write`");
}
