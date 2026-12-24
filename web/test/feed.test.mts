// A docket's activity on a phone (src/feed.ts): what each filter keeps, the
// days, the agents' tallies, and what a row says of a long entry.
import assert from "node:assert/strict";
import { test } from "node:test";
import type { DocketAgent, EntryView } from "../src/api.ts";
import { DAY_H, dayLabel, feedAgents, feedBlocks, feedDays, feedEntries, feedPlan, inView, lastAt, marked, NO_FILTER, previewOf, ROW_H, type FeedFilter } from "../src/feed.ts";

let n = 0;
const entry = (kind: string, more: Partial<EntryView> = {}): EntryView => {
  n += 1;
  return { seq: n, id: `sha256:${n}`, chain: "", kind, at: new Date(2026, 11, 12, 9, n).toISOString(), actor: { type: "hub", id: "hub@studio" }, body: "", data: null, mark: "said", ...more } as EntryView;
};
const person = { type: "person", id: "jordan" };
const agent = (block: string) => ({ type: "agent", id: "claude-code@studio", block });
const names = new Map([["b1", "lead"], ["b2", "m3-h-mac"]]);

const prompt = entry("note", { actor: person, body: "Build the scheduler", data: { via: "prompt", block: "b1" } });
const relayedPrompt = entry("note", { actor: person, body: "from the other Mac", data: { via: "prompt", from: "fleet", block: "b1" } });
const turn = entry("turn", { body: "The scheduler works", data: { block: "b2" } });
const peer = entry("note", { actor: agent("b1"), body: "take the fold", data: { message: 4, to: "wheelhouse/m3-h-mac" } });
const toMe = entry("note", { actor: agent("b1"), body: "it's live", data: { message: 5, to: "me" } });
const noted = entry("note", { actor: agent("b1"), body: "M0 merged" });
const joined = entry("claim", { data: { source: "join", block: "b2" } });
const leaving = entry("claim", { data: { source: "leave", block: "b2" } });
const question = entry("question", { actor: agent("b2"), body: "Which first?", data: { message: 6, to: "me", options: ["A"] } });
const answer = entry("decision", { actor: person, body: "A", data: { replies_to: 6, choice: "A", answers: question.id } });
const file = entry("artifact", { actor: agent("b1"), body: "Runbook", data: { name: "RUNBOOK.md" } });
const all = [prompt, relayedPrompt, turn, peer, toMe, noted, joined, leaving, question, answer, file];
const kept = (f: Partial<FeedFilter>) => feedEntries(all, { ...NO_FILTER, ...f }, feedBlocks(all), names);

test("key moments leave out turns, prompts, joins and agents' talk among themselves", () => {
  assert.deepEqual(kept({ view: "key" }), [toMe, noted, question, answer, file]);
});

test("from people is a person's own words, never another Mac's", () => {
  assert.deepEqual(kept({ view: "you" }), [prompt, answer]);
  assert.equal(inView(relayedPrompt, "you"), false);
});

test("everything leaves out only what the activity draws nothing for", () => {
  assert.deepEqual(kept({}), all.filter((e) => e !== leaving));
});

test("one agent's entries include what it was asked and the answers to its questions", () => {
  assert.deepEqual(kept({ block: "b2" }), [turn, joined, question, answer]);
  assert.deepEqual(kept({ block: "b1", view: "files" }), [file]);
});

test("search takes every word, in the text or the agent's name", () => {
  assert.deepEqual(kept({ find: "scheduler" }), [prompt, turn]);
  assert.deepEqual(kept({ find: "Scheduler mac" }), [turn]);
  assert.deepEqual(kept({ find: "nothing here" }), []);
});

test("days run newest first, and so do the entries in each", () => {
  const a = entry("note", { at: new Date(2026, 11, 12, 23, 50).toISOString() });
  const b = entry("note", { at: new Date(2026, 11, 13, 0, 10).toISOString() });
  const c = entry("note", { at: new Date(2026, 11, 13, 8, 0).toISOString() });
  assert.deepEqual(feedDays([a, b, c]).map((d) => d.entries), [[c, b], [a]]);
  assert.deepEqual(feedDays([]), []);
});

