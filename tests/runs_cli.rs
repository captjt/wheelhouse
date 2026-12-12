//! `wh run` from outside, as a person types it: what they type never
//! panics. Each call gets a socket where no hub runs, so it never reaches
//! one.

use std::process::Command;

/// E7 (review r1): `--request-id` is shown by its first 8 characters, not
/// bytes. A non-ASCII one used to panic (exit 101) before it was sent.
#[test]
fn a_request_id_of_any_characters_never_panics() {
    let dir = std::env::temp_dir().join(format!("wh-runs-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for id in ["ééééééééé", "1234567é9", "日本語のリクエスト"] {
        let out = Command::new(env!("CARGO_BIN_EXE_wh"))
            .args(["run", "start", "--request-id", id, "-C"])
            .arg(&dir)
            .arg("Fix the flaky retry test")
            .env("HOME", &dir)
            .env("WH_STATE", dir.join("state"))
            .env("WH_SOCKET", dir.join("no-hub.sock"))
            .env("WH_SETTINGS", dir.join("settings.json"))
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!err.contains("panicked"), "{id}: {err}");
        assert_eq!(out.status.code(), Some(1), "{id}: no hub there, an error that isn't a refusal: {err}");
        assert!(err.contains("the hub isn't running"), "{id}: {err}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
