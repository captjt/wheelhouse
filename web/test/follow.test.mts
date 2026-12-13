// Which of the hub's events each of the app's reads follows (src/follow.ts):
// an open docket fetches again for its own events, never another docket's;
// the recap for none; the hub's state for all of them. And `share`, which
// keeps what didn't change the same object.
import assert from "node:assert/strict";
import { test } from "node:test";
import { addEvent, affects, cursorOf, emptyChange, foldPage, foldState, isEmpty, lastSeq, liveKey, memoryDeps, merge, share, stateDeps, type Change, type Cursored, type Deps, type StateLike } from "../src/follow.ts";

/** The change a burst of events makes. */
const burst = (...events: unknown[]): Change => {
  const c = emptyChange();
  events.forEach((e, i) => addEvent(c, typeof e === "string" ? e : JSON.stringify(e), 100 + i));
  return c;
};

const state: Deps = "any";
const d1: Deps = { docket: "D-1" };
const d1ViaState: Deps = { docket: "D-1", live: false };
const recap: Deps = "none";

test("a docket's page follows its own events, not another docket's", () => {
  for (const type of ["docket", "turn", "needs", "build", "review"]) {
    assert.ok(affects(d1, burst({ type, docket: "D-1" })), `${type} on D-1`);
    assert.ok(!affects(d1, burst({ type, docket: "D-2" })), `${type} on D-2`);
    assert.ok(affects(state, burst({ type, docket: "D-2" })), `the state, for ${type} on D-2`);
  }
  // Many dockets in one burst: only if it's among them.
  assert.ok(affects(d1, burst({ type: "docket", docket: "D-2" }, { type: "turn", docket: "D-1" })));
  assert.ok(!affects(d1, burst({ type: "docket", docket: "D-2" }, { type: "turn", docket: "D-3" })));
});

test("live: by the list when the event has one, else anyone's", () => {
  assert.ok(affects(d1, burst({ type: "live" })), "no list: it could be D-1's");
  assert.ok(affects(d1, burst({ type: "live", dockets: ["D-3", "D-1"] })));
  assert.ok(!affects(d1, burst({ type: "live", dockets: ["D-3"] })));
  assert.ok(affects(state, burst({ type: "live", dockets: [] })), "the state follows every live event");
  // A page that follows live states through the hub's state skips the unlisted ones, not its own.
  assert.ok(!affects(d1ViaState, burst({ type: "live" })));
  assert.ok(affects(d1ViaState, burst({ type: "live", dockets: ["D-1"] })));
});

test("what can't be placed reaches every docket", () => {
  assert.ok(affects(d1, burst({ type: "docket" })), "a docket event without a docket");
  assert.ok(affects(d1, burst({ type: "review" })), "a review without a docket");
  assert.ok(affects(d1, burst({ type: "team" })));
  assert.ok(affects(d1, burst({ type: "something-new", docket: "D-9" })), "a type it doesn't know");
  assert.ok(affects(d1, burst("not json")));
  assert.ok(affects(d1, burst("[1,2]")));
  assert.ok(affects(d1, burst("null")));
});

test("messages and notifications are the state's, unless they name the docket", () => {
  assert.ok(!affects(d1, burst({ type: "message", id: 4, to: "me" })));
  assert.ok(affects(state, burst({ type: "message", id: 4, to: "me" })));
  assert.ok(!affects(d1, burst({ type: "notify", kind: "message", docket: null })));
  assert.ok(affects(d1, burst({ type: "notify", kind: "blocked", docket: "D-1" })));
});

test("the recap follows no events; a refresh reaches everything", () => {
  for (const ev of [{ type: "docket", docket: "D-1" }, { type: "live" }, { type: "team" }, "garbage"]) assert.ok(!affects(recap, burst(ev)));
  const reconnect = merge(emptyChange(), { ...emptyChange(5), all: true });
  assert.ok(!affects(recap, reconnect), "a reconnect fetches what follows events");
  assert.ok(affects(d1, reconnect) && affects(state, reconnect));
  const refresh = { ...emptyChange(5), refresh: true };
  for (const deps of [recap, d1, state, d1ViaState, () => false] as Deps[]) assert.ok(affects(deps, refresh));
});

test("nothing changed, nothing fetches", () => {
  assert.ok(isEmpty(emptyChange()));
  for (const deps of [recap, d1, state] as Deps[]) assert.ok(!affects(deps, emptyChange()));
});

