// Unified launch route, sidebar order (Web/Mac parity), shared keymap table,
// and single canonical "needs you" count (F1.1, F1.2, F3.4, F3.7).
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { test } from "node:test";
import type { Docket, Live, Msg, ReviewPr } from "../src/api.ts";
import {
  DEFAULT_ROUTE,
  GO_MAP,
  KEYMAP_ENTRIES,
  SIDEBAR_VIEWS,
  SNOOZE_STORAGE_KEY,
  UNDO_MS,
  failedCount,
  hasUrgent,
  isAnswerableKind,
  isNavActive,
  needsYouCount,
  readSnoozed,
  resolveRoute,
  visibleNeedsYou,
  type NeedsYouState,
} from "../src/keymap.ts";

const live = (block: string, state: string, o: Partial<Live> = {}): Live => ({
  block,
  state,
  app: "claude-code",
  rex_session: "wheelhouse",
  pane: block,
  ...o,
});

const docket = (id: string, o: Partial<Docket> = {}): Docket =>
  ({
    id,
    title: `Docket ${id}`,
    title_source: "person",
    status: "in_progress",
    protocol: "agent",
    prompts: 0,
    turns: 0,
    notes: 0,
    created_at: "2026-12-07T00:00:00Z",
    updated_at: "2026-12-07T00:00:00Z",
    entries: 1,
    head: "",
    short_head: "",
    live: null,
    quick: false,
    ...o,
  }) as Docket;

const message = (id: number, o: Partial<Msg> = {}): Msg => ({
  id,
  docket: "D-1",
  from: "claude-code",
  to: "you",
  subject: "Question",
  body: "Should we proceed?",
  options: ["Approve", "Revise"],
  status: "open",
  created_at: "2026-12-07T00:00:00Z",
  ...o,
});

const reviewPr = (fullKey: string, attention: ReviewPr["attention"] = null): ReviewPr => ({
  key: fullKey.split("/").pop() ?? fullKey,
  full_key: fullKey,
  repo: "acme/api",
  pr: 42,
  state: "reviewing",
  round: 1,
  reviewers: [],
  history: [],
  attention,
});

test("default launch route resolves to /inbox", () => {
  assert.equal(DEFAULT_ROUTE, "/inbox");
  assert.equal(resolveRoute(""), "/inbox");
  assert.equal(resolveRoute("/"), "/inbox");
  assert.equal(resolveRoute("#"), "/inbox");
  assert.equal(resolveRoute("#/"), "/inbox");
  assert.equal(resolveRoute("#/view/active"), "/view/active");
  assert.equal(resolveRoute("/reviews"), "/reviews");

  assert.equal(isNavActive("/inbox", ""), true, "empty route highlights Inbox");
  assert.equal(isNavActive("/inbox", "inbox"), true);
  assert.equal(isNavActive("/view/active", ""), false, "empty route must not highlight Active");
  assert.equal(isNavActive("/settings", "settings/runtimes"), true);
  assert.equal(isNavActive("/memory", "memory/m1"), true);
});

