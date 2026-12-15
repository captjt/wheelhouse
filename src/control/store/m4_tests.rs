//! M4's storage (docs/fleet-v2.md §25.7, §26.10, §21.7, §29.4's M4-A row):
//! `exec_effects`, `exec_lineages`, `exec_checkpoints`, `exec_results`,
//! `finish_requested_at`, `lineage_seq`, `wj_results`, the feed triggers,
//! and the `engine` migration helper for in-flight PRs and Builds.

use super::tests::{AT, attempt_on, fixtures, rid, run_on, scratch, store, wid, worker_row};
use super::*;
use crate::execution::ids::EffectId;
use crate::execution::state::AttemptPhase;
use crate::execution::transition::AttemptKind;

type Change = (String, i64, String, Option<String>);

fn max_seq(c: &Connection) -> i64 {
    c.query_row("SELECT COALESCE(MAX(seq), 0) FROM exec_changes", [], |r| r.get(0)).unwrap()
}

fn after(c: &Connection, seq: i64) -> Vec<Change> {
    let mut st = c.prepare("SELECT subject, revision, op, docket FROM exec_changes WHERE seq > ?1 ORDER BY seq").unwrap();
    st.query_map([seq], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().map(Result::unwrap).collect()
}

fn writes(c: &Connection, f: impl FnOnce(&Connection)) -> Vec<Change> {
    let seq = max_seq(c);
    f(c);
    after(c, seq)
}

fn up(subject: &str, revision: i64, docket: Option<&str>) -> Change {
    (subject.to_string(), revision, "upsert".to_string(), docket.map(str::to_string))
}

fn eid(n: u8) -> EffectId {
    EffectId(Id128::from_bytes([n; 16]))
}

fn insert_effect(c: &Connection, id: EffectId, op_key: &str, repo: &str, state: &str) -> rusqlite::Result<usize> {
    c.execute(
        "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, revision, created_at, updated_at)
         VALUES (?1, ?2, 'build', 'push', 'D-40', ?3, 'acme/api refs/heads/wh/D-40', 'sha256:df1713da364f9bdfe555024bb8a69edf57dcf2ce2a8004c65818816d058dd8b6', ?4, 1, ?5, ?5)",
        params![id.hex(), op_key, repo, state, AT],
    )
}

/// §25.7: `exec_effects` enforces its state CHECK, NULL-safe confirmed CHECK,
/// unique `op_key`, and one-sending-per-repo unique partial index.
#[test]
fn exec_effects_checks_and_unique_sending_per_repo() {
    let s = store();
    let c = s.conn();

    // Confirmed with neither receipt nor reason='resolved' MUST be refused (NULL-safe CHECK).
    assert!(insert_effect(c, eid(1), "build:D-40:open:push:wh/D-40:aaa:v1", "acme/api", "confirmed").is_err(), "confirmed without receipt or resolved reason must fail");
    // Unknown state refused.
    assert!(insert_effect(c, eid(1), "build:D-40:open:push:wh/D-40:aaa:v1", "acme/api", "bogus").is_err());

    // Confirmed with a receipt passes.
    c.execute(
        "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, receipt, revision, created_at, updated_at)
         VALUES (?1, 'build:D-40:open:push:wh/D-40:aaa:v1', 'build', 'push', 'D-40', 'acme/api', 't', 'sha256:aa', 'confirmed', '{}', 1, ?2, ?2)",
        params![eid(1).hex(), AT],
    )
    .unwrap();
    // Confirmed with reason = 'resolved' and NULL receipt (E12) passes.
    c.execute(
        "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, reason, revision, created_at, updated_at)
         VALUES (?1, 'build:D-40:open:pr:wh/D-40:v1', 'build', 'pr_create', 'D-40', 'acme/api', 't', 'sha256:bb', 'confirmed', 'resolved', 1, ?2, ?2)",
        params![eid(2).hex(), AT],
    )
    .unwrap();

    // Duplicate op_key refused.
    assert!(insert_effect(c, eid(3), "build:D-40:open:pr:wh/D-40:v1", "acme/api", "proposed").is_err());

    // At most one effect sending per repo; another repo in parallel is allowed.
    insert_effect(c, eid(4), "build:D-41:open:push:wh/D-41:bbb:v1", "acme/api", "sending").unwrap();
    assert!(insert_effect(c, eid(5), "build:D-42:open:push:wh/D-42:ccc:v1", "acme/api", "sending").is_err(), "second sending effect on the same repo must fail");
    insert_effect(c, eid(5), "build:D-42:open:push:wh/D-42:ccc:v1", "acme/api", "authorized").unwrap();
    insert_effect(c, eid(6), "build:D-43:open:push:wh/D-43:ddd:v1", "acme/web", "sending").unwrap();
}

/// §21.7, §25.7, §26.10, r2-N3: `exec_effects` writes `effect:` rows,
/// `exec_lineages` writes `lineage:` rows (and follows worker renames), and
/// `exec_results` writes a `run:` row without touching `exec_runs.revision`.
#[test]
fn m4_triggers_write_effect_lineage_and_result_run_rows() {
    let s = store();
    let c = s.conn();
    let w = wid(9);
    worker_row(c, w);
    let r = rid(7);
    run_on(c, r, "D-42", None).unwrap();

    // exec_results writes a run: row without changing exec_runs.revision (§29.4, r2-N3).
    let rev_before = run(c, r).unwrap().unwrap().revision;
    let res_changes = writes(c, |c| {
        c.execute(
            "INSERT INTO exec_results (run_id, n, name, version, marker, files, disposition, at)
             VALUES (?1, 1, 'draft', 1, 'READY_TO_POST 2222222', '[{\"path\":\".tmp/rounds/2/review.json\",\"digest\":\"sha256:5c2c39fba90ca9abae3be623ec01bc967dc1d078b37be4af06dc788b384f5e30\",\"bytes\":101}]', 'admitted', ?2)",
            params![r.hex(), AT],
        )
        .unwrap();
    });
    assert_eq!(res_changes, [up(&format!("run:{r}"), rev_before as i64, Some("D-42"))]);
    assert_eq!(run(c, r).unwrap().unwrap().revision, rev_before, "exec_results trigger must not touch exec_runs.revision");

    // Late results are stored in exec_results but excluded from admitted_results / RunState.results.
    c.execute(
        "INSERT INTO exec_results (run_id, n, name, version, marker, files, disposition, at)
         VALUES (?1, 1, 'draft', 2, 'READY_TO_POST 3333333', '[]', 'late', ?2)",
        params![r.hex(), AT],
    )
    .unwrap();
    let st = run_state(c, r).unwrap().unwrap();
    assert_eq!(st.results.len(), 1);
    assert_eq!((st.results[0].attempt, st.results[0].name.as_str(), st.results[0].version), (AttemptRef { run: r, n: 1 }, "draft", 1));

    // exec_effects: insert, watched updates, no-op / untracked updates.
    let e = eid(10);
    assert_eq!(
        writes(c, |c| {
            insert_effect(c, e, "review:acme/api#61:r2:post:222:v1", "acme/api", "proposed").unwrap();
        }),
        [up(&format!("effect:{e}"), 1, Some("D-40"))]
    );
    assert_eq!(
        writes(c, |c| {
            c.execute("UPDATE exec_effects SET state = 'authorized', basis = '{}', revision = 2, updated_at = ?2 WHERE effect_id = ?1", params![e.hex(), AT]).unwrap();
        }),
        [up(&format!("effect:{e}"), 2, Some("D-40"))]
    );
    // Internal backoff (`next_at`) produces no feed row.
    assert_eq!(
        writes(c, |c| {
            c.execute("UPDATE exec_effects SET next_at = ?2 WHERE effect_id = ?1", params![e.hex(), AT]).unwrap();
        }),
        []
    );
    // r1-S4: writing `absent_at` or `absence_proved_at` raises `revision` and writes a change row.
    assert_eq!(
        writes(c, |c| {
            c.execute("UPDATE exec_effects SET absent_at = ?2, revision = 3, updated_at = ?2 WHERE effect_id = ?1", params![e.hex(), AT]).unwrap();
        }),
        [up(&format!("effect:{e}"), 3, Some("D-40"))]
    );
    assert_eq!(
        writes(c, |c| {
            c.execute("UPDATE exec_effects SET absence_proved_at = ?2, revision = 4, updated_at = ?2 WHERE effect_id = ?1", params![e.hex(), AT]).unwrap();
        }),
        [up(&format!("effect:{e}"), 4, Some("D-40"))]
    );
    // Updating `handled_at` writes a row.
    assert_eq!(
        writes(c, |c| {
            c.execute("UPDATE exec_effects SET handled_at = ?2, revision = 5, updated_at = ?2 WHERE effect_id = ?1", params![e.hex(), AT]).unwrap();
        }),
        [up(&format!("effect:{e}"), 5, Some("D-40"))]
    );

    // exec_lineages: insert, revision update, same-revision no-op, worker rename.
    assert_eq!(
        writes(c, |c| {
            c.execute(
                "INSERT INTO exec_lineages (lineage, repo, docket, worker_id, generation, state, revision, created_at, updated_at)
                 VALUES ('build:D-40', 'acme/api', 'D-40', ?1, 1, 'live', 1, ?2, ?2)",
                params![w.hex(), AT],
            )
            .unwrap();
        }),
        [up("lineage:build:D-40", 1, Some("D-40"))]
    );
    assert_eq!(
        writes(c, |c| {
            c.execute("UPDATE exec_lineages SET state = 'moving', worker_id = NULL, generation = 2, revision = 2, updated_at = ?1 WHERE lineage = 'build:D-40'", [AT]).unwrap();
        }),
        [up("lineage:build:D-40", 2, Some("D-40"))]
    );
    assert_eq!(
        writes(c, |c| {
            c.execute("UPDATE exec_lineages SET updated_at = '2026-12-13T12:00:00.000Z' WHERE lineage = 'build:D-40'", []).unwrap();
        }),
        []
    );
    // Re-attach lineage to worker, then rename worker: lineage change row emitted.
    c.execute("UPDATE exec_lineages SET worker_id = ?1, state = 'live', revision = 3 WHERE lineage = 'build:D-40'", [w.hex()]).unwrap();
    let renamed = writes(c, |c| {
        c.execute("UPDATE exec_workers SET label = 'mbp-renamed', updated_at = ?2 WHERE worker_id = ?1", params![w.hex(), AT]).unwrap();
    });
    assert!(renamed.iter().any(|c| c.0 == "lineage:build:D-40" && c.1 == 3 && c.3.as_deref() == Some("D-40")), "worker rename reaches active lineage: {renamed:?}");
}

/// §25.1 (M4r1-S11), §29.4: upgrading an M3 store marks every PR and Build in
/// flight as `engine: "legacy"`, leaves finished and already-set rows alone,
/// converges on a fresh store's schema, writes no change rows, and a second
/// open changes nothing.
#[test]
fn migrate_m4_on_an_m3_store_marks_in_flight_legacy_and_converges() {
    let d = scratch("m4-upgrade");
    let path = d.join("wheelhouse.db");

    // Build an M3 store (M1 fixture + M2 rows, then M3 migration, BEFORE M4).
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(&std::fs::read_to_string(fixtures().join("m1.sql")).unwrap().replace("COMMIT;\n", &format!("{}COMMIT;\n", super::tests::M2_ROWS))).unwrap();
        migrate_m3(&c, AT).unwrap();
        crate::control::compact::migrate(&c).unwrap();

        // Seed review_prs: one in flight, one merged (finished), one already v2, one malformed JSON.
        c.execute(
            "INSERT INTO review_prs (key, repo, pr, docket, body, updated_at) VALUES
             ('acme/api#10', 'acme/api', 10, 'D-10', '{\"repo\":\"acme/api\",\"pr\":10,\"state\":\"reviewing\"}', ?1),
             ('acme/api#11', 'acme/api', 11, 'D-11', '{\"repo\":\"acme/api\",\"pr\":11,\"state\":\"merged\"}', ?1),
             ('acme/api#12', 'acme/api', 12, 'D-12', '{\"repo\":\"acme/api\",\"pr\":12,\"state\":\"reviewing\",\"engine\":\"v2\"}', ?1),
             ('acme/api#13', 'acme/api', 13, NULL, 'not json', ?1)",
            [AT],
        )
        .unwrap();
        // Seed build_tasks: one active (in flight), one discarded (finished), one already v2.
        c.execute(
            "INSERT INTO build_tasks (docket, body, updated_at) VALUES
             ('D-20', '{\"docket\":\"D-20\",\"state\":\"active\"}', ?1),
             ('D-21', '{\"docket\":\"D-21\",\"state\":\"discarded\"}', ?1),
             ('D-22', '{\"docket\":\"D-22\",\"state\":\"active\",\"engine\":\"v2\"}', ?1)",
            [AT],
        )
        .unwrap();
        // Clear any change rows written before upgrade so we verify migrate_m4 writes 0.
        c.execute("DELETE FROM exec_changes", []).unwrap();
    }

    // Open twice on M4.
    let m4_at_first = {
        let s = crate::store::Store::open(&path).unwrap();
        let c = s.conn();
        let changes: i64 = c.query_row("SELECT COUNT(*) FROM exec_changes", [], |r| r.get(0)).unwrap();
        assert_eq!(changes, 0, "migrate_m4 writes no change rows");

        let pr_engine = |k: &str| -> Option<String> {
            let body: String = c.query_row("SELECT body FROM review_prs WHERE key = ?1", [k], |r| r.get(0)).unwrap();
            serde_json::from_str::<serde_json::Value>(&body).ok().and_then(|v| v.get("engine").and_then(|e| e.as_str()).map(str::to_string))
        };
        assert_eq!(pr_engine("acme/api#10").as_deref(), Some(ENGINE_LEGACY));
        assert_eq!(pr_engine("acme/api#11"), None, "merged PR is not in flight");
        assert_eq!(pr_engine("acme/api#12").as_deref(), Some(ENGINE_V2), "already v2 kept");
        assert_eq!(pr_engine("acme/api#13"), None, "malformed JSON skipped safely");

        let build_engine = |k: &str| -> Option<String> {
            let body: String = c.query_row("SELECT body FROM build_tasks WHERE docket = ?1", [k], |r| r.get(0)).unwrap();
            serde_json::from_str::<serde_json::Value>(&body).ok().and_then(|v| v.get("engine").and_then(|e| e.as_str()).map(str::to_string))
        };
        assert_eq!(build_engine("D-20").as_deref(), Some(ENGINE_LEGACY));
        assert_eq!(build_engine("D-21"), None, "discarded Build is not in flight");
        assert_eq!(build_engine("D-22").as_deref(), Some(ENGINE_V2));

        let m4_at: String = c.query_row("SELECT v FROM meta WHERE k = ?1", [META_M4_AT], |r| r.get(0)).unwrap();
        m4_at
    };

    // Second open keeps META_M4_AT and changes nothing.
    let s2 = crate::store::Store::open(&path).unwrap();
    let m4_at_second: String = s2.conn().query_row("SELECT v FROM meta WHERE k = ?1", [META_M4_AT], |r| r.get(0)).unwrap();
    assert_eq!(m4_at_first, m4_at_second);
    let changes: i64 = s2.conn().query_row("SELECT COUNT(*) FROM exec_changes", [], |r| r.get(0)).unwrap();
    assert_eq!(changes, 0);
}

