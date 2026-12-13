// Runs and workers as the web shows them (src/runs.ts, docs/fleet-v2.md §3,
// §9): the CLI's words, the actions a run permits and nothing else, a
// command's stale revision asked again as `wh run` asks it, and the `run`
// event re-reading only the run it names.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { addEvent, emptyChange, type Change } from "../src/follow.ts";
import {
  actionsFor,
  actionView,
  CommandIds,
  commandBody,
  commandFor,
  commandReady,
  currentAttempt,
  endWords,
  kindWords,
  orderRuns,
  quarantinedPlace,
  RunBook,
  runHref,
  runTone,
  seenNote,
  seenWords,
  sendCommand,
  slotsWords,
  statusWord,
  whyWords,
  workerSeen,
  workerTone,
  type AttemptState,
  type Fetcher,
  type Got,
  type RunState,
  type WorkerView,
} from "../src/runs.ts";

const fixture = (name: string) => JSON.parse(readFileSync(new URL(`../../tests/fixtures/execution/v1/api/${name}.json`, import.meta.url), "utf8"));
const stalled = fixture("stalled");
const stale = fixture("stale");
const success = fixture("success");

const RUN = "7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c";

const attempt = (a: Partial<AttemptState> = {}): AttemptState => ({
  attempt: { run: RUN, n: 1 },
  alias: "D-57/r1.1",
  worker_label: "this-mac",
  phase: "running",
  observation: { quality: "current", age_ms: 0 },
  revision: 3,
  created_at: "2026-12-12T18:04:11.120Z",
  ...a,
});

const run = (r: Partial<RunState> = {}): RunState => ({
  run: RUN,
  alias: "D-57/r1",
  docket: "D-57",
  role: { kind: "agent" },
  desired: "run",
  status: "running",
  revision: 5,
  current: 1,
  created_at: "2026-12-12T18:04:11.120Z",
  updated_at: "2026-12-12T18:04:11.120Z",
  attempts: [attempt()],
  ...r,
});

// ---- the words ----

test("a run's status is the CLI's word: live ones as they are, an ended one with its outcome", () => {
  for (const s of ["queued", "placing", "starting", "running", "waiting", "suspended", "finishing", "uncertain", "stopping"] as const) {
    assert.equal(statusWord({ status: s }), s);
  }
  assert.equal(statusWord({ status: "ended", outcome: "canceled" }), "ended: canceled");
  assert.equal(statusWord({ status: "ended", outcome: "not_started" }), "ended: not started");
  assert.equal(statusWord({ status: "ended" }), "ended");
  // success.json's 202: a queued run with no attempt yet.
  const queued: RunState = JSON.parse(success.response.body_bytes).run;
  assert.equal(statusWord(queued), "queued");
  assert.equal(currentAttempt(queued), undefined);
  assert.equal(runTone(queued), "progress");
});

test("a quarantined run reads as wh run show says it: uncertain, its attempt quarantined, why and what's seen", () => {
  const q: RunState = stalled.steps[1].run;
  const a = currentAttempt(q)!;
  assert.equal(statusWord(q), "uncertain");
  assert.equal(a.alias, "D-61/r1.1");
  assert.equal(a.phase, "quarantined");
  assert.equal(whyWords(a), "stalled");
  assert.equal(seenWords(a), "unknown: coverage failed");
  assert.equal(runTone(q), "error", "quarantined: it needs its owner");
  // Before the quarantine: Unknown, with the phase it left.
  const u: AttemptState = stalled.given.attempt;
  assert.equal(whyWords(u), "coverage failed (was running)");
  assert.equal(runTone(run({ status: "uncertain", attempts: [u] })), "warn");
});

