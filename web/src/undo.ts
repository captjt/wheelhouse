import { useEffect, useState, useSyncExternalStore } from "react";
import { runtimeOf, type Docket, type Live, type Msg, type ReviewPr, type RuntimeName } from "./api.ts";

/** Default undo window for high-consequence Inbox actions (5 seconds). */
export const UNDO_MS = 5000;

/** localStorage key for client-side Inbox snoozes (`Record<key, expiryEpochMs>`). */
export const SNOOZE_KEY = "wh:snooze";

// ---- 5-second delayed action controller ----

export type DelayedActionOpts = {
  key: string;
  delayMs?: number;
  onCommit: () => void | Promise<void>;
  onCancel?: () => void;
};

export type DelayedActionHandle = {
  /** Cancels the pending action before it fires. Returns true if it was still pending. */
  cancel: () => boolean;
  /** Runs the action immediately instead of waiting out the timer. */
  flush: () => void;
};

type PendingEntry = {
  timer: ReturnType<typeof setTimeout>;
  cancel: () => boolean;
  flush: () => void;
};

const pending = new Map<string, PendingEntry>();
const listeners = new Set<() => void>();
let snapshot: ReadonlySet<string> = new Set();

function notifyPending() {
  snapshot = new Set(pending.keys());
  listeners.forEach((fn) => fn());
}

/**
 * Schedules a high-consequence action to execute after `delayMs` (default 5s).
 * Calling `cancel()` (or `cancelDelayedAction(key)`) prevents `onCommit` from
 * ever firing.
 */
export function scheduleDelayedAction(opts: DelayedActionOpts): DelayedActionHandle {
  const { key, delayMs = UNDO_MS, onCommit, onCancel } = opts;
  const existing = pending.get(key);
  if (existing) existing.cancel();

  let settled = false;
  let timer: ReturnType<typeof setTimeout>;

  const finish = () => {
    pending.delete(key);
    notifyPending();
  };

  const cancel = (): boolean => {
    if (settled) return false;
    settled = true;
    clearTimeout(timer);
    finish();
    onCancel?.();
    return true;
  };

  const flush = (): void => {
    if (settled) return;
    settled = true;
    clearTimeout(timer);
    finish();
    void onCommit();
  };

  timer = setTimeout(() => {
    if (settled) return;
    settled = true;
    finish();
    void onCommit();
  }, delayMs);

  pending.set(key, { timer, cancel, flush });
  notifyPending();

  return { cancel, flush };
}

/** Cancels a scheduled action by key, returning true if one was pending. */
export function cancelDelayedAction(key: string): boolean {
  const entry = pending.get(key);
  return entry ? entry.cancel() : false;
}

/** Whether a delayed action for `key` is currently waiting out its undo window. */
export function isActionPending(key: string): boolean {
  return pending.has(key);
}

/** Snapshot of all currently pending delayed action keys. */
export function pendingActionKeys(): ReadonlySet<string> {
  return snapshot;
}