test("a day is named by how near it is", () => {
  const now = new Date(2026, 11, 24, 1, 0);
  assert.equal(dayLabel(new Date(2026, 11, 24, 0, 5).toISOString(), now), "Today");
  assert.equal(dayLabel(new Date(2026, 11, 23, 23, 55).toISOString(), now), "Yesterday");
  assert.match(dayLabel(new Date(2026, 11, 12, 9, 0).toISOString(), now), /12/);
  assert.match(dayLabel(new Date(2025, 11, 12, 9, 0).toISOString(), now), /2025/);
});

test("agents: those on it first, then the latest at work, each pane once", () => {
  const a = (block: string, on: boolean, active_at: string): DocketAgent => ({ app: "claude-code", block, role: names.get(block) ?? block, on, active_at, joined_at: active_at }) as unknown as DocketAgent;
  const list = feedAgents({ agents: [a("b2", false, "2026-12-13T00:00:00Z"), a("b3", false, "2026-12-14T00:00:00Z"), a("b1", false, "2026-12-12T00:00:00Z"), a("b1", true, "2026-12-12T01:00:00Z")] }, all, feedBlocks(all));
  assert.deepEqual(list.map((x) => [x.block, x.count]), [["b1", 6], ["b3", 0], ["b2", 4]]);
  assert.equal(list[0].count, kept({ block: "b1" }).length);
  assert.equal(list[2].count, kept({ block: "b2" }).length);
});

test("a preview is words, not markup", () => {
  assert.equal(previewOf("## Done\n\n- **M0** is `merged`\n1. see [the PR](https://x.y/z)"), "Done M0 is merged see the PR");
  assert.equal(previewOf('<pasted_content id="96b5">\nhello\n</pasted_content>'), "hello");
  assert.equal(previewOf("| a | b |\n| --- | --- |\n| 1 | 2 |"), "| a | b | | 1 | 2 |");
  assert.equal(previewOf("snake_case and a*b stay"), "snake_case and a*b stay");
});

test("a preview shows what was looked for, however far in", () => {
  const long = `${"word ".repeat(600)}needle at the end`;
  assert.ok(!previewOf(long).includes("needle"));
  assert.match(previewOf(long, "Needle"), /^….*needle at the end$/);
});

test("matches are marked, and a pattern's characters are only characters", () => {
  assert.deepEqual(marked("Fix a.b now", "a.b"), [{ text: "Fix ", hit: false }, { text: "a.b", hit: true }, { text: " now", hit: false }]);
  assert.deepEqual(marked("axb", "a.b"), [{ text: "axb", hit: false }]);
  assert.deepEqual(marked("plain", " "), [{ text: "plain", hit: false }]);
});

test("where each row goes adds up, day by day", () => {
  const at = (day: number, h: number) => new Date(2026, 11, day, h, 0).toISOString();
  const a = entry("turn", { at: at(12, 9), body: "x" });
  const b = entry("claim", { at: at(13, 9), data: { source: "join" } });
  const c = entry("artifact", { at: at(13, 10), data: { name: "a.md" } });
  const plan = feedPlan(feedDays([a, b, c]));
  assert.deepEqual(plan.days.map((d) => [d.top, d.height, d.tops]), [
    [0, DAY_H + ROW_H.file + ROW_H.line, [DAY_H, DAY_H + ROW_H.file]],
    [DAY_H + ROW_H.file + ROW_H.line, DAY_H + ROW_H.say, [DAY_H]],
  ]);
  assert.equal(plan.height, 2 * DAY_H + ROW_H.file + ROW_H.line + ROW_H.say);
  assert.equal(plan.at.get(a.seq), plan.days[1].top + DAY_H);
  assert.deepEqual(feedPlan([]), { days: [], height: 0, at: new Map() });
});

test("the row at a height is the last to start by it", () => {
  assert.deepEqual([-5, 44, 127, 128, 9999].map((y) => lastAt([44, 128, 212], y)), [0, 0, 0, 1, 2]);
});
