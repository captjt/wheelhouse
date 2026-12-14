// M3-G web and phone tests (docs/fleet-v2.md §21.8, §23.2, §24.1, §24.2, §29.2):
// regression tests for WorkerView/Capabilities/slots, RunBook on the change feed,
// placement picker/preview/explanation, grant and rotation, pools, and fleet attention.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { addEvent, affects, emptyChange, isEmpty, merge } from "../src/follow.ts";
import { agentCapWords, parseCursorSeq, RunBook, slotsWords, workerRunsOn, type Fetcher, type Got, type WorkerView } from "../src/runs.ts";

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

// ---- RunBook on the change feed (§21.8) and `changes` hint (follow.ts) ----

test("follow.ts handles changes hint without triggering all/beyondRuns, while unknown events set all", () => {
  const c = addEvent(emptyChange(), JSON.stringify(feed.hint), 100);
  assert.equal(c.changesSeq, 1348);
  assert.equal(c.all, false);
  assert.equal(isEmpty(c), false);
  assert.equal(affects("any", c), false, "a changes hint does not refetch /api/state");
  assert.equal(affects({ docket: "D-12" }, c), false, "a changes hint does not refetch docket pages");
  // Peer changes hint is ignored
  const peer = addEvent(emptyChange(), JSON.stringify({ type: "changes", seq: 9999 }), 100, true);
  assert.equal(peer.changesSeq, null);
  // Merge keeps the max changesSeq
  const m = merge(emptyChange(), addEvent(emptyChange(), JSON.stringify({ type: "changes", seq: 10 }), 10));
  merge(m, addEvent(emptyChange(), JSON.stringify({ type: "changes", seq: 25 }), 20));
  merge(m, addEvent(emptyChange(), JSON.stringify({ type: "changes", seq: 12 }), 30));
  assert.equal(m.changesSeq, 25);
  // Unknown event type is still "everything changed"
  const unk = addEvent(emptyChange(), JSON.stringify({ type: "future_unknown_event", foo: 1 }), 40);
  assert.equal(unk.all, true);
  assert.equal(affects("any", unk), true);
  assert.equal(affects({ docket: "D-12" }, unk), true);
});

test("RunBook replays m3/feed.json snapshot (2 pages), changes (seq ordering, collapse, remove), repeated change no-op, and 410 resnapshot", async () => {
  const snap0 = feed.snapshot[0].response.body;
  const snap1 = feed.snapshot[1].response.body;
  const ch0 = feed.changes[0].response.body;
  const chEmpty = feed.changes[1].response.body;
  const err410 = feed.changes[2].response; // below floor

  const calls: string[] = [];
  let stage: "snap" | "changes" | "repeat" | "410" | "resnap" = "snap";
  const seenResyncing: boolean[] = [];

  const f: Fetcher = async (path): Promise<Got> => {
    calls.push(path);
    if (path.startsWith("/api/v1/snapshot")) {
      if (stage === "resnap") {
        // Fresh snapshot after 410: only studio remains, with a new cursor
        return {
          status: 200,
          etag: null,
          body: {
            cursor: "c1.aaaaaaaaaaaaaaaa.2000",
            items: [{ ...snap0.items[1], seq: 2000 }],
            page: null,
          },
        };
      }
      if (path.includes("page=")) return { status: 200, etag: null, body: snap1 };
      return { status: 200, etag: null, body: snap0 };
    }
    if (path.startsWith("/api/v1/changes")) {
      if (stage === "changes") return { status: 200, etag: null, body: ch0 };
      if (stage === "repeat") {
        // Repeated delivery of ch0 (same seqs): must be a no-op!
        return { status: 200, etag: null, body: ch0 };
      }
      if (stage === "410") {
        stage = "resnap";
        return { status: err410.status, etag: null, body: err410.body };
      }
      return { status: 200, etag: null, body: chEmpty };
    }
    return { status: 404, etag: null, body: { error: { code: "not_found", message: "not found" } } };
  };

  const b = new RunBook(f, { gap: 0 });
  b.subscribe(() => seenResyncing.push(b.resyncing));

  // 1. Two-page snapshot
  await b.sync();
  assert.equal(b.feedActive, true);
  assert.equal(b.cursor, "c1.3f9a2c4e5b6d7081.1342");
  assert.equal(parseCursorSeq(b.cursor), 1342);
  assert.equal(b.workers()?.length, 3);
  assert.equal(b.pools()?.length, 1);
  assert.equal(b.pool("mac")?.members.length, 2);
  assert.equal(b.pool("mac")?.members.find((m) => m.label === "mbp")?.state, "active");
  const runId = snap0.items[0].subject.run;
  assert.equal(b.run(runId)?.revision, 3);
  assert.equal(b.run(runId)?.attempts?.[0].observation.quality, "current");

  // 2. Changes page: run updated at SAME revision (3) by higher seq (1343), mbp draining (1346), pool mac updated (1347), mini removed (1348)
  stage = "changes";
  const vBeforeChanges = b.version;
  await b.pullChanges();
  assert.equal(b.version, vBeforeChanges + 1);
  assert.equal(b.cursor, "c1.3f9a2c4e5b6d7081.1348");
  assert.equal(b.run(runId)?.revision, 3);
  assert.equal(b.run(runId)?.attempts?.[0].observation.quality, "unreachable", "higher seq replaces same-revision run (M3r1-B1)");
  assert.equal(b.runSeq(runId), 1343);
  assert.equal(b.worker(mbpWorker.worker)?.state, "draining");
  assert.equal(b.workers()?.length, 2, "mini removed at seq 1348");
  assert.equal(b.pool("mac")?.members.length, 2);
  assert.equal(b.pool("mac")?.members.find((m) => m.label === "mbp")?.state, "draining");

  // 3. Repeated change is a no-op (no version bump)
  stage = "repeat";
  const vBeforeRepeat = b.version;
  await b.pullChanges();
  assert.equal(b.version, vBeforeRepeat, "repeated change must be a no-op");
  // Direct repeated applyChange (and older seq) is also a no-op
  assert.equal(b.applyChange(ch0.changes[0]), false);
  assert.equal(b.applyChange({ ...ch0.changes[0], seq: 1340 }), false);
  // Unknown subject kind is skipped safely
  assert.equal(b.applyChange({ seq: 9999, subject: { kind: "future_thing", id: "1" }, op: "upsert", revision: 1, object: {} }), false);

  // 4. 410 cursor_expired drops every cached run, worker, pool (resyncing = true) and takes a fresh snapshot
  stage = "410";
  seenResyncing.length = 0;
  await b.pullChanges();
  assert.ok(seenResyncing.includes(true), "resyncing was true while cache was cleared on 410");
  assert.equal(b.resyncing, false, "resyncing cleared after fresh snapshot");
  assert.equal(b.cursor, "c1.aaaaaaaaaaaaaaaa.2000");
  assert.equal(b.workers()?.length, 1);
  assert.equal(b.run(runId), undefined, "old run dropped on 410 resnapshot");
  assert.equal(b.pools()?.length, 0, "old pool dropped on 410 resnapshot");
});