test("SIDEBAR_VIEWS order has Memory before Recap and matches Mac Nav.swift Place.order", () => {
  assert.deepEqual(
    SIDEBAR_VIEWS.map((v) => v.id),
    ["inbox", "reviews", "builds", "active", "all", "done", "agents", "traffic", "effects", "team", "memory", "recap", "settings"],
  );
  const memIdx = SIDEBAR_VIEWS.findIndex((v) => v.id === "memory");
  const recIdx = SIDEBAR_VIEWS.findIndex((v) => v.id === "recap");
  assert.ok(memIdx >= 0 && recIdx >= 0 && memIdx < recIdx, "Memory must come before Recap");

  // Parity check against Mac's `Place.order` in `mac/Sources/Wheelhouse/Nav.swift`.
  const navSwift = fs.readFileSync(path.resolve(import.meta.dirname, "../../mac/Sources/Wheelhouse/Nav.swift"), "utf8");
  const match = navSwift.match(/static let order:\s*\[\(Place,\s*String\)\]\s*=\s*\[([^\]]+)\]/);
  assert.ok(match, "Place.order not found in mac/Sources/Wheelhouse/Nav.swift");
  const macOrder = [...match[1].matchAll(/\(\.(\w+),\s*"(\w)"\)/g)].map((m) => ({ id: m[1], goKey: m[2] }));
  // ⌘1–⌘9 are Place.order by position: only the views with a ⌘ number are in it (a tenth would ask for "⌘10").
  const webCmdViews = SIDEBAR_VIEWS.filter((v) => v.inMainNav && !v.teamOnly && v.cmdKey).map((v) => ({ id: v.id, goKey: v.goKey }));
  assert.deepEqual(macOrder, webCmdViews, "Mac Place.order must match Web main sidebar views with a ⌘ number, in exact order");
  assert.ok(macOrder.length <= 9, "the Go menu numbers ⌘1 to ⌘9 only");
  // The rest are reached by G then a key: Mac's Place.goOnly.
  const goOnly = navSwift.match(/static let goOnly:\s*\[\(Place,\s*String\)\]\s*=\s*\[([^\]]+)\]/);
  assert.ok(goOnly, "Place.goOnly not found in mac/Sources/Wheelhouse/Nav.swift");
  const macGoOnly = [...goOnly[1].matchAll(/\(\.(\w+),\s*"(\w)"\)/g)].map((m) => ({ id: m[1], goKey: m[2] }));
  const webGoOnly = SIDEBAR_VIEWS.filter((v) => v.inMainNav && !v.teamOnly && !v.cmdKey).map((v) => ({ id: v.id, goKey: v.goKey }));
  assert.deepEqual(webGoOnly, [
    { id: "traffic", goKey: "f" },
    { id: "effects", goKey: "e" },
  ]);
  for (const m of macGoOnly) {
    assert.ok(
      webGoOnly.some((w) => w.id === m.id && w.goKey === m.goKey),
      `Mac Place.goOnly entry ${m.id} (${m.goKey}) must appear in Web SIDEBAR_VIEWS`,
    );
  }
});

test("GO_MAP includes all views including r, b, e, p, t, m, s", () => {
  assert.deepEqual(GO_MAP, {
    i: "/inbox",
    r: "/reviews",
    b: "/builds",
    a: "/view/active",
    d: "/view/all",
    x: "/view/done",
    n: "/agents",
    f: "/traffic",
    e: "/effects",
    t: "/team",
    m: "/memory",
    p: "/recap",
    s: "/settings",
  });
});

test("Inbox keymap maps r/p/s/x/e correctly and NEVER binds d to deny", () => {
  const inbox = KEYMAP_ENTRIES.filter((e) => e.scope === "Inbox");
  const byBinding = new Map(inbox.filter((e) => e.binding).map((e) => [e.binding!, e]));

  assert.match(byBinding.get("r")?.action ?? "", /reply/i);
  assert.match(byBinding.get("p")?.action ?? "", /post/i);
  assert.equal(byBinding.get("p")?.undoMs, UNDO_MS);
  assert.match(byBinding.get("s")?.action ?? "", /snooze/i);
  assert.match(byBinding.get("x")?.action ?? "", /deny/i);
  assert.equal(byBinding.get("x")?.undoMs, UNDO_MS);
  assert.match(byBinding.get("e")?.action ?? "", /done/i);
  assert.equal(byBinding.get("e")?.undoMs, UNDO_MS);

  // `d` must NEVER deny (or even be bound) in Inbox.
  assert.equal(byBinding.has("d"), false, "d must never be bound in Inbox");
  assert.equal(
    inbox.some((e) => e.binding?.toLowerCase() === "d" || e.key.toLowerCase() === "d"),
    false,
    "no Inbox shortcut may use d",
  );

  // Docket scope: r replies (not rename), Shift+R renames, d opens diff, i toggles inspector.
  const docketKeys = KEYMAP_ENTRIES.filter((e) => e.scope === "Docket");
  const docketByBinding = new Map(docketKeys.filter((e) => e.binding).map((e) => [e.binding!, e]));
  assert.match(docketByBinding.get("r")?.action ?? "", /reply|composer/i);
  assert.doesNotMatch(docketByBinding.get("r")?.action ?? "", /rename/i);
  assert.match(docketByBinding.get("R")?.action ?? "", /rename/i);
  assert.match(docketByBinding.get("d")?.action ?? "", /diff|changes/i);
  assert.match(docketByBinding.get("i")?.action ?? "", /inspector/i);
});

