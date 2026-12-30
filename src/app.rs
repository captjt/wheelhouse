//! Wheelhouse.app as a release ships it: beside `wh`, as `<prefix>/bin/wh`
//! and `<prefix>/Wheelhouse.app` (the tarball, the Homebrew formula and the
//! installer all lay it out so). `wh setup` copies it into Applications,
//! so the app and `wh` are always one version.

use anyhow::{Context, Result, bail, ensure};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const NAME: &str = "Wheelhouse.app";
/// The daily app's bundle id and executable. Wheelhouse Dev's are its own,
/// so nothing here ever touches it.
const BUNDLE_ID: &str = "dev.wheelhouse.app";
const EXECUTABLE: &str = "Wheelhouse";

/// The app that shipped with this `wh`, if one did.
pub fn bundled() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    beside(&exe)
}

fn beside(exe: &Path) -> Option<PathBuf> {
    let app = exe.parent()?.parent()?.join(NAME);
    app.join("Contents/Info.plist").is_file().then_some(app)
}

/// Where Wheelhouse.app is installed: `/Applications` (skipped when running
/// inside an isolated scratch `HOME`), then `~/Applications`.
pub fn installed() -> Option<PathBuf> {
    let mut candidates = Vec::with_capacity(2);
    if !crate::setup::home_is_isolated() {
        candidates.push(PathBuf::from("/Applications").join(NAME));
    }
    candidates.push(crate::paths::home().join("Applications").join(NAME));
    candidates.into_iter().find(|p| p.exists())
}

/// What an app's Info.plist says it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Info {
    pub id: String,
    pub version: String,
    pub build: String,
    pub wh_build: Option<String>,
}

pub fn info(app: &Path) -> Option<Info> {
    let plist = app.join("Contents/Info.plist");
    if !plist.is_file() {
        return None;
    }
    let key = |k: &str| -> Option<String> {
        let out = Command::new("/usr/bin/plutil").args(["-extract", k, "raw", "-o", "-"]).arg(&plist).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|v| !v.is_empty())
    };
    Some(Info { id: key("CFBundleIdentifier")?, version: key("CFBundleShortVersionString")?, build: key("CFBundleVersion").unwrap_or_default(), wh_build: key("WHBuild") })
}

pub enum Outcome {
    /// That version and build was there already.
    Current(PathBuf, Info),
    Installed {
        path: PathBuf,
        info: Info,
        reopened: bool,
    },
}

/// Put `src` in Applications: where it's installed already, else
/// `~/Applications`. Copied beside the old one and checked first, then
/// swapped in, so a failure leaves the old app as it was. A running app
/// is quit for the swap and opened again after. Never touches
/// `Wheelhouse Dev.app` or `UserDefaults` (`hubAddress`).
pub fn install(src: &Path) -> Result<Outcome> {
    let dest = installed().unwrap_or_else(|| crate::paths::home().join("Applications").join(NAME));
    install_into(src, &dest, crate::setup::home_is_isolated())
}

fn install_into(src: &Path, dest: &Path, isolated: bool) -> Result<Outcome> {
    let new = info(src).with_context(|| format!("{} has no readable Info.plist", src.display()))?;
    ensure!(new.id == BUNDLE_ID, "{} is {}, not Wheelhouse.app ({BUNDLE_ID})", src.display(), new.id);
    if let Some(cur) = info(dest).filter(|cur| *cur == new) {
        return Ok(Outcome::Current(dest.to_path_buf(), cur));
    }
    let dir = dest.parent().context("Applications has no parent")?.to_path_buf();
    std::fs::create_dir_all(&dir).with_context(|| format!("making {}", dir.display()))?;
    let pid = std::process::id();
    let staged = dir.join(format!(".{NAME}.new-{pid}"));
    let old = dir.join(format!(".{NAME}.old-{pid}"));
    let _ = std::fs::remove_dir_all(&staged);
    // ditto keeps the bundle exactly, signature and all; cp -R can't be
    // trusted to with symlinks inside frameworks.
    run("/usr/bin/ditto", &[src.as_os_str(), staged.as_os_str()]).inspect_err(|_| {
        let _ = std::fs::remove_dir_all(&staged);
    })?;
    if let Err(e) = run("/usr/bin/codesign", &["--verify".as_ref(), "--strict".as_ref(), staged.as_os_str()]) {
        let _ = std::fs::remove_dir_all(&staged);
        bail!("the copy of {} doesn't pass its signature check, so the installed app is left as it was: {e:#}", src.display());
    }
    // Never touch or relaunch the live desktop app when installing into an
    // isolated scratch HOME (tests).
    let running = !isolated && is_running();
    if running && let Err(e) = quit() {
        let _ = std::fs::remove_dir_all(&staged);
        return Err(e);
    }
    let swapped = swap(&staged, dest, &old);
    // Open again whichever app is there now, new or (on a failure) old.
    let reopened = running && Command::new("/usr/bin/open").arg(dest).status().is_ok_and(|s| s.success());
    swapped?;
    Ok(Outcome::Installed { path: dest.to_path_buf(), info: new, reopened })
}