/// §26.10: `finish_requested_at` on `RunRow` and `lineage_seq` on `AttemptRow`
/// round-trip through the store's column plumbing.
#[test]
fn finish_requested_at_and_lineage_seq_round_trip() {
    let s = store();
    let c = s.conn();
    let w = wid(12);
    worker_row(c, w);
    let r = rid(12);
    run_on(c, r, "D-42", None).unwrap();
    attempt_on(c, r, 1, w, AttemptKind::Embedded, AttemptPhase::Running, Some("git:acme/api:writable:build:D-42")).unwrap();

    let was = run(c, r).unwrap().unwrap();
    assert_eq!(was.finish_requested_at, None);
    let now = RunRow { finish_requested_at: Some("2026-12-13T12:10:00.000Z".into()), ..was.clone() };
    let next = put_run(c, &was, &now, AT).unwrap();
    assert_eq!(next.finish_requested_at.as_deref(), Some("2026-12-13T12:10:00.000Z"));
    let st = run_state(c, r).unwrap().unwrap();
    assert_eq!(st.finish_requested_at.as_deref(), Some("2026-12-13T12:10:00.000Z"));

    c.execute("UPDATE exec_attempts SET lineage_seq = 3 WHERE run_id = ?1 AND n = 1", [r.hex()]).unwrap();
    let a = attempt(c, AttemptRef { run: r, n: 1 }).unwrap().unwrap();
    assert_eq!(a.lineage_seq, Some(3));
}