test("M2's states read when they come: suspended, and an attempt or worker that can't be reached", () => {
  const s = run({ status: "suspended", attempts: [attempt({ phase: "suspended", observation: { quality: "suspended", since: "2026-12-12T18:10:00Z", wake: "on_demand" } })] });
  assert.equal(statusWord(s), "suspended");
  assert.equal(seenWords(currentAttempt(s)!), "suspended");
  assert.equal(runTone(s), "idle");
  const away = run({ attempts: [attempt({ observation: { quality: "unreachable", since: "2026-12-12T18:10:00Z" } })] });
  assert.equal(statusWord(away), "running");
  assert.equal(seenWords(currentAttempt(away)!), "unreachable");
  assert.equal(runTone(away), "warn", "a running run on a laptop that's asleep");
  // Stale coverage, and an ended attempt, which shows how it ended instead.
  assert.equal(seenWords(attempt({ observation: { quality: "stale", reason: "coverage_partial" } })), "stale: coverage partial");
  // A list names only news; the detail says what wh run show says.
  assert.equal(seenNote(attempt({ observation: { quality: "stale", reason: "coverage_partial" } })), "stale: coverage partial");
  assert.equal(seenNote(currentAttempt(away)!), "unreachable");
  assert.equal(seenNote(attempt({ observation: { quality: "unknown", reason: "unreconciled" } })), null);
  assert.equal(seenWords(attempt({ observation: { quality: "unknown", reason: "unreconciled" } })), "unknown: unreconciled");
  const ended = attempt({ phase: "ended", observation: { quality: "unknown", reason: "unreconciled" }, end: { outcome: "canceled", reason: "canceled_by_owner", at: "2026-12-12T18:20:00Z" } });
  assert.equal(seenWords(ended), null);
  assert.equal(endWords(ended), "canceled: canceled by owner");
  assert.equal(endWords(attempt({ phase: "ended", end: { outcome: "failed", reason: "exec_failed", at: "x", exit: 127 } })), "failed: exec failed, exit 127");
});

test("a docket's runs: live ones before ended ones, each newest first", () => {
  const at = (h: number) => `2026-12-12T${String(h).padStart(2, "0")}:00:00.000Z`;
  const runs = [
    run({ run: "a".repeat(32), alias: "D-1/r1", status: "ended", outcome: "exited", created_at: at(1) }),
    run({ run: "b".repeat(32), alias: "D-1/r2", status: "running", created_at: at(2) }),
    run({ run: "c".repeat(32), alias: "D-1/r3", status: "ended", outcome: "lost", created_at: at(3) }),
    run({ run: "d".repeat(32), alias: "D-1/r4", status: "uncertain", created_at: at(4) }),
  ];
  assert.deepEqual(
    orderRuns(runs).map((r) => r.alias),
    ["D-1/r4", "D-1/r2", "D-1/r3", "D-1/r1"],
  );
  assert.equal(runHref("D-1/r4"), "#/d/D-1/run/r4");
  assert.equal(runHref("D-1/r4.2"), "#/d/D-1/run/r4", "an attempt's alias opens its run");
});

test("a worker in wh workers' words", () => {
  const w: WorkerView = {
    worker: "5f0c2a9be1d84f7aa0c3e6d1b2f49a77",
    label: "this-mac",
    kind: "embedded",
    state: "active",
    observation: { quality: "current", age_ms: 0 },
    capacity: { slots_free: 4294967295, slots_total: 4294967295 },
    attempts: [],
  };
  assert.equal(slotsWords(w), "no slot limit");
  assert.equal(slotsWords({ capacity: { slots_free: 1, slots_total: 4 } }), "1 of 4 slots free");
  assert.equal(kindWords("embedded"), "this Mac's own");
  assert.equal(kindWords("host"), "a Mac");
  assert.equal(workerSeen(w), "current");
  assert.equal(workerTone(w), "working");
  assert.equal(workerSeen({ observation: { quality: "unknown", reason: "unreconciled" } }), "unknown: unreconciled");
  assert.equal(workerTone({ state: "active", observation: { quality: "unreachable", since: "x" } }), "warn");
  assert.equal(workerTone({ state: "draining", observation: { quality: "current" } }), "progress");
});

// ---- what a run permits ----

