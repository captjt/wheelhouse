use super::*;

#[test]
fn the_schema_is_section_5_2s() {
    let doc = include_str!("../../../docs/fleet-v2.md");
    let a = doc.find("### 5.2 Control-plane tables (hub store)").unwrap();
    let b = doc.find("### 5.3 The worker journal").unwrap();
    let sql = doc[a..b].split("```sql\n").nth(1).unwrap().split("```").next().unwrap();
    assert_eq!(SCHEMA, sql, "src/control/store.rs SCHEMA and docs/fleet-v2.md §5.2 differ");
}

/// Review r1 item 4: `M3_TRIGGERS` is §21.7's triggers block, word for word.
#[test]
fn the_triggers_are_section_21_7s() {
    let doc = include_str!("../../../docs/fleet-v2.md");
    let a = doc.find("### 21.7 Tables and triggers").unwrap();
    let b = doc.find("### 21.8 What clients do").unwrap();
    let block = doc[a..b].split("```sql\n").skip(1).map(|x| x.split("```").next().unwrap()).find(|x| x.contains("exec_changes_run_new")).expect("§21.7 has the triggers' block");
    assert_eq!(M3_TRIGGERS.trim(), block.trim(), "src/control/store.rs M3_TRIGGERS and docs/fleet-v2.md §21.7 differ");
}

use crate::execution::spec::{AgentApp, AgentProfile, Placement, Priority, Resources, Target, WorkspaceSpec};
use crate::record::DocketState;

pub(super) fn store() -> crate::store::Store {
    crate::store::Store::in_memory().unwrap()
}

pub(super) fn rid(n: u8) -> RunId {
    RunId(Id128::from_bytes([n; 16]))
}

pub(super) fn wid(n: u8) -> WorkerId {
    WorkerId(Id128::from_bytes([n; 16]))
}

pub(super) fn spec(instance: Option<&str>) -> RunSpec {
    RunSpec {
        v: 1,
        target: Target::NewDocket,
        role: RoleSpec { kind: if instance.is_some() { RoleKind::Builder } else { RoleKind::Agent }, instance: instance.map(str::to_string), label: None, round: None },
        agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
        prompt: None,
        workspace: WorkspaceSpec::Folder { path: "/Users/you/git/api".into() },
        placement: Placement::Auto { requires: Default::default() },
        resources: Resources { slots: 1 },
        priority: Priority::Interactive,
        title: None,
    }
}

pub(super) const AT: &str = "2026-12-12T18:04:11.120Z";

pub(super) fn run_on(c: &Connection, run: RunId, docket: &str, instance: Option<&str>) -> Result<u32> {
    let sp = spec(instance);
    let d = Digest::of(b"x");
    insert_run(
        c,
        &NewRun {
            run_id: run,
            docket,
            spec: &sp,
            spec_bytes: "{}",
            spec_digest: &d,
            policy: "{}",
            principal: "owner",
            origin: "api",
            made_docket: false,
            parent_run: None,
            at: AT,
            project: None,
            origin_worker: None,
        },
    )
}

pub(super) fn worker_row(c: &Connection, w: WorkerId) {
    enroll_embedded(c, w, "mbp", &format!("ed25519:{}", "ab".repeat(32)), AT).unwrap();
}

pub(super) fn attempt_on(c: &Connection, run: RunId, n: u32, w: WorkerId, kind: AttemptKind, phase: AttemptPhase, ws: Option<&str>) -> Result<()> {
    let offer = kind.dispatched().then(|| OfferId(new_id()));
    insert_attempt(c, &NewAttempt { run_id: run, n, worker_id: w, kind, phase, offer_id: offer, workspace_key: ws, placement: None, at: AT })
}

