// Single source of truth for navigation routes, sidebar order, keyboard
// shortcuts, and the canonical "needs you" count (F1.1, F1.2, F3.4, F3.7).
// Pure TypeScript (no React/JSX) so `npm test` runs it directly in Node.

import { liveAgents, type Ask, type Attention, type Docket, type HubState, type Msg, type ReviewPr } from "./api.ts";
import { fleetMessageKey, fleetReviewKey, type FleetItems } from "./fleet.ts";

/** Launch / default route for empty hash or `/`. */
export const DEFAULT_ROUTE = "/inbox" as const;

/** High-consequence actions wait this long with Undo before firing. */
export const UNDO_MS = 5000;

/** LocalStorage key for client-side Inbox snoozes (`Record<string, number>` -> expiry epoch ms). */
export const SNOOZE_STORAGE_KEY = "wh:snooze";

/** Resolve a hash/path string to a normalized route; empty or `/` resolves to Inbox. */
export function resolveRoute(path: string): string {
  const clean = path.replace(/^#/, "").trim();
  if (!clean || clean === "/") return DEFAULT_ROUTE;
  return clean.startsWith("/") ? clean : `/${clean}`;
}

/** Whether a sidebar nav item (`path`) is active for the current `here` (`route.join("/")`). */
export function isNavActive(path: string, here: string): boolean {
  return (
    here === path.slice(1) ||
    (path === DEFAULT_ROUTE && here === "") ||
    (path === "/settings" && here.startsWith("settings/")) ||
    (path === "/memory" && here.startsWith("memory/")) ||
    (path === "/effects" && here.startsWith("effects/"))
  );
}

export type SidebarViewId =
  | "inbox"
  | "reviews"
  | "builds"
  | "active"
  | "all"
  | "done"
  | "agents"
  | "traffic"
  | "effects"
  | "team"
  | "memory"
  | "recap"
  | "settings";

export type SidebarView = {
  id: SidebarViewId;
  label: string;
  path: string;
  /** Letter pressed after `g` to jump here. */
  goKey: string;
  /** macOS Cmd shortcut (`⌘1`–`⌘9`, `⌘,`), when fixed. */
  cmdKey?: string;
  /** True for primary nav items; false for Settings (sidebar footer on Web / Settings window on Mac). */
  inMainNav: boolean;
  /** Shown only when the hub belongs to a team workspace. */
  teamOnly?: boolean;
};

/**
 * Exact unified sidebar order across Web desktop, Phone More sheet, and Mac
 * (`mac/Sources/Wheelhouse/Nav.swift` + `RootView.swift`).
 * Memory comes before Recap.
 */
export const SIDEBAR_VIEWS: readonly SidebarView[] = [
  { id: "inbox", label: "Inbox", path: "/inbox", goKey: "i", cmdKey: "⌘1", inMainNav: true },
  { id: "reviews", label: "Reviews", path: "/reviews", goKey: "r", cmdKey: "⌘2", inMainNav: true },
  { id: "builds", label: "Builds", path: "/builds", goKey: "b", cmdKey: "⌘3", inMainNav: true },
  { id: "active", label: "Active", path: "/view/active", goKey: "a", cmdKey: "⌘4", inMainNav: true },
  { id: "all", label: "All dockets", path: "/view/all", goKey: "d", cmdKey: "⌘5", inMainNav: true },
  { id: "done", label: "Done", path: "/view/done", goKey: "x", cmdKey: "⌘6", inMainNav: true },
  { id: "agents", label: "Agents", path: "/agents", goKey: "n", cmdKey: "⌘7", inMainNav: true },
  { id: "traffic", label: "Traffic", path: "/traffic", goKey: "f", inMainNav: true },
  { id: "effects", label: "Effects", path: "/effects", goKey: "e", inMainNav: true },
  { id: "team", label: "Team", path: "/team", goKey: "t", inMainNav: true, teamOnly: true },
  { id: "memory", label: "Memory", path: "/memory", goKey: "m", cmdKey: "⌘8", inMainNav: true },
  { id: "recap", label: "Recap", path: "/recap", goKey: "p", cmdKey: "⌘9", inMainNav: true },
  { id: "settings", label: "Settings", path: "/settings", goKey: "s", cmdKey: "⌘,", inMainNav: false },
] as const;

/** `g` then `<key>` destination map, derived from `SIDEBAR_VIEWS`. */
export const GO_MAP: Readonly<Record<string, string>> = Object.freeze(
  Object.fromEntries(SIDEBAR_VIEWS.map((v) => [v.goKey, v.path])),
);

export type KeyScope = "Global" | "Inbox" | "Docket";

export type KeymapEntry = {
  scope: KeyScope;
  /** Human-readable key label for help sheets. */
  key: string;
  /** Primary key binding when applicable (`KeyboardEvent.key` or range). */
  binding?: string;
  action: string;
  guard?: string;
  undoMs?: number;
};

/**
 * Single shared keymap table (F1.2, F3.4).
 * No key means opposite things in two places: in Inbox, `x` denies with 5s undo
 * and `d` NEVER denies. In Docket, `r` replies and `⇧R` renames.
 */
export const KEYMAP_ENTRIES: readonly KeymapEntry[] = [
  // Global
  { scope: "Global", key: "⌘K / /", binding: "/", action: "Command palette / search" },
  { scope: "Global", key: "⌘,", binding: ",", action: "Settings" },
  { scope: "Global", key: "c", binding: "c", action: "New docket" },
  {
    scope: "Global",
    key: "g then i r b a d x n f e t m p s",
    binding: "g",
    action: "Go to view (Inbox, Reviews, Builds, Active, All, Done, Agents, Traffic, Effects, Team, Memory, Recap, Settings)",
  },

  // Inbox
  { scope: "Inbox", key: "j / ↓", binding: "j", action: "Next row" },
  { scope: "Inbox", key: "k / ↑", binding: "k", action: "Previous row" },
  { scope: "Inbox", key: "↵", binding: "Enter", action: "Open selected docket" },
  { scope: "Inbox", key: "o", binding: "o", action: "Open in Rex / Herdr", guard: "disabled if stale" },
  { scope: "Inbox", key: "a", binding: "a", action: "Approve selected prompt", guard: "disabled if stale" },
  { scope: "Inbox", key: "x", binding: "x", action: "Deny selected prompt", guard: "5-second undo (delayed send)", undoMs: UNDO_MS },
  { scope: "Inbox", key: "r", binding: "r", action: "Reply to selected item (focus reply box / open chat composer)" },
  { scope: "Inbox", key: "p", binding: "p", action: "Post checked review", guard: "5-second undo (delayed post)", undoMs: UNDO_MS },
  { scope: "Inbox", key: "s", binding: "s", action: "Snooze selected item (default 30 min; repeatable to cycle/unsnooze)", guard: "toast with Undo" },
  { scope: "Inbox", key: "e", binding: "e", action: "Mark selected docket Done (or File message)", guard: "5-second undo", undoMs: UNDO_MS },
  {
    scope: "Inbox",
    key: "1–6",
    binding: "1-6",
    action: "Pick message option (or prompt picker choice)",
    guard: "Revise opens reply input; Discard uses 5-second undo",
  },

  // Docket
  { scope: "Docket", key: "j / k", binding: "j/k", action: "Next / previous docket in list" },
  { scope: "Docket", key: "Esc", binding: "Escape", action: "Back to list" },
  { scope: "Docket", key: "o", binding: "o", action: "Open in Rex / Herdr", guard: "disabled if stale" },
  { scope: "Docket", key: "r", binding: "r", action: "Focus reply / composer" },
  { scope: "Docket", key: "⇧R", binding: "R", action: "Rename docket" },
  { scope: "Docket", key: "s", binding: "s", action: "Change status menu" },
  { scope: "Docket", key: "d", binding: "d", action: "Open Changes (diff)" },
  { scope: "Docket", key: "e", binding: "e", action: "Mark docket Done", guard: "5-second undo", undoMs: UNDO_MS },
  { scope: "Docket", key: "i", binding: "i", action: "Toggle inspector visibility" },
] as const;

export type NeedsYouKind = "blocked" | "review" | "message" | "error" | "done";

export type NeedsYouEntry = {
  key: string;
  kind: NeedsYouKind;
};

/**
 * True for Inbox items that are actively waiting on your answer right now:
 * permission prompts / agent questions (`blocked`), inbox messages (`message`),
 * and review gates (`review`). Failures (`error`) are counted separately, and
 * finished turns (`done`) stay in the list without inflating the badge.
 */
export function isAnswerableKind(kind: NeedsYouKind): boolean {
  return kind === "blocked" || kind === "message" || kind === "review";
}

/** Read active snooze entries (`key -> expiry epoch ms`) safely from `localStorage`. */
export function readSnoozed(now = Date.now()): Record<string, number> {
  try {
    if (typeof localStorage === "undefined") return {};
    const raw = localStorage.getItem(SNOOZE_STORAGE_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw) as unknown;
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return {};
    const active: Record<string, number> = {};
    for (const [k, v] of Object.entries(parsed as Record<string, unknown>)) {
      if (typeof v === "number" && Number.isFinite(v) && v > now) active[k] = v;
    }
    return active;
  } catch {
    return {};
  }
}

/** Stable Inbox key for a remote Fleet v2 prompt (shared across `Inbox`, `keymap`, and snooze). */
export function remotePromptKey(id: { binding?: string | null; run?: string | null; docket?: string | null }): string {
  return `rp:${id.binding || id.run || id.docket || "unknown"}`;
}

/**
 * Pure mirror of `inboxItems` keys & kinds so `needsYouCount` and `hasUrgent`
 * can run in both browser and Node unit tests with exact Inbox parity.
 */
export function inboxEntries(
  dockets: readonly Docket[],
  messages: readonly Msg[] = [],
  prs: readonly ReviewPr[] = [],
  fleet?: FleetItems | null,
  attention: readonly Attention[] = [],
  asks: readonly Ask[] = [],
): NeedsYouEntry[] {
  const items: NeedsYouEntry[] = [];
  const seenRemote = new Set<string>();
  for (const p of prs) {
    if (!p.attention) continue;
    items.push({ key: `rv:${p.full_key}`, kind: "review" });
  }
  for (const r of fleet?.reviews ?? []) items.push({ key: fleetReviewKey(r), kind: "review" });
  for (const m of messages) {
    items.push({ key: `m${m.id}`, kind: "message" });
  }
  for (const m of fleet?.messages ?? []) items.push({ key: fleetMessageKey(m), kind: "message" });
  for (const a of attention) {
    if (a.kind !== "prompt") continue;
    const key = remotePromptKey(a);
    seenRemote.add(key);
    items.push({ key, kind: "blocked" });
  }
  for (const ask of asks) {
    if (!ask.remote || ask.what !== "blocked") continue;
    const key = remotePromptKey(ask);
    if (seenRemote.has(key)) continue;
    seenRemote.add(key);
    items.push({ key, kind: "blocked" });
  }
  for (const d of dockets) {
    const s = d.live?.state;
    const open = d.status === "todo" || d.status === "in_progress";
    const live = liveAgents(d);
    const several = live.length > 1;
    let asked = false;
    for (const a of live) {
      const l = a.live!;
      const key = several ? `${d.id}:${a.block}` : d.id;
      if (l.state === "blocked") items.push({ key, kind: "blocked" });
      else if (l.state === "error" && open) items.push({ key, kind: "error" });
      else continue;
      asked = true;
    }
    if (asked || (live.length && s !== "done")) continue;
    if (!live.length && s === "blocked") items.push({ key: d.id, kind: "blocked" });
    else if (!live.length && s === "error" && open) items.push({ key: d.id, kind: "error" });
    else if (s === "done" && open) items.push({ key: d.id, kind: "done" });
  }
  return items;
}

export type NeedsYouState = (Pick<HubState, "dockets" | "messages" | "review"> & Partial<Pick<HubState, "fleet_items" | "attention" | "asks">>) | null | undefined;

/** Agents on other Macs waiting on a permission prompt (kind `prompt` attention items): asks, like a local agent's. */
export const remotePrompts = (state: NeedsYouState): number => {
  const seen = new Set<string>();
  for (const a of state?.attention ?? []) if (a.kind === "prompt") seen.add(remotePromptKey(a));
  for (const ask of state?.asks ?? []) if (ask.remote && ask.what === "blocked") seen.add(remotePromptKey(ask));
  return seen.size;
};

/** Visible (non-snoozed) Inbox entries for the given hub state. */
export function visibleNeedsYou(
  state: NeedsYouState,
  now = Date.now(),
  snoozed?: Record<string, number>,
): NeedsYouEntry[] {
  if (!state) return [];
  const map = snoozed ?? readSnoozed(now);
  const all = inboxEntries(state.dockets ?? [], state.messages ?? [], state.review?.prs ?? [], state.fleet_items, state.attention ?? [], state.asks ?? []);
  return all.filter((it) => !((map[it.key] ?? 0) > now));
}

/**
 * Single canonical "needs you" count used everywhere on Web:
 * sidebar Inbox badge, Inbox header title & "waiting on you" pill,
 * browser tab title `(N) Wheelhouse`, PWA `navigator.setAppBadge(N)`,
 * and Phone Inbox tab badge.
 *
 * Counts every visible (non-snoozed) item waiting on your answer now
 * (`blocked`, `message`, `review`, including Fleet v2 remote prompts);
 * failures are counted separately via `failedCount`.
 */
export function needsYouCount(
  state: NeedsYouState,
  now = Date.now(),
  snoozed?: Record<string, number>,
): number {
  return visibleNeedsYou(state, now, snoozed).filter((it) => isAnswerableKind(it.kind)).length;
}

/** Visible (non-snoozed) failure count shown beside the waiting-on-you count. */
export function failedCount(
  state: NeedsYouState,
  now = Date.now(),
  snoozed?: Record<string, number>,
): number {
  return visibleNeedsYou(state, now, snoozed).filter((it) => it.kind === "error").length;
}

/**
 * Whether any visible (non-snoozed) Inbox item is urgent (`blocked`, `review`, `message`, `error`),
 * controlling orange alert badge styling.
 */
export function hasUrgent(
  state: NeedsYouState,
  now = Date.now(),
  snoozed?: Record<string, number>,
): boolean {
  return visibleNeedsYou(state, now, snoozed).some((it) => isAnswerableKind(it.kind) || it.kind === "error");
}