test("the actions are the run's permitted list, in its order, and nothing else", () => {
  const q: RunState = { ...stalled.steps[1].run, permitted: ["retry", "resolve", "mark_lost"] };
  const acts = actionsFor(q);
  assert.deepEqual(
    acts.map((a) => a.label),
    ["Supersede and retry", "Resolve", "Mark lost"],
  );
  assert.deepEqual(
    acts.map((a) => a.needsReason),
    [false, true, true],
  );
  assert.deepEqual(commandFor(q, "retry"), { action: "retry", supersede: true }, "an uncertain attempt is superseded first");
  // A permitted list that leaves one out shows none of it, whatever the phase.
  assert.deepEqual(
    actionsFor({ ...q, permitted: ["mark_lost"] }).map((a) => a.action),
    ["mark_lost"],
  );
  // Running: cancel only. Ended lost: retry, with no supersede.
  assert.deepEqual(
    actionsFor(run({ permitted: ["cancel"] })).map((a) => a.label),
    ["Cancel run"],
  );
  const lost = run({ status: "ended", outcome: "lost", permitted: ["retry"], attempts: [attempt({ phase: "ended" })] });
  assert.deepEqual(
    actionsFor(lost).map((a) => a.label),
    ["Retry"],
  );
  assert.deepEqual(commandFor(lost, "retry"), { action: "retry", supersede: false });
  // Nothing read yet, or nothing permitted: no actions.
  assert.deepEqual(actionsFor(run()), []);
  assert.deepEqual(actionsFor(run({ permitted: [] })), []);
});

test("a command's body: a fresh command ID, the revision read, and what was chosen", () => {
  const r = run({ revision: 7 });
  assert.deepEqual(commandBody(r, { action: "cancel", keep_pane: true }, "0a".repeat(16)), {
    command_id: "0a".repeat(16),
    action: "cancel",
    expected_revision: 7,
    keep_pane: true,
  });
  assert.deepEqual(commandBody(r, { action: "cancel", keep_pane: false, reason: "  done with it " }, "1b".repeat(16)), {
    command_id: "1b".repeat(16),
    action: "cancel",
    expected_revision: 7,
    keep_pane: false,
    reason: "done with it",
  });
  assert.deepEqual(commandBody(r, { action: "resolve", as: "canceled", reason: "pane closed by hand" }, "2c".repeat(16)), {
    command_id: "2c".repeat(16),
    action: "resolve",
    expected_revision: 7,
    as: "canceled",
    reason: "pane closed by hand",
  });
  // §9.2: 422 for a mark_lost or resolve without a reason, so it isn't sent without one.
  assert.equal(commandReady({ action: "mark_lost", reason: "  " }), false);
  assert.equal(commandReady({ action: "mark_lost", reason: "its Mac is gone" }), true);
  assert.equal(commandReady({ action: "resolve", as: "lost", reason: "" }), false);
  assert.equal(commandReady({ action: "retry", supersede: true }), true);
});

// ---- commands and a stale revision ----

/** A hub stand-in: answers in order, and keeps what it was asked. */
function hub(...answers: (Got | Error)[]): { f: Fetcher; asked: { path: string; method: string; body?: unknown; etag?: string | null }[] } {
  const asked: { path: string; method: string; body?: unknown; etag?: string | null }[] = [];
  const f: Fetcher = async (path, init = {}) => {
    asked.push({ path, method: init.method ?? "GET", body: init.body, etag: init.etag });
    const a = answers.shift();
    if (!a) throw new Error(`nothing more to answer ${path}`);
    if (a instanceof Error) throw a;
    return a;
  };
  return { f, asked };
}

test("a stale revision shows the run as it is now and asks again; the second ask sends the new revision and a new ID", async () => {
  const read = run({ revision: 3, status: "starting", permitted: ["cancel"] });
  const now = run({ revision: 5, permitted: ["cancel"] });
  const h = hub(stale.response, { status: 200, etag: '"r5"', body: now }, { status: 200, etag: null, body: { run: run({ revision: 6, status: "stopping", desired: "cancel" }) } });
  const first = await sendCommand(h.f, read, { action: "cancel", keep_pane: false }, stale.request.body.command_id);
  assert.deepEqual(h.asked[0], { path: `/api/v1/runs/${RUN}/commands`, method: "POST", body: { ...stale.request.body, keep_pane: false }, etag: undefined });
  assert.equal(first.kind, "stale");
  assert.ok(first.kind === "stale");
  assert.equal(first.message, "D-57/r1 changed since revision 3: it's running now. Look again before canceling.");
  assert.equal(first.run?.revision, 5);
  assert.equal(first.again, true, "running still takes a cancel: ask again");
  assert.deepEqual(h.asked[1], { path: `/api/v1/runs/${RUN}`, method: "GET", body: undefined, etag: undefined });
  // Asked again, on the run as it is now.
  const second = await sendCommand(h.f, first.run!, { action: "cancel", keep_pane: false });
  const body = h.asked[2].body as { command_id: string; expected_revision: number };
  assert.equal(body.expected_revision, 5);
  assert.match(body.command_id, /^[0-9a-f]{32}$/);
  assert.notEqual(body.command_id, stale.request.body.command_id, "a fresh command ID");
  assert.equal(second.kind, "done");
  assert.ok(second.kind === "done");
  assert.equal(statusWord(second.run), "stopping");
});

