// Phase 5 Display slice (5.2 web-display): UI preference normalization,
// live settings SSE change detection, saved-view filtering (all 5 starter views
// + custom filters), docket ordering, slug generation, landing routes, and repo derivation.
import assert from "node:assert/strict";
import { test } from "node:test";
import type { BuildTask, Docket, HubState, Live, Msg, ReviewPr } from "../src/api.ts";
import {
  BUILTIN_VIEWS,
  BUILTIN_VIEW_IDS,
  DEFAULT_DESKTOP_PREFS,
  DEFAULT_PHONE_PREFS,
  DEFAULT_UI_PREFS,
  attentionGroupKey,
  deleteCustomView,
  docketNeedsYou,
  docketRepo,
  getUiPrefsSnapshot,
  landingToPath,
  loadUiPrefs,
  matchesSavedView,
  normalizeUiResponse,
  resetUiProfile,
  saveCustomView,
  saveUiPref,
  slugifyViewId,
  sortDocketsByOrder,
  uiChangedInEvent,
  type SavedView,
} from "../src/uiPrefs.ts";

const mkLive = (o: Partial<Live> = {}): Live => ({
  block: "herdr:pane-1",
  runtime: "herdr",
  app: "claude-code",
  state: "working",
  rex_session: "wheelhouse",
  pane: "builder",
  cwd: "/Users/jordan/git/captjt/rex-hub",
  ...o,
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

const mkState = (o: Partial<HubState> = {}): HubState => ({
  messages: [],
  owner: "jordan",
  hooks: true,
  linear: true,
  rex: { connected: true },
  dockets: [],
  asks: [],
  agents: [],
  attention: [],
  ...o,
});

const mkView = (filters: Partial<SavedView["filters"]>, o: Partial<SavedView> = {}): SavedView => ({
  id: "custom",
  name: "Custom",
  builtin: false,
  filters: {
    needs_me: false,
    stalled: false,
    ...filters,
  },
  group_by: "attention",
  order_by: "updated",
  layout: "list",
  ...o,
});

// ---- uiChangedInEvent ----

test("uiChangedInEvent matches ui.*, ui, and file:settings.json while ignoring unrelated keys", () => {
  assert.equal(uiChangedInEvent(new Set()), false);
  assert.equal(uiChangedInEvent(new Set(["review.max_rounds", "build.paused"])), false);
  assert.equal(uiChangedInEvent(new Set(["doc:guide/pr-style.md"])), false);
  assert.equal(uiChangedInEvent(new Set(["ui"])), true);
  assert.equal(uiChangedInEvent(new Set(["ui.desktop.density"])), true);
  assert.equal(uiChangedInEvent(new Set(["ui.phone.tabs"])), true);
  assert.equal(uiChangedInEvent(new Set(["ui.views"])), true);
  assert.equal(uiChangedInEvent(new Set(["review.paused", "file:settings.json"])), true);
});

// ---- normalizeUiResponse ----

test("normalizeUiResponse fills missing fields with defaults and preserves valid overrides", () => {
  assert.deepEqual(normalizeUiResponse(null), DEFAULT_UI_PREFS);
  assert.deepEqual(normalizeUiResponse("not-an-object"), DEFAULT_UI_PREFS);

  const partial = normalizeUiResponse({
    version: 7,
    desktop: {
      density: "compact",
      font_size: "large",
      landing: "active",
      list_layout: "board",
      group_by: "repo",
      order_by: "priority",
      row_fields: ["id", "repo"],
      inspector_open: false,
    },
    phone: {
      density: "comfortable",
      tabs: ["inbox", "builds"],
    },
    views: [
      ...BUILTIN_VIEWS,
      mkView({ repo: "captjt/rex-hub" }, { id: "rex-hub", name: "Rex Hub" }),
    ],
  });

  assert.equal(partial.version, 7);
  assert.equal(partial.desktop.density, "compact");
  assert.equal(partial.desktop.font_size, "large");
  assert.equal(partial.desktop.landing, "active");
  assert.equal(partial.desktop.list_layout, "board");
  assert.equal(partial.desktop.group_by, "repo");
  assert.equal(partial.desktop.order_by, "priority");
  assert.deepEqual(partial.desktop.row_fields, ["id", "repo"]);
  assert.equal(partial.desktop.inspector_open, false);
  assert.deepEqual(partial.desktop.sidebar_order, DEFAULT_DESKTOP_PREFS.sidebar_order);
  assert.deepEqual(partial.desktop.pinned_views, DEFAULT_DESKTOP_PREFS.pinned_views);

  assert.equal(partial.phone.density, "comfortable");
  assert.equal(partial.phone.font_size, DEFAULT_PHONE_PREFS.font_size);
  assert.deepEqual(partial.phone.tabs, ["inbox", "builds"]);
  assert.equal(partial.views.length, BUILTIN_VIEWS.length + 1);
  assert.equal(partial.views[partial.views.length - 1].id, "rex-hub");
});

// ---- landingToPath ----

test("landingToPath maps all 5 landing views and falls back to /inbox", () => {
  assert.equal(landingToPath("inbox"), "/inbox");
  assert.equal(landingToPath("active"), "/view/active");
  assert.equal(landingToPath("reviews"), "/reviews");
  assert.equal(landingToPath("builds"), "/builds");
  assert.equal(landingToPath("agents"), "/agents");
  assert.equal(landingToPath("unknown"), "/inbox");
  assert.equal(landingToPath(undefined), "/inbox");
});

// ---- docketRepo ----

test("docketRepo derives repo from build task, review PR, or live/agent cwd", () => {
  const buildTask: BuildTask = {
    docket: "D-1",
    key: "D-1",
    title: "Build",
    source: "docket",
    repo: "acme/api",
    state: "active",
    plan_version: 1,
    check_n: 0,
    fix_used: 0,
    builder: {},
    checker: {},
    decisions: [],
    asks: [],
  };
  const pr: ReviewPr = {
    key: "acme/web#12",
    full_key: "acme/web#12",
    repo: "acme/web",
    pr: 12,
    state: "reviewing",
    round: 1,
    reviewers: [],
    history: [],
    docket: "D-2",
  };
  const state = mkState({
    build: { paused: false, tasks: [buildTask] },
    review: { enabled: true, paused: false, rex_reviewer_running: false, prs: [pr] },
  });

  const d1 = mkDocket("D-1", {
    live: mkLive({ cwd: "/Users/jordan/git/other/ignored" }),
  });
  const d2 = mkDocket("D-2");
  const d3 = mkDocket("D-3", {
    live: mkLive({ cwd: "/Users/jordan/git/captjt/rex-hub/" }),
  });
  const d4 = mkDocket("D-4", {
    agent: { app: "codex", host: "local", block: "rex-1", rex_session: "work", pane: "p1", cwd: "/Users/jordan/git/org/cli" },
  });
  const d5 = mkDocket("D-5", {
    agent: { app: "codex", host: "local", block: "rex-2", rex_session: "work", pane: "p2", cwd: "/single" },
  });
  const d6 = mkDocket("D-6");

  assert.equal(docketRepo(d1, state), "acme/api");
  assert.equal(docketRepo(d2, state), "acme/web");
  assert.equal(docketRepo(d3, state), "captjt/rex-hub");
  assert.equal(docketRepo(d4, state), "org/cli");
  assert.equal(docketRepo(d5, state), "single");
  assert.equal(docketRepo(d6, state), null);
});

// ---- matchesSavedView: all 5 built-in starter views ----

test("matchesSavedView evaluates all 5 built-in starter views accurately", () => {
  const byId = new Map(BUILTIN_VIEWS.map((v) => [v.id, v]));
  assert.equal(byId.size, 5);

  const dBlocked = mkDocket("D-10", {
    protocol: "agent",
    status: "in_progress",
    live: mkLive({ state: "blocked", msg: "Allow edit?" }),
  });
  const dBuilding = mkDocket("D-11", {
    protocol: "build",
    status: "in_progress",
    live: mkLive({ state: "working" }),
  });
  const dBuildDone = mkDocket("D-12", {
    protocol: "build",
    status: "done",
  });
  const dReview = mkDocket("D-13", {
    protocol: "review",
    status: "todo",
  });
  const dHeld = mkDocket("D-14", {
    protocol: "agent",
    status: "in_progress",
    hold: "Waiting for staging deploy",
  });
  const dMsg = mkDocket("D-15", {
    protocol: "agent",
    status: "in_progress",
    live: mkLive({ state: "working" }),
  });
  const dQuiet = mkDocket("D-16", {
    protocol: "agent",
    status: "todo",
  });
  const dDropped = mkDocket("D-17", {
    protocol: "agent",
    status: "dropped",
  });

  const msg: Msg = {
    id: 5,
    docket: "D-15",
    from: "wheelhouse",
    to: "me",
    body: "Approve plan?",
    options: ["Approve"],
    status: "open",
    created_at: "2026-12-07T02:00:00Z",
  };
  const pr: ReviewPr = {
    key: "acme/web#99",
    full_key: "acme/web#99",
    repo: "acme/web",
    pr: 99,
    state: "reviewing",
    round: 1,
    reviewers: [],
    history: [],
    docket: "D-13",
    attention: { kind: "ready", text: "Ready to post", round: 1 },
  };
  const state = mkState({
    messages: [msg],
    review: { enabled: true, paused: false, rex_reviewer_running: false, prs: [pr] },
    attention: [{ docket: "D-16", title: "Quiet", kind: "quiet", text: "Quiet for 2h" }],
  });

  const all = [dBlocked, dBuilding, dBuildDone, dReview, dHeld, dMsg, dQuiet, dDropped];
  const ids = (viewId: string) =>
    all.filter((d) => matchesSavedView(d, byId.get(viewId)!, state)).map((d) => d.id);

  assert.deepEqual(ids("waiting-on-me"), ["D-10", "D-13", "D-15"]);
  assert.deepEqual(ids("building"), ["D-11"]);
  assert.deepEqual(ids("reviewing"), ["D-13"]);
  assert.deepEqual(ids("stalled"), ["D-14", "D-16"]);
  assert.deepEqual(ids("by-repo"), ["D-10", "D-11", "D-13", "D-14", "D-15", "D-16"]);
});

// ---- matchesSavedView: custom filters ----

test("matchesSavedView handles custom repo, session, runtime, protocol, status, needs_me, and stalled filters", () => {
  const dHerdr = mkDocket("D-20", {
    status: "in_progress",
    protocol: "build",
    agent: { app: "claude-code", host: "local", block: "herdr:b1", rex_session: "alpha", pane: "p1", cwd: "/tmp/acme/api" },
    live: mkLive({ block: "herdr:b1", runtime: "herdr", rex_session: "alpha", state: "working", cwd: "/tmp/acme/api" }),
  });
  const dRexError = mkDocket("D-21", {
    status: "todo",
    protocol: "agent",
    agent: { app: "codex", host: "local", block: "rex-77", rex_session: "beta", pane: "p2", cwd: "/tmp/acme/web" },
    live: mkLive({ block: "rex-77", runtime: "rex", rex_session: "beta", state: "error", stale: true, cwd: "/tmp/acme/web" }),
  });
  const dDone = mkDocket("D-22", {
    status: "done",
    protocol: "none",
    agent: { app: "claude-code", host: "local", block: "herdr:b2", rex_session: "alpha", pane: "p3", cwd: "/tmp/acme/api" },
  });
  const state = mkState();
  const dockets = [dHerdr, dRexError, dDone];

  assert.deepEqual(
    dockets.filter((d) => matchesSavedView(d, mkView({ repo: "acme/api" }), state)).map((d) => d.id),
    ["D-20", "D-22"],
  );
  assert.deepEqual(
    dockets.filter((d) => matchesSavedView(d, mkView({ session: "beta" }), state)).map((d) => d.id),
    ["D-21"],
  );
  assert.deepEqual(
    dockets.filter((d) => matchesSavedView(d, mkView({ runtime: "herdr" }), state)).map((d) => d.id),
    ["D-20", "D-22"],
  );
  assert.deepEqual(
    dockets.filter((d) => matchesSavedView(d, mkView({ runtime: "rex" }), state)).map((d) => d.id),
    ["D-21"],
  );
  assert.deepEqual(
    dockets.filter((d) => matchesSavedView(d, mkView({ protocol: "none" }), state)).map((d) => d.id),
    ["D-22"],
  );
  assert.deepEqual(
    dockets.filter((d) => matchesSavedView(d, mkView({ status: ["done"] }), state)).map((d) => d.id),
    ["D-22"],
  );
  assert.deepEqual(
    dockets.filter((d) => matchesSavedView(d, mkView({ stalled: true }), state)).map((d) => d.id),
    ["D-21"],
  );
  // Combined multi-filter predicate.
  assert.deepEqual(
    dockets
      .filter((d) =>
        matchesSavedView(
          d,
          mkView({ repo: "acme/api", session: "alpha", runtime: "herdr", protocol: "build", status: ["in_progress"] }),
          state,
        ),
      )
      .map((d) => d.id),
    ["D-20"],
  );
});

// ---- sortDocketsByOrder ----

test("sortDocketsByOrder supports updated, created, priority, and title without mutating input", () => {
  const dTodo = mkDocket("D-1", {
    title: "Zebra task",
    status: "todo",
    created_at: "2026-12-01T00:00:00Z",
    updated_at: "2026-12-07T04:00:00Z",
  });
  const dWorking = mkDocket("D-2", {
    title: "alpha task",
    status: "in_progress",
    created_at: "2026-12-05T00:00:00Z",
    updated_at: "2026-12-07T02:00:00Z",
    live: mkLive({ state: "working" }),
  });
  const dBlocked = mkDocket("D-3", {
    title: "Middle task",
    status: "in_progress",
    created_at: "2026-12-03T00:00:00Z",
    updated_at: "2026-12-07T01:00:00Z",
    live: mkLive({ state: "blocked" }),
  });
  const dError = mkDocket("D-4", {
    title: "Beta task",
    status: "in_progress",
    created_at: "2026-12-06T00:00:00Z",
    updated_at: "2026-12-07T03:00:00Z",
    live: mkLive({ state: "error" }),
  });

  const input = [dTodo, dWorking, dBlocked, dError];
  const snapshot = input.map((d) => d.id);

  assert.deepEqual(
    sortDocketsByOrder(input, "updated").map((d) => d.id),
    ["D-1", "D-4", "D-2", "D-3"],
  );
  assert.deepEqual(
    sortDocketsByOrder(input, "created").map((d) => d.id),
    ["D-4", "D-2", "D-3", "D-1"],
  );
  assert.deepEqual(
    sortDocketsByOrder(input, "priority").map((d) => d.id),
    ["D-3", "D-4", "D-2", "D-1"],
  );
  assert.deepEqual(
    sortDocketsByOrder(input, "title").map((d) => d.id),
    ["D-2", "D-4", "D-3", "D-1"],
  );
  assert.deepEqual(
    input.map((d) => d.id),
    snapshot,
    "sortDocketsByOrder must not mutate input array",
  );
});

// ---- slugifyViewId ----

test("slugifyViewId produces valid lowercase slugs, avoids built-ins and duplicates", () => {
  assert.equal(slugifyViewId("API Work!", new Set()), "api-work");
  assert.equal(slugifyViewId("   !!!   ", new Set()), "view");

  // Built-in collisions get numbered suffixes.
  for (const builtinId of BUILTIN_VIEW_IDS) {
    const slug = slugifyViewId(builtinId.replace(/-/g, " "), new Set());
    assert.notEqual(slug, builtinId);
    assert.match(slug, /^[a-z0-9-]{1,48}$/);
  }
  assert.equal(slugifyViewId("Waiting on me", new Set()), "waiting-on-me-2");
  assert.equal(slugifyViewId("Waiting on me", new Set(["waiting-on-me-2"])), "waiting-on-me-3");

  // Duplicate custom IDs increment cleanly.
  const existing = new Set(["api-work", "api-work-2"]);
  assert.equal(slugifyViewId("API Work", existing), "api-work-3");

  // Long names stay within 48 chars.
  const longSlug = slugifyViewId("a".repeat(80), new Set());
  assert.ok(longSlug.length >= 1 && longSlug.length <= 48);
  assert.match(longSlug, /^[a-z0-9-]+$/);
});

// ---- B1: POST /api/settings payload shape + failure revert ----

test("B1: saveUiPref, resetUiProfile, saveCustomView, deleteCustomView post top-level {ui} and revert on failure", async () => {
  const calls: Array<{ url: string; method: string; body: Record<string, unknown> | null }> = [];
  let failNextPost = false;
  let serverState = {
    version: 1,
    desktop: { ...DEFAULT_DESKTOP_PREFS },
    phone: { ...DEFAULT_PHONE_PREFS },
    views: [...BUILTIN_VIEWS],
  };

  const prevFetch = globalThis.fetch;
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input);
    const method = init?.method ?? "GET";
    const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : null;
    calls.push({ url, method, body });
    if (method === "GET" && url === "/api/views") {
      return new Response(JSON.stringify(serverState), { status: 200, headers: { "content-type": "application/json" } });
    }
    if (method === "POST" && url === "/api/settings") {
      if (failNextPost) {
        failNextPost = false;
        return new Response(JSON.stringify({ error: "unknown setting settings" }), { status: 400, headers: { "content-type": "application/json" } });
      }
      return new Response(JSON.stringify({ ok: true, version: ++serverState.version, changed: ["ui"] }), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    }
    return new Response("not found", { status: 404 });
  }) as typeof fetch;

  try {
    await loadUiPrefs();
    calls.length = 0;

    // 1. saveUiPref posts top-level { ui: { desktop: ... } } with NO settings wrapper.
    await saveUiPref("desktop", { density: "compact" });
    const post1 = calls.find((c) => c.method === "POST");
    assert.ok(post1, "expected POST /api/settings");
    assert.equal("settings" in (post1.body ?? {}), false, "must NOT wrap payload in { settings: ... }");
    assert.deepEqual((post1.body as { ui?: unknown }).ui, { desktop: { density: "compact" } });

    // 2. resetUiProfile posts top-level { ui: { desktop: null } }.
    calls.length = 0;
    await resetUiProfile("desktop");
    const post2 = calls.find((c) => c.method === "POST");
    assert.ok(post2);
    assert.equal("settings" in (post2.body ?? {}), false);
    assert.deepEqual((post2.body as { ui?: unknown }).ui, { desktop: null });

    // 3. saveCustomView posts top-level { ui: { views: [...], desktop: { pinned_views: [...] } } }.
    calls.length = 0;
    const customView: SavedView = {
      id: "my-api",
      name: "My API",
      builtin: false,
      filters: { repo: "acme/api", needs_me: false, stalled: false },
      group_by: "repo",
      order_by: "updated",
      layout: "list",
    };
    await saveCustomView(customView, true);
    const post3 = calls.find((c) => c.method === "POST");
    assert.ok(post3);
    assert.equal("settings" in (post3.body ?? {}), false);
    assert.ok(Array.isArray((post3.body as { ui?: { views?: unknown[] } }).ui?.views));
    assert.equal((post3.body as { ui?: { views?: Array<{ id: string }> } }).ui?.views?.[0]?.id, "my-api");

    // 4. deleteCustomView posts top-level { ui: { views: [], desktop: { pinned_views: [...] } } }.
    calls.length = 0;
    await deleteCustomView("my-api");
    const post4 = calls.find((c) => c.method === "POST");
    assert.ok(post4);
    assert.equal("settings" in (post4.body ?? {}), false);
    assert.deepEqual((post4.body as { ui?: { views?: unknown[] } }).ui?.views, []);

    // 5. Failed save reverts optimistic state immediately and throws (never hides silently).
    failNextPost = true;
    await assert.rejects(() => saveUiPref("desktop", { density: "comfortable" }), /unknown setting/);
    assert.equal(getUiPrefsSnapshot().prefs.desktop.density, "default", "failed save must revert optimistic density immediately");
  } finally {
    globalThis.fetch = prevFetch;
  }
});

