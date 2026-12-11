// Docket ids and this hub's own (src/fleet.ts, mirroring src/fleet.rs).
import assert from "node:assert/strict";
import { test } from "node:test";
import { composeMode, docketNumber, isFleetDocket, isOwnDocket, macName, ownPrefix, parseDocketId, penAway, penSaid, setFleet, waitsWords } from "../src/fleet.ts";
import { docketRefAt, docketRefStart } from "../src/markdown.ts";
import { mateOf, wordlessAsk, type Live } from "../src/api.ts";

test("ids parse in their one spelling", () => {
  assert.deepEqual(parseDocketId("D-12"), { prefix: "D", n: 12 });
  assert.deepEqual(parseDocketId("ACME-0"), { prefix: "ACME", n: 0 });
  for (const bad of ["", "D", "D-", "d-12", "D-012", "D-1 ", " D-1", "D-1000000000", "D12", "D-1-2", "ABCDEFGHIJK-1", "../D-1", 12, null, undefined]) {
    assert.equal(parseDocketId(bad), null, String(bad));
  }
  assert.ok(isFleetDocket("D-1") && isFleetDocket("S-3") && !isFleetDocket("ACME-3") && !isFleetDocket("D-0") && !isFleetDocket("F-0"));
  assert.deepEqual(["D-12", "ACME-7", "junk"].map(docketNumber), [12, 7, 0]);
});

test("a hub's own are its prefix's alone; a team's never are", () => {
  setFleet(undefined);
  assert.equal(ownPrefix(), "D", "an older hub says nothing: D");
  assert.ok(isOwnDocket("D-1") && !isOwnDocket("S-1") && !isOwnDocket("DEV-1") && !isOwnDocket("D2-1"));
  setFleet({ node: "studio", prefix: "S", suffix: "studio" });
  assert.equal(ownPrefix(), "S");
  assert.ok(isOwnDocket("S-3") && !isOwnDocket("D-3") && !isOwnDocket("SAM-3") && !isOwnDocket("s-3"));
  // A prefix the hub can't have is ignored.
  for (const odd of ["ACME", "s", "", "D-", "F", 3]) {
    setFleet({ prefix: odd as string });
    assert.equal(ownPrefix(), "S", String(odd));
  }
  // Every id a hub makes is its own and nobody else's.
  for (const p of "ABCDEFGHIJKLMNOPQRSTUVWXYZ") {
    for (const n of [1, 9, 10, 595, 999999999]) {
      const id = `${p}-${n}`;
      assert.ok(isOwnDocket(id, p), id);
      for (const q of "ABCDEFGHIJKLMNOPQRSTUVWXYZ") if (q !== p) assert.ok(!isOwnDocket(id, q), `${q} owns ${id}`);
    }
  }
  setFleet({ prefix: "D" });
});

test("text links this hub's own dockets only", () => {
  assert.equal(docketRefStart("see D-12 and S-3", "D"), 4);
  assert.equal(docketRefStart("see D-12 and S-3", "S"), 13);
  assert.equal(docketRefAt("S-3, then", "S"), "S-3");
  assert.equal(docketRefAt("D-3", "S"), null);
  assert.equal(docketRefAt("D-012", "D"), null);
  assert.equal(docketRefStart("ACME-12 and ID-4 and x/D-4", "D"), undefined);
});

test("on a fleet docket the writer is a Mac, never a teammate", () => {
  assert.equal(mateOf({ type: "agent", id: "claude-code@studio" }, "S-3", null), null);
  assert.equal(mateOf({ type: "hub", id: "hub@mbp" }, "D-12", null), null);
  assert.equal(mateOf({ type: "agent", id: "codex@sam" }, "ACME-3", "jordan"), "sam");
  assert.equal(mateOf({ type: "person", id: "sam" }, "ACME-3", "jordan"), "sam");
  assert.equal(mateOf({ type: "agent", id: "codex@jordan" }, "ACME-3", "jordan"), null);
});

