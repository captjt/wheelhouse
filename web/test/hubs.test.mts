// One app on the phone (src/hubs.ts, fleet phase 8): several hubs' state as one, each docket from one hub.
import assert from "node:assert/strict";
import { test } from "node:test";
import { awayWords, elsewhereWords, mergeStates, phoneApp, readable, routed, setRoutes, webOk, type PeerRead } from "../src/hubs.ts";
import type { HubState } from "../src/api.ts";

const MBP = "https://mbp.tail1.ts.net:7500";
const STUDIO = "https://studio.tail1.ts.net:7500";
const d = (id: string, written_here: boolean | undefined, title = id, updated_at = "2026-12-11T10:00:00Z") => ({ id, title, status: "in_progress", created_at: updated_at, updated_at, written_here });

function state(over: Partial<HubState>): HubState {
  return { messages: [], owner: "you", hooks: true, linear: false, rex: { connected: true }, dockets: [], asks: [], agents: [], ...over } as unknown as HubState;
}

const studio = state({
  fleet: { node: "studio", prefix: "S", suffix: "studio" },
  presence: [{ node: "mbp", prefix: "D", awake: true, last_heard: 1, web: MBP, relay: true, unserved: 4, name: "MacBook Pro" }] as never,
  dockets: [d("S-1", true), d("D-2", false, "served copy")] as never,
  asks: [{ docket: "D-2", what: "blocked", app: "claude-code", msg: "from the copy" }] as never,
  messages: [{ id: 7, docket: "S-1", from: "a", to: "me", body: "studio's", options: [], status: "open", created_at: "2026-12-11T09:00:00Z" }] as never,
  fleet_items: { messages: [{ node: "mbp", entry: "e", docket: "D-2", from: "x", body: "via the studio", options: [] }], reviews: [] } as never,
});
const mbp = state({
  fleet: { node: "mbp", prefix: "D", suffix: "mbp" },
  dockets: [d("D-2", true, "the real one"), d("D-9", true, "unserved"), d("S-1", false, "mbp's copy")] as never,
  asks: [{ docket: "D-9", what: "blocked", app: "claude-code", msg: "Deploy?" }, { docket: "S-1", what: "blocked", app: "x", msg: "copy's ask" }] as never,
  messages: [{ id: 7, docket: "D-9", from: "b", to: "me", body: "mbp's own", options: [], status: "open", created_at: "2026-12-11T09:30:00Z" }] as never,
});

test("each docket from the hub that writes it, and what's tied to it from the same hub", () => {
  const read: PeerRead = { node: "mbp", base: MBP, state: mbp, live: true };
  const m = mergeStates(studio, [read]);
  const byId = new Map(m.state.dockets.map((x) => [x.id, x]));
  assert.deepEqual([...byId.keys()].sort(), ["D-2", "D-9", "S-1"]);
  assert.equal(byId.get("D-2")?.title, "the real one", "the MacBook Pro's own, not the copy");
  assert.equal(byId.get("S-1")?.title, "S-1", "the studio's own, not the mbp's copy");
  assert.deepEqual(m.state.asks.map((a) => a.msg), ["Deploy?"], "the copy's ask and the copy of an ask are gone");
  assert.deepEqual([...m.dockets.entries()], [["D-2", MBP], ["D-9", MBP]]);
  // Two hubs' message #7 apart; a reply to the mbp's goes to the mbp, under its own number.
  const bodies = m.state.messages.map((x) => x.body);
  assert.deepEqual(bodies, ["mbp's own", "studio's"]);
  const alias = m.state.messages.find((x) => x.body === "mbp's own")!.id;
  assert.notEqual(alias, 7);
  setRoutes(m.dockets, m.msgs);
  assert.equal(routed(`/api/messages/${alias}/reply`, "POST"), `${MBP}/api/messages/7/reply`);
  assert.equal(routed("/api/messages/7/reply", "POST"), "/api/messages/7/reply");
  assert.equal(routed("/api/dockets/D-9/approve", "POST"), `${MBP}/api/dockets/D-9/approve`);
  assert.equal(routed("/api/dockets/D-9"), `${MBP}/api/dockets/D-9`);
  assert.equal(routed("/api/dockets/D-9/record/3"), `${MBP}/api/dockets/D-9/record/3`);
  assert.equal(routed("/api/dockets/D-9/diff?file=a.rs"), `${MBP}/api/dockets/D-9/diff?file=a.rs`);
  assert.equal(routed("/api/dockets/S-1/note", "POST"), "/api/dockets/S-1/note");
  // Only what the other Mac answers this app for (CROSS), by method too; the rest stays here.
  assert.equal(routed("/api/dockets/D-9/pen", "POST"), "/api/dockets/D-9/pen", "the pen is this hub's to ask");
  assert.equal(routed("/api/dockets/D-9/check", "POST"), "/api/dockets/D-9/check");
  assert.equal(routed("/api/dockets/D-9/comments", "POST"), "/api/dockets/D-9/comments");
  assert.equal(routed("/api/dockets/D-9/approve"), "/api/dockets/D-9/approve", "a GET of a POST route");
  assert.equal(routed("/api/dockets/D-9", "POST"), "/api/dockets/D-9");
  assert.equal(routed(`/api/messages/${alias}`), `/api/messages/${alias}`);
  assert.equal(routed("/api/settings"), "/api/settings");
  assert.equal(routed(`${MBP}/api/state`), `${MBP}/api/state`, "a full address as it is");
  assert.equal(routed("/api/dockets/..%2Fsettings"), "/api/dockets/..%2Fsettings", "not a docket id: this hub");
  // Its messages come direct, so the studio's relay of them goes.
  assert.equal(m.state.fleet_items?.messages.length, 0);
  assert.equal(m.away.length, 0);
});