// ---- M1: CAS expect + 409 reload, re-apply, retry once ----

test("M1: concurrent saved-view writes send expect, retry on 409, and preserve both views", async () => {
  type CustomViewJson = {
    id: string;
    name: string;
    builtin: boolean;
    filters: Record<string, unknown>;
    group_by: string;
    order_by: string;
    layout: string;
  };
  let serverViews: CustomViewJson[] = [];
  let serverPinned = [...DEFAULT_DESKTOP_PREFS.pinned_views];
  let version = 1;
  const posts: Array<{ body: Record<string, unknown>; status: number }> = [];

  // Simulate another device saving view-b right before Device A's first POST lands.
  let injectedRemoteView = false;
  const remoteView: CustomViewJson = {
    id: "view-b",
    name: "View B",
    builtin: false,
    filters: { repo: "acme/web", session: null, runtime: null, protocol: null, status: null, needs_me: false, stalled: false },
    group_by: "attention",
    order_by: "updated",
    layout: "list",
  };

  const prevFetch = globalThis.fetch;
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input);
    const method = init?.method ?? "GET";
    if (method === "GET" && url === "/api/views") {
      return new Response(
        JSON.stringify({
          version,
          desktop: { ...DEFAULT_DESKTOP_PREFS, pinned_views: serverPinned },
          phone: { ...DEFAULT_PHONE_PREFS },
          views: [...BUILTIN_VIEWS, ...serverViews],
        }),
        { status: 200, headers: { "content-type": "application/json" } },
      );
    }
    if (method === "POST" && url === "/api/settings") {
      const body = JSON.parse(String(init?.body ?? "{}")) as {
        ui?: { views?: CustomViewJson[]; desktop?: { pinned_views?: string[] } };
        expect?: Record<string, unknown>;
      };
      if (!injectedRemoteView) {
        injectedRemoteView = true;
        serverViews = [remoteView];
        serverPinned = [...serverPinned, "view-b"];
        version++;
      }
      const exp = body.expect ?? {};
      const viewsMismatch = "ui.views" in exp && JSON.stringify(exp["ui.views"]) !== JSON.stringify(serverViews);
      const pinnedMismatch =
        "ui.desktop.pinned_views" in exp && JSON.stringify(exp["ui.desktop.pinned_views"]) !== JSON.stringify(serverPinned);
      if (viewsMismatch || pinnedMismatch) {
        posts.push({ body: body as Record<string, unknown>, status: 409 });
        return new Response(JSON.stringify({ error: "ui.views changed since you opened it", conflicts: [] }), {
          status: 409,
          headers: { "content-type": "application/json" },
        });
      }
      if (body.ui?.views) serverViews = body.ui.views;
      if (body.ui?.desktop?.pinned_views) serverPinned = body.ui.desktop.pinned_views;
      version++;
      posts.push({ body: body as Record<string, unknown>, status: 200 });
      return new Response(JSON.stringify({ ok: true, version, changed: ["ui.views", "ui.desktop.pinned_views"] }), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    }
    return new Response("not found", { status: 404 });
  }) as typeof fetch;

  try {
    await loadUiPrefs();
    const viewA: SavedView = {
      id: "view-a",
      name: "View A",
      builtin: false,
      filters: { repo: "acme/api", needs_me: false, stalled: false },
      group_by: "repo",
      order_by: "updated",
      layout: "list",
    };
    const res = await saveCustomView(viewA, true);

    assert.equal(posts.length, 2, "must hit 409 on first POST with stale expect, then reload and retry once");
    assert.equal(posts[0].status, 409);
    assert.ok("expect" in posts[0].body, "first POST must send expect map");
    assert.deepEqual((posts[0].body.expect as Record<string, unknown>)["ui.views"], []);
    assert.equal(posts[1].status, 200);
    assert.deepEqual(
      serverViews.map((v) => v.id).sort(),
      ["view-a", "view-b"],
      "both concurrent views must survive after 409 merge retry",
    );
    assert.ok(serverPinned.includes("view-a") && serverPinned.includes("view-b"), "both views stay pinned");
    assert.deepEqual(
      res.views.filter((v) => !v.builtin).map((v) => v.id).sort(),
      ["view-a", "view-b"],
    );
  } finally {
    globalThis.fetch = prevFetch;
  }
});