test("needsYouCount counts every answerable ask, keeps failures separate, and respects snoozes", () => {
  const now = 1_700_000_000_000;
  const state: NeedsYouState = {
    dockets: [
      docket("D-1", { live: live("b1", "blocked", { msg: "Run bash?" }) }),
      docket("D-2", { live: live("b2", "error", { msg: "Crashed" }) }),
      docket("D-3", { live: live("b3", "done") }),
      // Closed docket with error/done should not count; closed docket with blocked DOES count.
      docket("D-4", { status: "done", live: live("b4", "done") }),
      docket("D-5", { status: "done", live: live("b5", "blocked", { msg: "Still asking" }) }),
      // Working docket should not count.
      docket("D-6", { live: live("b6", "working") }),
    ],
    messages: [message(7)],
    review: {
      enabled: true,
      paused: false,
      rex_reviewer_running: true,
      prs: [
        reviewPr("acme/api#42", { kind: "ready", text: "Checked review ready", round: 1 }),
        reviewPr("acme/api#43", null),
      ],
    },
  };

  // Answerable asks without snooze: D-1 (blocked), D-5 (blocked), m7 (message), rv:acme/api#42 (review) => 4.
  // D-2 (error) is counted separately as failedCount = 1; D-3 (done) stays in visibleNeedsYou without inflating the badge.
  assert.equal(needsYouCount(state, now, {}), 4);
  assert.equal(failedCount(state, now, {}), 1);
  assert.equal(visibleNeedsYou(state, now, {}).length, 6);
  assert.equal(
    visibleNeedsYou(state, now, {}).filter((i) => isAnswerableKind(i.kind)).length,
    needsYouCount(state, now, {}),
    "Inbox header waiting count matches sidebar/tab badge count",
  );
  assert.equal(hasUrgent(state, now, {}), true);

  // Active snooze hides items; expired snooze does not.
  const snoozed = {
    "D-1": now + 30 * 60_000,
    m7: now + 60_000,
    "rv:acme/api#42": now - 1, // expired!
  };
  assert.equal(needsYouCount(state, now, snoozed), 2);
  assert.equal(failedCount(state, now, snoozed), 1);
  assert.deepEqual(
    visibleNeedsYou(state, now, snoozed)
      .map((i) => i.key)
      .sort(),
    ["D-2", "D-3", "D-5", "rv:acme/api#42"],
  );
  assert.equal(hasUrgent(state, now, snoozed), true);

  // Snoozing all urgent items leaves only the finished-turn item (D-3): count is 0, urgent alert is false.
  const snoozeAllUrgent = {
    "D-1": now + 60_000,
    "D-2": now + 60_000,
    "D-5": now + 60_000,
    m7: now + 60_000,
    "rv:acme/api#42": now + 60_000,
  };
  assert.equal(needsYouCount(state, now, snoozeAllUrgent), 0);
  assert.equal(failedCount(state, now, snoozeAllUrgent), 0);
  assert.equal(hasUrgent(state, now, snoozeAllUrgent), false);

  // Null/empty state returns 0 / false.
  assert.equal(needsYouCount(null, now, {}), 0);
  assert.equal(failedCount(null, now, {}), 0);
  assert.equal(hasUrgent(null, now, {}), false);
});

test("needsYouCount reads localStorage wh:snooze safely when present or absent", () => {
  const now = 1_700_000_000_000;
  const state: NeedsYouState = {
    dockets: [
      docket("D-1", { live: live("b1", "blocked") }),
      docket("D-2", { live: live("b2", "done") }),
      docket("D-3", { live: live("b3", "error") }),
    ],
    messages: [message(9)],
  };

  // Without localStorage (Node default): D-1 (blocked) + m9 (message) = 2; D-3 (error) separate; D-2 (done) excluded.
  assert.deepEqual(readSnoozed(now), {});
  assert.equal(needsYouCount(state, now), 2);
  assert.equal(failedCount(state, now), 1);

  // With a mock localStorage containing an active snooze on D-1 and an expired snooze on m9.
  const store = new Map<string, string>();
  store.set(SNOOZE_STORAGE_KEY, JSON.stringify({ "D-1": now + 10_000, m9: now - 10_000 }));
  const prev = globalThis.localStorage;
  Object.defineProperty(globalThis, "localStorage", {
    configurable: true,
    value: {
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => void store.set(k, v),
      removeItem: (k: string) => void store.delete(k),
    },
  });
  try {
    assert.deepEqual(readSnoozed(now), { "D-1": now + 10_000 });
    assert.equal(needsYouCount(state, now), 1);
    assert.equal(hasUrgent(state, now), true);

    // Corrupt JSON in localStorage is handled safely.
    store.set(SNOOZE_STORAGE_KEY, "{not-json");
    assert.deepEqual(readSnoozed(now), {});
    assert.equal(needsYouCount(state, now), 2);
  } finally {
    if (prev === undefined) delete (globalThis as { localStorage?: unknown }).localStorage;
    else Object.defineProperty(globalThis, "localStorage", { configurable: true, value: prev });
  }
});
