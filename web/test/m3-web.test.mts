// M3-G web and phone tests (docs/fleet-v2.md §21.8, §23.2, §24.1, §24.2, §29.2):
// regression tests for WorkerView/Capabilities/slots, RunBook on the change feed,
// placement picker/preview/explanation, grant and rotation, pools, and fleet attention.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import {
  canEditGrant,
  canRotateWorker,
  diskWords,
  emptyInvite,
  grantAskFrom,
  grantCommandBody,
  grantProblem,
  inviteBody,
  inviteProblem,
  inviteWords,
  linkSummary,
  patternOk,
  poolNameOk,
  rotateCommand,
  rotateInviteBody,
  runtimeSummary,
  sendGrantCommand,
  sendRotateInvite,
  workerAttemptItems,
} from "../src/enroll.ts";
import { attentionShown, fleetAttentionTarget } from "../src/evidence.ts";
import { addEvent, affects, emptyChange, isEmpty, merge } from "../src/follow.ts";
import {
  applyTargetsDefault,
  buildRawRunSpec,
  choiceFromDefault,
  choiceFromTarget,
  emptyWhere,
  fetchPreview,
  fetchRunPlacement,
  fetchTargets,
  parseAgentWhere,
  parseRequires,
  previewTone,
  queueLine,
  queueWords,
  reasonWord,
  RequestIds,
  slotsRatio,
  stageTone,
  stageWord,
  submitRun,
  targetNote,
  targetSelected,
  targetsForWorkspace,
  targetSummary,
  whereProblem,
  type Explanation,
  type PlacementTargets,
} from "../src/placement.ts";
import {
  deletePoolBody,
  emptyPoolAsk,
  mergePools,
  poolAskFrom,
  poolProblem,
  providerOfferWords,
  putPoolBody,
  sendDeletePool,
  sendPutPool,
} from "../src/pools.ts";
import { agentCapWords, parseCursorSeq, RunBook, slotsWords, workerRunsOn, type Fetcher, type Got, type PoolView, type WorkerView } from "../src/runs.ts";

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

// ---- placement picker, preview and explanation (§18.5, §18.10, §24.1, §24.2) ----

const targetsFixture: PlacementTargets = m3Fixture("targets").response.body;
const placementFixture = m3Fixture("placement");

test("WherePicker targets from m3/targets.json: Git offers all rows, folder offers only This Mac (§18.5)", () => {
  const gitRows = targetsForWorkspace(targetsFixture.targets, "git");
  assert.deepEqual(
    gitRows.map((t) => t.label),
    ["Auto", "This Mac", "mbp", "mini", "mac"],
  );
  assert.equal(slotsRatio(gitRows[1].slots), "8/8");
  assert.equal(slotsRatio(gitRows[2].slots), "2/4");
  assert.equal(gitRows[3].reachable, false);
  assert.equal(gitRows[4].kind, "pool");
  assert.deepEqual(gitRows[4].members, ["studio", "mbp", "mini"]);

  // Folder offers only This Mac (§18.5)
  const folderRows = targetsForWorkspace(targetsFixture.targets, "folder");
  assert.equal(folderRows.length, 1);
  assert.equal(folderRows[0].label, "This Mac");
  assert.equal(slotsRatio(folderRows[0].slots), "8/8");

  // Default for Git is auto (from fixture), for folder is This Mac
  const defGit = choiceFromDefault(targetsFixture.default, targetsFixture.targets, "git");
  assert.deepEqual(defGit, { mode: "auto" });
  assert.ok(targetSelected(gitRows[0], defGit));
  const defFolder = choiceFromDefault(targetsFixture.default, targetsFixture.targets, "folder");
  assert.equal(defFolder.mode, "pin");
  assert.ok(targetSelected(folderRows[0], defFolder));

  // Pool selection and phone sheet summary
  const poolChoice = choiceFromTarget(gitRows[4]);
  assert.deepEqual(poolChoice, { mode: "pool", pool: "mac" });
  assert.ok(targetSelected(gitRows[4], poolChoice));
  assert.deepEqual(targetSummary(choiceFromTarget(gitRows[2]), gitRows), { label: "mbp", note: "2 of 4 free" });
});

