// M3-G web and phone tests (docs/fleet-v2.md §21.8, §23.2, §24.1, §24.2, §29.2):
// regression tests for WorkerView/Capabilities/slots, RunBook on the change feed,
// placement picker/preview/explanation, grant and rotation, pools, and fleet attention.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { agentCapWords, slotsWords, workerRunsOn, type WorkerView } from "../src/runs.ts";

const m3Fixture = (name: string) =>
  JSON.parse(readFileSync(new URL(`../../tests/fixtures/execution/v1/m3/${name}.json`, import.meta.url), "utf8"));

const feed = m3Fixture("feed");
const studioWorker: WorkerView = feed.snapshot[0].response.body.items[1].object;
const mbpWorker: WorkerView = feed.snapshot[0].response.body.items[2].object;

test("regression: slotsWords handles null capacity from M3 WorkerView without showing 0 of 0 slots free", () => {
  // studio in m3/feed.json has capacity: null, slots: 8, charged: 0
  assert.equal(studioWorker.capacity, null);
  assert.equal(slotsWords(studioWorker), "8 of 8 slots free");
  // mbp in m3/feed.json has capacity: { slots_free: 3, slots_total: 4 }, charged: 1, slots: 4
  assert.equal(slotsWords(mbpWorker), "3 of 4 slots free");
  // unlimited worker with capacity: null and slots: null
  assert.equal(slotsWords({ capacity: null, slots: null, charged: 2 }), "no slot limit");
  // worker with capacity: null and slots: 4, charged: 1
  assert.equal(slotsWords({ capacity: null, slots: 4, charged: 1 }), "3 of 4 slots free");
  // worker with neither capacity nor slots known
  assert.equal(slotsWords({ capacity: null }), "slots unknown");
});

test("regression: capabilities.agents formats AgentCap objects instead of [object Object]", () => {
  const agents = studioWorker.capabilities?.agents ?? [];
  assert.equal(agents.length, 2);
  assert.equal(agentCapWords(agents[0]), "claude-code 2.1.341");
  assert.equal(agentCapWords(agents[1]), "codex");
  assert.equal(agentCapWords({ app: "claude-code", hooks: true, models: ["opus", "sonnet"] }), "claude-code (opus, sonnet)");
  assert.equal(agentCapWords("claude-code"), "claude-code");
  const line = workerRunsOn(studioWorker.capabilities);
  assert.ok(!line.includes("[object Object]"), `must not contain [object Object]: ${line}`);
  assert.equal(line, "macos/aarch64 · rex 1.0.1 · claude-code 2.1.341, codex");
});
