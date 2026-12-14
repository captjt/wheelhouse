//! T16's CLI part (§23.1, §29.2's M3-F row): the real `wh` binary against
//! a hub's own router on a scratch socket, each command's `--json` and its
//! exit code (§9.5: 0 done, 2 refused, 3 uncertain). Every child runs with
//! its own `WH_STATE`, `WH_SOCKET` and `HOME`, and no HTTP listener: never
//! this Mac's hub or state.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

use crate::control::admit::tests::{core, running};
use crate::hub::Shared;

/// A hub's router served on a socket in `dir`, for as long as it's held.
struct Served {
    sock: PathBuf,
    state: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Served {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn serve(shared: &Shared, dir: &Path) -> Served {
    let sock = dir.join("h.sock");
    let state = dir.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let app = crate::server::router(shared.clone());
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Served { sock, state, task }
}

/// `wh args…` against `s`: its exit code and stdout as JSON.
async fn wh(s: &Served, args: &[&str]) -> (i32, Value) {
    let (sock, state) = (s.sock.clone(), s.state.clone());
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    tokio::task::spawn_blocking(move || {
        let out = Command::new(crate::control::dispatch::tests::wh_bin())
            .args(&args)
            .env("WH_SOCKET", &sock)
            .env("WH_STATE", &state)
            .env("HOME", &state)
            .env("WH_HTTP", "off")
            .env("WH_NOTIFY", "off")
            .env("WH_TAILNET", "off")
            .env_remove("REX_SESSION")
            .env_remove("REX_BLOCK")
            .env_remove("HC_TERMINAL_ID")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let v = serde_json::from_str(stdout.trim()).unwrap_or_else(|_| Value::String(format!("{stdout}{}", String::from_utf8_lossy(&out.stderr))));
        (out.status.code().unwrap_or(-1), v)
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn every_command_answers_json_with_its_exit_code() {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-t16-{}", crate::control::store::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let mut c = core();
    let (acc, me, _) = running(&mut c, "d799ea38df6c4621924c0e6580551bf0", "block:91");
    let shared = Shared::new(c);
    let s = serve(&shared, &dir.0);

    // wh workers
    let (code, v) = wh(&s, &["workers", "ls", "--json"]).await;
    assert_eq!(code, 0, "{v}");
    assert_eq!((v["workers"][0]["label"].as_str(), v["workers"][0]["charged"].as_u64()), (Some("mbp"), Some(1)), "{v}");
    let (code, v) = wh(&s, &["workers", "show", "mbp", "--json"]).await;
    assert_eq!((code, v["live"][0]["alias"].as_str()), (0, Some(format!("{}.1", acc.alias).as_str())), "{v}");
    let (code, v) = wh(&s, &["workers", "show", "nope", "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("not_found")), "{v}");

    // wh pools, and a grant naming one
    let (code, v) = wh(&s, &["pools", "set", "mac", "--projects", "acme/*", "--description", "the Macs", "--json"]).await;
    assert_eq!((code, v["name"].as_str(), v["kind"].as_str()), (0, Some("mac"), Some("host")), "{v}");
    let (code, v) = wh(&s, &["pools", "set", "mac", "--roles", "agent,reviewer", "--json"]).await;
    assert_eq!((code, &v["roles"], &v["projects"]), (0, &json!(["agent", "reviewer"]), &json!(["acme/*"])), "a change keeps what isn't given: {v}");
    let (code, v) = wh(&s, &["pools", "set", "Bad Name", "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("invalid_spec")), "{v}");
    let (code, v) = wh(&s, &["workers", "grant", "mbp", "--pools", "mac", "--json"]).await;
    assert_eq!((code, &v["pools"]), (0, &json!(["mac"])), "{v}");
    let (code, v) = wh(&s, &["workers", "grant", "mbp", "--pools", "nope", "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("invalid_spec")), "{v}");
    let (code, v) = wh(&s, &["pools", "ls", "--json"]).await;
    assert_eq!((code, v["pools"][0]["members"][0]["label"].as_str()), (0, Some("mbp")), "{v}");
    let (code, v) = wh(&s, &["pools", "show", "mac", "--json"]).await;
    assert_eq!((code, v["description"].as_str()), (0, Some("the Macs")), "{v}");
    let (code, v) = wh(&s, &["pools", "rm", "mac", "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("invalid_state")), "a member keeps it: {v}");
    let (code, _) = wh(&s, &["workers", "grant", "mbp", "--pools", "--json"]).await;
    assert_eq!(code, 0, "--pools with nothing clears them");
    let (code, v) = wh(&s, &["pools", "rm", "mac", "--json"]).await;
    assert_eq!(code, 0, "{v}");
    let (code, v) = wh(&s, &["pools", "show", "mac", "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("not_found")), "{v}");

    // wh run
    let (code, v) = wh(&s, &["run", "show", &acc.alias, "--json"]).await;
    assert_eq!((code, v["allocations"][0]["state"].as_str()), (0, Some("claimed")), "{v}");
    assert_eq!((v["placement"]["stage"].as_str(), v["placement"]["run"].as_str()), (Some("placed"), Some(me.run.hex().as_str())), "{v}");
    let (code, v) = wh(&s, &["run", "show", "D-99/r1", "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("not_found")), "{v}");
    // wh run why, against the live placement route
    let (code, v) = wh(&s, &["run", "why", &acc.alias, "--json"]).await;
    assert_eq!((code, v["stage"].as_str(), v["run"].as_str()), (0, Some("placed"), Some(me.run.hex().as_str())), "{v}");
    let (code, v) = wh(&s, &["run", "why", "D-99/r1", "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("not_found")), "{v}");
    // wh run start --preview, against the live preview route: nothing accepted
    let runs_before: i64 = shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_runs", [], |r| r.get(0)).unwrap();
    let (code, v) = wh(&s, &["run", "start", "--preview", "--on", "mbp", "-C", "/Users/you/git/api", "--json"]).await;
    assert_eq!(code, 0, "{v}");
    assert!(v.get("run").is_none(), "preview makes no run: {v}");
    assert!(v["text"].as_str().unwrap_or("").starts_with("Would start on mbp"), "{v}");
    assert_eq!(v["candidates"][0]["eligible"], json!(true), "{v}");
    let (code, v) = wh(&s, &["run", "start", "--preview", "--pool", "nope", "--repo", "acme/api", "--head", &"1".repeat(40), "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("invalid_spec")), "{v}");
    let runs_after: i64 = shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_runs", [], |r| r.get(0)).unwrap();
    assert_eq!(runs_after, runs_before, "--preview accepts nothing");
    let (code, v) = wh(&s, &["run", "ls", "--worker", "mbp", "--json"]).await;
    assert_eq!((code, v["runs"][0]["run"].as_str()), (0, Some(me.run.hex().as_str())), "{v}");
    let (code, v) = wh(&s, &["run", "ls", "--status", "queued", "--json"]).await;
    assert_eq!((code, v["runs"].as_array().map(Vec::len)), (0, Some(0)), "{v}");
    let (code, v) = wh(&s, &["run", "ls", "--project", "/Users/you/git/api", "--json"]).await;
    assert_eq!((code, v["runs"].as_array().map(Vec::len)), (0, Some(1)), "{v}");
    let (code, v) = wh(&s, &["run", "retry", &acc.alias, "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("invalid_state")), "a running run isn't retried: {v}");

    // wh run why on a queued run shows its candidates and queue position.
    let queued = crate::control::accept::submit_in(
        &mut shared.lock(),
        &crate::control::admit::tests::submission(crate::control::admit::tests::spec_a(), "d799ea38df6c4621924c0e6580551bf1"),
    )
    .unwrap();
    let (code, v) = wh(&s, &["run", "why", &queued.alias, "--json"]).await;
    assert_eq!((code, v["run"].as_str(), v["candidates"][0]["label"].as_str()), (0, Some(queued.run.hex().as_str()), Some("mbp")), "{v}");
    let (code, shown) = wh(&s, &["run", "show", &queued.alias, "--json"]).await;
    assert_eq!((code, shown["placement"]["run"].as_str(), shown["placement"]["candidates"][0]["label"].as_str()), (0, Some(queued.run.hex().as_str()), Some("mbp")), "{shown}");

    // wh worker status: this hub runs no worker here.
    let (code, v) = wh(&s, &["worker", "status", "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("not_found")), "{v}");

    // wh store: refused while a hub answers on the socket.
    let (code, v) = wh(&s, &["store", "rotate", "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("invalid_state")), "{v}");
}

/// `wh store restore` and `wh store rotate` with the hub stopped (§21.5,
/// §23.1): a backup put in place, the old store kept beside it and named,
/// a new feed epoch and a raised authority; then a rotation in place.
#[tokio::test(flavor = "multi_thread")]
async fn the_store_is_restored_and_rotated_with_the_hub_stopped() {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-t16s-{}", crate::control::store::new_id().short())));
    let state = dir.0.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let db = state.join("wheelhouse.db");
    drop(crate::store::Store::open(&db).unwrap());
    let backup = dir.0.join("backup.db");
    drop(crate::store::Store::open(&backup).unwrap());
    let meta = |p: &Path, k: &str| -> Option<String> {
        let c = rusqlite::Connection::open(p).unwrap();
        rusqlite::OptionalExtension::optional(c.query_row("SELECT v FROM meta WHERE k = ?1", [k], |r| r.get(0))).unwrap()
    };
    // Each store its own control plane.
    for (p, id) in [(&db, "c9f0f895fb98ab9159f51fd0297e236d"), (&backup, "45c48cce2e2d7fbdea1afc51c7c6ad26")] {
        rusqlite::Connection::open(p).unwrap().execute("INSERT OR REPLACE INTO meta (k, v) VALUES (?1, ?2)", [crate::control::store::META_CONTROL, id]).unwrap();
    }
    let epoch_before = meta(&db, crate::control::store::META_CHANGES_EPOCH);
    // No hub: a socket nobody answers.
    let s = Served { sock: dir.0.join("none.sock"), state: state.clone(), task: tokio::spawn(async {}) };

    let (code, v) = wh(&s, &["store", "restore", &dir.0.join("not-there.db").to_string_lossy(), "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("invalid_spec")), "{v}");
    let (code, v) = wh(&s, &["store", "restore", &backup.to_string_lossy(), "--json"]).await;
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["before"].as_str(), Some(state.join("wheelhouse.db.before-restore").to_string_lossy().as_ref()), "{v}");
    assert!(Path::new(v["before"].as_str().unwrap()).exists());
    assert!(v["authority"].as_u64().unwrap() >= 1);
    assert_eq!(v["control"], json!({ "replaced": "c9f0f895fb98ab9159f51fd0297e236d", "restored": "45c48cce2e2d7fbdea1afc51c7c6ad26" }), "{v}");
    let epoch = meta(&db, crate::control::store::META_CHANGES_EPOCH);
    assert_eq!(epoch.as_deref(), v["epoch"].as_str());
    assert_ne!(epoch, epoch_before);

    let (code, r) = wh(&s, &["store", "rotate", "--json"]).await;
    assert_eq!(code, 0, "{r}");
    assert_eq!(r["authority"].as_u64(), v["authority"].as_u64().map(|a| a + 1), "{r}");
    assert_ne!(r["epoch"], v["epoch"]);
    assert_eq!(meta(&db, crate::control::store::META_CHANGES_EPOCH).as_deref(), r["epoch"].as_str());
}