test("buildRawRunSpec validates folder vs Git, always pins folder to this_device, and carries requires and priority", () => {
  // Incomplete folder / Git
  assert.match(whereProblem(emptyWhere("")) ?? "", /folder/i);
  assert.equal(buildRawRunSpec({ docket: "D-62", app: "claude-code", where: emptyWhere("") }), null);
  assert.match(whereProblem({ ...emptyWhere(), workspace: "git", repo: "bad", head: "4".repeat(40) }) ?? "", /owner\/name/);
  assert.match(whereProblem({ ...emptyWhere(), workspace: "git", repo: "acme/api", head: "not-a-sha" }) ?? "", /40- or 64/);

  // Folder forces this_device even if target was pool
  const folderSpec = buildRawRunSpec({
    docket: "D-62",
    app: "claude-code",
    prompt: "Fix it",
    where: {
      workspace: "folder",
      host: "local",
      cwd: "~/git/acme",
      repo: "",
      head: "",
      target: { mode: "pool", pool: "mac" },
      requires: "rust, label:gpu, rust",
      priority: "normal",
    },
  });
  assert.deepEqual(parseRequires("rust, label:gpu  os:macos, rust"), ["rust", "label:gpu", "os:macos"]);
  assert.deepEqual(folderSpec, {
    v: 1,
    target: { kind: "docket", docket: "D-62" },
    role: { kind: "agent" },
    agent: { app: "claude-code" },
    prompt: { text: "Fix it" },
    workspace: { kind: "folder", path: "~/git/acme" },
    placement: { mode: "this_device", requires: ["rust", "label:gpu"] },
    priority: "normal",
  });

  // Git with pool placement
  const gitSpec = buildRawRunSpec({
    docket: null,
    app: "codex",
    title: "Add tests",
    where: {
      workspace: "git",
      host: "local",
      cwd: "",
      repo: "acme/web",
      head: "3".repeat(40),
      target: { mode: "pool", pool: "mac" },
      requires: "label:gpu",
      priority: "background",
    },
  });
  assert.deepEqual(gitSpec, {
    v: 1,
    target: { kind: "new_docket" },
    role: { kind: "agent" },
    agent: { app: "codex" },
    title: "Add tests",
    workspace: { kind: "git", repo: "acme/web", head: "3".repeat(40), mode: "isolated" },
    placement: { mode: "pool", pool: "mac", requires: ["label:gpu"] },
    priority: "background",
  });
});

test("placement preview, targets, explanation and submit against m3/placement.json and m3/targets.json", async () => {
  const previewBody: Explanation = placementFixture.preview.response.body;
  const expBody: Explanation = placementFixture.explanation;
  const heldExp: Explanation = placementFixture.held.explanation;

  const calls: { path: string; method: string; body?: unknown }[] = [];
  const f: Fetcher = async (path, init = {}): Promise<Got> => {
    calls.push({ path, method: init.method ?? "GET", body: init.body });
    if (path.startsWith("/api/v1/placement/targets")) return { status: 200, etag: null, body: targetsFixture };
    if (path === "/api/v1/placement/preview") return { status: 200, etag: null, body: previewBody };
    if (path.endsWith("/placement")) return { status: 200, etag: null, body: expBody };
    if (path === "/api/v1/runs") {
      return {
        status: 202,
        etag: null,
        body: { run: { run: "a".repeat(32), alias: "D-62/r9", docket: "D-62", role: { kind: "agent" }, desired: "run", status: "queued", revision: 1, created_at: "t", updated_at: "t" } },
      };
    }
    return { status: 404, etag: null, body: { error: { code: "not_found", message: "missing" } } };
  };

  const t = await fetchTargets(f, "D-62");
  assert.equal(t?.targets.length, 5);

  const prev = await fetchPreview(f, placementFixture.preview.request.body.spec);
  assert.equal(prev.ok, true);
  if (prev.ok) {
    assert.equal(prev.explanation.stage, "permits");
    assert.equal(prev.explanation.text, "Waiting · the claude account is at its limit (6 of 6)");
    assert.equal(previewTone(prev.explanation), "warn");
  }
  assert.equal(previewTone({ ...previewBody, stage: "placed", text: "Would start on studio · cached checkout · 6 of 8 free" }), "working");

  const exp = await fetchRunPlacement(f, expBody.run!);
  assert.equal(exp.ok, true);
  if (exp.ok) {
    assert.equal(stageWord(exp.explanation.stage), "queued");
    assert.equal(stageTone(exp.explanation.stage), "progress");
    assert.equal(exp.explanation.candidates?.length, 3);
    assert.equal(exp.explanation.permits?.length, 2);
    assert.equal(queueWords(exp.explanation.queue!), "normal (aged to interactive) · waited 11m · next in flow · 2 flows");
  }
  assert.equal(stageWord(heldExp.stage), "held");
  assert.equal(stageTone(heldExp.stage), "warn");
  assert.equal(reasonWord("permit_exhausted"), "account at its limit");
  assert.equal(reasonWord("missing_tool"), "missing required tool or label");

  // RunsPanel queueLine: avoids doubling "Waiting ·", falls back to reasonWord
  assert.equal(queueLine({ status: "queued", queue: { code: "fair_share", text: "Waiting · other runs took the free slots first this pass", since: "t" } }), "Waiting · other runs took the free slots first this pass");
  assert.equal(queueLine({ status: "queued", queue: { code: "no_capacity", text: "", since: "t" } }), "Waiting · no free slot");
  assert.equal(queueLine({ status: "queued", queue: { code: "pen_away", text: "D-65's pen is on mbp", since: "t" } }), "Waiting · D-65's pen is on mbp");
  assert.equal(queueLine({ status: "running", queue: null }), null);

  // Submit sends RunRequest with v: 1 and request_id
  const sub = await submitRun(f, placementFixture.preview.request.body.spec, "01".repeat(16));
  assert.equal(sub.ok, true);
  assert.equal(calls.at(-1)?.path, "/api/v1/runs");
});

