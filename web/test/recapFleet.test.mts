// Recap across Macs, as the app says it: each Mac's part, a Mac that's
// missing, and what another Mac counted but doesn't share.
import assert from "node:assert/strict";
import { test } from "node:test";
import { byMac, missingLines, missingWords, moreLines, type Fleet } from "../src/recapFleet.ts";

const count = (n: number) => (n >= 1e9 ? `${(n / 1e9).toFixed(1)}B` : n >= 1e6 ? `${(n / 1e6).toFixed(0)}M` : String(n));
const at = (ms: number) => new Date(ms).toISOString().slice(11, 16);

const fleet = (over: Partial<Fleet> = {}): Fleet => ({
  macs: [
    { node: "mbp", name: "MacBook Pro", me: true, tokens: 10_100_000_000, cost: 4293.12, unpriced: 0, reviews: 144, started: 220, finished: 76, turns: 900 },
    { node: "studio", name: "Mac Studio", me: false, tokens: 169_000_000, cost: 69, unpriced: 0, reviews: 0, started: 36, finished: 9, turns: 1 },
  ],
  missing: [],
  unnamed: [],
  only: null,
  ...over,
});

test("each Mac's tokens and cost, only when more than one Mac's part is in", () => {
  assert.deepEqual(byMac(fleet(), count), [
    { node: "mbp", name: "MacBook Pro", me: true, tokens: "10.1B tokens", cost: "$4,293", reviews: "144 reviews", work: "76 done · 900 turns" },
    { node: "studio", name: "Mac Studio", me: false, tokens: "169M tokens", cost: "$69.00", reviews: "0 reviews", work: "9 done · 1 turn" },
  ]);
  assert.deepEqual(byMac(fleet({ macs: fleet().macs.slice(0, 1) }), count), [], "one Mac: nothing to break down");
  assert.deepEqual(byMac(undefined, count), [], "a hub not in a fleet");
  const unpriced = fleet();
  unpriced.macs[1] = { ...unpriced.macs[1], unpriced: 169_000_000, cost: 0 };
  assert.equal(byMac(unpriced, count)[1].cost, "unpriced", "never $0 for tokens with no price");
});

test("a Mac that's missing is named, asleep with since when, and the totals say whose", () => {
  const heard = Date.UTC(2026, 11, 11, 9, 12);
  const f = fleet({
    macs: fleet().macs.slice(0, 1),
    missing: [{ node: "studio", name: "Mac Studio", why: "asleep", last_heard: heard, words: "Mac Studio's part isn't included: asleep, or off the network (last heard 4 min ago)" }],
    only: "These totals are MacBook Pro's only.",
  });
  assert.deepEqual(missingLines(f, at), ["Mac Studio's part isn't included: asleep since 09:12", "These totals are MacBook Pro's only."]);
  const never = { node: "studio", name: "Mac Studio", why: "asleep", last_heard: null, words: "Mac Studio's part isn't included: asleep, or off the network" };
  assert.equal(missingWords(never, at), never.words, "never heard: the hub's words");
  const older = { node: "studio", name: "Mac Studio", why: "older", words: "Mac Studio's part isn't included: it runs an older Wheelhouse; update it to include its part" };
  assert.equal(missingWords(older, at), older.words);
  assert.deepEqual(missingLines(fleet(), at), [], "every Mac's part in: nothing to say");
  assert.deepEqual(missingLines(undefined, at), []);
});

test("what another Mac counted but doesn't share, under each list", () => {
  const f = fleet({ unnamed: [{ node: "studio", name: "Mac Studio", prs: { merged: 12, open: 0, closed: 1, all: 13 }, done: 2, builds: 0, decisions: 1 }] });
  assert.deepEqual(moreLines(f, "merged"), ["… and 12 more on Mac Studio, not shared"]);
  assert.deepEqual(moreLines(f, "open"), []);
  assert.deepEqual(moreLines(f, "closed"), ["… and 1 more on Mac Studio, not shared"]);
  assert.deepEqual(moreLines(f, "done"), ["… and 2 more on Mac Studio, not shared"]);
  assert.deepEqual(moreLines(f, "builds"), []);
  assert.deepEqual(moreLines(f, "decisions"), ["… and 1 more on Mac Studio, not shared"]);
  assert.deepEqual(moreLines(undefined, "done"), []);
});