/// Every partial unique index refuses its second row (§5.2), and lets it
/// in once the first stops counting.
#[test]
fn every_partial_unique_index_refuses_its_second_row() {
    let s = store();
    let c = s.conn_for_tests();
    let w = wid(1);
    worker_row(c, w);
    let refused = |r: Result<()>, what: &str| {
        let e = format!("{:#}", r.expect_err(what));
        assert!(e.contains("UNIQUE constraint failed"), "{what}: {e}");
    };

    // One live run per role instance; a run that gave up its role frees it.
    run_on(c, rid(1), "D-1", Some("build:D-1/builder")).unwrap();
    refused(run_on(c, rid(2), "D-1", Some("build:D-1/builder")).map(|_| ()), "a second live builder");
    c.execute("UPDATE exec_runs SET holds_role = 0 WHERE run_id = ?1", [rid(1).hex()]).unwrap();
    run_on(c, rid(2), "D-1", Some("build:D-1/builder")).unwrap();
    // Agents have no instance: as many as you like.
    run_on(c, rid(3), "D-1", None).unwrap();
    run_on(c, rid(4), "D-1", None).unwrap();
    assert_eq!(runs_on(c, "D-1").unwrap().iter().map(|r| r.alias()).collect::<Vec<_>>(), ["D-1/r1", "D-1/r2", "D-1/r3", "D-1/r4"]);
    // One ordinal per docket.
    refused(
        c.execute(
            "INSERT INTO exec_runs (run_id, docket, ordinal, role_kind, spec, spec_digest, policy, principal, origin, desired, status, revision, created_at, updated_at)
             VALUES (?1, 'D-1', 1, 'agent', '{}', 'sha256:x', '{}', 'owner', 'api', 'run', 'queued', 1, 'x', 'x')",
            [rid(9).hex()],
        )
        .map(|_| ())
        .map_err(Into::into),
        "a second r1",
    );

    // One active attempt per run; once it ends, the next.
    attempt_on(c, rid(3), 1, w, AttemptKind::Embedded, AttemptPhase::Running, Some("git:a")).unwrap();
    refused(attempt_on(c, rid(3), 2, w, AttemptKind::Embedded, AttemptPhase::Offered, Some("git:b")), "a second active attempt");
    c.execute("UPDATE exec_attempts SET phase = 'ended', outcome = 'exited' WHERE run_id = ?1 AND n = 1", [rid(3).hex()]).unwrap();
    attempt_on(c, rid(3), 2, w, AttemptKind::Embedded, AttemptPhase::Offered, Some("git:b")).unwrap();

    // One writer per workspace: a folder is shared on purpose; a held
    // (marked lost) attempt keeps its lock.
    attempt_on(c, rid(4), 1, w, AttemptKind::Embedded, AttemptPhase::Starting, Some("git:b")).map(|_| ()).expect_err("git:b is r3.2's");
    refused(attempt_on(c, rid(4), 1, w, AttemptKind::Embedded, AttemptPhase::Starting, Some("git:b")), "a second writer");
    attempt_on(c, rid(4), 1, w, AttemptKind::Embedded, AttemptPhase::Running, Some("folder:w:/Users/you/git/api")).unwrap();
    attempt_on(c, rid(2), 1, w, AttemptKind::Embedded, AttemptPhase::Running, Some("folder:w:/Users/you/git/api")).unwrap();
    c.execute("UPDATE exec_attempts SET phase = 'ended', outcome = 'lost', held = 1 WHERE run_id = ?1 AND n = 2", [rid(3).hex()]).unwrap();
    run_on(c, rid(5), "D-2", None).unwrap();
    refused(attempt_on(c, rid(5), 1, w, AttemptKind::Embedded, AttemptPhase::Offered, Some("git:b")), "a writer while a held attempt keeps the lock");
    assert!(release_held(c, AttemptRef { run: rid(3), n: 2 }, AT).unwrap());
    assert!(!release_held(c, AttemptRef { run: rid(3), n: 2 }, AT).unwrap(), "once");
    attempt_on(c, rid(5), 1, w, AttemptKind::Embedded, AttemptPhase::Offered, Some("git:b")).unwrap();

    // One admitted receipt per attempt; a late one beside it is kept.
    let receipt = |digest: &str, disposition: &str| -> Result<()> {
        c.execute(
            "INSERT INTO exec_receipts (run_id, n, digest, worker_id, outcome, disposition, at) VALUES (?1, 1, ?2, ?3, 'exited', ?4, 'x')",
            params![rid(4).hex(), digest, w.hex(), disposition],
        )?;
        Ok(())
    };
    receipt("sha256:1", "admitted").unwrap();
    receipt("sha256:2", "late").unwrap();
    refused(receipt("sha256:3", "admitted"), "a second admitted receipt");

    // One live binding per pane, and per attempt; released ones don't count.
    let bind = |b: u8, run: RunId, n: u32, block: &str, state: BindingState| -> Result<()> {
        insert_binding(
            c,
            &NewBinding {
                binding_id: BindingId(Id128::from_bytes([b; 16])),
                attempt: AttemptRef { run, n },
                generation: 1,
                worker_id: w,
                instance: "rex-1",
                session: Some("session:wh-1"),
                window: None,
                block: Some(block),
                label: "D-1",
                agent_session: None,
                activation: ActivationMode::Required,
                correlation: Some(CorrelationId(Id128::from_bytes([b; 16]))),
                state,
                at: AT,
            },
        )
    };
    bind(1, rid(4), 1, "block:1", BindingState::Live).unwrap();
    refused(bind(2, rid(2), 1, "block:1", BindingState::Pending), "a second binding on one pane");
    refused(bind(3, rid(4), 1, "block:2", BindingState::Pending), "a second binding for one attempt");
    bind(4, rid(3), 2, "block:1", BindingState::Released).unwrap();
    assert_eq!(binding_by_block(c, "block:1").unwrap().unwrap().binding_id, BindingId(Id128::from_bytes([1; 16])));

    // One activation per binding, ever.
    let activate = |a: u8, state: &str| -> Result<()> {
        c.execute(
            "INSERT INTO exec_activations (activation_id, binding_id, run_id, n, intent_revision, state, issued_at) VALUES (?1, ?2, ?3, 1, 5, ?4, 'x')",
            params![Id128::from_bytes([a; 16]).hex(), BindingId(Id128::from_bytes([1; 16])).hex(), rid(4).hex(), state],
        )?;
        Ok(())
    };
    activate(1, "fenced").unwrap();
    refused(activate(2, "issued"), "a second activation for one binding");

    // A cloned key is never two workers; a label is one live worker's.
    let other = |w2: WorkerId, label: &str, key: &str| -> Result<()> {
        c.execute(
            "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, created_at, updated_at) VALUES (?1, 'host', ?2, ?3, 1, 'active', '{}', 'x', 'x')",
            params![w2.hex(), label, key],
        )?;
        Ok(())
    };
    refused(other(wid(2), "studio", &format!("ed25519:{}", "ab".repeat(32))), "a cloned key");
    refused(other(wid(3), "mbp", "ed25519:cd"), "a label taken");
    other(wid(4), "studio", "ed25519:ef").unwrap();
}

