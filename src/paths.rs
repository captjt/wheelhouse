//! Where Wheelhouse keeps its state.

use std::path::PathBuf;

/// `$WH_STATE`, or `~/.local/state/wheelhouse`. In unit tests, never the
/// real one: a folder of the test run's own, so a Mac's own fleet key (or
/// anything else of its hub's) neither stops a test nor is touched by one.
pub fn state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("WH_STATE") {
        return PathBuf::from(dir);
    }
    if cfg!(test) {
        return std::env::temp_dir().join(format!("wh-test-state-{}", std::process::id()));
    }
    home().join(".local/state/wheelhouse")
}

/// The hub's socket, for the CLI and the agents' hooks.
pub fn socket() -> PathBuf {
    if let Some(p) = std::env::var_os("WH_SOCKET") {
        return PathBuf::from(p);
    }
    state_dir().join("wh.sock")
}

pub fn db() -> PathBuf {
    state_dir().join("wheelhouse.db")
}

pub fn keys() -> PathBuf {
    state_dir().join("keys")
}

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into()))
}

/// The home that Wheelhouse's folders default to (`~/.config/wheelhouse`,
/// `~/.cache/wheelhouse`, `~/.local/share/wheelhouse`, and rex-reviewer's,
/// which it imports from). It's your home, except in unit tests: there it's
/// a folder of the test run's own, so a test never reads your settings or
/// writes over your files.
pub fn wh_home() -> PathBuf {
    if cfg!(test) {
        return std::env::temp_dir().join(format!("wh-test-home-{}", std::process::id()));
    }
    home()
}

/// The environment every git run gets in unit tests: none of your own git
/// config (global, system, or the ignore and attributes files in
/// `~/.config/git`). A global ignore, a hook or signing then can't change
/// what a test sees. Outside tests it's empty, and the hub runs git as you
/// set it up.
pub fn test_git_env() -> impl Iterator<Item = (&'static str, &'static str)> {
    [("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1"), ("XDG_CONFIG_HOME", "/dev/null")].into_iter().filter(|_| cfg!(test))
}