// ---- Workers view in full, grant editing and rotation (§19.2–§19.4, §23.2, §24.2) ----

test("WorkerView full formatting against m3/feed.json: runtimes, link, disk, attempts", () => {
  const mbpAfter: WorkerView = feed.changes[0].response.body.changes[1].object;
  assert.equal(runtimeSummary(mbpAfter.runtimes![0]), "api · complete coverage · 3f1c2b7a");
  assert.equal(runtimeSummary({ ...mbpAfter.runtimes![0], quarantined: true }), "api · complete coverage · 3f1c2b7a · quarantined");
  assert.equal(linkSummary(mbpAfter.link!), "conn 3 · up 2m · proto 1.0 · inv rev 41");
  assert.equal(
    linkSummary({ ...mbpAfter.link!, commands_pending: 2, events_held: 1, streams_stopped: 1 }),
    "conn 3 · up 2m · proto 1.0 · inv rev 41 · 2 cmds pending · 1 held · 1 stopped",
  );
  assert.equal(diskWords(29952), "29.3 GB free");
  assert.equal(diskWords(512), "512 MB free");
  assert.equal(diskWords(null), null);

  const items = workerAttemptItems(mbpAfter);
  assert.equal(items.length, 1);
  assert.equal(items[0].alias, "D-12/r2.1");
  assert.equal(items[0].phase, "running");
  assert.equal(items[0].held, false);
});

test("grant editing: validation, embedded worker allowed, body and stale_revision retry (§19.2)", async () => {
  assert.equal(canEditGrant(studioWorker), true, "embedded worker takes grants");
  assert.equal(canEditGrant({ state: "revoked" }), false);
  assert.equal(poolNameOk("mac-1"), true);
  assert.equal(poolNameOk("Bad_Name"), false);
  assert.equal(patternOk("*"), true);
  assert.equal(patternOk("acme/*"), true);
  assert.equal(patternOk("acme/api"), true);
  assert.equal(patternOk("bad/repo/extra"), false);

  const ask = grantAskFrom(mbpWorker);
  assert.deepEqual(ask.pools, ["mac"]);
  assert.equal(ask.projects, "acme/*");
  assert.equal(ask.max_slots, "4");
  assert.equal(grantProblem(ask), null);
  assert.match(grantProblem({ ...ask, roles: [] }) ?? "", /at least one role/);
  assert.match(grantProblem({ ...ask, labels: "BAD LABEL" }) ?? "", /label/);
  assert.match(grantProblem({ ...ask, projects: "nope" }) ?? "", /project pattern/);

  const body = grantCommandBody(mbpWorker, { ...ask, labels: "gpu, fast", reason: "add gpu" }, "aa".repeat(16));
  assert.deepEqual(body, {
    command_id: "aa".repeat(16),
    action: "grant",
    expected_enrollment: 1,
    grant: {
      pools: ["mac"],
      labels: ["gpu", "fast"],
      projects: ["acme/*"],
      roles: ["agent", "reviewer"],
      max_slots: 4,
    },
    reason: "add gpu",
  });

  const updated = { ...mbpWorker, revision: 7 };
  const f: Fetcher = async () => ({ status: 200, etag: null, body: updated });
  const res = await sendGrantCommand(f, mbpWorker, ask, "aa".repeat(16));
  assert.equal(res.kind, "done");
});

