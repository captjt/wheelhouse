//! `wh store restore` and `wh store rotate` (docs/fleet-v2.md §21.5, §23.1):
//! the hub's store, with the hub stopped.
//!
//! - `restore <backup>` puts a backup in place with M3-A's
//!   `Store::restore_from`: the backup is copied beside the store and
//!   checked first, the live store moves aside whole, and the copy gets a
//!   new feed epoch, a new store instance and a raised authority. It says
//!   where the old store went and, when the two control plane IDs differ,
//!   both.
//! - `rotate`, after a whole-folder restore (Time Machine, `cp -R` of
//!   `WH_STATE`), which can't be told from a restart: the same rotation, in
//!   place (`control::store::rotate_instance`).
//!
//! Both refuse while a hub answers on this state's socket or port: the hub
//! holds the store open and would keep writing to the one moved aside.

use anyhow::Result;
use clap::Subcommand;
use serde_json::json;

use crate::runs_cli::Exit;

#[derive(Subcommand)]
pub enum StoreCmd {
    /// Put a backup of the store in place, with the hub stopped: the store
    /// it replaces is kept beside it, and every client takes a fresh view.
    Restore {
        /// The backup: a copy of wheelhouse.db.
        #[arg(value_hint = clap::ValueHint::FilePath)]
        backup: String,
        #[arg(long)]
        json: bool,
    },
    /// After restoring the whole state folder (Time Machine, a copy of
    /// WH_STATE), with the hub stopped: every client's view starts again
    /// and the control plane's authority rises, as a restore does.
    Rotate {
        #[arg(long)]
        json: bool,
    },
}

/// Why the store can't be changed now: a hub answers on this state's
/// socket, or holds its port.
fn hub_running() -> Option<String> {
    let sock = crate::paths::socket();
    if std::os::unix::net::UnixStream::connect(&sock).is_ok() {
        return Some(format!("a hub is running on {}", crate::paths::tilde(&sock.to_string_lossy())));
    }
    if let Some(addr) = crate::server::http_addr()
        && std::net::TcpListener::bind(addr).is_err()
    {
        return Some(format!("{addr} is in use, by a hub or another app"));
    }
    None
}

/// An exit with its words, or `{"error": …}` on stdout for `--json`.
fn fail(exit_code: i32, code: &str, retry: &str, msg: String, json_out: bool) -> anyhow::Error {
    if json_out {
        println!("{}", json!({ "error": { "code": code, "message": msg, "retry": retry, "correlation": "local" } }));
    }
    Exit(exit_code, (!json_out).then_some(msg)).into()
}

fn refuse(code: &str, msg: String, json_out: bool) -> anyhow::Error {
    fail(2, code, "never", msg, json_out)
}

/// Classify a `Store::restore_from` error: bad backup arguments are
/// `invalid_spec` (exit 2), while I/O or storage failures are `unavailable`
/// (exit 1), never `invalid_spec`.
fn restore_error(e: &anyhow::Error) -> (i32, &'static str, &'static str) {
    if e.chain().any(|c| c.is::<std::io::Error>()) {
        return (1, "unavailable", "later");
    }
    let msg = format!("{e:#}");
    if msg.contains("isn't a file") || msg.contains("is the store itself") || msg.contains("isn't a Wheelhouse store") {
        return (2, "invalid_spec", "never");
    }
    (1, "unavailable", "later")
}