/// The rows' own rules (§5.2): an attempt's activation follows its kind,
/// a held attempt is one `mark_lost` ended, and a binding's correlation
/// follows its activation (N7, V8, M1-A r1).
#[test]
fn the_checks_hold_an_attempt_to_its_kind() {
    let s = store();
    let c = s.conn_for_tests();
    let w = wid(1);
    worker_row(c, w);
    run_on(c, rid(1), "D-1", None).unwrap();
    let check = |r: rusqlite::Result<usize>, what: &str| {
        let e = r.expect_err(what).to_string();
        assert!(e.contains("CHECK constraint failed"), "{what}: {e}");
    };
    let raw = |n: u32, activation: &str, kind: &str, offer: Option<&str>, ws: Option<&str>| {
        c.execute(
            "INSERT INTO exec_attempts (run_id, n, worker_id, phase, revision, activation, kind, offer_id, workspace_key, created_at, updated_at) VALUES (?1, ?2, ?3, 'ended', 1, ?4, ?5, ?6, ?7, 'x', 'x')",
            params![rid(1).hex(), n, w.hex(), activation, kind, offer, ws],
        )
    };
    check(raw(1, "required", "attached", Some("o1"), Some("folder:x")), "an attached attempt needs no activation");
    check(raw(1, "not_required", "embedded", None, None), "an embedded attempt does");
    check(raw(1, "required", "embedded", None, Some("folder:x")), "a dispatched attempt has an offer");
    check(raw(1, "not_required", "herdr", None, None), "no other kind");
    raw(1, "not_required", "basic", None, None).unwrap();
    raw(2, "required", "remote", Some("o2"), Some("git:x")).unwrap();
    check(c.execute("UPDATE exec_attempts SET held = 1, outcome = 'exited' WHERE run_id = ?1 AND n = 1", [rid(1).hex()]), "held only once ended lost");
    // A NULL outcome isn't `lost` either: the check reads `outcome IS
    // 'lost'`, since SQLite takes a NULL check as met (review round 1).
    check(c.execute("UPDATE exec_attempts SET held = 1, outcome = NULL WHERE run_id = ?1 AND n = 1", [rid(1).hex()]), "held with no outcome");
    c.execute("UPDATE exec_attempts SET held = 1, outcome = 'lost' WHERE run_id = ?1 AND n = 1", [rid(1).hex()]).unwrap();
    check(
        c.execute(
            "INSERT INTO exec_bindings (binding_id, run_id, n, generation, worker_id, runtime, instance, label, activation, state, created_at, updated_at) VALUES ('b', ?1, 2, 1, ?2, 'rex', 'i', 'D-1', 'required', 'pending', 'x', 'x')",
            params![rid(1).hex(), w.hex()],
        ),
        "a dispatched binding has a correlation",
    );
    check(
        c.execute(
            "INSERT INTO exec_bindings (binding_id, run_id, n, generation, worker_id, runtime, instance, label, activation, correlation, state, created_at, updated_at) VALUES ('b', ?1, 2, 1, ?2, 'herdr', 'i', 'D-1', 'required', 'c', 'pending', 'x', 'x')",
            params![rid(1).hex(), w.hex()],
        ),
        "Rex only",
    );
}

/// Rows read back as they were written, and a stale write is refused.
#[test]
fn rows_read_back_and_a_stale_write_is_refused() {
    let s = store();
    let c = s.conn_for_tests();
    let w = wid(7);
    worker_row(c, w);
    assert_eq!(embedded_worker(c).unwrap(), Some(w));
    assert_eq!(worker(c, w).unwrap().unwrap().label, "mbp");
    enroll_embedded(c, w, "studio", "ed25519:01", AT).unwrap();
    assert_eq!(worker(c, w).unwrap().unwrap().label, "studio", "again: kept up to date");
    assert!(enroll_embedded(c, wid(8), "x", "ed25519:02", AT).is_err(), "one embedded worker");
    let control = control_id(c).unwrap();
    assert_eq!(control_id(c).unwrap(), control, "made once");
    assert_eq!(authority(c).unwrap(), 1);

    assert_eq!(run_on(c, rid(1), "D-3", None).unwrap(), 1);
    let r = run(c, rid(1)).unwrap().unwrap();
    assert_eq!((r.alias(), r.status, r.desired, r.revision, r.holds_role), ("D-3/r1".to_string(), RunStatus::Queued, Desired::Run, 1, true));
    let mut next = r.clone();
    next.status = RunStatus::Placing;
    next.current_n = Some(1);
    let put = put_run(c, &r, &next, AT).unwrap();
    assert_eq!(put.revision, 2);
    assert_eq!(run(c, rid(1)).unwrap().unwrap(), put);
    assert!(put_run(c, &r, &next, AT).unwrap_err().to_string().contains("changed underneath"), "a write from revision 1 again");
    assert_eq!(put_run(c, &put, &put, AT).unwrap().revision, 2, "nothing changed: no revision");

    attempt_on(c, rid(1), 1, w, AttemptKind::Embedded, AttemptPhase::Offered, Some("folder:x")).unwrap();
    let a = attempt(c, AttemptRef { run: rid(1), n: 1 }).unwrap().unwrap();
    assert_eq!((a.phase, a.kind, a.activation, a.revision, a.held), (AttemptPhase::Offered, AttemptKind::Embedded, ActivationMode::Required, 1, false));
    let mut b = a.clone();
    b.phase = AttemptPhase::Unknown;
    b.prior_phase = Some(AttemptPhase::Starting);
    b.reason = Some(ReasonCode::CoveragePartial);
    let b = put_attempt(c, &a, &b, AT).unwrap();
    assert_eq!(attempt(c, a.attempt_ref()).unwrap().unwrap(), b);
    assert!(put_attempt(c, &a, &b, AT).is_err());
    let st = run_state(c, rid(1)).unwrap().unwrap();
    assert_eq!((st.alias.as_str(), st.attempts.len(), st.attempts[0].alias.as_str(), st.attempts[0].worker_label.as_str()), ("D-3/r1", 1, "D-3/r1.1", "studio"));
    assert_eq!(blocking_pen(c, "D-3").unwrap(), ["D-3/r1.1"]);
    assert!(quarantined_on(c, "D-3").unwrap().is_empty());
}