test("invite with pools and labels, and rotation invite for a live worker (§19.4)", async () => {
  // Invite with pools and labels
  const ask = { ...emptyInvite(), label: "mbp", pools: ["mac"], labels: "gpu", max_slots: "6" };
  assert.equal(inviteProblem(ask), null);
  assert.deepEqual(inviteBody(ask).grant, { roles: ["agent"], pools: ["mac"], labels: ["gpu"], max_slots: 6 });

  // Rotation permissions & request body
  assert.equal(canRotateWorker(studioWorker), false, "embedded worker does not rotate by invite");
  assert.equal(canRotateWorker(mbpWorker), true);
  assert.equal(canRotateWorker({ kind: "host", state: "quarantined" }), true, "quarantined remote worker can rotate its key");
  assert.equal(canRotateWorker({ kind: "host", state: "revoked" }), false, "revoked worker cannot rotate");
  assert.deepEqual(rotateInviteBody("mbp", 900), { label: "mbp", kind: "host", rotate: true, ttl_s: 900 });
  assert.equal(rotateCommand(), "wh worker rotate");

  const rotInvited = {
    invite: "11".repeat(16),
    code: "whinv1_abc.4f1c2a9be1d84f7aa0c3e6d1b2f49a77",
    expires_at: "2026-12-13T18:15:00.000Z",
    control: { id: "c0ffee00c0ffee00c0ffee00c0ffee00", fingerprint: "4f1c2a9be1d84f7aa0c3e6d1b2f49a77", endpoint: "https://studio:7500" },
    rotates: mbpWorker.worker,
  };
  const words = inviteWords("mbp", rotInvited);
  assert.equal(words.enroll, "wh worker rotate", "rotation invite prints wh worker rotate, never the code");
  assert.ok(!words.enroll.includes("whinv1_"));

  const sent = await sendRotateInvite(async () => ({ status: 201, etag: null, body: rotInvited }), "mbp", 900);
  assert.equal(sent.ok, true);
});

// ---- Pools (Settings › Pools, §19.1, §19.6, §24.2) ----

test("host pool validation, PUT/DELETE bodies, stale_revision and invalid_state, and provider pool offer merge", async () => {
  const macPool: PoolView = feed.changes[0].response.body.changes[2].object;
  assert.equal(poolProblem(emptyPoolAsk()), "Name the pool (for example, mac or gpu).");
  assert.match(poolProblem({ ...emptyPoolAsk(), name: "Bad_Pool" }) ?? "", /lowercase letters/);
  assert.match(poolProblem({ ...emptyPoolAsk(), name: "mac", projects: "not-a-repo" }) ?? "", /project pattern/);
  assert.equal(poolProblem({ name: "gpu", description: "GPU hosts", projects: "acme/*", roles: ["agent", "builder"] }), null);

  // Create omits expected_revision; edit includes it
  const createBody = putPoolBody({ name: "gpu", description: "GPU hosts", projects: "acme/*", roles: ["agent"] }, "bb".repeat(16));
  assert.equal("expected_revision" in createBody, false);
  assert.deepEqual(createBody, { command_id: "bb".repeat(16), description: "GPU hosts", projects: ["acme/*"], roles: ["agent"] });

  const editBody = putPoolBody(poolAskFrom(macPool), "cc".repeat(16), macPool.revision);
  assert.equal(editBody.expected_revision, 1);
  assert.deepEqual(deletePoolBody("dd".repeat(16), 1), { command_id: "dd".repeat(16), expected_revision: 1 });

  // PUT and DELETE through fake hub
  const putOk = await sendPutPool(async () => ({ status: 200, etag: null, body: { ...macPool, revision: 2 } }), "mac", poolAskFrom(macPool), "cc".repeat(16), 1);
  assert.equal(putOk.kind, "done");

  const delBlocked = await sendDeletePool(
    async () => ({ status: 409, etag: null, body: { error: { code: "invalid_state", message: "Pool mac still has members: studio, mbp." } } }),
    "mac",
    1,
    "dd".repeat(16),
  );
  assert.equal(delBlocked.kind, "refused");
  if (delBlocked.kind === "refused") assert.match(delBlocked.message, /members: studio, mbp/);

  // Provider pool merge + offer summary
  const providerPool: PoolView = {
    name: "yard:rex-claude",
    kind: "provider",
    generation: 1,
    provider: "99".repeat(16),
    description: "Elastic Claude sandboxes",
    projects: ["acme/*"],
    roles: ["agent", "reviewer"],
    members: [],
    offer: {
      pool: "yard:rex-claude",
      template: "claude-linux",
      max: 12,
      affinity: "docket",
      capabilities: {
        os: "linux",
        arch: "x86_64",
        agents: [{ app: "claude-code", hooks: true }],
        tools: ["git", "rust"],
        limits: { slots: 2, disk_free_mb: 20480, max_bundle_mb: 64 },
      },
    },
    revision: 1,
  };
  const merged = mergePools([macPool], [macPool, providerPool]);
  assert.deepEqual(
    merged?.map((p) => `${p.kind}:${p.name}`),
    ["host:mac", "provider:yard:rex-claude"],
  );
  const offerText = providerOfferWords(providerPool.offer);
  assert.match(offerText, /max 12/);
  assert.match(offerText, /docket affinity/);
  assert.match(offerText, /2 slots per sandbox/);
  assert.match(offerText, /linux\/x86_64/);
  assert.match(offerText, /claude-code/);
  assert.match(offerText, /tools: git, rust/);
});