test("a stale revision the run no longer takes says so; invalid_state shows the API's message; no answer may have gone through", async () => {
  const h = hub(stale.response, { status: 200, etag: null, body: run({ revision: 5, status: "ended", outcome: "exited", permitted: [] }) });
  const gone = await sendCommand(h.f, run({ revision: 3, permitted: ["cancel"] }), { action: "cancel", keep_pane: false });
  assert.ok(gone.kind === "stale");
  assert.equal(gone.again, false);
  const msg = "D-61/r1.1 is running: mark lost takes an uncertain or quarantined attempt.";
  const refused = await sendCommand(
    hub({ status: 409, etag: null, body: { error: { code: "invalid_state", message: msg, retry: "after_change", correlation: "1a2b3c4d" } } }).f,
    run({ permitted: ["mark_lost"] }),
    { action: "mark_lost", reason: "x" },
  );
  assert.deepEqual(refused, { kind: "refused", code: "invalid_state", message: msg });
  const lost = await sendCommand(hub(new Error("Failed to fetch")).f, run(), { action: "retry", supersede: true });
  assert.equal(lost.kind, "unknown");
  assert.ok(lost.kind === "unknown");
  assert.match(lost.message, /may have gone through: look at D-57\/r1 again/);
});

// ---- the run event ----

/** A burst of the hub's events, as live.tsx makes one. */
const burst = (...events: unknown[]): Change => {
  const c = emptyChange();
  events.forEach((e, i) => addEvent(c, typeof e === "string" ? e : JSON.stringify(e), 100 + i));
  return c;
};

/** A book over a stand-in hub that answers by path, with no gap between reads. */
function book(routes: Record<string, (etag?: string | null) => Got>) {
  const asked: { path: string; etag?: string | null }[] = [];
  const f: Fetcher = async (path, init = {}) => {
    asked.push({ path, etag: init.etag ?? null });
    const r = routes[path];
    if (!r) return { status: 404, etag: null, body: { error: { code: "not_found", message: `no ${path}` } } };
    return r(init.etag);
  };
  return { b: new RunBook(f, { gap: 0 }), asked };
}

test("a run event re-reads only that run, with If-None-Match, and only when its revision is new", async () => {
  const listPath = "/api/v1/runs?docket=D-57&status=all&limit=200";
  const onePath = `/api/v1/runs/${RUN}`;
  let rev = 5;
  const { b, asked } = book({
    [listPath]: () => ({ status: 200, etag: '"list"', body: { runs: [run({ revision: 5 })], next: null } }),
    [onePath]: (etag) => (etag === `"r${rev}"` ? { status: 304, etag, body: null } : { status: 200, etag: `"r${rev}"`, body: run({ revision: rev, permitted: ["cancel"] }) }),
  });
  b.showList("D-57");
  await b.readList("D-57");
  assert.deepEqual(asked, [{ path: listPath, etag: null }]);
  assert.equal(b.list("D-57")?.length, 1);

  // A revision it holds already: nothing read.
  await Promise.all(b.follow(burst({ type: "run", run: RUN, docket: "D-57", revision: 5 })));
  assert.equal(asked.length, 1);

  // A newer one: that run, and only it. Its first read has no ETag to send.
  rev = 6;
  await Promise.all(b.follow(burst({ type: "run", run: RUN, docket: "D-57", revision: 6 })));
  assert.deepEqual(asked.slice(1), [{ path: onePath, etag: null }]);
  assert.equal(b.run(RUN)?.revision, 6);
  assert.deepEqual(b.run(RUN)?.permitted, ["cancel"]);

  // The next sends the ETag it got; an unchanged run answers 304 and stays as it was.
  const held = b.run(RUN);
  await b.readRun(RUN);
  assert.deepEqual(asked.at(-1), { path: onePath, etag: '"r6"' });
  assert.equal(b.run(RUN), held, "a 304 keeps what's held");

  // Another docket's run, when that docket isn't shown: nothing.
  const before = asked.length;
  await Promise.all(b.follow(burst({ type: "run", run: "e".repeat(32), docket: "D-99", revision: 1 })));
  assert.equal(asked.length, before);
});