/// §7.4: what a pen move waits for, by `transition::blocks_pen`.
#[test]
fn what_blocks_the_pen() {
    let s = store();
    let c = s.conn_for_tests();
    let w = wid(1);
    worker_row(c, w);
    let cases = [
        (AttemptKind::Embedded, AttemptPhase::Starting, true),
        (AttemptKind::Embedded, AttemptPhase::Unknown, true),
        (AttemptKind::Embedded, AttemptPhase::Running, false),
        (AttemptKind::Embedded, AttemptPhase::Quarantined, false),
        (AttemptKind::Basic, AttemptPhase::Unknown, false),
        (AttemptKind::Basic, AttemptPhase::Starting, true),
        (AttemptKind::Attached, AttemptPhase::Running, false),
    ];
    for (i, (kind, phase, _)) in cases.iter().enumerate() {
        let r = rid(i as u8 + 1);
        run_on(c, r, "D-5", None).unwrap();
        attempt_on(c, r, 1, w, *kind, *phase, Some(&format!("folder:{i}"))).unwrap();
    }
    let want: Vec<String> = cases.iter().enumerate().filter(|(_, c)| c.2).map(|(i, _)| format!("D-5/r{}.1", i + 1)).collect();
    assert_eq!(blocking_pen(c, "D-5").unwrap(), want);
    assert_eq!(quarantined_on(c, "D-5").unwrap(), ["D-5/r4.1"]);
}

// ---- §5.7: migration from the three store fixtures ------------------------------------

/// Where the store fixtures are: SQL, so a reviewer reads what's in them.
pub(super) fn fixtures() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1/stores")
}