test("a read can decide for itself", () => {
  const memory: Deps = (c) => c.anyDocket || c.dockets.has("D-359");
  assert.ok(affects(memory, burst({ type: "docket", docket: "D-359" })));
  assert.ok(!affects(memory, burst({ type: "docket", docket: "D-1" })));
  assert.ok(affects(memory, burst({ type: "docket" })), "what can't be placed, still");
});

test("a burst remembers when its last event came, so a read begun after it can skip it", () => {
  const c = burst({ type: "docket", docket: "D-1" }, { type: "docket", docket: "D-1" }, { type: "live" });
  assert.equal(c.at, 102);
  const m = merge(emptyChange(), c);
  merge(m, burst({ type: "team" }));
  assert.equal(m.at, 102);
  assert.ok(m.anyDocket && m.live && m.dockets.has("D-1") && m.types.has("team"));
});

test("share keeps what didn't change the same object", () => {
  const before = { dockets: [{ id: "D-1", live: { state: "working" }, n: 1 }, { id: "D-2", live: null, n: 2 }], owner: "jt" };
  const same = JSON.parse(JSON.stringify(before));
  assert.equal(share(before, same), before, "all equal: the old one");

  const after = JSON.parse(JSON.stringify(before));
  after.dockets[0].live.state = "blocked";
  const s = share(before, after);
  assert.notEqual(s, before);
  assert.deepEqual(s, after);
  assert.notEqual(s.dockets[0], before.dockets[0]);
  assert.equal(s.dockets[1], before.dockets[1], "the docket that didn't change");

  // Reordered (a docket moved to the top): matched by id, kept.
  const moved = { ...JSON.parse(JSON.stringify(before)), dockets: [JSON.parse(JSON.stringify(before.dockets[1])), JSON.parse(JSON.stringify(before.dockets[0]))] };
  const m = share(before, moved);
  assert.equal(m.dockets[0], before.dockets[1]);
  assert.equal(m.dockets[1], before.dockets[0]);
  assert.notEqual(m.dockets, before.dockets);

  // An entry appended: the others are kept, by seq.
  const page = { entries: [{ seq: 1, body: "a" }, { seq: 2, body: "b" }] };
  const more = share(page, { entries: [{ seq: 1, body: "a" }, { seq: 2, body: "b" }, { seq: 3, body: "c" }] });
  assert.equal(more.entries[0], page.entries[0]);
  assert.equal(more.entries[1], page.entries[1]);
  assert.equal(more.entries.length, 3);
});

test("share: a field gone, added or changed in kind is a change", () => {
  const a = { x: 1, y: { z: 2 } };
  assert.deepEqual(share(a, { x: 1 }), { x: 1 });
  assert.deepEqual(share(a, { x: 1, y: { z: 2 }, w: 3 }), { x: 1, y: { z: 2 }, w: 3 });
  assert.deepEqual(share(a, { x: 1, y: [2] }), { x: 1, y: [2] });
  assert.deepEqual(share({ v: [1, 2] }, { v: { 0: 1, 1: 2 } }), { v: { 0: 1, 1: 2 } });
  assert.deepEqual(share({ v: undefined }, { w: undefined }), { w: undefined });
  // Duplicate ids: matched by place, never by a key that isn't one.
  const dup = [{ id: "a", n: 1 }, { id: "a", n: 2 }];
  assert.deepEqual(share(dup, [{ id: "a", n: 2 }, { id: "a", n: 1 }]), [{ id: "a", n: 2 }, { id: "a", n: 1 }]);
  assert.equal(share(null, 5), 5);
  assert.equal(share({ a: 1 }, null), null);
});

test("liveKey: what the state and a docket's page both say of its live state", () => {
  const fromState = { id: "D-1", live: { state: "working" }, lead: "b1", agents: [{ block: "b1", on: true, live: { state: "working" }, addr: "x" }] };
  const page = { ...fromState, entries: 9, agents: [...fromState.agents, { block: "b0", on: false, live: null, addr: null }] };
  assert.equal(liveKey(fromState), liveKey(page), "the page's agents that left aren't in the state's");
  assert.notEqual(liveKey(fromState), liveKey({ ...page, live: { state: "blocked" } }));
  assert.equal(liveKey(undefined), "");
  assert.equal(liveKey({}), liveKey({ live: null, lead: null, agents: [] }));
});

// ---- a docket's page, a part at a time (`?after=`) ----

const entry = (seq: number) => ({ seq, kind: "note", body: `#${seq}` });
type Page = { docket: { id: string; updated_at: string }; verify: { ok: boolean }; entries: { seq: number; kind: string; body: string }[]; head: number; after?: number };
const pageOf = (seqs: number[], extra: Partial<Page> = {}): Page => ({ docket: { id: "D-1", updated_at: "t0" }, verify: { ok: true }, entries: seqs.map(entry), head: seqs.length ? seqs[seqs.length - 1] : 0, ...extra });

