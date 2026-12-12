// Run milestones in the timeline: one short line each, as `wh show` says them.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runAliases, runLine, type RunData } from "../src/runs.ts";

const record = JSON.parse(readFileSync(new URL("../../tests/fixtures/execution/v1/record.json", import.meta.url), "utf8"));

test("every run milestone in record.json is one short line, named by its alias", () => {
  const entries: { data: RunData }[] = record.entries;
  const aliases = runAliases(entries);
  const lines = entries.map((e) => runLine(e.data, e.data.run ? aliases.get(e.data.run) : undefined)).filter((l) => l !== null);
  assert.deepEqual(lines, [
    "Run D-57/r1 requested",
    "Run D-57/r1.1 uncertain: coverage partial",
    "Run D-57/r1.1 reconciled",
    "Run D-57/r1.1 suspended",
    "Run D-57/r1.1 resumed",
    "Run D-57/r1.1 quarantined: identity conflict",
    "Run D-57/r1 ended: superseded, by you",
    "Run D-57/r1 retried: attempt 2, by you",
    "Run D-57/r1 cancel requested, by you",
    "Run D-57/r1 ended: exited",
  ]);
  assert.equal(runAliases(entries), aliases, "kept per list");
});

test("without its requested entry, a run is named by its ID; anything else isn't a run line", () => {
  assert.equal(runLine({ what: "run", event: "ended", run: "8a0c2e4a6c8e0a2c", attempt: 1, outcome: "exited" }), "Run 8a0c2e4a ended: exited");
  assert.equal(runLine({ what: "blocked" }), null);
});