/** Subscribe to changes in the set of pending delayed actions. */
export function subscribePendingActions(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

/** Clears every pending delayed action without committing (for tests/cleanup). */
export function clearAllDelayedActions(): void {
  for (const entry of [...pending.values()]) entry.cancel();
}

/** React hook subscribing to pending delayed action keys. */
export function usePendingActions(): ReadonlySet<string> {
  return useSyncExternalStore(subscribePendingActions, pendingActionKeys, pendingActionKeys);
}

// ---- snooze storage ----

export type SnoozeMap = Record<string, number>;

function getStorage(): Storage | null {
  try {
    return typeof localStorage !== "undefined" ? localStorage : null;
  } catch {
    return null;
  }
}

function emitSnoozeChanged(): void {
  if (typeof window !== "undefined" && typeof window.dispatchEvent === "function") {
    try {
      window.dispatchEvent(new CustomEvent("wh:snooze-changed"));
    } catch {
      /* non-browser environment */
    }
  }
}

/** Drops expired or invalid entries from a snooze map. */
export function pruneSnoozes(map: SnoozeMap, now = Date.now()): SnoozeMap {
  const out: SnoozeMap = {};
  for (const [k, until] of Object.entries(map)) {
    if (typeof until === "number" && Number.isFinite(until) && until > now) {
      out[k] = until;
    }
  }
  return out;
}

/** Loads active snoozes from localStorage (gracefully empty in Node/SSR). */
export function loadSnoozes(now = Date.now()): SnoozeMap {
  const st = getStorage();
  if (!st) return {};
  try {
    const raw = st.getItem(SNOOZE_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return {};
    const pruned = pruneSnoozes(parsed as SnoozeMap, now);
    if (Object.keys(pruned).length !== Object.keys(parsed as Record<string, unknown>).length) {
      try {
        st.setItem(SNOOZE_KEY, JSON.stringify(pruned));
      } catch {
        /* ignore write failure */
      }
    }
    return pruned;
  } catch {
    return {};
  }
}

function saveSnoozes(map: SnoozeMap): void {
  const st = getStorage();
  if (st) {
    try {
      st.setItem(SNOOZE_KEY, JSON.stringify(map));
    } catch {
      /* ignore write failure */
    }
  }
  emitSnoozeChanged();
}

/** Whether `key` is snoozed at `now`. */
export function isSnoozed(key: string, map?: SnoozeMap, now = Date.now()): boolean {
  const m = map ?? loadSnoozes(now);
  const until = m[key];
  return typeof until === "number" && until > now;
}

/** Snoozes `key` for `minutes` (default 30m) and returns its expiry timestamp. */
export function snoozeItem(key: string, minutes = 30, now = Date.now()): number {
  const until = now + Math.max(1, minutes) * 60_000;
  return snoozeUntil(key, until, now);
}

/** Snoozes `key` until a specific epoch timestamp (`untilMs`). */
export function snoozeUntil(key: string, untilMs: number, now = Date.now()): number {
  const next = loadSnoozes(now);
  next[key] = untilMs;
  saveSnoozes(next);
  return untilMs;
}

/** Removes a snooze for `key`. */
export function unsnoozeItem(key: string, now = Date.now()): void {
  const next = loadSnoozes(now);
  if (!(key in next)) return;
  delete next[key];
  saveSnoozes(next);
}

/** Epoch ms for tomorrow at 09:00 local time. */
export function tomorrowMorningMs(now = Date.now()): number {
  const d = new Date(now);
  d.setDate(d.getDate() + 1);
  d.setHours(9, 0, 0, 0);
  return d.getTime();
}

/** Human-readable remaining snooze duration (e.g. "28m", "2h", "tomorrow"). */
export function formatSnoozeLeft(untilMs: number, now = Date.now()): string {
  const mins = Math.max(1, Math.ceil((untilMs - now) / 60_000));
  if (mins < 60) return `${mins}m`;
  const hrs = Math.round(mins / 60);
  if (hrs < 24) return `${hrs}h`;
  return `${Math.round(hrs / 24)}d`;
}

/** Splits items into visible (non-snoozed) and currently snoozed lists. */
export function partitionSnoozed<T extends { key: string }>(
  items: readonly T[],
  snoozes: SnoozeMap,
  now = Date.now(),
): { visible: T[]; snoozed: T[] } {
  const visible: T[] = [];
  const snoozed: T[] = [];
  for (const it of items) {
    if (isSnoozed(it.key, snoozes, now)) snoozed.push(it);
    else visible.push(it);
  }
  return { visible, snoozed };
}

/** React hook keeping snoozes live across tabs, edits, and expiry timers. */
export function useSnoozes(): SnoozeMap {
  const [map, setMap] = useState<SnoozeMap>(() => loadSnoozes());
  useEffect(() => {
    const sync = () => setMap(loadSnoozes());
    const onStorage = (e: StorageEvent) => {
      if (!e.key || e.key === SNOOZE_KEY) sync();
    };
    window.addEventListener("wh:snooze-changed", sync);
    window.addEventListener("storage", onStorage);
    const tick = window.setInterval(sync, 30_000);
    return () => {
      window.removeEventListener("wh:snooze-changed", sync);
      window.removeEventListener("storage", onStorage);
      window.clearInterval(tick);
    };
  }, []);
  return map;
}

// ---- message option classification & body preview ----

/** True for message options that ask for revisions (e.g. "Revise", "Revise plan"). */
export function isReviseOption(label: string): boolean {
  return /^revise\b/i.test(label.trim());
}

/** True for message options that discard work/plans (e.g. "Discard", "Discard plan"). */
export function isDiscardOption(label: string): boolean {
  return /^discard\b/i.test(label.trim());
}

/**
 * Extracts a clean multi-line preview of a message/plan body: strips leading
 * Markdown headings, bullets, blockquotes, task markers, and simple inline
 * formatting, and clamps to `maxLines` (default 3) non-empty lines.
 */
export function bodyPreview(text?: string | null, maxLines = 3): string {
  if (!text || maxLines <= 0) return "";
  const lines: string[] = [];
  let inFence = false;
  for (const raw of text.split(/\r?\n/)) {
    const trimmed = raw.trim();
    if (/^(`{3,}|~{3,})/.test(trimmed)) {
      inFence = !inFence;
      continue;
    }
    if (inFence || !trimmed) continue;
    if (/^([-*_])\1{2,}$/.test(trimmed)) continue;
    let clean = trimmed;
    // Strip leading blockquote markers, headings, list markers, and task checkboxes.
    clean = clean.replace(/^(?:>\s*)+/, "");
    clean = clean.replace(/^#{1,6}\s+/, "");
    clean = clean.replace(/^(?:[-*+]\s+|\d+\.\s+)/, "");
    clean = clean.replace(/^\[[ xX]\]\s+/, "");
    // Clean simple inline Markdown without mangling snake_case identifiers.
    clean = clean.replace(/\[([^\]]+)\]\([^)]+\)/g, "$1");
    clean = clean.replace(/\*\*([^*]+)\*\*/g, "$1");
    clean = clean.replace(/`([^`]+)`/g, "$1");
    clean = clean.replace(/\s+/g, " ").trim();
    if (!clean) continue;
    lines.push(clean);
    if (lines.length >= maxLines) break;
  }
  return lines.join("\n");
}

// ---- Inbox triage filtering & grouping ----

export type InboxItemLike = {
  key: string;
  kind: "blocked" | "error" | "done" | "message" | "review";
  d: Docket;
  live?: Live | null;
  p?: ReviewPr;
  m?: Msg;
  at?: string | null;
};

export type InboxFilter = {
  repo?: string | null;
  session?: string | null;
  runtime?: RuntimeName | null;
};

export type InboxDocketGroup<T extends InboxItemLike> = {
  docketId: string;
  docket: Docket;
  items: T[];
};

function cwdRepoName(cwd?: string | null): string | null {
  if (!cwd) return null;
  const cleaned = cwd.replace(/[\\/]+$/, "");
  if (!cleaned) return null;
  const seg = cleaned.split(/[\\/]/).pop();
  return seg || null;
}

/** Derives a short repo label for an Inbox item, if known. */
export function itemRepo(it: InboxItemLike): string | null {
  if (it.p?.repo) return it.p.repo;
  if (it.d.review?.repo) return it.d.review.repo;
  return cwdRepoName(it.live?.cwd ?? it.d.live?.cwd ?? it.d.agent?.cwd);
}

/** Derives the multiplexer session name for an Inbox item, if known. */
export function itemSession(it: InboxItemLike): string | null {
  return it.live?.rex_session || it.d.live?.rex_session || it.d.agent?.rex_session || it.d.session || null;
}

/** Derives the pane runtime ("herdr" | "rex") for an Inbox item, if any. */
export function itemRuntime(it: InboxItemLike): RuntimeName | null {
  if (it.live?.runtime) return it.live.runtime;
  if (it.live?.block) return runtimeOf(it.live.block);
  if (it.d.live?.runtime) return it.d.live.runtime;
  const block = it.d.live?.block || it.d.agent?.block;
  return block ? runtimeOf(block) : null;
}

/** Filters Inbox items by repo, session, and/or runtime. */
export function filterInboxItems<T extends InboxItemLike>(items: readonly T[], filter: InboxFilter): T[] {
  const repo = filter.repo?.trim() || null;
  const session = filter.session?.trim() || null;
  const runtime = filter.runtime || null;
  if (!repo && !session && !runtime) return [...items];
  return items.filter((it) => {
    if (repo && itemRepo(it) !== repo) return false;
    if (session && itemSession(it) !== session) return false;
    if (runtime && itemRuntime(it) !== runtime) return false;
    return true;
  });
}

/** Extracts sorted filter facets present in the current Inbox items. */
export function inboxFacets<T extends InboxItemLike>(
  items: readonly T[],
): { repos: string[]; sessions: string[]; runtimes: RuntimeName[] } {
  const repos = new Set<string>();
  const sessions = new Set<string>();
  const runtimes = new Set<RuntimeName>();
  for (const it of items) {
    const r = itemRepo(it);
    if (r) repos.add(r);
    const s = itemSession(it);
    if (s) sessions.add(s);
    const rt = itemRuntime(it);
    if (rt) runtimes.add(rt);
  }
  const rtOrder = (r: RuntimeName) => (r === "herdr" ? 0 : 1);
  return {
    repos: [...repos].sort((a, b) => a.localeCompare(b)),
    sessions: [...sessions].sort((a, b) => a.localeCompare(b)),
    runtimes: [...runtimes].sort((a, b) => rtOrder(a) - rtOrder(b)),
  };
}

/** Groups Inbox items sharing the same `d.id` under one docket header, keeping first-seen priority order. */
export function groupInboxByDocket<T extends InboxItemLike>(items: readonly T[]): InboxDocketGroup<T>[] {
  const groups: InboxDocketGroup<T>[] = [];
  const byId = new Map<string, InboxDocketGroup<T>>();
  for (const it of items) {
    const id = it.d.id;
    let g = byId.get(id);
    if (!g) {
      g = { docketId: id, docket: it.d, items: [] };
      byId.set(id, g);
      groups.push(g);
    }
    g.items.push(it);
  }
  return groups;
}
