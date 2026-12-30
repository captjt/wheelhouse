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

/// This `wh`'s path, for what outlives this copy of it: the LaunchAgents
/// (`dev.wheelhouse.hub`, `dev.wheelhouse.worker`, `dev.wheelhouse.workspace`)
/// and the agents' hooks. Symlinks are resolved, except into Homebrew's
/// Cellar, whose version folder `brew upgrade` deletes: there it's the
/// formula's `opt` link, which follows each upgrade.
pub fn stable_exe() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    Ok(stable_exe_for(&exe))
}

/// Resolve `exe` to a path that outlives a Homebrew Cellar upgrade: returns
/// `<prefix>/opt/<formula>/<rest>` when `exe` canonicalizes into a Homebrew
/// Cellar and that `opt` link resolves to the same binary, else canonical `exe`.
pub(crate) fn stable_exe_for(exe: &std::path::Path) -> PathBuf {
    let real = exe.canonicalize().unwrap_or_else(|_| exe.to_path_buf());
    homebrew_opt(&real).filter(|opt| opt.canonicalize().is_ok_and(|p| p == real)).unwrap_or(real)
}

/// `<prefix>/Cellar/<formula>/<version>/<rest>` as `<prefix>/opt/<formula>/<rest>`.
fn homebrew_opt(real: &std::path::Path) -> Option<PathBuf> {
    use std::path::Component;
    let parts: Vec<Component> = real.components().collect();
    let cellar = parts.iter().rposition(|c| c.as_os_str() == "Cellar")?;
    let (formula, version) = (parts.get(cellar + 1)?, parts.get(cellar + 2)?);
    let rest = parts.get(cellar + 3..).filter(|r| !r.is_empty())?;
    if !matches!(formula, Component::Normal(_)) || !matches!(version, Component::Normal(_)) {
        return None;
    }
    let mut opt: PathBuf = parts[..cellar].iter().collect();
    opt.push("opt");
    opt.push(formula);
    opt.extend(rest);
    Some(opt)
}

/// Whether `path` points to a Homebrew-managed `wheelhouse` binary (either
/// `<prefix>/opt/wheelhouse/...` or `<prefix>/Cellar/wheelhouse/...`).
pub fn is_homebrew_exe(path: &std::path::Path) -> bool {
    if homebrew_opt(path).is_some_and(|opt| is_homebrew_opt_wheelhouse(&opt)) {
        return true;
    }
    is_homebrew_opt_wheelhouse(path)
}

fn is_homebrew_opt_wheelhouse(path: &std::path::Path) -> bool {
    let parts: Vec<&std::ffi::OsStr> = path.components().map(|c| c.as_os_str()).collect();
    parts.windows(2).any(|w| w[0] == "opt" && w[1] == "wheelhouse")
}

/// Whether this `wh` binary is installed via Homebrew (`opt/wheelhouse` or
/// `Cellar/wheelhouse`).
pub fn is_homebrew_install() -> bool {
    stable_exe().is_ok_and(|p| is_homebrew_exe(&p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn a_cellar_path_becomes_the_formulas_opt_link() {
        let p = homebrew_opt(Path::new("/opt/homebrew/Cellar/wheelhouse/0.2.0/bin/wh")).unwrap();
        assert_eq!(p, Path::new("/opt/homebrew/opt/wheelhouse/bin/wh"));
        let p = homebrew_opt(Path::new("/usr/local/Cellar/wheelhouse/0.2.0_1/bin/wh")).unwrap();
        assert_eq!(p, Path::new("/usr/local/opt/wheelhouse/bin/wh"));
    }

    #[test]
    fn paths_outside_a_cellar_are_left_alone() {
        for p in [
            "/Users/me/.cargo/bin/wh",
            "/Users/me/.local/share/wheelhouse/bin/wh",
            "/opt/homebrew/Cellar",
            "/opt/homebrew/Cellar/wheelhouse",
            "/opt/homebrew/Cellar/wheelhouse/0.2.0",
            "wh",
        ] {
            assert_eq!(homebrew_opt(Path::new(p)), None, "{p}");
        }
    }

    #[test]
    fn an_opt_link_that_isnt_this_binary_is_not_used() {
        // stable_exe only takes the opt link when it resolves to this very
        // file: the test binary is in no Cellar, so it's its own path.
        let exe = stable_exe().unwrap();
        assert_eq!(exe, std::env::current_exe().unwrap().canonicalize().unwrap());
    }

    #[test]
    fn the_opt_link_is_taken_when_it_resolves_to_the_binary() {
        let dir = std::env::temp_dir().join(format!("wh-paths-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _gone = crate::hub::TestDir(dir.clone());
        let bin = dir.join("Cellar/wheelhouse/0.2.0/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("wh"), "").unwrap();
        std::fs::create_dir_all(dir.join("opt")).unwrap();
        std::os::unix::fs::symlink("../Cellar/wheelhouse/0.2.0", dir.join("opt/wheelhouse")).unwrap();
        let real = bin.join("wh").canonicalize().unwrap();
        let opt = homebrew_opt(&real).unwrap();
        assert_eq!(opt.canonicalize().unwrap(), real);
        assert!(opt.to_string_lossy().ends_with("opt/wheelhouse/bin/wh"));
        let resolved = stable_exe_for(&bin.join("wh"));
        assert_eq!(resolved, opt);
        assert!(is_homebrew_exe(&resolved));
        assert!(is_homebrew_exe(&real));
        assert!(!is_homebrew_exe(Path::new("/Users/me/.cargo/bin/wh")));
        assert!(!is_homebrew_exe(Path::new("/Users/me/.local/share/wheelhouse/bin/wh")));
        assert!(!is_homebrew_exe(Path::new("/opt/homebrew/opt/other/bin/wh")));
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
        child.args(["review::rounds::tests::", "diffs::tests::"]);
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