// ---- Inbox fleet attention items (M3-F, §24.2) ----

test("Inbox fleet attention items open the run or worker and never collapse distinct fleet alerts", () => {
  const wId = mbpWorker.worker;
  const quarantinedWorker = {
    docket: null,
    title: "mbp",
    kind: "worker",
    worker: wId,
    text: "Worker mbp is quarantined (cloned key): revoke it, then on each machine run wh worker leave --new-key and enroll it on its own",
    actions: ["wh workers revoke mbp --reason TEXT", "wh worker leave --new-key"],
  };
  const stoppedAttempt = {
    docket: null,
    title: "mbp",
    kind: "fleet",
    check: "stopped_streams",
    subject: `worker:${wId}`,
    text: "mbp's events for D-12/r2.1 stopped at a conflict: that attempt is quarantined",
    actions: ["wh run show D-12/r2.1; then inspect mbp"],
  };
  const stoppedAttempt2 = {
    docket: null,
    title: "mbp",
    kind: "fleet",
    check: "stopped_streams",
    subject: `worker:${wId}`,
    text: "mbp's events for D-14/r1.1 stopped at a conflict: that attempt is quarantined",
    actions: ["wh run show D-14/r1.1; then inspect mbp"],
  };
  const stuckRotation = {
    docket: null,
    title: "fleet",
    kind: "fleet",
    check: "rotation",
    subject: null,
    text: "Rotation to studio stopped: signed refusal",
    actions: ["wh worker status"],
  };
  const dupRex = {
    docket: null,
    title: "fleet",
    kind: "fleet",
    check: "duplicate_rex",
    subject: null,
    text: "studio and mbp report the same Rex (host 3f1c2b7a): one driver per Rex",
    actions: ["wh workers revoke mbp --reason TEXT"],
  };

  // All 5 stay distinct in attentionShown
  const shown = attentionShown([quarantinedWorker, stoppedAttempt, stoppedAttempt2, stuckRotation, dupRex, dupRex], []);
  assert.equal(shown.length, 5, "distinct fleet alerts stay separate while exact duplicates collapse");

  // Quarantined worker opens Settings › Workers › <id>
  assert.deepEqual(fleetAttentionTarget(quarantinedWorker), {
    href: `/settings/workers/${wId}`,
    primaryLabel: "Open worker",
  });

  // Stopped stream on an attempt opens the run AND offers Open worker
  assert.deepEqual(fleetAttentionTarget(stoppedAttempt), {
    href: "/d/D-12/run/r2",
    primaryLabel: "Inspect run",
    workerHref: `/settings/workers/${wId}`,
    runAlias: "D-12/r2.1",
  });

  // Stuck rotation and duplicate Rex open Settings › Workers
  assert.deepEqual(fleetAttentionTarget(stuckRotation), {
    href: "/settings/workers",
    primaryLabel: "Open workers",
  });
  assert.deepEqual(fleetAttentionTarget(dupRex), {
    href: "/settings/workers",
    primaryLabel: "Open workers",
  });

  // Non-fleet attention returns null
  assert.equal(fleetAttentionTarget({ kind: "quarantined", text: "D-1/r1 stalled" }), null);
});

// ---- Round 2 regression tests (r1-B1, r1-S1..S10, nits) ----

const deferred = <T,>() => {
  let r!: (v: T) => void;
  let j!: (e: unknown) => void;
  const p = new Promise<T>((a, b) => {
    r = a;
    j = b;
  });
  return { p, r, j };
};