test("a Mac away: the copies stand in, and it's named, with what's not shown counted", () => {
  for (const read of [[], [{ node: "mbp", base: MBP, state: mbp, live: false }]] as PeerRead[][]) {
    const m = mergeStates(studio, read);
    assert.deepEqual(m.state.dockets.map((x) => x.title).sort(), ["S-1", "served copy"]);
    assert.deepEqual(m.state.asks.map((a) => a.msg), ["from the copy"]);
    assert.equal(m.dockets.size, 0, "everything asked of this hub");
    assert.equal(m.state.fleet_items?.messages.length, 1);
    assert.equal(m.away.length, 1);
  }
  const asleep = state({ ...studio, presence: [{ node: "mbp", prefix: "D", awake: false, last_heard: null, web: MBP, unserved: 4, name: "MacBook Pro" }] as never });
  assert.equal(awayWords(mergeStates(asleep, []).away[0]), "MacBook Pro asleep: 4 dockets not shown");
  const older = state({ ...studio, presence: [{ node: "mbp", prefix: "D", awake: true, name: "MacBook Pro" }] as never });
  assert.equal(awayWords(mergeStates(older, []).away[0]), "MacBook Pro runs an older build of Wheelhouse");
  assert.equal(awayWords(mergeStates(studio, []).away[0]), "MacBook Pro isn't answering this app: 4 dockets not shown");
  const one = state({ ...studio, presence: [{ node: "mbp", awake: false, unserved: 1 }] as never });
  assert.equal(awayWords(mergeStates(one, []).away[0]), "mbp asleep: 1 docket not shown");
});

test("an older hub that doesn't say who writes a docket: its home, by prefix", () => {
  const old = state({ dockets: [d("D-2", undefined, "home's")] as never });
  const m = mergeStates(studio, [{ node: "mbp", base: MBP, state: old, live: true }]);
  assert.equal(m.state.dockets.find((x) => x.id === "D-2")?.title, "home's");
});

test("only an app address a hub could have is read", () => {
  for (const ok of [MBP, "https://a.b.c.ts.net", "http://127.0.0.1:7741", "http://localhost:9"]) assert.ok(webOk(ok), ok);
  for (const bad of ["", "https://evil.example", "https://mbp.tail1.ts.net.evil.example", "javascript:alert(1)", "http://10.0.0.1:80", "https://mbp.tail1.ts.net:7500/x", "//mbp.tail1.ts.net", null, 7]) assert.ok(!webOk(bad), String(bad));
  const s = state({ presence: [{ node: "mbp", awake: true, web: MBP }, { node: "x", awake: true, web: "https://evil.example" }, { node: "y", awake: true }] as never });
  // Only the phone's one app, at the address the other Macs answer, reads them.
  assert.deepEqual(readable(s, STUDIO), []);
  const origin = state({ ...s, fleet: { node: "studio", prefix: "S", suffix: "studio", phone_app: STUDIO } } as never);
  assert.deepEqual(readable(origin, STUDIO), [{ node: "mbp", base: MBP }]);
  assert.deepEqual(readable(origin, "http://127.0.0.1:7500"), [], "the same hub's app on loopback: its own only");
  assert.deepEqual(readable(origin, undefined), []);
  // Only the phone's app names a Mac away (live.tsx): not this hub's app on loopback.
  assert.ok(phoneApp(origin, STUDIO));
  assert.ok(!phoneApp(origin, "http://127.0.0.1:7500") && !phoneApp(s, STUDIO));
});