test("another Mac's items: its node by prefix, asleep said plainly, their own keys", async () => {
  const { nodeOfDocket, asleepBadge, waitingOn, fleetMessageKey, fleetReviewKey } = await import("../src/fleet.ts");
  const { staleBadge, staleReason, staleAnswerReason, paneActions } = await import("../src/api.ts");
  const { inboxEntries, needsYouCount } = await import("../src/keymap.ts");
  setFleet({ node: "mbp", prefix: "D", suffix: "mbp" });
  const presence = [{ node: "studio", prefix: "S", awake: false, last_heard: 1 }];
  assert.equal(nodeOfDocket("S-3", presence), "studio");
  assert.equal(nodeOfDocket("D-3", presence), null, "this Mac's own has no badge");
  assert.equal(nodeOfDocket("ACME-3", presence), null, "a team's docket isn't a Mac's");
  assert.equal(nodeOfDocket("Q-3", presence), null, "a prefix nobody has");
  // By the Mac's name, as the hub has it; its node id from a hub that says none.
  setFleet({ node: "studio", prefix: "S", suffix: "studio", names: { mbp: "MacBook Pro", studio: "Mac Studio" } });
  assert.equal(asleepBadge("studio"), "Mac Studio asleep");
  assert.equal(waitingOn("mbp"), "waiting on MacBook Pro (asleep)");
  assert.equal(asleepBadge(null), "Other Mac asleep");
  const away = { block: "b", runtime: "rex" as const, stale: true, away: true, host: "mbp", app: "claude-code", state: "blocked", rex_session: "", pane: "", answerable: true };
  assert.equal(staleBadge(away), "MacBook Pro asleep");
  assert.equal(staleReason(null, away), "waiting on MacBook Pro (asleep): answer it once it's back");
  assert.equal(staleAnswerReason(null, away), "waiting on MacBook Pro (asleep): you can answer once it's back.");
  setFleet({ node: "mbp", prefix: "D", suffix: "mbp", names: {} });
  assert.equal(asleepBadge("studio"), "studio asleep");
  assert.equal(staleBadge(away), "mbp asleep");
  assert.equal(paneActions(null, { ...away, stale: false }).canApprove, false, "away alone is enough to press nothing");
  const m = { node: "studio", entry: `sha256:${"ab".repeat(32)}`, docket: "S-1", from: "studio/agent", body: "Merge?", options: ["Yes"] };
  const r = { node: "studio", docket: "S-2", key: "o/r#1", attention: { kind: "ready" } };
  assert.equal(fleetMessageKey(m), `fm:studio:sha256:${"ab".repeat(32)}`);
  assert.equal(fleetReviewKey(r), "fr:studio:S-2:o/r#1");
  const entries = inboxEntries([], [], [], { messages: [m], reviews: [r] });
  assert.deepEqual(entries.map((e) => e.kind), ["review", "message"]);
  assert.equal(needsYouCount({ dockets: [], messages: [], fleet_items: { messages: [m], reviews: [r] } }, Date.now(), {}), 2);
  setFleet({ node: "mbp", prefix: "D", suffix: "mbp" });
});

test("a permission prompt with no words says so plainly, naming whose", () => {
  const ask = (l: Partial<Live>) => ({ block: "b", state: "blocked", kind: "permission", app: "claude-code", msg: null, ...l }) as Live;
  setFleet({ prefix: "D", names: { studio: "Mac Studio" } });
  assert.equal(wordlessAsk(ask({ host: "studio" })), "Mac Studio's agent asks permission; it didn't say for what");
  setFleet({ prefix: "D", names: {} });
  assert.equal(wordlessAsk(ask({ host: "studio" })), "studio's agent asks permission; it didn't say for what");
  assert.equal(wordlessAsk(ask({ msg: "  " })), "Claude Code asks permission; it didn't say for what");
  assert.equal(wordlessAsk(ask({ msg: "Bash: ls" })), null);
  assert.equal(wordlessAsk(ask({ kind: "question" })), null);
  assert.equal(wordlessAsk(ask({ state: "idle" })), null);
});

test("a docket is written elsewhere only when the hub says its pen is on another Mac", () => {
  assert.equal(penAway({ writer: "studio", written_here: false }), "studio");
  // Written here, outside a fleet, or an older hub that doesn't say: never locked.
  assert.equal(penAway({ writer: "mbp", written_here: true }), null);
  assert.equal(penAway({}), null);
  assert.equal(penAway({ written_here: false }), null);
  assert.equal(penAway({ writer: "", written_here: false }), null);
  assert.equal(penAway({ writer: null, written_here: false }), null);
  assert.equal(macName(""), "The other Mac");
});