/// §26.10: the worker journal creates `wj_results` on open with its composite primary key.
#[test]
fn worker_journal_has_wj_results_table() {
    let d = scratch("wj-results");
    let (_j, _) = crate::worker::journal::Journal::open(&d.0).unwrap();
    let c = Connection::open(d.join("journal.db")).unwrap();
    c.execute(
        "INSERT INTO wj_results (control, run_id, n, name, version, digest, sent)
         VALUES ('c1', 'b32cf326f93f2360f0eb63a6f7be0d67', 1, 'draft', 1, 'sha256:aa', 1)",
        [],
    )
    .unwrap();
    let dup = c.execute(
        "INSERT INTO wj_results (control, run_id, n, name, version, digest, sent)
         VALUES ('c1', 'b32cf326f93f2360f0eb63a6f7be0d67', 1, 'draft', 1, 'sha256:bb', 0)",
        [],
    );
    assert!(dup.is_err(), "duplicate (control, run_id, n, name, version) must fail PK");
}

/// r1: `M4_TRIGGERS` (including `exec_changes_result`) matches §21.7's M4 SQL block word for word.
#[test]
fn m4_triggers_are_section_21_7s() {
    let doc = include_str!("../../../docs/fleet-v2.md");
    let a = doc.find("### 21.7 Tables and triggers").unwrap();
    let b = doc.find("### 21.8 What clients do").unwrap();
    let block = doc[a..b].split("```sql\n").skip(1).map(|x| x.split("```").next().unwrap()).find(|x| x.contains("exec_changes_result")).expect("§21.7 has M4's triggers block");
    assert_eq!(M4_TRIGGERS.trim(), block.trim(), "src/control/store.rs M4_TRIGGERS and docs/fleet-v2.md §21.7 differ");
}

