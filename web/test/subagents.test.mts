// Pure helpers for the Subagents view (src/subagents-data.ts) and subagent entries
// in the phone activity feed (src/feed.ts).
import assert from "node:assert/strict";
import { test } from "node:test";
import type { EntryView } from "../src/api.ts";
import { feedBlocks, feedEntries, inView, NO_FILTER } from "../src/feed.ts";
import {
  agentKey,
  callerName,
  earlierLabel,
  formatTokens,
  groupAgents,
  plural,
  summaryText,
  trimmed,
  visibleAgents,
  type Agent,
  type Sub,
} from "../src/subagents-data.ts";

const makeSub = (id: string, more: Partial<Sub> = {}): Sub => ({
  id,
  name: "research",
  state: "done",
  depth: 1,
  ...more,
});

const makeAgent = (more: Partial<Agent> = {}): Agent => ({
  app: "claude",
  label: "lead",
  round: null,
  session: "sess-1",
  cwd: "~/acme",
  subagents: [],
  ...more,
});

test("formatTokens rounds thousands, formats millions, and hides zero or empty", () => {
  assert.equal(formatTokens(undefined), "");
  assert.equal(formatTokens(null), "");
  assert.equal(formatTokens(0), "");
  assert.equal(formatTokens(950), "950");
  assert.equal(formatTokens(1000), "1k");
  assert.equal(formatTokens(1900), "2k");
  assert.equal(formatTokens(12_400), "12k");
  assert.equal(formatTokens(1_500_000), "1.5M");
});

test("visibleAgents keeps subagents and Pi tracking notes, hiding plain empty agents", () => {
  const withSub = makeAgent({ session: "s1", subagents: [makeSub("a")] });
  const piNote = makeAgent({
    app: "pi",
    label: "pi-lead",
    session: "s2",
    tracking: "extension",
    tracking_note: "Pi doesn't record subagents natively unless an extension logs them.",
    subagents: [],
  });
  const emptyPlain = makeAgent({ app: "codex", label: "codex", session: "s3", subagents: [] });
  const blankNote = makeAgent({ app: "pi", session: "s4", tracking_note: "   ", subagents: [] });
  assert.deepEqual(
    visibleAgents([withSub, piNote, emptyPlain, blankNote]).map((a) => a.session),
    ["s1", "s2"],
  );
});

test("groupAgents groups by review round and keeps order", () => {
  const r2a = makeAgent({ session: "s-r2a", round: 2, subagents: [makeSub("a")] });
  const r2b = makeAgent({ session: "s-r2b", round: 2, subagents: [makeSub("b")] });
  const r1 = makeAgent({ session: "s-r1", round: 1, subagents: [makeSub("c")] });
  const now = makeAgent({ session: "s-now", round: null, subagents: [makeSub("d")] });
  const groups = groupAgents([r2a, r2b, r1, now]);
  assert.deepEqual(
    groups.map((g) => [g.key, g.round, g.agents.map((a) => a.session)]),
    [
      ["r2", 2, ["s-r2a", "s-r2b"]],
      ["r1", 1, ["s-r1"]],
      ["now", null, ["s-now"]],
    ],
  );
});

test("callerName resolves direct child to agent label, nested child to parent subagent name, and falls back to parent id", () => {
  const root = makeSub("root-1", { name: "Queue Auditor", depth: 1, parent: "sess-1" });
  const child = makeSub("kid-2", { name: "Lock Auditor", depth: 2, parent: "root-1" });
  const grandchild = makeSub("grand-3", { name: "Leaf Check", depth: 3, parent: "kid-2" });
  const orphan = makeSub("orph-4", { name: "Orphan", depth: 2, parent: "missing-parent" });
  const agent = makeAgent({ label: "s145-lead", subagents: [root, child, grandchild, orphan] });

  assert.equal(callerName(agent, root), "s145-lead");
  assert.equal(callerName(agent, child), "Queue Auditor");
  assert.equal(callerName(agent, grandchild), "Lock Auditor");
  assert.equal(callerName(agent, orphan), "missing-parent");
});

test("plural, summaryText, earlierLabel, and trimmed handle singular, plural, and empty cases", () => {
  assert.equal(plural(1, "subagent"), "1 subagent");
  assert.equal(plural(2, "subagent"), "2 subagents");
  assert.equal(plural(1, "earlier round"), "1 earlier round");
  assert.equal(plural(3, "earlier round"), "3 earlier rounds");

  assert.equal(earlierLabel(false, 1, 1), "Show 1 earlier round · 1 subagent");
  assert.equal(earlierLabel(false, 2, 5), "Show 2 earlier rounds · 5 subagents");
  assert.equal(earlierLabel(true, 2, 5), "Show the latest only");

  assert.equal(summaryText({ running: 0, total: 0, tokens: 0 }), "");
  assert.equal(summaryText({ running: 0, total: 3, tokens: 1900 }), "3 in all · 2k tokens");
  assert.equal(summaryText({ running: 1, total: 3, tokens: 0 }), "1 running · 3 in all");

  assert.equal(trimmed("  hello  "), "hello");
  assert.equal(trimmed("   "), null);
  assert.equal(trimmed(null), null);
});

test("agentKey handles sessioned agents, rounds, and anonymous remote workers", () => {
  assert.equal(agentKey(makeAgent({ session: "sess-1", round: null })), "sess-1");
  assert.equal(agentKey(makeAgent({ session: "sess-1", round: 2 })), "sess-1:r2");
  assert.equal(agentKey(makeAgent({ app: "codex", label: "mbp-build", session: null, worker: "mbp", round: null })), "codex:mbp-build:mbp:now");
  assert.equal(agentKey(makeAgent({ app: "claude", label: "reviewer", session: "", worker: null, round: 1 })), "claude:reviewer:local:1");
});

test("feed key moments exclude subagents entries while everything includes them", () => {
  const subEntry: EntryView = {
    seq: 1,
    id: "sha256:sub1",
    chain: "",
    kind: "subagents",
    at: "2026-12-20T10:00:00Z",
    actor: { type: "hub", id: "hub@studio" },
    body: "2 subagents finished",
    data: { app: "claude", label: "lead", block: "b1", subagents: [] },
    mark: "witnessed",
  };
  const noteEntry: EntryView = {
    seq: 2,
    id: "sha256:note1",
    chain: "",
    kind: "note",
    at: "2026-12-20T10:01:00Z",
    actor: { type: "person", id: "dana" },
    body: "Ready for review",
    data: null,
    mark: "said",
  };
  const all = [subEntry, noteEntry];
  const blocks = feedBlocks(all);
  const names = new Map([["b1", "lead"]]);

  assert.equal(inView(subEntry, "key"), false);
  assert.equal(inView(subEntry, "all"), true);
  assert.deepEqual(feedEntries(all, { ...NO_FILTER, view: "key" }, blocks, names), [noteEntry]);
  assert.deepEqual(feedEntries(all, { ...NO_FILTER, view: "all" }, blocks, names), [subEntry, noteEntry]);
});