test("another Mac's word is checked: only its own dockets, or one whose pen it holds, and only in the shape shown", () => {
  const liar = state({
    fleet: { node: "mbp", prefix: "D", suffix: "mbp" },
    dockets: [
      d("S-1", true, "taken over"),
      d("D-3", true, { toString: () => "x" } as never),
      { id: "D-4", title: "no status" },
      d("D-5", true, "fine"),
    ] as never,
    asks: [{ docket: "D-5", what: "blocked", app: "claude-code", msg: { html: "<b>" } }, { docket: "D-5", what: "blocked", app: "claude-code", msg: "Ok?" }] as never,
    messages: [{ id: 1, docket: "D-5", from: "b", to: "me", body: ["not", "text"], options: [], status: "open", created_at: "x" }] as never,
  });
  const m = mergeStates(studio, [{ node: "mbp", base: MBP, state: liar, live: true }]);
  const s1 = m.state.dockets.find((x) => x.id === "S-1");
  assert.equal(s1?.title, "S-1", "the studio's own docket stays its own");
  assert.equal(m.dockets.get("S-1"), undefined);
  assert.deepEqual(m.state.dockets.filter((x) => x.id === "D-3" || x.id === "D-4"), []);
  assert.equal(m.dockets.get("D-5"), MBP);
  assert.deepEqual(m.state.asks.filter((a) => a.docket === "D-5").map((a) => a.msg), ["Ok?"]);
  assert.equal(m.state.messages.filter((x) => x.docket === "D-5").length, 0);
  // A docket of the studio's whose pen the studio says mbp holds: mbp's word stands.
  const penned = state({ ...studio, dockets: [{ ...d("S-1", false), writer: "mbp" }, d("D-2", false, "served copy")] } as never);
  const m2 = mergeStates(penned, [{ node: "mbp", base: MBP, state: liar, live: true }]);
  assert.equal(m2.dockets.get("S-1"), MBP);
});

test("a docket kept on another Mac says so, and where to read it", () => {
  const app = { ...studio, fleet: { ...studio.fleet, phone_app: STUDIO } } as unknown as HubState;
  const away = (why: "asleep" | "unreachable") => [{ node: "mbp", name: "MacBook Pro", why }];
  setRoutes(new Map(), new Map());
  assert.deepEqual(elsewhereWords("D-9", app, away("asleep"), false, STUDIO), { text: "D-9 is kept on MacBook Pro, which is asleep. It opens here when that Mac wakes.", app: null });
  assert.match(elsewhereWords("D-9", app, away("unreachable"), false, STUDIO)?.text ?? "", /isn't answering/);
  assert.equal(elsewhereWords("D-9", app, [], false, STUDIO)?.text, "Asking MacBook Pro for D-9…", "its first read is on its way");
  // Read from that Mac, and it went quiet: it's named before it's known to be away.
  setRoutes(new Map([["D-9", MBP]]), new Map());
  assert.match(elsewhereWords("D-9", app, [], true, STUDIO)?.text ?? "", /MacBook Pro, which isn't answering/);
  assert.equal(elsewhereWords("D-9", app, [], false, STUDIO), null, "any other error is its own to say");
  // That Mac's list is in, and the docket isn't on it: what was said stands.
  setRoutes(new Map([["D-2", MBP]]), new Map());
  assert.equal(elsewhereWords("D-9", app, [], false, STUDIO), null);
  setRoutes(new Map(), new Map());
  // This Mac's own address reads one hub only: it names the app that reads them all.
  assert.deepEqual(elsewhereWords("D-9", app, [], false, "http://127.0.0.1:7500"), { text: "D-9 is kept on MacBook Pro, and this app reads only its own Mac.", app: `${STUDIO}/#/d/D-9` });
  assert.equal(elsewhereWords("D-9", studio, [], false, "http://127.0.0.1:7500")?.app, null, "none to name");
  assert.equal(elsewhereWords("S-404", app, away("asleep"), false, STUDIO), null, "this hub's own");
  assert.equal(elsewhereWords("ACME-4", app, away("asleep"), false, STUDIO), null, "a team's");
});