pub(super) fn scratch(name: &str) -> crate::hub::TestDir {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("wh-test-control-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    crate::hub::TestDir(d)
}

/// A store as SQL: every table's statement (an FTS index's own tables
/// aside: it makes them), then every table's rows, then its indexes and
/// triggers, in one transaction whose foreign keys are checked at the end
/// (the hub store enforces them). What a fixture holds.
pub(crate) fn dump(c: &Connection) -> String {
    let mut st = c
        .prepare(
            "SELECT type, name, sql FROM sqlite_master WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%'
             ORDER BY CASE type WHEN 'table' THEN 0 WHEN 'index' THEN 1 ELSE 2 END, name",
        )
        .unwrap();
    let objs: Vec<(String, String, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect();
    let objs: Vec<_> = objs.into_iter().filter(|(_, name, _)| !name.starts_with("memory_fts_")).collect();
    let mut out = String::from("BEGIN;\nPRAGMA defer_foreign_keys = ON;\n");
    for (_, _, sql) in objs.iter().filter(|o| o.0 == "table") {
        out.push_str(sql);
        out.push_str(";\n");
    }
    for (_, name, sql) in objs.iter().filter(|o| o.0 == "table" && !o.2.starts_with("CREATE VIRTUAL")) {
        let _ = sql;
        let mut rows = c.prepare(&format!("SELECT * FROM \"{name}\" ORDER BY rowid")).or_else(|_| c.prepare(&format!("SELECT * FROM \"{name}\""))).unwrap();
        let n = rows.column_count();
        let mut q = rows.query([]).unwrap();
        while let Some(r) = q.next().unwrap() {
            let vals: Vec<String> = (0..n).map(|i| sql_value(r.get_ref(i).unwrap())).collect();
            out.push_str(&format!("INSERT INTO \"{name}\" VALUES({});\n", vals.join(",")));
        }
    }
    for (_, _, sql) in objs.iter().filter(|o| o.0 != "table") {
        out.push_str(sql);
        out.push_str(";\n");
    }
    out.push_str("COMMIT;\n");
    out
}

/// A value as SQL writes it.
pub(super) fn sql_value(v: rusqlite::types::ValueRef<'_>) -> String {
    use rusqlite::types::ValueRef;
    match v {
        ValueRef::Null => "NULL".to_string(),
        ValueRef::Integer(x) => x.to_string(),
        ValueRef::Real(x) => format!("{x:?}"),
        ValueRef::Text(t) => format!("'{}'", String::from_utf8_lossy(t).replace('\'', "''")),
        ValueRef::Blob(b) => format!("X'{}'", b.iter().map(|x| format!("{x:02x}")).collect::<String>()),
    }
}

/// Each control-plane table a store has, with its columns in order.
fn exec_columns(c: &Connection) -> Vec<(String, Vec<String>)> {
    let mut st = c.prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'exec_%' ORDER BY name").unwrap();
    let tables: Vec<String> = st.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    tables
        .into_iter()
        .map(|t| {
            let mut st = c.prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid").unwrap();
            let cols = st.query_map([&t], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
            (t, cols)
        })
        .collect()
}

/// Every row of the tables and columns `cols` names, as a dump writes it:
/// what a store held before a migration added columns and tables.
fn exec_rows_in(c: &Connection, cols: &[(String, Vec<String>)]) -> Vec<String> {
    let mut out = Vec::new();
    for (t, cs) in cols {
        let mut st = c.prepare(&format!("SELECT {} FROM \"{t}\" ORDER BY rowid", cs.join(", "))).unwrap();
        let mut q = st.query([]).unwrap();
        while let Some(r) = q.next().unwrap() {
            let vals: Vec<String> = (0..cs.len()).map(|i| sql_value(r.get_ref(i).unwrap())).collect();
            out.push(format!("INSERT INTO \"{t}\" VALUES({});", vals.join(",")));
        }
    }
    out
}

/// A store's shape: each table's columns (in any order) and each index's
/// and trigger's name, and the control plane's objects word for word.
fn shape(c: &Connection) -> Vec<String> {
    let mut st = c.prepare("SELECT type, name, sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name").unwrap();
    let objs: Vec<(String, String, Option<String>)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect();
    let mut out = Vec::new();
    for (typ, name, sql) in objs {
        if typ == "table" {
            let mut cols: Vec<String> = c
                .prepare(&format!("PRAGMA table_info(\"{name}\")"))
                .unwrap()
                .query_map([], |r| {
                    Ok(format!("{} {} {} {:?} {}", r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?, r.get::<_, Option<String>>(4)?, r.get::<_, i64>(5)?))
                })
                .unwrap()
                .map(Result::unwrap)
                .collect();
            cols.sort();
            out.push(format!("table {name}: {}", cols.join(", ")));
        } else {
            out.push(format!("{typ} {name}"));
        }
        if name.starts_with("exec_") {
            out.push(sql.unwrap_or_default());
        }
    }
    out
}

/// Every entry, byte for byte, with its place and journal number.
fn entries_of(c: &Connection) -> Vec<String> {
    let mut st = c
        .prepare("SELECT docket || '#' || seq || ' ' || node || ' ' || id || ' ' || chain || ' ' || kind || ' ' || at || ' ' || keyid || ' ' || COALESCE(journal, '-') || ' ' || COALESCE(pen, '-') || ' ' || envelope FROM entries ORDER BY docket, seq")
        .unwrap();
    st.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
}

/// Every control-plane row, as a dump writes it.
pub(super) fn exec_rows(c: &Connection) -> Vec<String> {
    dump(c).lines().filter(|l| l.starts_with("INSERT INTO \"exec_")).map(str::to_string).collect()
}

/// An M1 store with a run in every phase (§5.7), made the same each time:
/// fixed IDs, times and keys. Ended twice: an attached run that exited, and
/// a run `mark_lost` ended that still holds its slot (V8).
fn m1_store(path: &std::path::Path) {
    use crate::record::entry::Actor;
    use crate::record::{Entry, Envelope, Key};
    let mut s = crate::store::Store::open(path).unwrap();
    let hub = Key::from_seed("hub", &[9u8; 32]).unwrap();
    let w = WorkerId::parse("5f0c2a9be1d84f7aa0c3e6d1b2f49a77").unwrap();
    {
        let c = s.conn();
        c.execute("UPDATE meta SET v = 'a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0' WHERE k = 'journal_id'", []).unwrap();
        c.execute("INSERT OR REPLACE INTO meta (k, v) VALUES ('exec.control_id', '8f14e45fceea167a5a36dedd4bea2543')", []).unwrap();
        c.execute("INSERT INTO keys (keyid, name, added_at) VALUES (?1, 'hub', ?2)", params![hub.keyid(), AT]).unwrap();
        enroll_embedded(c, w, "mbp", "ed25519:03a107bff3ce10be1d70dd18e74bc09967e4d6309ba50d5f1ddc8664125531b8", AT).unwrap();
    }
    let phases = AttemptPhase::ALL;
    for (i, phase) in phases.iter().enumerate() {
        let i = i as u8 + 1;
        let docket = format!("D-{i}");
        for (kind, data) in
            [("open", serde_json::json!({ "protocol": "agent" })), ("observed", serde_json::json!({ "what": "run", "v": 1, "event": "requested", "run": rid(i).hex() }))]
        {
            let e = Entry::new(&docket, kind, AT, Actor::new("hub", "hub@local")).data(data);
            let e = if kind == "open" { e.body(format!("Run {i}")) } else { e };
            let env = Envelope::sign(&e.to_bytes(), &hub).to_string_compact();
            s.append_folded(&docket, &env, kind, AT, &hub.keyid(), |x, was| {
                let mut st = was.unwrap_or_else(|| DocketState::new(&docket));
                st.apply(&x.node, x.seq, &x.chain, &e);
                Some(st)
            })
            .unwrap();
        }
        let c = s.conn();
        let kind = match phase {
            AttemptPhase::Finishing => AttemptKind::Remote,
            AttemptPhase::Unknown => AttemptKind::Basic,
            AttemptPhase::Ended => AttemptKind::Attached,
            _ => AttemptKind::Embedded,
        };
        run_on(c, rid(i), &docket, None).unwrap();
        let ws = kind.dispatched().then(|| format!("folder:{w}:/Users/you/git/api{i}"));
        let offer = kind.dispatched().then(|| OfferId(Id128::from_bytes([0x40 + i; 16])));
        insert_attempt(c, &NewAttempt { run_id: rid(i), n: 1, worker_id: w, kind, phase: *phase, offer_id: offer, workspace_key: ws.as_deref(), placement: None, at: AT }).unwrap();
        let status = crate::execution::transition::status_of(*phase).unwrap_or(RunStatus::Ended);
        c.execute(
            "UPDATE exec_runs SET status = ?2, current_n = 1, revision = 2, desired = ?3, outcome = ?4, holds_role = ?5 WHERE run_id = ?1",
            params![
                rid(i).hex(),
                word(&status),
                if *phase == AttemptPhase::Stopping { "cancel" } else { "run" },
                (*phase == AttemptPhase::Ended).then_some("exited"),
                *phase != AttemptPhase::Ended
            ],
        )
        .unwrap();
        let prior = (*phase == AttemptPhase::Unknown).then_some("starting");
        let reason = match phase {
            AttemptPhase::Unknown => Some("create_unknown"),
            AttemptPhase::Quarantined => Some("stalled"),
            AttemptPhase::Waiting => Some("permission_prompt"),
            _ => None,
        };
        c.execute(
            "UPDATE exec_attempts SET prior_phase = ?3, reason = ?4, outcome = ?5, end_reason = ?6, ended_at = ?7 WHERE run_id = ?1 AND n = ?2",
            params![
                rid(i).hex(),
                1,
                prior,
                reason,
                (*phase == AttemptPhase::Ended).then_some("exited"),
                (*phase == AttemptPhase::Ended).then_some("pane_closed"),
                (*phase == AttemptPhase::Ended).then_some(AT)
            ],
        )
        .unwrap();
        if !matches!(phase, AttemptPhase::Offered | AttemptPhase::Reserved | AttemptPhase::Preparing) {
            let state = match phase {
                AttemptPhase::Starting => BindingState::Pending,
                AttemptPhase::Ended => BindingState::Released,
                AttemptPhase::Unknown => BindingState::Stale,
                _ => BindingState::Live,
            };
            insert_binding(
                c,
                &NewBinding {
                    binding_id: BindingId(Id128::from_bytes([0x80 + i; 16])),
                    attempt: AttemptRef { run: rid(i), n: 1 },
                    generation: 1,
                    worker_id: w,
                    instance: "3f1c2b7a-5d4e-4c3b-9a8f-7e6d5c4b3a21",
                    session: Some("session:wh-1"),
                    window: Some("window:7"),
                    block: Some(&format!("block:{}", 90 + i as u32)),
                    label: &docket,
                    agent_session: None,
                    activation: kind.activation(),
                    correlation: kind.dispatched().then(|| CorrelationId(Id128::from_bytes([0xc0 + i; 16]))),
                    state,
                    at: AT,
                },
            )
            .unwrap();
        }
        if kind.dispatched() && phase.charges_slot() {
            allocate(c, AttemptRef { run: rid(i), n: 1 }, &slot_class(w), 1, "claimed", AT).unwrap();
        }
    }
    let c = s.conn();
    // A run mark_lost ended, still holding its slot and lock (V8).
    run_on(c, rid(20), "D-12", None).unwrap();
    insert_attempt(
        c,
        &NewAttempt {
            run_id: rid(20),
            n: 1,
            worker_id: w,
            kind: AttemptKind::Embedded,
            phase: AttemptPhase::Ended,
            offer_id: Some(OfferId(Id128::from_bytes([0x60; 16]))),
            workspace_key: Some("git:captjt/wheelhouse:lineage-1"),
            placement: None,
            at: AT,
        },
    )
    .unwrap();
    c.execute("UPDATE exec_attempts SET outcome = 'lost', end_reason = 'lost', held = 1, ended_at = ?2 WHERE run_id = ?1", params![rid(20).hex(), AT]).unwrap();
    c.execute("UPDATE exec_runs SET status = 'ended', outcome = 'lost', current_n = 1, holds_role = 0, revision = 3 WHERE run_id = ?1", [rid(20).hex()]).unwrap();
    allocate(c, AttemptRef { run: rid(20), n: 1 }, &slot_class(w), 1, "claimed", AT).unwrap();
    // A request, an activation, a command, an event and its cursor, a receipt, and a queued entry.
    c.execute("INSERT INTO exec_requests (principal, request_id, spec_digest, run_id, response, created_at) VALUES ('owner', 'd799ea38df6c4621924c0e6580551bf0', 'sha256:x', ?1, '{}', ?2)", params![rid(5).hex(), AT]).unwrap();
    c.execute("INSERT INTO exec_activations (activation_id, binding_id, run_id, n, intent_revision, state, issued_at, settled_at) VALUES ('a0c2e4a6c8e0a2c4e6a8c0e2a4c6e8a0', ?1, ?2, 1, 4, 'consumed', ?3, ?3)", params![BindingId(Id128::from_bytes([0x85; 16])).hex(), rid(5).hex(), AT]).unwrap();
    c.execute("INSERT INTO exec_outbox (principal, cmd_seq, command_id, lane, run_id, n, body, state, created_at) VALUES (?1, 1, 'c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1', 'run', ?2, 1, '{\"type\":\"settle\"}', 'pending', ?3)", params![format!("worker:{w}"), rid(12).hex(), AT]).unwrap();
    c.execute("INSERT INTO exec_events (principal, stream, seq, event_id, digest, bytes, disposition, received_at) VALUES (?1, ?2, 1, 'e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1', 'sha256:y', '{\"type\":\"reserved\"}', 'admitted', ?3)", params![format!("worker:{w}"), format!("attempt:{}.1", rid(2).hex()), AT]).unwrap();
    c.execute("INSERT INTO exec_cursors (principal, stream, committed) VALUES (?1, ?2, 1)", params![format!("worker:{w}"), format!("attempt:{}.1", rid(2).hex())]).unwrap();
    c.execute(
        "INSERT INTO exec_receipts (run_id, n, digest, worker_id, outcome, disposition, at) VALUES (?1, 1, 'sha256:z', ?2, 'exited', 'admitted', ?3)",
        params![rid(12).hex(), w.hex(), AT],
    )
    .unwrap();
    c.execute(
        "INSERT INTO exec_record_outbox (seq, docket, kind, data, run_id, n, queued_at) VALUES (1, 'D-12', 'release', '{\"reason\":\"pane closed\"}', ?1, 1, ?2)",
        params![rid(12).hex(), AT],
    )
    .unwrap();
}

/// The §5.2 statements a store that was partly upgraded by hand already
/// has: a few tables and one of their indexes, as a crash or a hand edit
/// might have left them.
const BY_HAND: &[&str] = &["CREATE TABLE IF NOT EXISTS exec_workers (", "CREATE UNIQUE INDEX IF NOT EXISTS exec_workers_label", "CREATE TABLE IF NOT EXISTS exec_runs ("];

fn by_hand() -> String {
    let mut out = String::new();
    for stmt in SCHEMA.split(";\n") {
        let body: String = stmt.lines().filter(|l| !l.trim_start().starts_with("--")).collect::<Vec<_>>().join("\n");
        if BY_HAND.iter().any(|p| body.trim_start().starts_with(p)) {
            out.push_str(body.trim());
            out.push_str(";\n");
        }
    }
    out
}

/// What an M2 store adds to M1's (§29.2: `migrate_m3` on an M2 store): an
/// enrolled host from a used invite, a remote run running on it with its
/// binding, slot, acked command, cursor and audit. M2 changed no table, so
/// its rows are M1's statements' rows.
pub(super) const M2_ROWS: &str = r#"
INSERT INTO exec_invites (invite_id, code_hash, kind, label, grant_json, expires_at, used_at, used_by, created_at)
  VALUES ('b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1', 'sha256:5e0f', 'host', 'laptop', '{"revision":1,"roles":["agent"],"max_slots":4,"trust":"owner"}',
          '2026-12-13T18:00:00.000Z', '2026-12-12T18:10:00.000Z', 'a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1', '2026-12-12T18:00:00.000Z');
INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, capabilities, boot_id, connection, session_id, inventory_rev, commands_acked, last_seen_at, created_at, updated_at)
  VALUES ('a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1', 'host', 'laptop', 'ed25519:1c8e4f02d77a0b33d9e2c4f6a8b0d2e4f6a8c0e2a4b6c8d0e2f4a6b8c0d2e4f6', 1, 'active',
          '{"revision":1,"roles":["agent"],"max_slots":4,"trust":"owner"}', '{"os":"macos"}', 'b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0', 3, 'c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0', 12, 2,
          '2026-12-12T18:20:00.000Z', '2026-12-12T18:10:00.000Z', '2026-12-12T18:20:00.000Z');
INSERT INTO exec_runs (run_id, docket, ordinal, role_kind, spec, spec_digest, policy, principal, origin, desired, status, revision, current_n, created_at, updated_at)
  VALUES ('30303030303030303030303030303030', 'D-30', 1, 'agent', '{"workspace":{"kind":"folder","path":"/Users/you/git/web"},"priority":"normal"}',
          'sha256:2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881', '{}', 'owner', 'api', 'run', 'running', 6, 1, '2026-12-12T18:11:00.000Z', '2026-12-12T18:12:00.000Z');
INSERT INTO exec_attempts (run_id, n, worker_id, enrollment, boot_id, phase, revision, activation, kind, offer_id, workspace_key, obs_quality, obs_at, created_at, updated_at)
  VALUES ('30303030303030303030303030303030', 1, 'a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1', 1, 'b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0', 'running', 6, 'required', 'remote',
          'd1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1', 'folder:/Users/you/git/web', 'current', '2026-12-12T18:20:00.000Z', '2026-12-12T18:11:00.000Z', '2026-12-12T18:12:00.000Z');
INSERT INTO exec_bindings (binding_id, run_id, n, generation, worker_id, runtime, instance, session, block, label, activation, correlation, state, created_at, updated_at)
  VALUES ('e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1', '30303030303030303030303030303030', 1, 1, 'a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1', 'rex', 'laptop-rex', 'wheelhouse', 'blk-30', 'D-30',
          'required', 'f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1', 'live', '2026-12-12T18:11:30.000Z', '2026-12-12T18:12:00.000Z');
INSERT INTO exec_allocations VALUES ('30303030303030303030303030303030', 1, 'slot:a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1', 1, 'claimed', '2026-12-12T18:11:10.000Z');
INSERT INTO exec_outbox VALUES ('worker:a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1', 1, 'c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3', 'run', '30303030303030303030303030303030', 1, '{}', 'acked', '2026-12-12T18:11:00.000Z');
INSERT INTO exec_cursors VALUES ('worker:a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1', 'attempt:30303030303030303030303030303030.1', 4);
INSERT INTO exec_audit VALUES ('2026-12-12T18:10:00.000Z', 'owner', 'enroll', 'worker:a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1', NULL);
"#;

/// Writes the fixtures again: `STORE_FIXTURE_3CEA05B=<a wheelhouse.db
/// that build made>` for the first (scripts in the fixtures' README), and
/// the other two from this build. Run by hand, with --ignored.
#[test]
#[ignore]
fn write_the_store_fixtures() {
    let dir = fixtures();
    std::fs::create_dir_all(&dir).unwrap();
    if let Some(old) = std::env::var_os("STORE_FIXTURE_3CEA05B") {
        let c = Connection::open(old).unwrap();
        std::fs::write(dir.join("3cea05b.sql"), dump(&c)).unwrap();
    }
    let d = scratch("m1");
    let path = d.join("wheelhouse.db");
    m1_store(&path);
    let c = Connection::open(&path).unwrap();
    std::fs::write(dir.join("m1.sql"), dump(&c)).unwrap();
    let old = std::fs::read_to_string(dir.join("3cea05b.sql")).unwrap();
    let partial = old.replace("COMMIT;\n", &format!("{}COMMIT;\n", by_hand()));
    std::fs::write(dir.join("partial.sql"), partial).unwrap();
}

/// §5.7, T19: a store from 3cea05b (no exec_*), an M1 store with runs in
/// every phase, one partly upgraded by hand, and (M3, §29.2) an M2 store
/// each open, twice, keep every entry byte, keep every control row and
/// column, and converge on the schema a new store has; M3's migration
/// writes no change row, and a second open changes nothing.
#[test]
fn a_store_opens_from_every_fixture_and_converges() {
    let fresh = {
        let d = scratch("fresh");
        let s = crate::store::Store::open(&d.join("wheelhouse.db")).unwrap();
        shape(s.conn())
    };
    assert!(fresh.iter().any(|l| l.starts_with("table exec_record_outbox")), "a new store has the control plane's tables");
    for name in ["3cea05b", "m1", "partial", "m2", "m3"] {
        let file = if matches!(name, "m2" | "m3") { "m1" } else { name };
        let mut sql = std::fs::read_to_string(fixtures().join(format!("{file}.sql"))).unwrap_or_else(|e| panic!("{file}.sql: {e}"));
        if matches!(name, "m2" | "m3") {
            sql = sql.replace("COMMIT;\n", &format!("{M2_ROWS}COMMIT;\n"));
        }
        let d = scratch(name);
        let path = d.join("wheelhouse.db");
        let (entries, rows, cols) = {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(&sql).unwrap();
            if name == "m3" {
                migrate_m3(&c, AT).unwrap();
                crate::control::compact::migrate(&c).unwrap();
                c.execute("INSERT INTO exec_pools (name, description, generation, created_at, updated_at) VALUES ('mac', 'Macs', 1, ?1, ?1)", [AT]).unwrap();
                c.execute("DELETE FROM exec_changes", []).unwrap();
            }
            if name == "3cea05b" {
                assert!(!shape(&c).iter().any(|l| l.contains("exec_")), "3cea05b knew no control plane");
            }
            if name == "partial" {
                assert!(shape(&c).iter().any(|l| l.starts_with("table exec_runs")) && !shape(&c).iter().any(|l| l.starts_with("table exec_attempts")), "partly");
            }
            (entries_of(&c), exec_rows(&c), exec_columns(&c))
        };
        // What the first open made, M3's additions included (§29.2).
        let mut migrated: Option<Vec<String>> = None;
        assert!(entries.len() >= 5, "{name}: {} entries", entries.len());
        for round in 1..=2 {
            let s = crate::store::Store::open(&path).unwrap_or_else(|e| panic!("{name}, open {round}: {e:#}"));
            let c = s.conn();
            assert_eq!(entries_of(c), entries, "{name}, open {round}: every entry byte kept");
            // M3 adds columns and tables: every row and column there before is kept.
            assert_eq!(exec_rows_in(c, &cols), rows, "{name}, open {round}: every control row kept");
            let all = exec_rows(c);
            match &migrated {
                None => migrated = Some(all),
                Some(first) => assert_eq!(&all, first, "{name}, open {round}: a second open changes nothing"),
            }
            let changes: i64 = c.query_row("SELECT COUNT(*) FROM exec_changes", [], |r| r.get(0)).unwrap();
            assert_eq!(changes, 0, "{name}, open {round}: the migration writes no change row");
            assert_eq!(shape(c), fresh, "{name}, open {round}: the same schema as a new store");
            assert_eq!(crate::fleet::tables::unclassed(c).unwrap(), Vec::<String>::new());
        }
        if name == "m1" {
            let s = crate::store::Store::open(&path).unwrap();
            let c = s.conn();
            let phases: Vec<AttemptPhase> = (1..=12u8).map(|i| attempt(c, AttemptRef { run: rid(i), n: 1 }).unwrap().unwrap().phase).collect();
            assert_eq!(phases, AttemptPhase::ALL, "a run in every phase, read back");
            let lost = attempt(c, AttemptRef { run: rid(20), n: 1 }).unwrap().unwrap();
            assert!(lost.held && lost.outcome == Some(Outcome::Lost));
            assert_eq!(blocking_pen(c, "D-4").unwrap(), ["D-4/r1.1"], "Starting blocks the pen");
        }
    }
}
