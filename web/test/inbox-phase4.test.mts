// Phase 4 Inbox slice: 5-second delayed undo controller, Revise/Discard guards,
// Markdown body preview clamping, triage filtering/grouping, and snooze storage.
import assert from "node:assert/strict";
import { afterEach, test } from "node:test";
import type { Docket, Live, Msg, ReviewPr } from "../src/api.ts";
import {
  SNOOZE_KEY,
  UNDO_MS,
  bodyPreview,
  cancelDelayedAction,
  clearAllDelayedActions,
  filterInboxItems,
  groupInboxByDocket,
  inboxFacets,
  isActionPending,
  isDiscardOption,
  isReviseOption,
  isSnoozed,
  itemRepo,
  itemRuntime,
  itemSession,
  loadSnoozes,
  partitionSnoozed,
  pendingActionKeys,
  pruneSnoozes,
  scheduleDelayedAction,
  snoozeItem,
  snoozeUntil,
  subscribePendingActions,
  tomorrowMorningMs,
  unsnoozeItem,
  type InboxItemLike,
} from "../src/undo.ts";

afterEach(() => {
  clearAllDelayedActions();
});

const mkDocket = (id: string, o: Partial<Docket> = {}): Docket =>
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
    updated_at: "2026-12-07T01:00:00Z",
    entries: 1,
    head: "",
    short_head: "",
    live: null,
    quick: false,
    ...o,
  }) as Docket;

const mkLive = (o: Partial<Live> = {}): Live => ({
  block: "block:pane-1",
  runtime: "rex",
  app: "claude-code",
  state: "blocked",
  rex_session: "wheelhouse",
  pane: "builder",
  cwd: "/Users/jordan/git/captjt/rex-hub",
  ...o,
});

const mkItem = (key: string, kind: InboxItemLike["kind"], d: Docket, o: Partial<InboxItemLike> = {}): InboxItemLike => ({
  key,
  kind,
  d,
  ...o,
});

// ---- 5-second undo controller ----

test("scheduleDelayedAction waits 5000ms before committing", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  assert.equal(UNDO_MS, 5000);

  let committed = 0;
  let updates = 0;
  const unsub = subscribePendingActions(() => {
    updates++;
  });

  scheduleDelayedAction({
    key: "review-post:org/repo#42",
    onCommit: () => {
      committed++;
    },
  });

  assert.equal(isActionPending("review-post:org/repo#42"), true);
  assert.equal(pendingActionKeys().has("review-post:org/repo#42"), true);
  assert.equal(committed, 0);

  t.mock.timers.tick(4999);
  assert.equal(committed, 0, "must not commit before 5000ms");
  assert.equal(isActionPending("review-post:org/repo#42"), true);

  t.mock.timers.tick(1);
  assert.equal(committed, 1, "commits at 5000ms");
  assert.equal(isActionPending("review-post:org/repo#42"), false);
  assert.equal(updates, 2, "notifies on schedule and on commit");
  unsub();
});

test("cancel() prevents Post review, Discard, and Deny actions from ever firing", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });

  const fired: string[] = [];
  const cancelled: string[] = [];

  const postHandle = scheduleDelayedAction({
    key: "review-post:captjt/rex-hub#101",
    onCommit: () => {
      fired.push("post");
    },
    onCancel: () => {
      cancelled.push("post");
    },
  });
  const discardHandle = scheduleDelayedAction({
    key: "discard:m:17",
    onCommit: () => {
      fired.push("discard");
    },
    onCancel: () => {
      cancelled.push("discard");
    },
  });
  scheduleDelayedAction({
    key: "deny:D-454",
    onCommit: () => {
      fired.push("deny");
    },
    onCancel: () => {
      cancelled.push("deny");
    },
  });

  t.mock.timers.tick(2500);
  assert.equal(postHandle.cancel(), true);
  assert.equal(postHandle.cancel(), false, "second cancel is a no-op");
  assert.equal(discardHandle.cancel(), true);
  assert.equal(cancelDelayedAction("deny:D-454"), true);

  t.mock.timers.tick(10_000);
  assert.deepEqual(fired, [], "none of the cancelled actions commit");
  assert.deepEqual(cancelled, ["post", "discard", "deny"]);
  assert.equal(pendingActionKeys().size, 0);
});

test("flush() commits immediately and re-scheduling same key cancels prior timer", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });

  const log: string[] = [];
  scheduleDelayedAction({
    key: "deny:D-1",
    onCommit: () => {
      log.push("first");
    },
    onCancel: () => {
      log.push("first-cancelled");
    },
  });
  const second = scheduleDelayedAction({
    key: "deny:D-1",
    onCommit: () => {
      log.push("second");
    },
  });

  assert.deepEqual(log, ["first-cancelled"]);
  second.flush();
  assert.deepEqual(log, ["first-cancelled", "second"]);
  assert.equal(isActionPending("deny:D-1"), false);

  t.mock.timers.tick(10_000);
  assert.deepEqual(log, ["first-cancelled", "second"], "no duplicate commit after flush");
});

