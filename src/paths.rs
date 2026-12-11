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
}