test("a run new to a docket that's shown re-reads its list; the same burst seen by two views is read once", async () => {
  const listPath = "/api/v1/runs?docket=D-57&status=all&limit=200";
  const second = run({ run: "f".repeat(32), alias: "D-57/r2", revision: 1, status: "queued", created_at: "2026-12-12T19:00:00.000Z", attempts: [] });
  let runs = [run()];
  const { b, asked } = book({ [listPath]: () => ({ status: 200, etag: null, body: { runs, next: null } }) });
  const hide = b.showList("D-57");
  await b.readList("D-57");
  runs = [second, run()];
  const c = burst({ type: "run", run: second.run, docket: "D-57", revision: 1 });
  // Two views (the docket's runs and a run's detail) both get this burst.
  await Promise.all([...b.follow(c), ...b.follow(c)]);
  assert.deepEqual(
    asked.map((a) => a.path),
    [listPath, listPath],
  );
  assert.deepEqual(
    b.list("D-57")?.map((r) => r.alias),
    ["D-57/r2", "D-57/r1"],
  );
  // The stream reopening reads what's shown again.
  await Promise.all(b.follow({ ...emptyChange(), all: true }));
  assert.equal(asked.length, 3);
  // Once no view shows the docket, its runs' events read nothing, and what's held is forgotten.
  hide();
  await Promise.all(b.follow(burst({ type: "run", run: RUN, docket: "D-57", revision: 9 })));
  await Promise.all(b.follow({ ...emptyChange(), all: true }));
  assert.equal(asked.length, 3);
  assert.equal(b.run(RUN), undefined);
  assert.equal(b.list("D-57"), undefined);
});

test("reads of one run never come faster than the gap, and one asked for meanwhile runs once after", async () => {
  let t = 0;
  const slept: number[] = [];
  const asked: string[] = [];
  const f: Fetcher = async (path) => {
    asked.push(path);
    return { status: 200, etag: null, body: run({ revision: asked.length }) };
  };
  const b = new RunBook(f, { gap: 1000, now: () => t, sleep: async (ms) => void (slept.push(ms), (t += ms)) });
  await b.readRun(RUN);
  t += 200;
  // Three asks while the next waits out its gap: one read for them all.
  const p = [b.readRun(RUN), b.readRun(RUN), b.readRun(RUN)];
  await Promise.all(p);
  assert.equal(asked.length, 2);
  assert.deepEqual(slept, [800]);
});

test("a command's answer is kept, but never over a newer revision, and a list never drops what a run's own read said", async () => {
  const listPath = "/api/v1/runs?docket=D-57&status=all&limit=200";
  const { b } = book({ [listPath]: () => ({ status: 200, etag: null, body: { runs: [run({ revision: 5 })], next: null } }) });
  b.put(run({ revision: 5, permitted: ["cancel"] }), '"r5"');
  await b.readList("D-57");
  assert.deepEqual(b.run(RUN)?.permitted, ["cancel"], "the list's copy of revision 5 has no permitted list");
  b.put(run({ revision: 7, status: "stopping" }));
  b.put(run({ revision: 6, status: "running" }));
  assert.equal(b.run(RUN)?.revision, 7);
  assert.equal(b.run(RUN)?.permitted, undefined, "a command's answer doesn't say: the detail reads it");
});

// ---- review r1 (round 2) ----

test("r2 item 1: a run shown on its own is forgotten when its view hides, so the next view reads it fresh", async () => {
  // The reviewer's probe: Inspect from the Inbox at revision 5, close it,
  // the run moves on with no view following it, Inspect again.
  let rev = 5;
  let n = 1;
  const asked: { path: string; etag?: string | null }[] = [];
  const quarantined = () =>
    run({ revision: rev, current: n, status: "uncertain", permitted: ["retry", "resolve", "mark_lost"], attempts: [attempt({ attempt: { run: RUN, n }, alias: `D-57/r1.${n}`, phase: "quarantined" })] });
  const b = new RunBook(
    async (path, init = {}) => {
      asked.push({ path, etag: init.etag ?? null });
      return { status: 200, etag: `"r${rev}"`, body: quarantined() };
    },
    { gap: 0 },
  );
  const hide = b.showRun(RUN);
  await b.readRun(RUN);
  hide();
  rev = 9;
  n = 2;
  assert.equal(b.run(RUN), undefined, "nothing followed it once hidden: no old copy, with old actions, is kept");
  b.showRun(RUN);
  await b.readRun(RUN);
  assert.equal(b.run(RUN)?.revision, 9);
  assert.equal(currentAttempt(b.run(RUN)!)?.alias, "D-57/r1.2");
  // A run a shown list holds stays when its detail hides: the list follows it.
  const listPath = "/api/v1/runs?docket=D-57&status=all&limit=200";
  const { b: b2 } = book({ [listPath]: () => ({ status: 200, etag: null, body: { runs: [run()], next: null } }) });
  b2.showList("D-57");
  await b2.readList("D-57");
  b2.showRun(RUN)();
  assert.ok(b2.run(RUN));
});