test("lastSeq: the last entry held", () => {
  assert.equal(lastSeq(pageOf([1, 2, 3])), 3);
  assert.equal(lastSeq(pageOf([])), null);
  assert.equal(lastSeq(null), null);
});

test("an answer to the ask appends, keeping the entries held", () => {
  const held = foldPage(null, pageOf([1, 2, 3]), null);
  const got = { ...pageOf([4, 5]), docket: { id: "D-1", updated_at: "t1" }, after: 3 };
  const next = foldPage(held, got, 3);
  assert.deepEqual(next.entries.map((e) => e.seq), [1, 2, 3, 4, 5]);
  assert.equal(next.entries[0], held.entries[0], "an entry held is the same object");
  assert.equal(next.entries[2], held.entries[2]);
  assert.equal(next.docket.updated_at, "t1", "the rest is the new page's");
  assert.equal(next.verify, held.verify, "and what didn't change is kept");
  assert.equal(next.head, 5);
  assert.ok(!("after" in next), "the page held has no `after`");
});

test("an empty append changes nothing: the page held, the same object", () => {
  const held = foldPage(null, pageOf([1, 2, 3]), null);
  const next = foldPage(held, { ...pageOf([]), head: 3, after: 3 }, 3);
  assert.equal(next, held);
  assert.equal(next.entries, held.entries);
});

test("an answer to another ask, or a whole page, replaces what's held", () => {
  const held = foldPage(null, pageOf([1, 2, 3]), null);
  // Not this ask's answer: taken whole.
  const mismatch = foldPage(held, { ...pageOf([5, 6]), after: 4 }, 3);
  assert.deepEqual(mismatch.entries.map((e) => e.seq), [5, 6]);
  // No `after`: a hub that doesn't page, or one that ignored the ask (past its head): whole.
  const whole = foldPage(held, pageOf([1, 2, 3, 4]), 3);
  assert.deepEqual(whole.entries.map((e) => e.seq), [1, 2, 3, 4]);
  assert.equal(whole.entries[1], held.entries[1], "whole, but what didn't change is kept");
  // A head behind what's held: the record isn't the one held (a fresh hub, a restored copy): whole.
  const behind = foldPage(held, { ...pageOf([]), head: 2, after: 3 }, 3);
  assert.deepEqual(behind.entries, []);
  // Asked whole: whole.
  assert.deepEqual(foldPage(held, pageOf([9]), null).entries.map((e) => e.seq), [9]);
});

test("an append never repeats an entry held", () => {
  const held = foldPage(null, pageOf([1, 2, 3]), null);
  const next = foldPage(held, { ...pageOf([3, 4]), after: 3 }, 3);
  assert.deepEqual(next.entries.map((e) => e.seq), [1, 2, 3, 4]);
});

test("Memory follows its repos' memory dockets and a docket it doesn't know yet, not others' work", () => {
  const follows = memoryDeps([
    { id: "D-1", protocol: "agent", title: "Fix the build" },
    { id: "D-2", protocol: "none", title: "Memory: o/api" },
  ]);
  assert.equal(affects(follows, burst({ type: "docket", docket: "D-2" })), true, "a memory kept");
  assert.equal(affects(follows, burst({ type: "docket", docket: "D-1" }, { type: "turn", docket: "D-1" })), false, "another docket's work");
  assert.equal(affects(follows, burst({ type: "docket", docket: "D-9" })), true, "a repo's first memory opens its docket");
  assert.equal(affects(follows, burst({ type: "team" })), true);
  assert.equal(affects(follows, burst({ type: "resync" })), true, "fell behind: everything");
  assert.equal(affects(follows, burst({ type: "live" })), false);
});

// ---- the hub's state, by what changed (src/listing.rs) ----

type St = Cursored & { review?: unknown; owner?: string; dockets: { id: string; title: string }[] };
const row = (id: string, title = id) => ({ id, title });