/// The home folder as `~`, for display.
pub fn tilde(path: &str) -> String {
    let home = home();
    let home = home.to_string_lossy();
    match path.strip_prefix(home.as_ref()) {
        Some("") => "~".to_string(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_string(),
    }
}

/// Every path in `text` under the home folder as `~/…`: for words that go
/// on the record, which keeps this Mac's home as `~` (as it does agents'
/// folders), never the account's name in it.
pub fn tilde_in(text: &str) -> String {
    tilde_in_home(text, &home().to_string_lossy())
}

/// [`tilde_in`] with the home folder given. Only the whole folder is
/// taken: `/Users/you/x` and `/Users/you` alone, never `/Users/yours`
/// or `/Volumes/x/Users/you`.
pub fn tilde_in_home(text: &str, home: &str) -> String {
    let home = home.trim_end_matches('/');
    if home.is_empty() {
        return text.to_string();
    }
    let name = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find(home) {
        let (before, after) = (&rest[..i], &rest[i + home.len()..]);
        let starts = !before.ends_with(name);
        let ends = after.is_empty() || after.starts_with('/') || !after.starts_with(name);
        out.push_str(before);
        out.push_str(if starts && ends { "~" } else { home });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// `~/x` as a path in the home folder; anything else as it is.
pub fn expand(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None if path == "~" => home(),
        None => PathBuf::from(path),
    }
}

/// A program on PATH, or in the usual places a LaunchAgent's PATH lacks.
pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var("PATH").unwrap_or_default();
    path.split(':').map(PathBuf::from).chain(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from)).map(|d| d.join(name)).find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_home_folder_in_words_is_tilde_only_whole() {
        let h = "/Users/you";
        for (text, want) in [
            ("in /Users/you/code/api-D-12 on wh/D-12", "in ~/code/api-D-12 on wh/D-12"),
            ("/Users/you", "~"),
            ("fatal: '/Users/you/code/api' and '/Users/you/x' differ", "fatal: '~/code/api' and '~/x' differ"),
            ("no clone at /Users/yours/api", "no clone at /Users/yours/api"),
            ("/Volumes/b/Users/you/api", "/Volumes/b/Users/you/api"),
            ("/Users/you.old/api", "/Users/you.old/api"),
            ("nothing here", "nothing here"),
        ] {
            assert_eq!(tilde_in_home(text, h), want, "{text}");
        }
        assert_eq!(tilde_in_home("/Users/you/x", "/Users/you/"), "~/x");
        assert_eq!(tilde_in_home("/x", "/"), "/x", "a home of / changes nothing");
        assert_eq!(tilde_in_home("/x", ""), "/x");
    }

    /// In unit tests, the folders Wheelhouse otherwise keeps in your home
    /// are the test run's own: a test never reads your settings or review
    /// config, nor writes over your guides or caches.
    #[test]
    fn in_tests_wheelhouses_folders_are_never_yours() {
        let _lock = crate::settings::ENV_LOCK.blocking_lock();
        let _env = crate::settings::EnvGuard::set(&[
            ("WH_CONFIG", None),
            ("WH_SETTINGS", None),
            ("WH_REVIEW_CONFIG", None),
            ("WH_BUILD_CONFIG", None),
            ("WH_REVIEW_DATA", None),
            ("WH_REVIEW_CACHE", None),
            ("WH_BUILD_DATA", None),
            ("REX_REVIEWER_STATE_DIR", None),
        ]);
        let temp = std::env::temp_dir();
        for (what, p) in [
            ("config", crate::review::config::dir()),
            ("settings", crate::settings::path()),
            ("review config", crate::review::config::path()),
            ("build config", crate::build::config::path()),
            ("review data", crate::review::data_dir()),
            ("caches", crate::review::cache_dir()),
            ("build data", crate::build::data_dir()),
            ("rex-reviewer's state", crate::review::rex_reviewer_state_dir()),
        ] {
            assert!(p.starts_with(&temp), "{what} in a test is {}, not the test run's own", p.display());
        }
    }

    /// The tests that run git pass whatever git config a developer keeps.
    /// This home's git ignores `.tmp` (as a global ignore often does), runs
    /// a hook that fails, and signs each commit with a program that fails.
    /// The test binary runs its git tests again under it.
    #[test]
    fn git_tests_pass_under_any_git_config_at_home() {
        let home = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-test-git-home-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&home.0);
        std::fs::create_dir_all(home.0.join(".config/git")).unwrap();
        std::fs::create_dir_all(home.0.join("hooks")).unwrap();
        std::fs::write(home.0.join(".config/git/ignore"), ".tmp\n").unwrap();
        std::fs::write(home.0.join("ignore"), ".tmp\n*.md\n").unwrap();
        let hook = home.0.join("hooks/pre-commit");
        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let config = format!(
            "[core]\n\texcludesFile = {}\n\thooksPath = {}\n[commit]\n\tgpgSign = true\n[gpg]\n\tprogram = /usr/bin/false\n[status]\n\tshowUntrackedFiles = no\n",
            home.0.join("ignore").display(),
            home.0.join("hooks").display()
        );
        std::fs::write(home.0.join(".gitconfig"), config).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.args(["review::rounds::tests::", "diffs::tests::", "fleet::work::tests::", "hub::fleet_tests::a_dockets_work_goes", "hub::fleet_tests::an_agents_docket_is_served"]);
        child.env_clear().env("HOME", &home.0).env("TMPDIR", std::env::temp_dir());
        for k in ["PATH", "USER", "LOGNAME", "CARGO_MANIFEST_DIR"] {
            if let Some(v) = std::env::var_os(k) {
                child.env(k, v);
            }
        }
        let out = child.output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{said}");
        assert!(said.contains("a_pruned_worktree_gets_its_record_back_at_the_commit_its_files_are_on ... ok"), "{said}");
    }
}