// ---- Revise & Discard option classification ----

test("isReviseOption matches Revise variants and rejects other options", () => {
  assert.equal(isReviseOption("Revise"), true);
  assert.equal(isReviseOption("Revise plan"), true);
  assert.equal(isReviseOption("  revise with notes  "), true);
  assert.equal(isReviseOption("REVISE"), true);
  assert.equal(isReviseOption("Approve"), false);
  assert.equal(isReviseOption("Approve plan"), false);
  assert.equal(isReviseOption("Discard"), false);
  assert.equal(isReviseOption("Supervise"), false);
  assert.equal(isReviseOption("Revised"), false, "word boundary avoids matching past participle");
});

test("isDiscardOption matches Discard variants and rejects other options", () => {
  assert.equal(isDiscardOption("Discard"), true);
  assert.equal(isDiscardOption("discard"), true);
  assert.equal(isDiscardOption("Discard plan"), true);
  assert.equal(isDiscardOption("  Discard draft "), true);
  assert.equal(isDiscardOption("Approve"), false);
  assert.equal(isDiscardOption("Revise"), false);
  assert.equal(isDiscardOption("Keep"), false);
});

// ---- Markdown body preview clamping ----

test("bodyPreview strips Markdown headings, bullets, blockquotes, and clamps to 3 lines", () => {
  const md = [
    "",
    "# Plan for D-454",
    "---",
    "> **Summary:** Wire `scheduleDelayedAction` across [Inbox](https://example.com)",
    "- [ ] Add `body_preview` helper in undo.ts",
    "2. Add inline quick-reply to finished turns",
    "* Fourth line should be clamped out",
    "```ts",
    "const ignored = true;",
    "```",
  ].join("\n");

  const preview = bodyPreview(md, 3);
  assert.equal(
    preview,
    [
      "Plan for D-454",
      "Summary: Wire scheduleDelayedAction across Inbox",
      "Add body_preview helper in undo.ts",
    ].join("\n"),
  );
  assert.equal(preview.split("\n").length, 3);
  assert.equal(bodyPreview("", 3), "");
  assert.equal(bodyPreview(null, 3), "");
  assert.equal(bodyPreview("Only one line", 3), "Only one line");
});

// ---- Triage filtering & docket grouping ----

test("filterInboxItems filters by repo, session, and runtime, and inboxFacets derives sorted facets", () => {
  const d1 = mkDocket("D-1", {
    session: "work",
    live: mkLive({ block: "block:1", runtime: "rex", rex_session: "work", cwd: "/Users/jordan/git/alpha/" }),
  });
  const d2 = mkDocket("D-2", {
    session: "personal",
    live: mkLive({ block: "rex-9", runtime: undefined, rex_session: "personal", cwd: "/Users/jordan/git/beta" }),
  });
  const pr: ReviewPr = {
    key: "org/gamma#7",
    full_key: "org/gamma#7",
    repo: "org/gamma",
    pr: 7,
    state: "reviewing",
    phase: "awaiting",
    round: 1,
    reviewers: [],
    history: [],
    attention: { kind: "ready", text: "Ready", round: 1 },
  };
  const d3 = mkDocket("org/gamma#7", { entries: 0, live: null });

  const items: InboxItemLike[] = [
    mkItem("D-1", "blocked", d1, { live: d1.live }),
    mkItem("D-2", "done", d2, { live: d2.live }),
    mkItem("rv:org/gamma#7", "review", d3, { p: pr }),
  ];

  assert.equal(itemRepo(items[0]), "alpha");
  assert.equal(itemRuntime(items[0]), "rex");
  assert.equal(itemSession(items[0]), "work");

  assert.equal(itemRepo(items[1]), "beta");
  assert.equal(itemRuntime(items[1]), "rex");
  assert.equal(itemSession(items[1]), "personal");

  assert.equal(itemRepo(items[2]), "org/gamma");
  assert.equal(itemRuntime(items[2]), null);
  assert.equal(itemSession(items[2]), null);

  assert.deepEqual(inboxFacets(items), {
    repos: ["alpha", "beta", "org/gamma"],
    sessions: ["personal", "work"],
    runtimes: ["rex"],
  });

  assert.deepEqual(
    filterInboxItems(items, {}).map((i) => i.key),
    ["D-1", "D-2", "rv:org/gamma#7"],
  );
  assert.deepEqual(
    filterInboxItems(items, { repo: "org/gamma" }).map((i) => i.key),
    ["rv:org/gamma#7"],
  );
  assert.deepEqual(
    filterInboxItems(items, { session: "work" }).map((i) => i.key),
    ["D-1"],
  );
  assert.deepEqual(
    filterInboxItems(items, { runtime: "rex" }).map((i) => i.key),
    ["D-1", "D-2"],
  );
  assert.deepEqual(
    filterInboxItems(items, { runtime: "rex", session: "personal" }).map((i) => i.key),
    ["D-2"],
  );
  assert.deepEqual(
    filterInboxItems(items, { runtime: "rex", repo: "org/gamma" }),
    [],
  );
});