test("a delta lays only what changed over the state held, and keeps the rest the same objects", () => {
  const held = foldState<St>(null, { cursor: "e.1", owner: "you", review: { prs: [] }, dockets: [row("D-3"), row("D-2"), row("D-1")] })!;
  assert.equal(cursorOf(held), "e.1");
  // Nothing changed: the same object.
  assert.equal(foldState<St>(held, { cursor: "e.1", delta: true, dockets: [] }), held);
  // One row and Review moved.
  const next = foldState<St>(held, { cursor: "e.2", delta: true, review: { prs: [1] }, dockets: [row("D-2", "Renamed")] })!;
  assert.deepEqual(next, { cursor: "e.2", owner: "you", review: { prs: [1] }, dockets: [row("D-3"), row("D-2", "Renamed"), row("D-1")] });
  assert.equal(next.dockets[0], held.dockets[0], "an unchanged row is the same object");
  assert.equal(next.dockets[2], held.dockets[2]);
  assert.ok(!("delta" in next) && !("ids" in next));
  // One came, one went: the order is the hub's.
  const moved = foldState<St>(next, { cursor: "e.3", delta: true, ids: ["D-4", "D-3", "D-1"], dockets: [row("D-4")] })!;
  assert.deepEqual(moved.dockets.map((d) => d.id), ["D-4", "D-3", "D-1"]);
  assert.equal(moved.review, next.review);
});

test("the whole state, or a delta over nothing it can place, isn't folded", () => {
  const held = foldState<St>(null, { cursor: "e.5", owner: "you", dockets: [row("D-1")] })!;
  // The whole state again (the hub restarted): taken as it is.
  const whole = foldState<St>(held, { cursor: "f.1", owner: "you", dockets: [row("D-2"), row("D-1")] })!;
  assert.deepEqual(whole.dockets.map((d) => d.id), ["D-2", "D-1"]);
  assert.equal(whole.dockets[1], held.dockets[0]);
  // A delta with nothing held, or naming a docket held nowhere: read it whole.
  assert.equal(foldState<St>(null, { cursor: "e.6", delta: true, dockets: [] }), null);
  assert.equal(foldState<St>(held, { cursor: "e.6", delta: true, ids: ["D-9", "D-1"], dockets: [] }), null);
  assert.equal(cursorOf(null), null);
  assert.equal(cursorOf({ cursor: "" }), null);
});

// The owner API's `run` event (docs/fleet-v2.md §9.2): only the views of
// runs read again for it (src/runs.ts).
const RUN = "7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c";

test("a run event names its run for the views of runs, and makes nothing else read again", () => {
  const c = burst({ type: "run", run: RUN, docket: "D-57", revision: 4 }, { type: "run", run: RUN, docket: "D-57", revision: 6 });
  assert.equal(c.all, false, "before, a run event read as anything: every read fetched again");
  assert.deepEqual([...c.runs], [[RUN, { docket: "D-57", revision: 6 }]]);
  assert.equal(affects(state, c), false, "the hub's state doesn't read again for a run's revision");
  assert.equal(affects({ docket: "D-57" }, c), false, "nor its docket's page");
  assert.equal(
    affects((x) => x.runs.size > 0, c),
    true,
    "a view of runs does",
  );
  // With a docket's own event in the same burst, its page reads as before.
  assert.equal(affects({ docket: "D-57" }, burst({ type: "run", run: RUN, docket: "D-57", revision: 7 }, { type: "docket", docket: "D-57" })), true);
  // A run event it can't read is anything.
  assert.equal(burst({ type: "run", docket: "D-57" }).all, true);
  // Two bursts merged keep each run's newest revision.
  const m = merge(burst({ type: "run", run: RUN, docket: "D-57", revision: 9 }), burst({ type: "run", run: RUN, docket: "D-57", revision: 8 }));
  assert.equal(m.runs.get(RUN)?.revision, 9);
});

test("r2 item 2: the hub's state reads again for a run its attention names, and for a run on a docket whose pen is away", () => {
  const held: StateLike = {
    attention: [{ run: RUN }],
    dockets: [
      { id: "D-57", written_here: true, writer: "mbp" },
      { id: "D-61", written_here: false, writer: "studio" },
    ],
  };
  const hub = stateDeps(() => held);
  // Mark lost or Retry from anywhere takes its item away: the run's revision says so.
  assert.equal(affects(hub, burst({ type: "run", run: RUN, docket: "D-57", revision: 9 })), true);
  // With the pen away, a quarantine's record entries wait and send no docket event.
  assert.equal(affects(hub, burst({ type: "run", run: "b".repeat(32), docket: "D-61", revision: 6 })), true);
  // Any other run's revision: no read of the state.
  assert.equal(affects(hub, burst({ type: "run", run: "c".repeat(32), docket: "D-57", revision: 2 })), false);
  // Every other event, as before.
  assert.equal(affects(hub, burst({ type: "docket", docket: "D-57" })), true);
  assert.equal(affects(hub, { ...emptyChange(), all: true }), true);
  assert.equal(affects(stateDeps(() => null), burst({ type: "run", run: RUN, docket: "D-57", revision: 9 })), false);
});