/// §25.1 (r1): a missing `engine` reads as `v2`, except `legacy` on a Herdr spawn runtime (D8).
#[test]
fn effective_engine_defaults_to_v2_or_legacy_on_herdr() {
    assert_eq!(effective_engine(Some(ENGINE_LEGACY), false), ENGINE_LEGACY);
    assert_eq!(effective_engine(Some(ENGINE_V2), true), ENGINE_V2);
    assert_eq!(effective_engine(None, false), ENGINE_V2);
    assert_eq!(effective_engine(None, true), ENGINE_LEGACY);
}

/// r2-nits: enrollment rotation renumbering a pending superseded outbox row
/// updates `cmd_seq` inside `superseded_body` as well as `body`.
#[test]
fn r2_nit3_rotation_updates_superseded_body_cmd_seq() {
    let s = store();
    let c = s.conn();
    let w = wid(21);
    worker_row(c, w);
    let principal = worker_principal(w);
    c.execute("UPDATE exec_workers SET minor = 1, features = '[\"activation.exec_gate\",\"lineages.v1\"]' WHERE worker_id = ?1", [w.hex()]).unwrap();

    // Push 4 minor-0 commands and ack them so the 5th lands at cmd_seq = 5.
    for _ in 0..4 {
        outbox_push(
            c,
            &principal,
            crate::execution::wire::Lane::Control,
            None,
            None,
            crate::execution::wire::Command::Inspect(crate::execution::wire::Inspect { attempt: None }),
            AT,
        )
        .unwrap();
    }
    ack_commands(c, &principal, 4).unwrap();
    let rl = outbox_push(
        c,
        &principal,
        crate::execution::wire::Lane::Control,
        None,
        None,
        crate::execution::wire::Command::ReleaseLineage(crate::execution::wire::ReleaseLineage { lineage: "build:D-40".into(), generation: 1 }),
        AT,
    )
    .unwrap();
    assert_eq!(rl.cmd_seq, 5);

    // Supersede it at minor 0 while still pending.
    let minor0: std::collections::BTreeSet<String> = ["activation.exec_gate".to_string()].into();
    let sup_before = supersede_unsupported_outbox(c, &principal, &minor0).unwrap();
    assert_eq!(sup_before.len(), 1);
    assert_eq!(sup_before[0].cmd_seq, 5);

    // Rotate enrollment with archive_old = true: pending row renumbers 5 -> 1.
    let moved = crate::control::enroll::move_enrollment(c, w, 1, 2, true, AT).unwrap();
    assert_eq!(moved, 1);
    let pending = outbox_pending(c, &principal).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].cmd_seq, 1);
    let sup_after = outbox_superseded(c, &principal, SUPERSEDED_FEATURE).unwrap();
    assert_eq!(sup_after.len(), 1);
    assert_eq!(sup_after[0].cmd_seq, 1);
    assert_eq!(sup_after[0].original.cmd_seq, 1, "superseded_body.cmd_seq must be renumbered too");
}