/// `staged` in place of `dest`, the old one kept aside at `old` until the
/// new one is in, and put back if it can't be.
fn swap(staged: &Path, dest: &Path, old: &Path) -> Result<()> {
    let had_old = dest.exists();
    if had_old && let Err(e) = std::fs::rename(dest, old) {
        let _ = std::fs::remove_dir_all(staged);
        return Err(e).with_context(|| format!("moving the old app aside ({})", dest.display()));
    }
    if let Err(e) = std::fs::rename(staged, dest) {
        if had_old {
            let _ = std::fs::rename(old, dest);
        }
        let _ = std::fs::remove_dir_all(staged);
        return Err(e).with_context(|| format!("putting the new app at {}", dest.display()));
    }
    if had_old {
        let _ = std::fs::remove_dir_all(old);
    }
    Ok(())
}

fn run(cmd: &str, args: &[&std::ffi::OsStr]) -> Result<()> {
    let out = Command::new(cmd).args(args).output().with_context(|| format!("running {cmd}"))?;
    ensure!(out.status.success(), "{cmd} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

fn is_running() -> bool {
    Command::new("/usr/bin/pgrep").args(["-x", EXECUTABLE]).output().is_ok_and(|o| o.status.success())
}

/// Quit the daily app (SIGTERM, by its executable's exact name, as
/// `mac/build.sh` does), and wait for it to go.
fn quit() -> Result<()> {
    let _ = Command::new("/usr/bin/pkill").args(["-x", EXECUTABLE]).status();
    for _ in 0..50 {
        if !is_running() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("Wheelhouse.app didn't quit: quit it, then run wh setup again")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_app_that_ships_is_found_beside_bin() {
        let dir = std::env::temp_dir().join(format!("wh-app-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _gone = crate::hub::TestDir(dir.clone());
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("bin/wh"), "").unwrap();
        assert_eq!(beside(&dir.join("bin/wh")), None, "no app there yet");
        // A folder named like the app, but no bundle: not an app.
        std::fs::create_dir_all(dir.join(NAME)).unwrap();
        assert_eq!(beside(&dir.join("bin/wh")), None);
        std::fs::create_dir_all(dir.join(NAME).join("Contents")).unwrap();
        std::fs::write(dir.join(NAME).join("Contents/Info.plist"), "").unwrap();
        assert_eq!(beside(&dir.join("bin/wh")), Some(dir.join(NAME)));
    }

    #[test]
    fn info_reads_a_bundles_plist_and_refuses_one_that_isnt_there() {
        let dir = std::env::temp_dir().join(format!("wh-app-info-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _gone = crate::hub::TestDir(dir.clone());
        let app = dir.join(NAME);
        assert_eq!(info(&app), None);
        std::fs::create_dir_all(app.join("Contents")).unwrap();
        std::fs::write(
            app.join("Contents/Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>dev.wheelhouse.app</string>
<key>CFBundleShortVersionString</key><string>0.2.0</string>
<key>CFBundleVersion</key><string>812</string>
<key>WHBuild</key><string>main abc1234</string>
</dict></plist>"#,
        )
        .unwrap();
        assert_eq!(info(&app), Some(Info { id: BUNDLE_ID.into(), version: "0.2.0".into(), build: "812".into(), wh_build: Some("main abc1234".into()) }));
    }

    #[test]
    fn a_swap_replaces_the_old_app_and_keeps_it_when_the_new_one_cant_go_in() {
        let dir = std::env::temp_dir().join(format!("wh-app-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _gone = crate::hub::TestDir(dir.clone());
        let (staged, dest, old) = (dir.join(".new"), dir.join(NAME), dir.join(".old"));
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(staged.join("v"), "2").unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("v"), "1").unwrap();
        swap(&staged, &dest, &old).unwrap();
        assert_eq!(std::fs::read_to_string(dest.join("v")).unwrap(), "2");
        assert!(!old.exists() && !staged.exists());
        // Nothing staged (the copy vanished): the old app stays where it was.
        let e = swap(&staged, &dest, &old).unwrap_err();
        assert!(format!("{e:#}").contains("putting the new app"), "{e:#}");
        assert_eq!(std::fs::read_to_string(dest.join("v")).unwrap(), "2");
        assert!(!old.exists());
        // A first install: nothing to move aside.
        std::fs::remove_dir_all(&dest).unwrap();
        std::fs::create_dir_all(&staged).unwrap();
        swap(&staged, &dest, &old).unwrap();
        assert!(dest.exists() && !staged.exists());
    }

    #[test]
    fn a_bundle_that_isnt_the_daily_app_is_never_installed() {
        let dir = std::env::temp_dir().join(format!("wh-app-dev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _gone = crate::hub::TestDir(dir.clone());
        let app = dir.join(NAME);
        std::fs::create_dir_all(app.join("Contents")).unwrap();
        std::fs::write(
            app.join("Contents/Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>CFBundleIdentifier</key><string>dev.wheelhouse.app.dev</string><key>CFBundleShortVersionString</key><string>0.2.0</string></dict></plist>"#,
        )
        .unwrap();
        let e = install(&app).err().expect("refused").to_string();
        assert!(e.contains("not Wheelhouse.app"), "{e}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn install_in_isolated_home_swaps_signed_app_and_leaves_dev_app_untouched() {
        let dir = std::env::temp_dir().join(format!("wh-app-iso-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _gone = crate::hub::TestDir(dir.clone());
        let apps = dir.join("Applications");
        std::fs::create_dir_all(&apps).unwrap();
        let dev_app = apps.join("Wheelhouse Dev.app");
        std::fs::create_dir_all(dev_app.join("Contents")).unwrap();
        std::fs::write(dev_app.join("Contents/sentinel"), "dev-untouched").unwrap();

        let make_signed = |subdir: &str, ver: &str, build: &str| {
            let bundle = dir.join(subdir).join(NAME);
            std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
            std::fs::copy("/usr/bin/true", bundle.join("Contents/MacOS/Wheelhouse")).unwrap();
            std::fs::write(
                bundle.join("Contents/Info.plist"),
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>dev.wheelhouse.app</string>
<key>CFBundleExecutable</key><string>Wheelhouse</string>
<key>CFBundleShortVersionString</key><string>{ver}</string>
<key>CFBundleVersion</key><string>{build}</string>
</dict></plist>"#
                ),
            )
            .unwrap();
            let status = Command::new("/usr/bin/codesign").args(["--force", "--sign", "-", "--timestamp=none"]).arg(&bundle).status().unwrap();
            assert!(status.success(), "codesign failed");
            bundle
        };

        let dest = apps.join(NAME);
        let v1 = make_signed("v1", "0.1.0", "10");
        match install_into(&v1, &dest, true).unwrap() {
            Outcome::Installed { path, info, reopened } => {
                assert_eq!(path, dest);
                assert_eq!(info.version, "0.1.0");
                assert!(!reopened, "isolated install never launches GUI");
            }
            Outcome::Current(..) => panic!("expected fresh install"),
        }
        // Re-running with same version is a no-op Current.
        assert!(matches!(install_into(&v1, &dest, true).unwrap(), Outcome::Current(_, i) if i.version == "0.1.0"));
        // Upgrading swaps atomically and leaves Wheelhouse Dev.app untouched.
        let v2 = make_signed("v2", "0.2.0", "20");
        assert!(matches!(install_into(&v2, &dest, true).unwrap(), Outcome::Installed { info, .. } if info.version == "0.2.0"));
        assert_eq!(info(&dest).unwrap().version, "0.2.0");
        assert_eq!(std::fs::read_to_string(dev_app.join("Contents/sentinel")).unwrap(), "dev-untouched");
    }
}