const probeRunId = "a".repeat(32);
const probeRun = (quality: string, revision = 3) => ({
  run: probeRunId,
  alias: "D-1/r1",
  docket: "D-1",
  revision,
  status: "running",
  desired: "run",
  role: { kind: "agent" },
  created_at: "2026-12-13T18:00:00Z",
  updated_at: "2026-12-13T18:00:00Z",
  permitted: ["cancel"],
  attempts: [{ attempt: { run: probeRunId, n: 1 }, alias: "D-1/r1.1", worker_label: "mbp", phase: "running", observation: { quality }, revision, created_at: "2026-12-13T18:00:00Z" }],
});

const probeSnap = (seq: number, quality = "current"): Got => ({
  status: 200,
  etag: null,
  body: {
    cursor: `c1.e.${seq}`,
    items: [{ seq, subject: { kind: "run", run: probeRunId }, op: "upsert", revision: 3, object: probeRun(quality) }],
  },
});

test("r1-B1 Probe A: 503 with retry_after_ms during a second hint retries after server backoff and reaches seq 12", async () => {
  let n = 0;
  const gate = deferred<Got>();
  const sleeps: number[] = [];
  const f: Fetcher = async (path) => {
    if (path.startsWith("/api/v1/snapshot")) return probeSnap(10);
    n++;
    if (n === 1) return gate.p;
    return {
      status: 200,
      etag: null,
      body: {
        changes: [{ seq: 12, subject: { kind: "run", run: probeRunId }, op: "upsert", revision: 3, object: probeRun("unreachable") }],
        next: "c1.e.12",
        more: false,
      },
    };
  };
  const b = new RunBook(f, {
    gap: 0,
    sleep: async (ms) => {
      sleeps.push(ms);
      await Promise.resolve();
    },
  });
  await b.sync();
  const p1 = b.follow(addEvent(emptyChange(), JSON.stringify({ type: "changes", seq: 11 }), 1));
  await Promise.resolve();
  // Second hint arrives while first pull is in flight.
  const p2 = b.follow(addEvent(emptyChange(), JSON.stringify({ type: "changes", seq: 12 }), 2));
  gate.r({ status: 503, etag: null, body: { error: { code: "unavailable", message: "busy", retry_after_ms: 1000 } } });
  await Promise.all([...p1, ...p2]);
  // Let scheduled retry settle.
  await new Promise((r) => setTimeout(r, 10));
  assert.deepEqual(sleeps, [1000], "honors retry_after_ms from 503 response");
  assert.equal(n, 2, "retried /api/v1/changes automatically");
  assert.equal(b.cursorSeq, 12);
  assert.equal(b.run(probeRunId)?.attempts?.[0]?.observation.quality, "unreachable");
  b.stop();
});

test("r1-B1 Probe C: 410 followed by failed snapshots retries with exponential backoff and clears resyncing", async () => {
  let snaps = 0;
  const sleeps: number[] = [];
  const f: Fetcher = async (path) => {
    if (path.startsWith("/api/v1/snapshot")) {
      snaps++;
      if (snaps === 1) return probeSnap(10);
      if (snaps <= 3) throw new Error("offline");
      return probeSnap(15, "current");
    }
    return { status: 410, etag: null, body: { error: { code: "cursor_expired", message: "gone" } } };
  };
  const b = new RunBook(f, {
    gap: 0,
    retryBaseMs: 500,
    retryMaxMs: 4000,
    sleep: async (ms) => {
      sleeps.push(ms);
      await new Promise((r) => setTimeout(r, 1));
    },
  });
  await b.sync();
  await Promise.all(b.follow(addEvent(emptyChange(), JSON.stringify({ type: "changes", seq: 11 }), 1)));
  await new Promise((r) => setTimeout(r, 30));
  assert.deepEqual(sleeps, [500, 1000], "backs off exponentially while snapshot fails");
  assert.equal(snaps, 4);
  assert.equal(b.resyncing, false, "resyncing clears once snapshot recovers");
  assert.equal(b.cursor, "c1.e.15");
  assert.equal(b.list("D-1")?.length, 1, "list recovers after resnapshot");
  b.stop();
});

test("r1-S10 Probe D: readRun resolving after a newer feed change at the same revision does not overwrite it", async () => {
  const gate = deferred<Got>();
  const f: Fetcher = async (path) => {
    if (path.startsWith("/api/v1/snapshot")) return probeSnap(10, "current");
    if (path.startsWith("/api/v1/changes")) {
      return {
        status: 200,
        etag: null,
        body: {
          changes: [{ seq: 12, subject: { kind: "run", run: probeRunId }, op: "upsert", revision: 3, object: probeRun("unreachable") }],
          next: "c1.e.12",
          more: false,
        },
      };
    }
    return gate.p;
  };
  const b = new RunBook(f, { gap: 0 });
  await b.sync();
  const rr = b.readRun(probeRunId);
  await b.pullChanges();
  gate.r({ status: 200, etag: '"x"', body: probeRun("current") });
  await rr;
  assert.equal(b.run(probeRunId)?.attempts?.[0]?.observation.quality, "unreachable");
  assert.equal(b.runSeq(probeRunId), 12);
});