// ---- M4: Canonical "Needs you" grouping parity (Active/phone/Mac/Inbox) ----

test("M4: attentionGroupKey places dockets with open questions or review gates in Needs you", () => {
  const d11 = mkDocket("D-11", { live: mkLive({ state: "blocked", msg: "Bash: a11y" }) });
  const d1 = mkDocket("D-1", { live: mkLive({ state: "blocked", msg: "Bash: test" }) });
  const d5 = mkDocket("D-5", { live: mkLive({ state: "done" }) });
  const d9 = mkDocket("D-9", { status: "todo", protocol: "review" });
  const d3 = mkDocket("D-3", { live: mkLive({ state: "error" }) });
  const msg: Msg = {
    id: 4,
    docket: "D-5",
    from: "codex",
    to: "me",
    body: "Reindex now or tonight?",
    options: ["Tonight at 2am", "Now"],
    status: "open",
    created_at: "2026-12-07T02:00:00Z",
  };
  const pr: ReviewPr = {
    key: "acme/web#214",
    full_key: "acme/web#214",
    repo: "acme/web",
    pr: 214,
    state: "reviewing",
    round: 1,
    reviewers: [],
    history: [],
    docket: "D-9",
    attention: { kind: "ready", text: "Ready to post", round: 1 },
  };
  const state = mkState({
    dockets: [d11, d1, d5, d9, d3],
    messages: [msg],
    review: { enabled: true, paused: false, rex_reviewer_running: false, prs: [pr] },
  });

  const needsYou = [d11, d1, d5, d9, d3].filter((d) => attentionGroupKey(d, state) === "blocked").map((d) => d.id);
  assert.deepEqual(needsYou, ["D-11", "D-1", "D-5", "D-9"]);
  assert.equal(attentionGroupKey(d5, state), "blocked", "D-5 with open Codex question belongs in Needs you, not Finished");
  assert.equal(attentionGroupKey(d3, state), "error");
  assert.equal(docketNeedsYou(d5, state), true);
  assert.equal(docketNeedsYou(d3, state), false);
});
