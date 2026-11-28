//! Where Wheelhouse keeps its state.

use std::path::PathBuf;

/// `$WH_STATE`, or `~/.local/state/wheelhouse`.
pub fn state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("WH_STATE") {
        return PathBuf::from(dir);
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

/// This `wh`'s path, for what outlives this copy of it: the LaunchAgent
/// and the agents' hooks. Symlinks are resolved, except into Homebrew's
/// Cellar, whose version folder `brew upgrade` deletes: there it's the
/// formula's `opt` link, which follows each upgrade.
pub fn stable_exe() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let real = exe.canonicalize().unwrap_or(exe);
    Ok(homebrew_opt(&real).filter(|opt| opt.canonicalize().is_ok_and(|p| p == real)).unwrap_or(real))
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
    }
}