test("groupInboxByDocket groups multiple asks for the same docket together in priority order", () => {
  const d10 = mkDocket("D-10");
  const d20 = mkDocket("D-20");
  const m1: Msg = { id: 1, docket: "D-10", from: "wheelhouse", to: "me", body: "Approve plan?", options: ["Approve", "Revise", "Discard"], status: "open", created_at: "2026-12-07T01:00:00Z" };

  const items: InboxItemLike[] = [
    mkItem("D-10:block:1", "blocked", d10, { live: mkLive({ block: "block:1" }) }),
    mkItem("D-20", "blocked", d20, { live: mkLive({ block: "block:2" }) }),
    mkItem("m1", "message", d10, { m: m1 }),
    mkItem("D-10:block:3", "error", d10, { live: mkLive({ block: "block:3", state: "error" }) }),
  ];

  const groups = groupInboxByDocket(items);
  assert.equal(groups.length, 2);
  assert.equal(groups[0].docketId, "D-10");
  assert.deepEqual(
    groups[0].items.map((i) => i.key),
    ["D-10:block:1", "m1", "D-10:block:3"],
  );
  assert.equal(groups[1].docketId, "D-20");
  assert.deepEqual(
    groups[1].items.map((i) => i.key),
    ["D-20"],
  );
});

// ---- Snooze storage & expiry ----

test("snooze hides active snoozed items, expires past timestamps, and handles missing localStorage", () => {
  // Without localStorage in Node, loadSnoozes degrades gracefully.
  assert.deepEqual(loadSnoozes(1000), {});

  const now = Date.UTC(2026, 11, 7, 10, 0, 0);
  const pruned = pruneSnoozes({ active: now + 60_000, expired: now - 1, exactNow: now, bad: Number.NaN }, now);
  assert.deepEqual(pruned, { active: now + 60_000 });

  assert.equal(isSnoozed("active", pruned, now), true);
  assert.equal(isSnoozed("expired", pruned, now), false);
  assert.equal(isSnoozed("active", pruned, now + 60_001), false);

  // Install mock localStorage and window event target to verify persistence & event dispatch.
  const storeMap = new Map<string, string>();
  let events = 0;
  const prevStorage = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  const prevWindow = Object.getOwnPropertyDescriptor(globalThis, "window");

  Object.defineProperty(globalThis, "localStorage", {
    configurable: true,
    value: {
      getItem: (k: string) => storeMap.get(k) ?? null,
      setItem: (k: string, v: string) => {
        storeMap.set(k, v);
      },
      removeItem: (k: string) => {
        storeMap.delete(k);
      },
    },
  });
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: {
      dispatchEvent: (ev: Event) => {
        if (ev.type === "wh:snooze-changed") events++;
        return true;
      },
    },
  });

  try {
    const until = snoozeItem("D-454", 30, now);
    assert.equal(until, now + 30 * 60_000);
    assert.equal(events, 1);
    assert.ok(storeMap.has(SNOOZE_KEY));

    const loaded = loadSnoozes(now);
    assert.equal(loaded["D-454"], until);
    assert.equal(isSnoozed("D-454", undefined, now), true);

    const rows = [{ key: "D-454" }, { key: "D-455" }];
    const part1 = partitionSnoozed(rows, loaded, now);
    assert.deepEqual(part1.visible.map((r) => r.key), ["D-455"]);
    assert.deepEqual(part1.snoozed.map((r) => r.key), ["D-454"]);

    // After 31 minutes, D-454 expires and returns to visible.
    const later = now + 31 * 60_000;
    const part2 = partitionSnoozed(rows, loadSnoozes(later), later);
    assert.deepEqual(part2.visible.map((r) => r.key), ["D-454", "D-455"]);
    assert.deepEqual(part2.snoozed, []);

    // Explicit snoozeUntil + unsnoozeItem.
    const tmrw = tomorrowMorningMs(now);
    assert.ok(tmrw > now);
    snoozeUntil("m42", tmrw, now);
    assert.equal(isSnoozed("m42", undefined, now), true);
    unsnoozeItem("m42", now);
    assert.equal(isSnoozed("m42", undefined, now), false);
    assert.equal(events, 3);
  } finally {
    if (prevStorage) Object.defineProperty(globalThis, "localStorage", prevStorage);
    else delete (globalThis as Record<string, unknown>).localStorage;
    if (prevWindow) Object.defineProperty(globalThis, "window", prevWindow);
    else delete (globalThis as Record<string, unknown>).window;
  }
});
