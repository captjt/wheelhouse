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

/// V14b (M2-A r1): an invite code never goes in argv, where `ps` shows it.
/// `--code CODE` is refused (exit 2) before anything is sent, and never
/// echoed; `--code -` reads it from stdin.
#[test]
fn an_invite_code_in_argv_is_refused() {
    let dir = std::env::temp_dir().join(format!("wh-runs-cli-enroll-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let code = "whinv1_Mf3n7xQ2pL9vR4tK8wY1zA6bC5dE0gH2jN4sU7iO3qX.0123456789abcdef0123456789abcdef";
    let wh = |args: &[&str], stdin: Option<&str>| {
        use std::io::Write;
        let mut c = Command::new(env!("CARGO_BIN_EXE_wh"));
        c.args(args)
            .env("HOME", &dir)
            .env("WH_STATE", dir.join("state"))
            .env("WH_SOCKET", dir.join("no-hub.sock"))
            .env("WH_SETTINGS", dir.join("settings.json"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut p = c.spawn().unwrap();
        let mut input = p.stdin.take().unwrap();
        if let Some(s) = stdin {
            input.write_all(s.as_bytes()).unwrap();
        }
        drop(input);
        p.wait_with_output().unwrap()
    };
    let out = wh(&["worker", "enroll", "--server", "https://studio.tail1.ts.net:7500", "--code", code], None);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(err.contains("never goes on the command line"), "{err}");
    assert!(!err.contains("whinv1_") && !String::from_utf8_lossy(&out.stdout).contains("whinv1_"), "never echoed: {err}");
    // From stdin it's read, and goes on to the hub (none runs here).
    let out = wh(&["worker", "enroll", "--server", "https://studio.tail1.ts.net:7500", "--code", "-"], Some(&format!("{code}\n")));
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("the hub isn't running"), "{err}");
    assert!(!err.contains("whinv1_"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}
