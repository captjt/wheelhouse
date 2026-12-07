// Traffic: folding the hub's answers, windows, edges, waiting counts, timing, names.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  addressesOf,
  appsOf,
  edgesOf,
  fold,
  fromMessage,
  fromPrompt,
  keyOf,
  medianDelivery,
  nameOf,
  phaseOf,
  prune,
  replayGaps,
  shows,
  span,
  timing,
  waitingBy,
  type Item,
  type TrafficAnswer,
  type TrafficMessage,
  type TrafficPrompt,
} from "../src/traffic-data.ts";

const T0 = Date.parse("2026-12-07T17:00:00.000Z");
const iso = (ms: number) => new Date(ms).toISOString();

function m(id: number, over: Partial<TrafficMessage> = {}): TrafficMessage {
  return {
    id,
    docket: "D-1",
    from: "s/lead",
    from_block: "block:lead",
    to: "s/worker",
    to_block: "block:worker",
    excerpt: `message ${id}`,
    size: 9,
    status: "queued",
    created_at: iso(T0 + id * 1000),
    updated_at: iso(T0 + id * 1000),
    ...over,
  };
}
const p = (id: number, over: Partial<TrafficPrompt> = {}): TrafficPrompt => ({ id, docket: "D-1", to_block: "block:worker", excerpt: "run it", size: 6, status: "queued", created_at: iso(T0 + id * 1000), ...over });
const answer = (messages: TrafficMessage[], prompts: TrafficPrompt[] = [], whole = false): TrafficAnswer => ({ now: iso(T0), since: iso(T0 - 3600e3), cursor: iso(T0), whole, messages, prompts });

test("a node is its pane's block, else you, Wheelhouse, or the address", () => {
  assert.equal(keyOf("s/lead", "block:lead"), "block:lead");
  assert.equal(keyOf("me", null), "me");
  assert.equal(keyOf("wheelhouse"), "wheelhouse");
  assert.equal(keyOf("@D-12"), "@D-12");
});

test("a whole read arrives nothing; what comes after does, and status changes are moves", () => {
  const held = new Map<string, Item>();
  const first = fold(held, answer([m(1), m(2, { status: "delivered" })], [p(1)], true), true);
  assert.equal(first.arrived.length, 0);
  assert.equal(first.changed, true);
  assert.equal(held.size, 3);

  const next = fold(held, answer([m(1, { status: "delivered", updated_at: iso(T0 + 5000) }), m(3)], [p(1)]), false);
  assert.deepEqual(next.arrived.map((i) => i.uid), ["m3"]);
  assert.deepEqual(next.moved.map((x) => [x.item.uid, x.was, x.item.status]), [["m1", "queued", "delivered"]]);
});

test("a row that comes again unchanged changes nothing", () => {
  const held = new Map<string, Item>();
  fold(held, answer([m(1)]), true);
  const again = fold(held, answer([m(1)]), false);
  assert.equal(again.changed, false);
  assert.equal(again.arrived.length + again.moved.length, 0);
});

test("phases: in flight, landed, failed, or elsewhere (a teammate's hub has it)", () => {
  assert.deepEqual(["queued", "open", "waiting", "sending"].map(phaseOf), ["flight", "flight", "flight", "flight"]);
  assert.deepEqual(["delivered", "read", "answered", "done", "sent"].map(phaseOf), ["landed", "landed", "landed", "landed", "landed"]);
  assert.deepEqual(["failed", "dropped", "cancelled"].map(phaseOf), ["failed", "failed", "failed"]);
  assert.equal(phaseOf("remote"), "elsewhere");
});

test("the window shows what was sent in it and whatever is still in flight; prompts only when asked", () => {
  const now = T0 + 7200e3;
  const old = fromMessage(m(1, { status: "delivered" }));
  const oldWaiting = fromMessage(m(2));
  const fresh = fromMessage(m(3, { created_at: iso(now - 1000), status: "delivered" }));
  assert.equal(shows(old, now, 3600e3, true), false);
  assert.equal(shows(oldWaiting, now, 3600e3, true), true);
  assert.equal(shows(fresh, now, 3600e3, true), true);
  const held = new Map<string, Item>();
  fold(held, answer([], [p(9, { created_at: iso(now) })]), true);
  const prompt = held.get("p9")!;
  assert.equal(shows(prompt, now, 3600e3, true), true);
  assert.equal(shows(prompt, now, 3600e3, false), false);
});