test("r2 expected_attempt: a command names the attempt shown when its form opened", async () => {
  const r = run({ revision: 7, current: 1 });
  assert.equal(commandBody(r, { action: "mark_lost", reason: "gone" }, "0a".repeat(16), 1).expected_attempt, 1);
  assert.equal("expected_attempt" in commandBody(r, { action: "retry", supersede: false }, "0a".repeat(16), null), false, "a queued run has no attempt to name");
  // r1.1 was replaced by r1.2 while the reason was typed: the hub refuses rather than mark r1.2.
  const h = hub({ status: 409, etag: null, body: { error: { code: "stale_revision", message: "D-57/r1 is on attempt 2 now, not attempt 1. Look again before marking it lost.", retry: "after_change", correlation: "1", revision: 8 } } }, { status: 200, etag: null, body: run({ revision: 8, current: 2, permitted: ["cancel"] }) });
  const out = await sendCommand(h.f, run({ revision: 8, current: 2 }), { action: "mark_lost", reason: "gone" }, "1b".repeat(16), 1);
  assert.equal((h.asked[0].body as Record<string, unknown>).expected_attempt, 1);
  assert.ok(out.kind === "stale");
  assert.equal(out.again, false, "a run on attempt 2 that's running doesn't take mark lost");
});

test("r2 item 3: another Mac's quarantined item offers no actions here, and says where it lives", () => {
  const item = { docket: "S-61", title: "Fix it", kind: "quarantined", run: "a".repeat(32), text: "S-61/r1.1 stalled starting: inspect it, retry it, or mark it lost", actions: ["wh run show S-61/r1", "wh run retry S-61/r1 --supersede", "wh run mark-lost S-61/r1 --reason TEXT"] };
  assert.deepEqual(quarantinedPlace(item, "", "Mac Studio"), { here: true });
  assert.deepEqual(quarantinedPlace(item, "http://studio.local:7437", "Mac Studio"), {
    here: false,
    words: "It's on Mac Studio: wh run show S-61/r1 there, and retry or mark it lost there.",
  });
  // Without its actions, the alias comes from its text.
  assert.deepEqual(quarantinedPlace({ ...item, actions: undefined }, "http://studio.local:7437", "Mac Studio"), {
    here: false,
    words: "It's on Mac Studio: wh run show S-61/r1 there, and retry or mark it lost there.",
  });
});

test("r2 item 3: another Mac's run event reads nothing on this hub", async () => {
  const c = emptyChange();
  addEvent(c, JSON.stringify({ type: "run", run: RUN, docket: "S-61", revision: 4 }), 100, true);
  assert.equal(c.runs.size, 0);
  assert.equal(c.all, false);
  const { b, asked } = book({});
  b.showList("S-61");
  await Promise.all(b.follow(c));
  assert.equal(asked.length, 0);
});