test("the pen's banner and Hand to say the Mac's name, else its node id", async () => {
  const { penBanner, handTo } = await import("../src/fleet.ts");
  // As /api/state's fleet says them now.
  setFleet({ node: "mbp", prefix: "D", suffix: "mbp", names: { mbp: "MacBook Pro", studio: "Mac Studio" } });
  assert.equal(penBanner("studio"), "on Mac Studio's pen");
  assert.equal(handTo("studio"), "Hand to Mac Studio");
  // An older hub, or a peer that gave no name: the node id.
  setFleet({ node: "mbp", prefix: "D", suffix: "mbp", names: { mbp: "MacBook Pro" } });
  assert.equal(penBanner("studio"), "on studio's pen");
  assert.equal(handTo("studio"), "Hand to studio");
  setFleet({ prefix: "D", names: {} });
});

test("a Mac is shown by the name the hub has for it, else its node id", () => {
  setFleet({ prefix: "D" });
  assert.equal(macName("studio"), "studio", "no names yet: the node id");
  setFleet({ prefix: "D", names: { mbp: "MacBook Pro", studio: "Mac Studio", air: 7, bad: "two\nlines", long: "x".repeat(41) } });
  assert.deepEqual(["mbp", "studio", "air", "bad", "long", "new"].map(macName), ["MacBook Pro", "Mac Studio", "air", "bad", "long", "new"]);
  setFleet({ prefix: "D", names: { mbp: "MacBook Pro" } });
  assert.equal(macName("studio"), "studio", "names are replaced whole");
  setFleet({ prefix: "D" });
  assert.equal(macName("mbp"), "MacBook Pro", "an older hub that says none leaves them as they were");
});

test("a pen entry says who moved the pen, where, and what went with it", () => {
  setFleet({ prefix: "D", names: { studio: "Studio", mbp: "MacBook Pro" } });
  const work = { branch: "feat/pen", snapshot: true, sha256: "x", bytes: 1 };
  assert.deepEqual(penSaid({ to: "studio", request: { by: "you", on: "mbp", how: "give" }, work }), {
    hub: false,
    text: "handed the pen to Studio, with its work on feat/pen and changes not committed",
  });
  assert.deepEqual(penSaid({ to: "studio", request: { how: "ask", on: "studio" }, work: { branch: "wh/D-6", snapshot: false } }), {
    hub: false,
    text: "asked for the pen on Studio, with its work on wh/D-6",
  });
  assert.deepEqual(penSaid({ to: "mbp", request: { how: "give" } }), { hub: false, text: "handed the pen to MacBook Pro" });
  assert.deepEqual(penSaid({ to: "mbp", request: { by: "fleet log", how: "reclaim", revoked: "studio", log: 4 } }), {
    hub: true,
    text: "brought the pen home to MacBook Pro: the fleet log revoked Studio",
  });
  // A peer's bytes: anything out of shape reads as missing, never throws.
  for (const bad of [null, undefined, 7, "pen", [], { to: 3, request: "give", work: { branch: { x: 1 }, snapshot: "yes" } }]) {
    const said = penSaid(bad);
    assert.equal(said.hub, false);
    assert.match(said.text, /^handed the pen to The other Mac/);
  }
  assert.equal(penSaid({ to: "s", work: { branch: 5, snapshot: "true" } }).text, "handed the pen to s, with its work on its branch");
});

test("a message to an agent on another Mac's docket is never queued there", () => {
  const here = { writer: "mbp", written_here: true };
  const there = { writer: "studio", written_here: false };
  for (const st of ["working", "starting", "blocked"]) {
    assert.equal(composeMode(st, here), "queue", st);
    assert.equal(composeMode(st, there), "wait", st);
    // Outside a fleet, or from a hub that doesn't say: as here.
    assert.equal(composeMode(st, {}), "queue", st);
  }
  for (const st of ["idle", "done", undefined, null]) {
    assert.equal(composeMode(st, here), "send", String(st));
    assert.equal(composeMode(st, there), "send", String(st));
  }
  setFleet({ node: "mbp", prefix: "D", names: { studio: "Mac Studio" } });
  assert.equal(waitsWords("Claude Code", "studio"), "Claude Code is busy on Mac Studio: message it when its turn ends");
  setFleet({ names: {} });
});