test("edges count both ways as one line; waiting counts go to the receiver", () => {
  const items = [m(1), m(2, { from: "s/worker", from_block: "block:worker", to: "s/lead", to_block: "block:lead", status: "delivered" }), m(3, { to: "me", to_block: null, status: "open" })].map(fromMessage);
  const edges = edgesOf(items);
  const pair = edges.find((e) => e.key === "block:lead|block:worker")!;
  assert.equal(pair.n, 2);
  assert.equal(edges.length, 2);
  const w = waitingBy(items);
  assert.equal(w.get("block:worker"), 1);
  assert.equal(w.get("me"), 1);
  assert.equal(w.get("block:lead"), undefined);
});

test("the median time to delivery counts delivered messages only", () => {
  const d = (id: number, took: number) => fromMessage(m(id, { status: "delivered", updated_at: iso(T0 + id * 1000 + took) }));
  assert.equal(medianDelivery([d(1, 100), d(2, 300), d(3, 2000)]), 300);
  assert.equal(medianDelivery([d(1, 100), d(2, 300)]), 200);
  assert.equal(medianDelivery([fromMessage(m(4))]), null);
});

test("spans and timing read the way people say them", () => {
  assert.deepEqual([span(340), span(2100), span(4 * 60e3), span(1.5 * 3600e3), span(NaN)], ["340 ms", "2.1 s", "4 min", "1.5 h", ""]);
  const waiting = fromMessage(m(1));
  assert.equal(timing(waiting, waiting.created + 90e3), "waiting 2 min");
  const done = fromMessage(m(2, { status: "delivered", updated_at: iso(T0 + 2000 + 900) }));
  assert.equal(timing(done, T0), "in after 900 ms");
  assert.equal(timing(fromMessage(m(3, { status: "failed" })), T0), "");
});

test("names: the address agents used, else the live pane's, else the block's tail", () => {
  const items = [m(1), m(2, { to: "s/worker-renamed", updated_at: iso(T0 + 9000), created_at: iso(T0 + 9000) })].map(fromMessage);
  const addrs = addressesOf(items);
  assert.equal(addrs.get("block:worker"), "s/worker-renamed");
  assert.equal(nameOf("block:worker", addrs.get("block:worker"), undefined), "s/worker-renamed");
  assert.equal(nameOf("block:x", undefined, { block: "block:x", rex_session: "guardian", pane: "lead" }), "guardian/lead");
  assert.equal(nameOf("herdr:t2n", undefined, { block: "herdr:t2n", pane: "audit-lead" }), "audit-lead");
  assert.equal(nameOf("block:01a2516b-89f2", undefined, undefined), "01a2516b");
  assert.equal(nameOf("me", undefined, undefined), "You");
  // @D-12 rows (only teammates' agents) never name a pane.
  assert.equal(addressesOf([fromMessage(m(5, { to: "@D-1", to_block: null }))]).has("@D-1"), false);
});

test("apps come from the rows when the pane is gone", () => {
  const apps = appsOf([fromMessage(m(1, { from_app: "claude-code", to_app: "codex" }))]);
  assert.equal(apps.get("block:lead"), "claude-code");
  assert.equal(apps.get("block:worker"), "codex");
});

test("replay squeezes the gaps between sends, within bounds", () => {
  const items = [m(1), m(2), m(400)].map(fromMessage);
  const gaps = replayGaps(items, 40, 120, 1400);
  assert.deepEqual(gaps, [0, 120, 1400]);
});

test("prompts come whole: a waiting one missing from an answer was taken back; a done one just left the window", () => {
  const held = new Map<string, Item>();
  fold(held, answer([], [p(1), p(2, { status: "sent", sent_at: iso(T0 + 3000) })], true), true);
  const r = fold(held, answer([], []), false);
  assert.deepEqual(r.moved.map((x) => [x.item.uid, x.was, x.item.status]), [["p1", "queued", "cancelled"]]);
  assert.equal(phaseOf(held.get("p1")!.status), "failed");
  assert.equal(held.has("p2"), false);
  // Sent since the cursor, though older than the window: it comes, and moves.
  const again = new Map<string, Item>([["p3", fromPrompt(p(3))]]);
  const s = fold(again, answer([], [p(3, { status: "sent", sent_at: iso(T0 + 9000) })]), false);
  assert.deepEqual(s.moved.map((x) => x.item.status), ["sent"]);
});

test("prune forgets what's done and out of the window, never what's in flight", () => {
  const held = new Map<string, Item>();
  fold(held, answer([m(1, { status: "delivered" }), m(2), m(50, { status: "delivered" })], [], true), true);
  const now = T0 + 60_000;
  assert.equal(prune(held, now, 30_000), 1);
  assert.deepEqual([...held.keys()].sort(), ["m2", "m50"]);
});