test("r2 nits: past five runs in one burst, the list is read once instead of each run", async () => {
  const listPath = "/api/v1/runs?docket=D-57&status=all&limit=200";
  const ids = Array.from({ length: 30 }, (_, i) => i.toString(16).padStart(32, "0"));
  const { b, asked } = book({
    [listPath]: () => ({ status: 200, etag: null, body: { runs: ids.map((id) => run({ run: id, revision: 1 })), next: null } }),
  });
  b.showList("D-57");
  await b.readList("D-57");
  await Promise.all(b.follow(burst(...ids.map((id) => ({ type: "run", run: id, docket: "D-57", revision: 2 })))));
  assert.deepEqual(
    asked.map((a) => a.path),
    [listPath, listPath],
  );
  // Five or fewer: each alone.
  const { b: b2, asked: asked2 } = book({
    [listPath]: () => ({ status: 200, etag: null, body: { runs: ids.slice(0, 5).map((id) => run({ run: id, revision: 1 })), next: null } }),
    ...Object.fromEntries(ids.slice(0, 5).map((id) => [`/api/v1/runs/${id}`, () => ({ status: 200, etag: null, body: run({ run: id, revision: 2 }) })])),
  });
  b2.showList("D-57");
  await b2.readList("D-57");
  await Promise.all(b2.follow(burst(...ids.slice(0, 5).map((id) => ({ type: "run", run: id, docket: "D-57", revision: 2 })))));
  assert.equal(asked2.filter((a) => a.path.startsWith("/api/v1/runs/")).length, 5);
});

test("r2 nits: a run that comes while a docket's list is first read is read after it", async () => {
  const listPath = "/api/v1/runs?docket=D-57&status=all&limit=200";
  let release: () => void = () => {};
  let reads = 0;
  const b = new RunBook(
    async (path) => {
      assert.equal(path, listPath);
      reads++;
      if (reads === 1) await new Promise<void>((r) => (release = r));
      return { status: 200, etag: null, body: { runs: reads === 1 ? [run()] : [run({ run: "f".repeat(32), alias: "D-57/r2", created_at: "2026-12-12T19:00:00.000Z" }), run()], next: null } };
    },
    { gap: 0 },
  );
  b.showList("D-57");
  const first = b.readList("D-57");
  const during = b.follow(burst({ type: "run", run: "f".repeat(32), docket: "D-57", revision: 1 }));
  release();
  await first;
  await Promise.all(during);
  assert.equal(reads, 2);
  assert.deepEqual(
    b.list("D-57")?.map((r) => r.alias),
    ["D-57/r2", "D-57/r1"],
  );
});

test("r2 nits: Resolve has no default, a command's ID stays while what it sends stays, and its words", async () => {
  const q = run({ status: "uncertain", permitted: ["resolve"], attempts: [attempt({ phase: "quarantined" })] });
  const c = commandFor(q, "resolve");
  assert.deepEqual(c, { action: "resolve", as: null, reason: "" });
  assert.equal(commandReady({ action: "resolve", as: null, reason: "pane closed by hand" }), false, "wh run resolve requires --as");
  assert.equal(commandReady({ action: "resolve", as: "lost", reason: "pane closed by hand" }), true);
  // Labels are sentence case, taken or not.
  assert.equal(actionView(run({ permitted: [] }), "mark_lost").label, "Mark lost");
  assert.equal(actionView(q, "retry").label, "Supersede and retry");
  // The same command again keeps its ID (the hub replays its first answer); any change gets a new one.
  let made = 0;
  const ids = new CommandIds(() => `id${++made}`);
  const r = run({ revision: 5 });
  const lost = { action: "mark_lost" as const, reason: "gone" };
  assert.equal(ids.for(r, lost, 1), "id1");
  assert.equal(ids.for(r, { ...lost }, 1), "id1");
  assert.equal(ids.for(r, { ...lost, reason: "gone for good" }, 1), "id2");
  assert.equal(ids.for(run({ revision: 6 }), { ...lost, reason: "gone for good" }, 1), "id3");
  assert.equal(ids.for(run({ revision: 6 }), { ...lost, reason: "gone for good" }, 2), "id4");
  // A POST that times out: its outcome is unknown, in 30 s's words.
  const timeout = Object.assign(new Error("The operation was aborted due to timeout"), { name: "TimeoutError" });
  const out = await sendCommand(hub(timeout).f, r, lost);
  assert.ok(out.kind === "unknown");
  assert.equal(out.message, "The hub didn't answer in 30 s. It may have gone through: look at D-57/r1 again.");
  // A stale answer whose re-read fails says so, rather than that the run doesn't take it.
  const failed = await sendCommand(hub(stale.response, { status: 503, etag: null, body: { error: { code: "unavailable", message: "The hub can't read runs now." } } }).f, r, lost);
  assert.ok(failed.kind === "stale");
  assert.equal(failed.run, null);
  assert.equal(failed.reread, "The hub can't read runs now.");
});

