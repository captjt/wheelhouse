# Store fixtures (docs/fleet-v2.md §5.7)

Three hub stores, as SQL, that `Store::open` must migrate without losing an
entry byte or a control row, converging on the schema a new store has
(`control::store::tests::a_store_opens_from_every_fixture_and_converges`).

| File | What it is |
| --- | --- |
| `3cea05b.sql` | A store the `3cea05b` build (`origin/main`) made on a scratch hub with stand-ins: two dockets, an open, a note, an intent and a status. No `exec_*` table. |
| `m1.sql` | An M1 store with a run in every attempt phase, an attempt `mark_lost` ended that still holds its slot (V8), and a row in each of the control plane's other tables that M1 writes. Fixed IDs, times and a test-only key. |
| `partial.sql` | `3cea05b.sql` plus a few of §5.2's statements run by hand (`exec_workers`, its label index, `exec_runs`). |

They're written by `control::store::tests::write_the_store_fixtures`
(`cargo test -- --ignored write_the_store_fixtures`). For the first, point
`STORE_FIXTURE_3CEA05B` at a `wheelhouse.db` that build made: build
`git archive 3cea05b` in a scratch folder, run its `wh serve` with its own
`HOME`, `WH_STATE`, `WH_SOCKET`, `WH_HTTP`, `WH_REX=scripts/fake-rex` and
`WH_TAILNET=off`, then `wh new`, `wh note`, `wh intent` and `wh set` against it.

Each file is one transaction that creates every table, then their rows,
then the indexes and triggers, with foreign keys checked at the commit.