pub fn run(cmd: StoreCmd) -> Result<()> {
    let json_out = match &cmd {
        StoreCmd::Restore { json, .. } | StoreCmd::Rotate { json } => *json,
    };
    if let Some(why) = hub_running() {
        return Err(refuse(
            "invalid_state",
            format!("The store can't change while its hub runs: {why}. Stop it first (wh down, or quit its terminal), then run this again."),
            json_out,
        ));
    }
    let db = crate::paths::db();
    match cmd {
        StoreCmd::Restore { backup, .. } => {
            let path = crate::paths::expand(&backup);
            let r = crate::store::Store::restore_from(&path, &db).map_err(|e| {
                let (code_num, code, retry) = restore_error(&e);
                fail(code_num, code, retry, format!("{e:#}"), json_out)
            })?;
            if json_out {
                let control = r.control.as_ref().map(|(was, now)| json!({ "replaced": was, "restored": now }));
                println!(
                    "{}",
                    json!({ "restored": path, "store": db, "before": r.before, "epoch": r.epoch, "authority": r.authority, "instance": r.instance, "control": control })
                );
            } else {
                print!("{}", restored_text(&path, &r));
            }
            Ok(())
        }
        StoreCmd::Rotate { .. } => {
            if !db.exists() {
                return Err(refuse("not_found", format!("There's no store at {}.", crate::paths::tilde(&db.to_string_lossy())), json_out));
            }
            let store = crate::store::Store::open(&db)?;
            let file = db.parent().unwrap_or(std::path::Path::new(".")).join(crate::control::store::STORE_INSTANCE_FILE);
            let rotated = crate::control::store::rotate_instance(store.conn(), &file)?;
            let crate::control::store::Instance::Rotated { epoch, authority } = rotated else { anyhow::bail!("the store didn't rotate") };
            if json_out {
                println!("{}", json!({ "store": db, "epoch": epoch, "authority": authority }));
            } else {
                println!(
                    "Rotated {}: every client takes a fresh view (feed epoch {epoch}), and the control plane's authority is {authority}. Start the hub again (wh up).",
                    crate::paths::tilde(&db.to_string_lossy())
                );
            }
            Ok(())
        }
    }
}

/// What `wh store restore` says: what's in place, where the old store went,
/// what clients see, and both control plane IDs when they differ.
pub fn restored_text(backup: &std::path::Path, r: &crate::store::Restored) -> String {
    let tilde = |p: &std::path::Path| crate::paths::tilde(&p.to_string_lossy());
    let mut out = format!(
        "Restored {} as the store. The store it replaced is at {} (with its -wal and -shm, if it had them).\nEvery client takes a fresh view (feed epoch {}), and the control plane's authority is {}.\n",
        tilde(backup),
        tilde(&r.before),
        r.epoch,
        r.authority
    );
    if let Some((was, now)) = &r.control {
        out.push_str(&format!(
            "The backup is control plane {now}; the store it replaced was {was}. Workers enrolled with {was} don't know this one: enroll them again (wh workers invite).\n"
        ));
    }
    out.push_str("Start the hub again: wh up.\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// §21.5 (M3-A r1): what a restore says, the two control plane IDs
    /// when they differ.
    #[test]
    fn a_restore_says_where_the_old_store_went() {
        let r = crate::store::Restored {
            epoch: "9f2c4a1b7e3d5c60".into(),
            authority: 3,
            instance: "0".repeat(32),
            before: "/tmp/wh/wheelhouse.db.before-restore".into(),
            control: Some(("c9f0f895fb98ab9159f51fd0297e236d".into(), "45c48cce2e2d7fbdea1afc51c7c6ad26".into())),
        };
        let text = restored_text(std::path::Path::new("/tmp/backup.db"), &r);
        assert!(text.starts_with("Restored /tmp/backup.db as the store. The store it replaced is at /tmp/wh/wheelhouse.db.before-restore"), "{text}");
        assert!(text.contains("feed epoch 9f2c4a1b7e3d5c60"));
        assert!(text.contains("authority is 3"));
        assert!(text.contains("The backup is control plane 45c48cce2e2d7fbdea1afc51c7c6ad26; the store it replaced was c9f0f895fb98ab9159f51fd0297e236d"));
        let same = crate::store::Restored { control: None, ..r };
        assert!(!restored_text(std::path::Path::new("/tmp/backup.db"), &same).contains("The backup is control plane"));
    }

    /// Review r1 Nit 8: I/O errors during restore are `unavailable` (exit 1),
    /// not `invalid_spec`; missing or invalid backup files stay `invalid_spec`.
    #[test]
    fn io_errors_are_unavailable_not_invalid_spec() {
        let io_err: anyhow::Error = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "permission denied").into();
        assert_eq!(restore_error(&io_err), (1, "unavailable", "later"));
        let wrapped = io_err.context("renaming store");
        assert_eq!(restore_error(&wrapped), (1, "unavailable", "later"));
        let missing = anyhow::anyhow!("/tmp/missing.db isn't a file");
        assert_eq!(restore_error(&missing), (2, "invalid_spec", "never"));
        let bad_db = anyhow::anyhow!("/tmp/junk.db isn't a Wheelhouse store: it has no meta table");
        assert_eq!(restore_error(&bad_db), (2, "invalid_spec", "never"));
    }
}
