// Docket ids and this hub's own (src/fleet.ts, mirroring src/fleet.rs).
import assert from "node:assert/strict";
import { test } from "node:test";
import { docketNumber, isFleetDocket, isOwnDocket, ownPrefix, parseDocketId, penSaid, setFleet } from "../src/fleet.ts";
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

test("a permission prompt with no words says so plainly, naming whose", () => {
  const ask = (l: Partial<Live>) => ({ block: "b", state: "blocked", kind: "permission", app: "claude-code", msg: null, ...l }) as Live;
  assert.equal(wordlessAsk(ask({ host: "worker:studio" })), "studio's agent asks permission; it didn't say for what");
  assert.equal(wordlessAsk(ask({ host: "studio" })), "studio's agent asks permission; it didn't say for what");
  assert.equal(wordlessAsk(ask({ msg: "  " })), "Claude Code asks permission; it didn't say for what");
  assert.equal(wordlessAsk(ask({ msg: "Bash: ls" })), null);
  assert.equal(wordlessAsk(ask({ kind: "question" })), null);
  assert.equal(wordlessAsk(ask({ state: "idle" })), null);
});

test("a historical pen entry says who moved the pen, where, and what went with it", () => {
  const work = { branch: "feat/pen", snapshot: true, sha256: "x", bytes: 1 };
  assert.deepEqual(penSaid({ to: "studio", request: { by: "you", on: "mbp", how: "give" }, work }), {
    hub: false,
    text: "handed the pen to studio, with its work on feat/pen and changes not committed",
  });
  assert.deepEqual(penSaid({ to: "studio", request: { how: "ask", on: "studio" }, work: { branch: "wh/D-6", snapshot: false } }), {
    hub: false,
    text: "asked for the pen on studio, with its work on wh/D-6",
  });
  assert.deepEqual(penSaid({ to: "mbp", request: { how: "give" } }), { hub: false, text: "handed the pen to mbp" });
  assert.deepEqual(penSaid({ to: "mbp", request: { by: "fleet log", how: "reclaim", revoked: "studio", log: 4 } }), {
    hub: true,
    text: "brought the pen home to mbp: the fleet log revoked studio",
  });
  // Anything out of shape reads as missing, never throws.
  for (const bad of [null, undefined, 7, "pen", [], { to: 3, request: "give", work: { branch: { x: 1 }, snapshot: "yes" } }]) {
    const said = penSaid(bad);
    assert.equal(said.hub, false);
    assert.match(said.text, /^handed the pen to another Mac/);
  }
  assert.equal(penSaid({ to: "s", work: { branch: 5, snapshot: "true" } }).text, "handed the pen to s, with its work on its branch");
});