test("RunBook works both before and after server wires changes hints, and loops on more: true", async () => {
  const snap0 = feed.snapshot[0].response.body;
  const calls: string[] = [];
  let pageCount = 0;
  const f: Fetcher = async (path): Promise<Got> => {
    calls.push(path);
    if (path.startsWith("/api/v1/snapshot")) {
      return { status: 200, etag: null, body: { cursor: "c1.abc.10", items: [snap0.items[0]], page: null } };
    }
    if (path.startsWith("/api/v1/changes")) {
      pageCount++;
      if (pageCount === 1) {
        return { status: 200, etag: null, body: { changes: [], next: "c1.abc.15", more: true } };
      }
      return { status: 200, etag: null, body: { changes: [], next: "c1.abc.20", more: false } };
    }
    return { status: 404, etag: null, body: null };
  };

  const b = new RunBook(f, { gap: 0 });
  await b.sync();
  assert.equal(b.cursorSeq, 10);

  // Before any `changes` hint: M1 `run` event triggers pullChanges (and loops while `more: true`)
  const m1Burst = addEvent(emptyChange(), JSON.stringify({ type: "run", run: "a".repeat(32), docket: "D-12", revision: 4 }), 100);
  await Promise.all(b.follow(m1Burst));
  assert.equal(b.cursorSeq, 20, "followed both more:true pages");
  assert.equal(pageCount, 2);

  // Once a `changes` hint arrives with seq <= 20: no fetch, but hasChangesHint becomes true
  const oldHint = addEvent(emptyChange(), JSON.stringify({ type: "changes", seq: 20 }), 110);
  await Promise.all(b.follow(oldHint));
  assert.equal(b.hasChangesHint, true);
  assert.equal(pageCount, 2, "seq <= cursorSeq does not fetch");

  // Now M1 `run` events are ignored (§21.8)
  const m1After = addEvent(emptyChange(), JSON.stringify({ type: "run", run: "a".repeat(32), docket: "D-12", revision: 5 }), 120);
  await Promise.all(b.follow(m1After));
  assert.equal(pageCount, 2, "M1 run event ignored once changes hints are active");

  // Newer `changes` hint pulls again
  const newHint = addEvent(emptyChange(), JSON.stringify({ type: "changes", seq: 25 }), 130);
  await Promise.all(b.follow(newHint));
  assert.equal(pageCount, 3);
});