test("r1-S2: readList merges older ended runs (>7d) and more flag without clobbering feed-owned runs", async () => {
  const oldRunId = "b".repeat(32);
  const oldRun = {
    run: oldRunId,
    alias: "D-1/r0",
    docket: "D-1",
    revision: 5,
    status: "ended",
    outcome: "completed",
    desired: "run",
    role: { kind: "agent" },
    created_at: "2026-11-01T10:00:00Z",
    updated_at: "2026-11-01T11:00:00Z",
    attempts: [],
  };
  const f: Fetcher = async (path) => {
    if (path.startsWith("/api/v1/snapshot")) return probeSnap(10, "unreachable");
    if (path.startsWith("/api/v1/runs?docket=D-1")) {
      return { status: 200, etag: null, body: { runs: [probeRun("current", 3), oldRun], next: "page-2" } };
    }
    throw new Error(`unexpected ${path}`);
  };
  const b = new RunBook(f, { gap: 0 });
  const hide = b.showList("D-1");
  await b.sync();
  await b.readList("D-1");
  const list = b.list("D-1") ?? [];
  assert.equal(list.length, 2, "both feed run and older ended run appear");
  assert.equal(list[0].run, probeRunId, "live run stays first");
  assert.equal(list[0].attempts?.[0]?.observation.quality, "unreachable", "feed-owned run is not overwritten by list read");
  assert.equal(list[1].run, oldRunId, "older ended run merged from /api/v1/runs");
  assert.equal(b.more("D-1"), true, "more flag preserved when >200 runs exist");
  hide();
});

test("r1-nit: SSE reconnect (c.all) resets hasChangesHint so M1 run events wake pullChanges again", async () => {
  let pulls = 0;
  const f: Fetcher = async (path) => {
    if (path.startsWith("/api/v1/snapshot")) return probeSnap(10);
    pulls++;
    return { status: 200, etag: null, body: { changes: [], next: `c1.e.${10 + pulls}`, more: false } };
  };
  const b = new RunBook(f, { gap: 0 });
  await b.sync();
  await Promise.all(b.follow(addEvent(emptyChange(), JSON.stringify({ type: "changes", seq: 11 }), 1)));
  assert.equal(b.hasChangesHint, true);
  assert.equal(pulls, 1);

  // While hints are active, M1 run event is ignored.
  await Promise.all(b.follow(addEvent(emptyChange(), JSON.stringify({ type: "run", run: probeRunId, docket: "D-1", revision: 4 }), 2)));
  assert.equal(pulls, 1);

  // Reconnect resets hasChangesHint and pulls once.
  const reconnect = emptyChange(3);
  reconnect.all = true;
  await Promise.all(b.follow(reconnect));
  assert.equal(b.hasChangesHint, false);
  assert.equal(pulls, 2);

  // Now an M1 run event wakes pullChanges again.
  await Promise.all(b.follow(addEvent(emptyChange(), JSON.stringify({ type: "run", run: probeRunId, docket: "D-1", revision: 5 }), 4)));
  assert.equal(pulls, 3);
});

test("r1-S1: applyTargetsDefault preserves user-entered cwd and fields when targets resolve late", () => {
  const edited = { ...emptyWhere("~/git/my-app"), requires: "rust", priority: "normal" as const };
  const merged = applyTargetsDefault(edited, targetsFixture);
  assert.equal(merged.cwd, "~/git/my-app");
  assert.equal(merged.requires, "rust");
  assert.equal(merged.priority, "normal");
  assert.equal(merged.target.mode, "pin");

  const gitEdited = { ...emptyWhere(), workspace: "git" as const, repo: "acme/api", head: "4".repeat(40), requires: "label:gpu" };
  const gitMerged = applyTargetsDefault(gitEdited, targetsFixture);
  assert.equal(gitMerged.repo, "acme/api");
  assert.equal(gitMerged.head, "4".repeat(40));
  assert.deepEqual(gitMerged.target, { mode: "auto" });
});

