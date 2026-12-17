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
    wh_env(s, args, &[]).await
}

/// `wh args…` against `s` with extra env vars: its exit code and stdout as JSON.
async fn wh_env(s: &Served, args: &[&str], extra_env: &[(&str, &str)]) -> (i32, Value) {
    let (sock, state) = (s.sock.clone(), s.state.clone());
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let extra: Vec<(String, String)> = extra_env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    tokio::task::spawn_blocking(move || {
        let mut cmd = Command::new(crate::control::dispatch::tests::wh_bin());
        cmd.args(&args)
            .env("WH_SOCKET", &sock)
            .env("WH_STATE", &state)
            .env("HOME", &state)
            .env("WH_HTTP", "off")
            .env("WH_NOTIFY", "off")
            .env("WH_TAILNET", "off")
            .env_remove("REX_SESSION")
            .env_remove("REX_BLOCK")
            .env_remove("HC_TERMINAL_ID")
            .env_remove("WH_RUN")
            .env_remove("WH_RUN_TOKEN_FILE");
        for (k, v) in &extra {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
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

/// T16 (§28.4, §29.4 M4-G row): `wh effect` (ls, show, authorize, deny, retry,
/// resolve, lookup), managed-pane and run-token refusal on `authorize`, and
/// `RunState.results` on `wh run show`, with complete JSON and §9.5 exit codes.
#[tokio::test(flavor = "multi_thread")]
async fn m4_effects_cli_json_exit_codes_pane_refusal_and_run_results() {
    use crate::control::effects::{Proposal, propose};
    use crate::control::hooks::OWNER_CONTROLLER;
    use crate::execution::effect::{Payload, effect_marker};
    use crate::execution::ids::{Digest, GitOid};
    use crate::hub::Who;

    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-t16-m4fx-{}", crate::control::store::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let mut c = core();
    let (acc, me, _) = running(&mut c, "d799ea38df6c4621924c0e6580551bf0", "block:91");
    let docket = acc.docket.clone();

    // Seed an admitted result on the running run so `wh run show` displays RunState.results.
    c.store
        .conn()
        .execute(
            "INSERT INTO exec_results (run_id, n, name, version, marker, files, bundle, disposition, at)
             VALUES (?1, 1, 'draft', 1, 'READY_TO_POST', ?2, NULL, 'admitted', '2026-12-13T11:20:00.000Z')",
            rusqlite::params![me.run.hex(), r#"[{"path":".tmp/review.json","digest":"sha256:1111111111111111111111111111111111111111111111111111111111111111","bytes":42}]"#,],
        )
        .unwrap();

    // Seed 4 effects: proposed (for authorize + pane refusal), proposed (for deny),
    // unknown (for lookup + resolve --as confirmed --pr 88), and failed owner + failed review (for retry).
    let make_comment = |c: &mut crate::hub::Core, key: &str, ctrl: &'static str| {
        let prop = Proposal {
            op_key: key.to_string(),
            controller: ctrl,
            docket: docket.clone(),
            run: Some(me.run),
            repo: "acme/api".into(),
            target: "acme/api#10".into(),
            payload: Payload::IssueComment { repo: "acme/api".into(), number: 10, body: format!("hi\n{}", effect_marker(key)) },
            parent: None,
        };
        c.commit(&[Who::Hub, Who::Owner], |tx, s| propose(tx, s, &prop)).unwrap().0
    };
    let e_auth = make_comment(&mut c, &format!("owner:{docket}:auth:v1"), OWNER_CONTROLLER);
    let e_deny = make_comment(&mut c, &format!("owner:{docket}:deny:v1"), OWNER_CONTROLLER);
    let e_unk = {
        let key = format!("build:{docket}:open:pr:wh/{docket}:v1");
        let body_digest = Digest::of(b"PR body");
        c.store
            .conn()
            .execute(
                "INSERT OR IGNORE INTO blobs (digest, bytes, size, added_at) VALUES (?1, ?2, 7, '2026-12-13T11:00:00.000Z')",
                rusqlite::params![body_digest.hex(), b"PR body".as_slice()],
            )
            .unwrap();
        let prop = Proposal {
            op_key: key,
            controller: "build",
            docket: docket.clone(),
            run: Some(me.run),
            repo: "acme/api".into(),
            target: format!("acme/api (wh/{docket})"),
            payload: Payload::PrCreate {
                repo: "acme/api".into(),
                base: "main".into(),
                branch: format!("wh/{docket}"),
                head: GitOid::parse(&"a".repeat(40)).unwrap(),
                title: "Add retries".into(),
                body: body_digest,
                draft: false,
            },
            parent: None,
        };
        let id = c.commit(&[Who::Hub, Who::Owner], |tx, s| propose(tx, s, &prop)).unwrap().0;
        c.store.conn().execute("UPDATE exec_effects SET state = 'unknown', sends = 1, revision = 2 WHERE effect_id = ?1", [id.hex()]).unwrap();
        id
    };
    let e_retry_owner = make_comment(&mut c, &format!("owner:{docket}:retry:v1"), OWNER_CONTROLLER);
    c.store.conn().execute("UPDATE exec_effects SET state = 'failed', reason = 'provider_refused', revision = 2 WHERE effect_id = ?1", [e_retry_owner.hex()]).unwrap();
    let e_retry_review = make_comment(&mut c, &format!("review:{docket}:retry:v1"), "review");
    c.store.conn().execute("UPDATE exec_effects SET state = 'failed', reason = 'provider_refused', revision = 2 WHERE effect_id = ?1", [e_retry_review.hex()]).unwrap();

    let shared = Shared::new(c);
    let s = serve(&shared, &dir.0);

    // RunState.results on `wh run show` (both JSON and human output).
    let (code, v) = wh(&s, &["run", "show", &acc.alias, "--json"]).await;
    assert_eq!(
        (code, v["results"][0]["name"].as_str(), v["results"][0]["version"].as_u64(), v["results"][0]["marker"].as_str()),
        (0, Some("draft"), Some(1), Some("READY_TO_POST")),
        "{v}"
    );
    let (code, txt) = wh(&s, &["run", "show", &acc.alias]).await;
    assert_eq!(code, 0);
    assert!(txt.as_str().unwrap_or("").contains("result draft v1 (attempt 1, marker READY_TO_POST · 1 file"), "{txt}");

    // `wh effect ls` with filters and truthful JSON pagination (r1-N5).
    let (code, v) = wh(&s, &["effect", "ls", "--docket", &docket, "--json"]).await;
    assert_eq!((code, v["effects"].as_array().map(Vec::len), v["next"].is_null()), (0, Some(5), true), "{v}");
    let (code, p1) = wh(&s, &["effect", "ls", "--docket", &docket, "--limit", "2", "--json"]).await;
    let next1 = p1["next"].as_str().expect("page 1 must return truthful next cursor").to_string();
    assert_eq!((code, p1["effects"].as_array().map(Vec::len)), (0, Some(2)), "{p1}");
    let (code, p2) = wh(&s, &["effect", "ls", "--docket", &docket, "--limit", "2", "--after", &next1, "--json"]).await;
    let next2 = p2["next"].as_str().expect("page 2 must return truthful next cursor").to_string();
    assert_eq!((code, p2["effects"].as_array().map(Vec::len)), (0, Some(2)), "{p2}");
    let (code, p3) = wh(&s, &["effect", "ls", "--docket", &docket, "--limit", "2", "--after", &next2, "--json"]).await;
    assert_eq!((code, p3["effects"].as_array().map(Vec::len), p3["next"].is_null()), (0, Some(1), true), "{p3}");
    let (code, v) = wh(&s, &["effect", "ls", "--state", "unknown", "--json"]).await;
    assert_eq!((code, v["effects"].as_array().map(Vec::len), v["effects"][0]["effect"].as_str()), (0, Some(1), Some(e_unk.hex().as_str())), "{v}");

    // `wh effect show` by 8-hex prefix and missing ID.
    let (code, v) = wh(&s, &["effect", "show", &e_auth.short(), "--json"]).await;
    assert_eq!((code, v["effect"].as_str(), v["state"].as_str(), v["lookups"].is_array()), (0, Some(e_auth.hex().as_str()), Some("proposed"), true), "{v}");
    let (code, v) = wh(&s, &["effect", "show", "deadbeef", "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("not_found")), "{v}");

    // §29.4 M4-G & r1-S2: `wh effect authorize` from an agent pane or run token is refused (403 -> exit 2),
    // while the owner's plain shell in a Rex pane succeeds.
    {
        let mut c = shared.lock();
        c.agents.by_block.insert("block:91".into(), crate::agents::Tracked::on_for_test(&docket, "claude"));
        let mut shell = crate::mirror::Pane::new("session:wh", "block:owner-shell");
        shell.process = Some("zsh".into());
        c.mirror.panes.insert("block:owner-shell".into(), shell);
    }
    let (code, v) = wh_env(&s, &["effect", "authorize", &e_auth.short(), "--json"], &[("REX_BLOCK", "block:91")]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("forbidden")), "agent pane must be refused: {v}");
    let tok_file = dir.0.join("token");
    std::fs::write(&tok_file, "whrun1_testtoken").unwrap();
    let (code, v) = wh_env(&s, &["effect", "authorize", &e_auth.short(), "--json"], &[("WH_RUN_TOKEN_FILE", tok_file.to_str().unwrap())]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("forbidden")), "run token must be refused: {v}");

    // `wh effect authorize` by the owner from a plain Rex pane succeeds (r1-S2).
    let (code, v) = wh_env(&s, &["effect", "authorize", &e_auth.short(), "--json"], &[("REX_BLOCK", "block:owner-shell")]).await;
    assert_eq!((code, v["state"].as_str(), v["basis"]["kind"].as_str()), (0, Some("authorized"), Some("approval")), "{v}");

    // `wh effect deny` succeeds on proposed, fails (exit 2) once denied.
    let (code, v) = wh(&s, &["effect", "deny", &e_deny.short(), "--json"]).await;
    assert_eq!((code, v["state"].as_str()), (0, Some("denied")), "{v}");
    let (code, v) = wh(&s, &["effect", "deny", &e_deny.short(), "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("invalid_state")), "{v}");

    // `wh effect lookup` succeeds on unknown, fails on denied.
    let (code, v) = wh(&s, &["effect", "lookup", &e_unk.short(), "--json"]).await;
    assert_eq!((code, v["state"].as_str(), v["revision"].as_u64()), (0, Some("unknown"), Some(3)), "{v}");
    let (code, v) = wh(&s, &["effect", "lookup", &e_deny.short(), "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("invalid_state")), "{v}");

    // `wh effect resolve` rejects `--pr` with `--as failed`, succeeds with `--as confirmed --pr 88`.
    let (code, v) = wh(&s, &["effect", "resolve", &e_unk.short(), "--as", "failed", "--reason", "nope", "--pr", "88", "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("invalid_spec")), "{v}");
    let (code, v) = wh(&s, &["effect", "resolve", &e_unk.short(), "--as", "confirmed", "--reason", "verified on GitHub", "--pr", "88", "--json"]).await;
    assert_eq!((code, v["state"].as_str(), v["receipt"]["kind"].as_str(), v["receipt"]["number"].as_u64()), (0, Some("confirmed"), Some("pr"), Some(88)), "{v}");
    assert_eq!(v["receipt"]["url"].as_str(), Some("https://github.com/acme/api/pull/88"));

    // `wh effect retry`: owner failed effect succeeds (proposes v2); unregistered review controller answers 409 invalid_state (exit 2).
    let (code, v) = wh(&s, &["effect", "retry", &e_retry_owner.short(), "--json"]).await;
    assert_eq!(code, 0, "{v}");
    let (code, ls_after) = wh(&s, &["effect", "ls", "--docket", &docket, "--json"]).await;
    assert_eq!(code, 0);
    assert!(ls_after["effects"].as_array().unwrap().iter().any(|x| x["op_key"].as_str() == Some(format!("owner:{docket}:retry:v2").as_str())), "v2 should be proposed: {ls_after}");
    let (code, v) = wh(&s, &["effect", "retry", &e_retry_review.short(), "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("invalid_state")), "{v}");
}

/// T16 (§26.5, §28.4, §29.4 M4-G row): `wh lineage` (show, preview, move,
/// move with `--accept-loss`, and `restore --from-branch` against a local bare
/// repo), with complete JSON and §9.5 exit codes.
#[tokio::test(flavor = "multi_thread")]
async fn m4_lineages_cli_show_preview_move_accept_loss_and_restore() {
    use crate::execution::ids::{AttemptRef, Digest, GitOid, RunId, WorkerId};
    use crate::execution::workspace::{CHECKPOINT_VERSION, Checkpoint, ExcludeWhy, Excluded, FileChange, ReturnBundle};
    use std::collections::BTreeMap;

    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    struct ResetBundleSettings;
    impl Drop for ResetBundleSettings {
        fn drop(&mut self) {
            crate::control::bundles::set_test_settings(None);
        }
    }
    let _reset = ResetBundleSettings;

    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-t16-m4lin-{}", crate::control::store::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();

    // Build a tiny local bare origin + control-plane clone with branch `wh/D-1` for `restore --from-branch`.
    let bare = dir.0.join("origin.git");
    let work = dir.0.join("work");
    let clone = dir.0.join("clone");
    let git = |cwd: &Path, args: &[&str]| {
        let out =
            Command::new("git").current_dir(cwd).args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"]).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    std::fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "--bare", "-b", "main"]);
    git(&dir.0, &["clone", bare.to_str().unwrap(), work.to_str().unwrap()]);
    std::fs::write(work.join("README.md"), "hello\n").unwrap();
    git(&work, &["add", "README.md"]);
    git(&work, &["commit", "-m", "init"]);
    git(&bare, &["fetch", work.to_str().unwrap(), "refs/heads/main:refs/heads/main"]);
    git(&work, &["checkout", "-b", "wh/D-1"]);
    std::fs::write(work.join("app.txt"), "branch work\n").unwrap();
    git(&work, &["add", "app.txt"]);
    git(&work, &["commit", "-m", "branch tip"]);
    let branch_tip = git(&work, &["rev-parse", "HEAD"]);
    git(&bare, &["fetch", work.to_str().unwrap(), "refs/heads/wh/D-1:refs/heads/wh/D-1"]);
    git(&dir.0, &["clone", bare.to_str().unwrap(), clone.to_str().unwrap()]);

    let mut clones = BTreeMap::new();
    clones.insert("acme/api".to_string(), clone.clone());
    crate::control::bundles::set_test_settings(Some(crate::control::bundles::Settings {
        clones: Some(clones),
        git: PathBuf::from("git"),
        env: Vec::new(),
        network_timeout: std::time::Duration::from_secs(30),
    }));

    let mut c = core();
    let docket = c.open(&crate::hub::Who::Owner, "Lineage CLI test", json!({})).unwrap();
    assert_eq!(docket, "D-1");
    let wid = WorkerId::parse(crate::control::admit::tests::WORKER).unwrap();
    let run1 = RunId::parse("11111111111111111111111111111111").unwrap();
    let run2 = RunId::parse("22222222222222222222222222222222").unwrap();
    let tip_oid = GitOid::parse(&branch_tip).unwrap();

    // Helper to seed a verified checkpoint manifest blob + row.
    let seed_cp = |c: &mut crate::hub::Core, lineage: &str, creator: AttemptRef, excluded: Vec<Excluded>| -> Digest {
        let mut refs = BTreeMap::new();
        refs.insert("refs/heads/wh/D-1".to_string(), tip_oid.clone());
        let manifest = Checkpoint {
            v: CHECKPOINT_VERSION,
            lineage: lineage.to_string(),
            generation: 1,
            repo: "acme/api".into(),
            base: tip_oid.clone(),
            tip: tip_oid.clone(),
            bundle: ReturnBundle { digest: Digest::of(b"bundle"), bytes: 6, base: tip_oid.clone(), refs },
            dirty: Vec::<FileChange>::new(),
            files: None,
            excluded,
            tree: Digest::of(b"tree"),
            creator,
            worker: wid,
            at: "2026-12-13T11:00:00.000Z".into(),
        };
        let bytes = serde_json::to_vec(&manifest).unwrap();
        let d = Digest::of(&bytes);
        c.store
            .conn()
            .execute(
                "INSERT OR IGNORE INTO blobs (digest, bytes, size, added_at) VALUES (?1, ?2, ?3, '2026-12-13T11:00:00.000Z')",
                rusqlite::params![d.hex(), bytes, bytes.len() as i64],
            )
            .unwrap();
        c.store
            .conn()
            .execute(
                "INSERT INTO exec_checkpoints (digest, lineage, generation, run_id, n, worker_id, tip, tree, files, state, at)
                 VALUES (?1, ?2, 1, ?3, ?4, ?5, ?6, ?7, NULL, 'verified', '2026-12-13T11:00:00.000Z')",
                rusqlite::params![d.as_str(), lineage, creator.run.hex(), creator.n, wid.hex(), tip_oid.as_str(), manifest.tree.as_str()],
            )
            .unwrap();
        d
    };

    // Lineage 1: clean move (`build:D-1`).
    c.store
        .conn()
        .execute(
            "INSERT INTO exec_lineages (lineage, repo, docket, worker_id, generation, last_writer_run, last_writer_n, writer_seq, state, revision, created_at, updated_at)
             VALUES ('build:D-1', 'acme/api', 'D-1', ?1, 1, ?2, 1, 1, 'live', 1, '2026-12-13T11:00:00.000Z', '2026-12-13T11:00:00.000Z')",
            rusqlite::params![wid.hex(), run1.hex()],
        )
        .unwrap();
    let cp1 = seed_cp(&mut c, "build:D-1", AttemptRef { run: run1, n: 1 }, vec![Excluded { path: "target/debug".into(), why: ExcludeWhy::Ignored }]);
    c.store.conn().execute("UPDATE exec_lineages SET checkpoint = ?1 WHERE lineage = 'build:D-1'", [cp1.as_str()]).unwrap();

    // Lineage 2: parked with newer last_writer lacking checkpoint (`build:D-1-loss`) -> requires `--accept-loss`.
    c.store
        .conn()
        .execute(
            "INSERT INTO exec_lineages (lineage, repo, docket, worker_id, generation, last_writer_run, last_writer_n, writer_seq, state, reason, revision, created_at, updated_at)
             VALUES ('build:D-1-loss', 'acme/api', 'D-1', ?1, 1, ?2, 1, 2, 'parked', 'checkpoint_incomplete', 2, '2026-12-13T11:00:00.000Z', '2026-12-13T11:05:00.000Z')",
            rusqlite::params![wid.hex(), run2.hex()],
        )
        .unwrap();
    let cp2 = seed_cp(&mut c, "build:D-1-loss", AttemptRef { run: run1, n: 1 }, vec![]);
    c.store.conn().execute("UPDATE exec_lineages SET checkpoint = ?1 WHERE lineage = 'build:D-1-loss'", [cp2.as_str()]).unwrap();

    // Lineage 3: parked with no checkpoint (`build:D-1-branch`) -> `restore --from-branch`.
    c.store
        .conn()
        .execute(
            "INSERT INTO exec_lineages (lineage, repo, docket, worker_id, generation, checkpoint, last_writer_run, last_writer_n, writer_seq, state, reason, revision, created_at, updated_at)
             VALUES ('build:D-1-branch', 'acme/api', 'D-1', NULL, 2, NULL, ?1, 1, 2, 'parked', 'checkpoint_mismatch', 3, '2026-12-13T11:00:00.000Z', '2026-12-13T11:05:00.000Z')",
            rusqlite::params![run2.hex()],
        )
        .unwrap();

    let shared = Shared::new(c);
    let s = serve(&shared, &dir.0);

    // `wh lineage show` (found & not found).
    let (code, v) = wh(&s, &["lineage", "show", "build:D-1", "--json"]).await;
    assert_eq!((code, v["state"].as_str(), v["generation"].as_u64(), v["label"].as_str()), (0, Some("live"), Some(1), Some("mbp")), "{v}");
    let (code, v) = wh(&s, &["lineage", "show", "build:D-999", "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("not_found")), "{v}");

    // `wh lineage preview` and `wh lineage move --preview`: both write nothing.
    let (code, p1) = wh(&s, &["lineage", "preview", "build:D-1", "--json"]).await;
    assert_eq!((code, p1["expected_checkpoint"].as_str(), p1["excluded"][0]["path"].as_str()), (0, Some(cp1.as_str()), Some("target/debug")), "{p1}");
    let (code, p2) = wh(&s, &["lineage", "move", "build:D-1", "--preview", "--json"]).await;
    assert_eq!((code, p2["expected_checkpoint"].as_str()), (0, Some(cp1.as_str())), "{p2}");
    let (code, still_live) = wh(&s, &["lineage", "show", "build:D-1", "--json"]).await;
    assert_eq!((code, still_live["state"].as_str(), still_live["generation"].as_u64()), (0, Some("live"), Some(1)), "preview writes nothing: {still_live}");

    // `wh lineage move` (clean move -> moving, gen 2).
    let (code, v) = wh(&s, &["lineage", "move", "build:D-1", "--reason", "laptop asleep", "--json"]).await;
    assert_eq!((code, v["state"].as_str(), v["generation"].as_u64()), (0, Some("moving"), Some(2)), "{v}");

    // `wh lineage move` on loss lineage without `--accept-loss` -> exit 2 `invalid_state`.
    let (code, v) = wh(&s, &["lineage", "move", "build:D-1-loss", "--reason", "move anyway", "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("invalid_state")), "{v}");
    // r1-N4: `--accept-loss` without a tty requires `--yes` (refused exit 2).
    let (code, v) = wh(&s, &["lineage", "move", "build:D-1-loss", "--accept-loss", "--reason", "accept lost attempt", "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("invalid_spec")), "non-tty --accept-loss without --yes must fail: {v}");
    assert!(v["error"]["message"].as_str().unwrap_or("").contains("--yes"), "error must mention --yes: {v}");
    // With `--accept-loss --yes` -> succeeds (moving, gen 2).
    let (code, v) = wh(&s, &["lineage", "move", "build:D-1-loss", "--accept-loss", "--yes", "--reason", "accept lost attempt", "--json"]).await;
    assert_eq!((code, v["state"].as_str(), v["generation"].as_u64()), (0, Some("moving"), Some(2)), "{v}");

    // r1-N4: `wh lineage restore --from-branch` without a tty requires `--yes` (refused exit 2).
    let (code, v) = wh(&s, &["lineage", "restore", "build:D-1-branch", "--from-branch", "--reason", "dead mac", "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("invalid_spec")), "non-tty restore without --yes must fail: {v}");
    assert!(v["error"]["message"].as_str().unwrap_or("").contains("--yes"), "error must mention --yes: {v}");
    // With `--yes` (default branch `wh/D-1`) restores from bare origin -> moving, gen 3!
    let (code, v) = wh(&s, &["lineage", "restore", "build:D-1-branch", "--from-branch", "--yes", "--reason", "dead mac", "--json"]).await;
    assert_eq!((code, v["state"].as_str(), v["generation"].as_u64(), v["checkpoint"]["tip"].as_str()), (0, Some("moving"), Some(3), Some(branch_tip.as_str())), "{v}");
    // Restoring a non-parked lineage is refused (exit 2 `invalid_state`).
    let (code, v) = wh(&s, &["lineage", "restore", "build:D-1-branch", "--from-branch", "wh/D-1", "--yes", "--reason", "again", "--json"]).await;
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("invalid_state")), "{v}");
}