test("r1-S3: parseAgentWhere strips remote host prefixes and buildRawRunSpec supports Rex basic hosts and defers Herdr", () => {
  assert.deepEqual(parseAgentWhere("rex:mini:/p"), { host: "rex:mini", cwd: "/p" });
  assert.deepEqual(parseAgentWhere("herdr:dgx:~/work"), { host: "herdr:dgx", cwd: "~/work" });
  assert.deepEqual(parseAgentWhere("mini:/p", "rex:mini"), { host: "rex:mini", cwd: "/p" });
  assert.deepEqual(parseAgentWhere("/Users/j/proj", "local"), { host: "local", cwd: "/Users/j/proj" });
  assert.deepEqual(parseAgentWhere("~/proj"), { host: "local", cwd: "~/proj" });

  const rexSpec = buildRawRunSpec({
    docket: "D-62",
    app: "claude-code",
    where: emptyWhere("/p", "rex:mini"),
  });
  assert.deepEqual(rexSpec?.placement, { mode: "basic", host: "rex:mini" });
  assert.deepEqual(rexSpec?.workspace, { kind: "folder", path: "/p" });

  // Herdr hosts route through /api/agents/start, not /api/v1/runs.
  const herdrSpec = buildRawRunSpec({
    docket: "D-62",
    app: "claude-code",
    where: emptyWhere("/p", "herdr:dgx"),
  });
  assert.equal(herdrSpec, null);
});

test("r1-S4: RequestIds reuses one request_id across retries of the same spec and mints a fresh one on edit", () => {
  let seq = 0;
  const ids = new RequestIds(() => String(++seq).padStart(32, "0"));
  const specA = buildRawRunSpec({ docket: "D-1", app: "claude-code", prompt: "Fix it", where: emptyWhere("~/proj") })!;
  const specB = buildRawRunSpec({ docket: "D-1", app: "claude-code", prompt: "Fix it now", where: emptyWhere("~/proj") })!;
  const id1 = ids.for(specA);
  const id2 = ids.for({ ...specA });
  const id3 = ids.for(specB);
  assert.equal(id1, id2, "retry of identical spec replays the same request_id");
  assert.notEqual(id1, id3, "edited spec gets a fresh request_id");
});

test("r1-S7: putPoolBody sends empty string description on edit so the server clears it", () => {
  const macPool: PoolView = feed.changes[0].response.body.changes[2].object;
  const cleared = { ...poolAskFrom(macPool), description: "   " };
  const body = putPoolBody(cleared, "ee".repeat(16), macPool.revision);
  assert.equal(body.description, "", "empty string clears description on PUT (null would keep existing)");
  assert.equal(body.expected_revision, macPool.revision);
});

test("r1-S9: runtimeSummary formats complete, partial (missing), and failed (why) Coverage accurately", () => {
  assert.equal(
    runtimeSummary({ instance: "1234567890abcdef", boot: "b1", backend: "api", coverage: { coverage: "complete" }, quarantined: false }),
    "api · complete coverage · 12345678",
  );
  assert.equal(
    runtimeSummary({ instance: "1234567890abcdef", boot: "b1", backend: "cli", coverage: { coverage: "partial", missing: ["pane-1", "pane-2"] }, quarantined: false }),
    "cli · partial coverage (missing: pane-1, pane-2) · 12345678",
  );
  assert.equal(
    runtimeSummary({ instance: "1234567890abcdef", boot: "b1", backend: "api", coverage: { coverage: "failed", why: "rex unreachable" }, quarantined: true }),
    "api · failed coverage: rex unreachable · 12345678 · quarantined",
  );
});

test("r1-nits: targetNote avoids duplicating slot counts, and workerSeq/poolsSeq track per-subject changes", async () => {
  assert.equal(targetNote({ kind: "worker", label: "mbp", reachable: true, slots: [0, 4], note: "4 of 4 free" }), "4 of 4 free");
  assert.equal(targetNote({ kind: "worker", label: "mbp", reachable: true, slots: [4, 4], note: "full" }), "4/4 · full");
  assert.equal(targetNote({ kind: "pool", pool: "mac", label: "mac", reachable: true, members: ["studio", "mbp"], note: "2 workers" }), "2 workers (studio, mbp)");

  const b = new RunBook(async () => probeSnap(1), { gap: 0 });
  b.applyChange({ seq: 5, subject: { kind: "worker", worker: "w1" }, op: "upsert", revision: 1, object: studioWorker });
  b.applyChange({ seq: 8, subject: { kind: "pool", pool: "mac" }, op: "upsert", revision: 1, object: feed.changes[0].response.body.changes[2].object });
  assert.equal(b.workerSeq("w1"), 5);
  assert.equal(b.workerSeq("w2"), 0);
  assert.equal(b.poolsSeq(), 8);
});
