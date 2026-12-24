import { useCallback, useEffect, useSyncExternalStore } from "react";
import { effectiveLive, get, liveAgents, runtimeOf, workerFromHost, type Docket, type HubState } from "./api.ts";

export type Density = "compact" | "default" | "comfortable";
export type FontSize = "small" | "default" | "large";
export type LandingView = "inbox" | "active" | "reviews" | "builds" | "agents";
export type ListLayout = "list" | "board";
export type GroupBy = "attention" | "status" | "session" | "repo" | "none";
export type OrderBy = "updated" | "created" | "priority" | "title";
export type RowField = "id" | "status" | "session" | "agent" | "turns" | "age" | "repo" | "path" | "note";
export type PhoneTabId = "inbox" | "active" | "reviews" | "builds" | "agents" | "traffic" | "effects" | "memory" | "recap";
export type DocketTabId = "activity" | "intent" | "calls" | "decisions" | "verify" | "artifacts";

export const ALL_ROW_FIELDS: readonly { id: RowField; label: string }[] = [
  { id: "id", label: "ID" },
  { id: "status", label: "Status" },
  { id: "session", label: "Session" },
  { id: "agent", label: "Agent" },
  { id: "turns", label: "Turns" },
  { id: "age", label: "Age" },
  { id: "repo", label: "Repo" },
  { id: "path", label: "Path" },
  { id: "note", label: "Note" },
];

export const ALL_PHONE_TABS: readonly { id: PhoneTabId; label: string }[] = [
  { id: "inbox", label: "Inbox" },
  { id: "active", label: "Active" },
  { id: "reviews", label: "Reviews" },
  { id: "builds", label: "Builds" },
  { id: "agents", label: "Agents" },
  { id: "traffic", label: "Traffic" },
  { id: "effects", label: "Effects" },
  { id: "memory", label: "Memory" },
  { id: "recap", label: "Recap" },
];

export const ALL_DOCKET_TABS: readonly { id: DocketTabId; label: string }[] = [
  { id: "activity", label: "Activity" },
  { id: "intent", label: "Intent" },
  { id: "calls", label: "Calls" },
  { id: "decisions", label: "Decisions" },
  { id: "verify", label: "Verify" },
  { id: "artifacts", label: "Artifacts" },
];

export const LANDING_OPTIONS: readonly { id: LandingView; label: string; path: string }[] = [
  { id: "inbox", label: "Inbox", path: "/inbox" },
  { id: "active", label: "Active", path: "/view/active" },
  { id: "reviews", label: "Reviews", path: "/reviews" },
  { id: "builds", label: "Builds", path: "/builds" },
  { id: "agents", label: "Agents", path: "/agents" },
];

export type DesktopPrefs = {
  density: Density;
  font_size: FontSize;
  landing: LandingView;
  list_layout: ListLayout;
  group_by: GroupBy;
  order_by: OrderBy;
  row_fields: RowField[];
  sidebar_order: string[];
  sidebar_hidden: string[];
  pinned_views: string[];
  pinned_sessions: string[];
  hidden_sessions: string[];
  docket_tabs: DocketTabId[];
  docket_hidden_tabs: DocketTabId[];
  inspector_open: boolean;
};

export type PhonePrefs = {
  density: Density;
  font_size: FontSize;
  landing: LandingView;
  group_by: GroupBy;
  order_by: OrderBy;
  row_fields: RowField[];
  tabs: PhoneTabId[];
};

export type SavedViewFilters = {
  repo?: string | null;
  session?: string | null;
  worker?: string | null;
  runtime?: string | null;
  protocol?: string | null;
  status?: string[] | null;
  needs_me: boolean;
  stalled: boolean;
};

export type SavedView = {
  id: string;
  name: string;
  builtin: boolean;
  filters: SavedViewFilters;
  group_by: GroupBy;
  order_by: OrderBy;
  layout: ListLayout;
};

export type UiViewsResponse = {
  version: number;
  desktop: DesktopPrefs;
  phone: PhonePrefs;
  views: SavedView[];
};

export const BUILTIN_VIEW_IDS: readonly string[] = [
  "waiting-on-me",
  "building",
  "reviewing",
  "stalled",
  "by-repo",
];

export const DEFAULT_DESKTOP_PREFS: DesktopPrefs = {
  density: "default",
  font_size: "default",
  landing: "inbox",
  list_layout: "list",
  group_by: "attention",
  order_by: "updated",
  row_fields: ["id", "status", "session", "agent", "turns", "age", "note"],
  sidebar_order: ["inbox", "reviews", "builds", "active", "all", "done", "agents", "traffic", "effects", "team", "memory", "recap"],
  sidebar_hidden: [],
  pinned_views: ["waiting-on-me", "building", "reviewing", "stalled", "by-repo"],
  pinned_sessions: [],
  hidden_sessions: [],
  docket_tabs: ["activity", "intent", "calls", "decisions", "verify", "artifacts"],
  docket_hidden_tabs: [],
  inspector_open: true,
};

export const DEFAULT_PHONE_PREFS: PhonePrefs = {
  density: "default",
  font_size: "default",
  landing: "inbox",
  group_by: "attention",
  order_by: "updated",
  row_fields: ["id", "status", "session", "agent", "age", "note"],
  tabs: ["inbox", "active", "reviews", "builds"],
};

export const BUILTIN_VIEWS: readonly SavedView[] = [
  {
    id: "waiting-on-me",
    name: "Waiting on me",
    builtin: true,
    filters: { needs_me: true, stalled: false },
    group_by: "attention",
    order_by: "updated",
    layout: "list",
  },
  {
    id: "building",
    name: "Building",
    builtin: true,
    filters: { protocol: "build", status: ["todo", "in_progress"], needs_me: false, stalled: false },
    group_by: "status",
    order_by: "updated",
    layout: "list",
  },
  {
    id: "reviewing",
    name: "Reviewing",
    builtin: true,
    filters: { protocol: "review", status: ["todo", "in_progress"], needs_me: false, stalled: false },
    group_by: "attention",
    order_by: "updated",
    layout: "list",
  },
  {
    id: "stalled",
    name: "Stalled",
    builtin: true,
    filters: { stalled: true, status: ["todo", "in_progress"], needs_me: false },
    group_by: "attention",
    order_by: "updated",
    layout: "list",
  },
  {
    id: "by-repo",
    name: "By repo",
    builtin: true,
    filters: { status: ["todo", "in_progress"], needs_me: false, stalled: false },
    group_by: "repo",
    order_by: "updated",
    layout: "list",
  },
];

export const DEFAULT_UI_PREFS: UiViewsResponse = {
  version: 0,
  desktop: { ...DEFAULT_DESKTOP_PREFS },
  phone: { ...DEFAULT_PHONE_PREFS },
  views: BUILTIN_VIEWS.map((v) => ({ ...v, filters: { ...v.filters } })),
};

export function landingToPath(landing: LandingView | string | undefined): string {
  const hit = LANDING_OPTIONS.find((o) => o.id === landing);
  return hit ? hit.path : "/inbox";
}

export function uiChangedInEvent(changed: ReadonlySet<string>): boolean {
  for (const k of changed) {
    if (k === "ui" || k.startsWith("ui.") || k === "file:settings.json") return true;
  }
  return false;
}

const isRecord = (v: unknown): v is Record<string, unknown> => !!v && typeof v === "object" && !Array.isArray(v);
const strList = <T extends string>(v: unknown, fallback: readonly T[]): T[] =>
  Array.isArray(v) ? (v.filter((x): x is T => typeof x === "string") as T[]) : [...fallback];

export function normalizeUiResponse(raw: unknown): UiViewsResponse {
  if (!isRecord(raw)) return DEFAULT_UI_PREFS;
  const d = isRecord(raw.desktop) ? raw.desktop : {};
  const p = isRecord(raw.phone) ? raw.phone : {};
  const desktop: DesktopPrefs = {
    density: (d.density as Density) || DEFAULT_DESKTOP_PREFS.density,
    font_size: (d.font_size as FontSize) || DEFAULT_DESKTOP_PREFS.font_size,
    landing: (d.landing as LandingView) || DEFAULT_DESKTOP_PREFS.landing,
    list_layout: (d.list_layout as ListLayout) || DEFAULT_DESKTOP_PREFS.list_layout,
    group_by: (d.group_by as GroupBy) || DEFAULT_DESKTOP_PREFS.group_by,
    order_by: (d.order_by as OrderBy) || DEFAULT_DESKTOP_PREFS.order_by,
    row_fields: strList<RowField>(d.row_fields, DEFAULT_DESKTOP_PREFS.row_fields),
    sidebar_order: strList<string>(d.sidebar_order, DEFAULT_DESKTOP_PREFS.sidebar_order),
    sidebar_hidden: strList<string>(d.sidebar_hidden, DEFAULT_DESKTOP_PREFS.sidebar_hidden),
    pinned_views: strList<string>(d.pinned_views, DEFAULT_DESKTOP_PREFS.pinned_views),
    pinned_sessions: strList<string>(d.pinned_sessions, DEFAULT_DESKTOP_PREFS.pinned_sessions),
    hidden_sessions: strList<string>(d.hidden_sessions, DEFAULT_DESKTOP_PREFS.hidden_sessions),
    docket_tabs: strList<DocketTabId>(d.docket_tabs, DEFAULT_DESKTOP_PREFS.docket_tabs),
    docket_hidden_tabs: strList<DocketTabId>(d.docket_hidden_tabs, DEFAULT_DESKTOP_PREFS.docket_hidden_tabs),
    inspector_open: typeof d.inspector_open === "boolean" ? d.inspector_open : DEFAULT_DESKTOP_PREFS.inspector_open,
  };
  const phone: PhonePrefs = {
    density: (p.density as Density) || DEFAULT_PHONE_PREFS.density,
    font_size: (p.font_size as FontSize) || DEFAULT_PHONE_PREFS.font_size,
    landing: (p.landing as LandingView) || DEFAULT_PHONE_PREFS.landing,
    group_by: (p.group_by as GroupBy) || DEFAULT_PHONE_PREFS.group_by,
    order_by: (p.order_by as OrderBy) || DEFAULT_PHONE_PREFS.order_by,
    row_fields: strList<RowField>(p.row_fields, DEFAULT_PHONE_PREFS.row_fields),
    tabs: strList<PhoneTabId>(p.tabs, DEFAULT_PHONE_PREFS.tabs),
  };
  const views: SavedView[] = Array.isArray(raw.views)
    ? (raw.views as SavedView[])
    : BUILTIN_VIEWS.map((v) => ({ ...v, filters: { ...v.filters } }));
  return {
    version: typeof raw.version === "number" ? raw.version : 0,
    desktop,
    phone,
    views,
  };
}

/** Derive a docket's repository name from build tasks, review PRs, or its working dir. */
export function docketRepo(d: Docket, state?: HubState | null): string | null {
  const buildTask = state?.build?.tasks?.find((t) => t.docket === d.id);
  if (buildTask?.repo) return buildTask.repo;
  const pr = state?.review?.prs?.find((p) => p.docket === d.id);
  if (pr?.repo) return pr.repo;
  const dir = d.live?.cwd || d.agent?.cwd;
  if (!dir) return null;
  const parts = dir.replace(/\/+$/, "").split("/").filter(Boolean);
  if (parts.length >= 2) return parts.slice(-2).join("/");
  return parts[parts.length - 1] ?? null;
}

/** Workers currently running an agent on `d` (from `remote_live`, `remote_agents`, or `agents[].host`). */
export function docketWorkers(d: Docket): string[] {
  const out = new Set<string>();
  if (d.remote_live?.worker) out.add(d.remote_live.worker);
  for (const r of d.remote_agents ?? []) if (r.worker) out.add(r.worker);
  for (const a of d.agents ?? []) {
    if (a.remote_live?.worker) out.add(a.remote_live.worker);
    const w = workerFromHost(a.host);
    if (w) out.add(w);
  }
  const hw = workerFromHost(d.agent?.host);
  if (hw) out.add(hw);
  return [...out];
}

/**
 * Canonical "needs you" predicate for a docket, matching Inbox and the
 * `waiting-on-me` saved view: any live (local or remote) agent blocked on a prompt/question,
 * an open inbox message on this docket, or a review PR gate needing you.
 */
export function docketNeedsYou(d: Docket, state?: HubState | null): boolean {
  const lives = liveAgents(d);
  const eff = effectiveLive(d);
  return (
    lives.some((a) => a.live?.state === "blocked") ||
    (d.remote_agents?.some((r) => !r.unreachable && (r.state === "blocked" || !!r.prompt)) ?? false) ||
    eff?.state === "blocked" ||
    (state?.messages?.some((m) => m.docket === d.id) ?? false) ||
    (state?.review?.prs?.some((p) => p.docket === d.id && !!p.attention) ?? false)
  );
}

/** Attention group key used by desktop and phone Active/All/Saved lists. */
export function attentionGroupKey(d: Docket, state?: HubState | null): "blocked" | "error" | "working" | "done" | "idle" | "todo" | "closed" | "dropped" {
  const eff = effectiveLive(d);
  if (docketNeedsYou(d, state)) return "blocked";
  if (eff?.state === "error") return "error";
  if (eff?.state === "working" || eff?.state === "starting") return "working";
  if (eff?.state === "done") return "done";
  if (eff) return "idle";
  if (d.status === "todo" || d.status === "in_progress") return "todo";
  if (d.status === "done") return "closed";
  return "dropped";
}

/** Whether a docket matches a saved view's filter predicate. */
export function matchesSavedView(d: Docket, view: SavedView, state?: HubState | null): boolean {
  const f = view.filters;
  const eff = effectiveLive(d);
  if (f.status && f.status.length > 0 && !f.status.includes(d.status)) return false;
  if (f.protocol && d.protocol !== f.protocol) return false;
  if (f.session && (d.agent?.rex_session ?? "") !== f.session) return false;
  if (f.worker) {
    const workers = docketWorkers(d);
    if (!workers.includes(f.worker)) return false;
  }
  if (f.runtime) {
    const rt = eff?.runtime ?? (eff?.block ? runtimeOf(eff.block) : d.agent?.block ? runtimeOf(d.agent.block) : null);
    if (rt !== f.runtime) return false;
  }
  if (f.repo) {
    const repo = docketRepo(d, state);
    if (!repo || repo !== f.repo) return false;
  }
  if (f.needs_me && !docketNeedsYou(d, state)) return false;
  if (f.stalled) {
    const hasStallAtt =
      state?.attention?.some((a) => a.docket === d.id && (a.kind === "quiet" || a.kind === "long" || a.kind === "held")) ?? false;
    const isHeldOrQuiet = !!d.hold || hasStallAtt || eff?.state === "error" || !!eff?.stale || !!eff?.unreachable;
    if (!isHeldOrQuiet) return false;
  }
  return true;
}

const PRIORITY_RANK: Record<string, number> = {
  blocked: 0,
  error: 1,
  working: 2,
  done: 3,
};

/** Sort dockets according to `OrderBy` without mutating the input. */
export function sortDocketsByOrder(dockets: readonly Docket[], orderBy: OrderBy): Docket[] {
  const list = [...dockets];
  switch (orderBy) {
    case "created":
      return list.sort((a, b) => (b.created_at || "").localeCompare(a.created_at || ""));
    case "title":
      return list.sort((a, b) => (a.title || a.id).localeCompare(b.title || b.id, undefined, { sensitivity: "base" }));
    case "priority":
      return list.sort((a, b) => {
        const la = effectiveLive(a);
        const lb = effectiveLive(b);
        const ra = la?.state ? (PRIORITY_RANK[la.state] ?? 4) : a.status === "in_progress" ? 4 : 5;
        const rb = lb?.state ? (PRIORITY_RANK[lb.state] ?? 4) : b.status === "in_progress" ? 4 : 5;
        return ra - rb || (b.updated_at || "").localeCompare(a.updated_at || "");
      });
    case "updated":
    default:
      return list.sort((a, b) => (b.updated_at || "").localeCompare(a.updated_at || ""));
  }
}

/** Generate a valid unique custom view ID (`[a-z0-9-]`, 1–48 chars, not built-in). */
export function slugifyViewId(name: string, existingIds: ReadonlySet<string>): string {
  const base = name
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 40) || "view";
  const taken = new Set([...BUILTIN_VIEW_IDS, ...existingIds]);
  if (!taken.has(base)) return base;
  for (let i = 2; i < 100; i++) {
    const candidate = `${base.slice(0, 44)}-${i}`;
    if (!taken.has(candidate)) return candidate;
  }
  return `${base.slice(0, 40)}-${Date.now().toString(36).slice(-4)}`;
}

/** Apply `data-density` and `data-font` attributes to `<html>` safely. */
export function applyUiDom(density: Density, fontSize: FontSize): void {
  if (typeof document === "undefined") return;
  const el = document.documentElement;
  el.dataset.density = density;
  el.dataset.font = fontSize;
}

// ---- External store so every component shares one live UI preferences snapshot ----

type StoreState = {
  prefs: UiViewsResponse;
  loaded: boolean;
};

let snapshot: StoreState = { prefs: DEFAULT_UI_PREFS, loaded: false };
const listeners = new Set<() => void>();

function emit(next: StoreState) {
  snapshot = next;
  listeners.forEach((fn) => fn());
}

function subscribe(fn: () => void): () => void {
  listeners.add(fn);
  return () => {
    listeners.delete(fn);
  };
}

export function getUiPrefsSnapshot(): StoreState {
  return snapshot;
}

export async function loadUiPrefs(): Promise<UiViewsResponse> {
  try {
    const raw = await get<unknown>("/api/views");
    const prefs = normalizeUiResponse(raw);
    emit({ prefs, loaded: true });
    return prefs;
  } catch {
    emit({ ...snapshot, loaded: true });
    return snapshot.prefs;
  }
}

class UiSaveError extends Error {
  status: number;
  constructor(message: string, status: number) {
    super(message);
    this.status = status;
  }
}

async function postSettings(body: Record<string, unknown>): Promise<unknown> {
  const res = await fetch("/api/settings", {
    method: "POST",
    headers: { "Content-Type": "application/json", "X-Wheelhouse": "web" },
    body: JSON.stringify(body),
  });
  const text = await res.text();
  if (!res.ok) {
    let msg = text;
    try {
      const parsed = JSON.parse(text) as { error?: string };
      if (parsed.error) msg = parsed.error;
    } catch {
      /* plain text */
    }
    throw new UiSaveError(msg || `${res.status}`, res.status);
  }
  return text ? JSON.parse(text) : {};
}

function serializeCustomView(v: SavedView) {
  return {
    id: v.id,
    name: v.name.trim(),
    builtin: false,
    filters: {
      repo: v.filters.repo ?? null,
      session: v.filters.session ?? null,
      ...(v.filters.worker ? { worker: v.filters.worker } : {}),
      runtime: v.filters.runtime ?? null,
      protocol: v.filters.protocol ?? null,
      status: v.filters.status ?? null,
      needs_me: !!v.filters.needs_me,
      stalled: !!v.filters.stalled,
    },
    group_by: v.group_by,
    order_by: v.order_by,
    layout: v.layout,
  };
}

/** Merge a single add/remove list change (e.g. pinned_views or phone.tabs) onto a freshly reloaded base list. */
function mergeListDelta<T extends string>(oldBase: readonly T[], intended: readonly T[], freshBase: readonly T[]): T[] {
  const added = intended.filter((x) => !oldBase.includes(x));
  const removed = new Set(oldBase.filter((x) => !intended.includes(x)));
  const merged = freshBase.filter((x) => !removed.has(x));
  for (const item of added) {
    if (!merged.includes(item)) merged.push(item);
  }
  return merged;
}

export async function saveUiPref(
  profile: "desktop" | "phone",
  patch: Partial<DesktopPrefs> | Partial<PhonePrefs>,
): Promise<UiViewsResponse> {
  const attempt = async (currentPatch: Partial<DesktopPrefs> | Partial<PhonePrefs>, allowRetry: boolean): Promise<UiViewsResponse> => {
    const prev = snapshot.prefs;
    // Optimistic update for snappy UI response; reverted immediately if the server rejects.
    const optimistic: UiViewsResponse = {
      ...prev,
      desktop: profile === "desktop" ? { ...prev.desktop, ...(currentPatch as Partial<DesktopPrefs>) } : prev.desktop,
      phone: profile === "phone" ? { ...prev.phone, ...(currentPatch as Partial<PhonePrefs>) } : prev.phone,
    };
    emit({ prefs: optimistic, loaded: true });

    const expect: Record<string, unknown> = {};
    if (profile === "desktop" && "pinned_views" in currentPatch) {
      expect["ui.desktop.pinned_views"] = prev.desktop.pinned_views;
    }
    if (profile === "phone" && "tabs" in currentPatch) {
      expect["ui.phone.tabs"] = prev.phone.tabs;
    }
    const body: Record<string, unknown> = {
      ui: { [profile]: currentPatch },
      ...(Object.keys(expect).length > 0 ? { expect } : {}),
    };

    try {
      await postSettings(body);
    } catch (err) {
      if (allowRetry && err instanceof UiSaveError && err.status === 409) {
        const fresh = await loadUiPrefs();
        const nextPatch: Record<string, unknown> = { ...(currentPatch as Record<string, unknown>) };
        if (profile === "desktop" && Array.isArray((currentPatch as Partial<DesktopPrefs>).pinned_views)) {
          nextPatch.pinned_views = mergeListDelta(
            prev.desktop.pinned_views,
            (currentPatch as Partial<DesktopPrefs>).pinned_views!,
            fresh.desktop.pinned_views,
          );
        }
        if (profile === "phone" && Array.isArray((currentPatch as Partial<PhonePrefs>).tabs)) {
          const merged = mergeListDelta(prev.phone.tabs, (currentPatch as Partial<PhonePrefs>).tabs!, fresh.phone.tabs);
          nextPatch.tabs = merged.slice(0, 4);
        }
        return attempt(nextPatch as Partial<DesktopPrefs> | Partial<PhonePrefs>, false);
      }
      emit({ prefs: prev, loaded: true });
      throw err;
    }
    return loadUiPrefs();
  };
  return attempt(patch, true);
}

export async function resetUiProfile(profile: "desktop" | "phone"): Promise<UiViewsResponse> {
  const prev = snapshot.prefs;
  const optimistic: UiViewsResponse = {
    ...prev,
    desktop: profile === "desktop" ? { ...DEFAULT_DESKTOP_PREFS } : prev.desktop,
    phone: profile === "phone" ? { ...DEFAULT_PHONE_PREFS } : prev.phone,
  };
  emit({ prefs: optimistic, loaded: true });
  try {
    await postSettings({ ui: { [profile]: null } });
  } catch (err) {
    emit({ prefs: prev, loaded: true });
    throw err;
  }
  return loadUiPrefs();
}

export async function saveCustomView(view: SavedView, pin = true): Promise<UiViewsResponse> {
  const attempt = async (allowRetry: boolean): Promise<UiViewsResponse> => {
    const prev = snapshot.prefs;
    const baseCustom = prev.views.filter((v) => !v.builtin).map(serializeCustomView);
    const cleanView = serializeCustomView(view);
    const nextCustom = [...baseCustom.filter((v) => v.id !== cleanView.id), cleanView];
    const basePinned = prev.desktop.pinned_views;
    const nextPinned = pin && !basePinned.includes(cleanView.id) ? [...basePinned, cleanView.id] : basePinned;
    const expect: Record<string, unknown> = {
      "ui.views": baseCustom,
      ...(pin ? { "ui.desktop.pinned_views": basePinned } : {}),
    };
    try {
      await postSettings({
        ui: {
          views: nextCustom,
          ...(pin ? { desktop: { pinned_views: nextPinned } } : {}),
        },
        expect,
      });
    } catch (err) {
      if (allowRetry && err instanceof UiSaveError && err.status === 409) {
        await loadUiPrefs();
        return attempt(false);
      }
      emit({ prefs: prev, loaded: true });
      throw err;
    }
    return loadUiPrefs();
  };
  return attempt(true);
}

export async function deleteCustomView(id: string): Promise<UiViewsResponse> {
  const attempt = async (allowRetry: boolean): Promise<UiViewsResponse> => {
    const prev = snapshot.prefs;
    const baseCustom = prev.views.filter((v) => !v.builtin).map(serializeCustomView);
    const nextCustom = baseCustom.filter((v) => v.id !== id);
    const basePinned = prev.desktop.pinned_views;
    const nextPinned = basePinned.filter((v) => v !== id);
    try {
      await postSettings({
        ui: {
          views: nextCustom,
          desktop: { pinned_views: nextPinned },
        },
        expect: {
          "ui.views": baseCustom,
          "ui.desktop.pinned_views": basePinned,
        },
      });
    } catch (err) {
      if (allowRetry && err instanceof UiSaveError && err.status === 409) {
        await loadUiPrefs();
        return attempt(false);
      }
      emit({ prefs: prev, loaded: true });
      throw err;
    }
    return loadUiPrefs();
  };
  return attempt(true);
}

/** Hook returning live hub-synced UI preferences and save helpers. */
export function useUiPrefs() {
  const state = useSyncExternalStore(subscribe, getUiPrefsSnapshot, getUiPrefsSnapshot);
  const reload = useCallback(async () => {
    await loadUiPrefs();
  }, []);
  const saveDesktop = useCallback(async (patch: Partial<DesktopPrefs>) => {
    await saveUiPref("desktop", patch);
  }, []);
  const savePhone = useCallback(async (patch: Partial<PhonePrefs>) => {
    await saveUiPref("phone", patch);
  }, []);
  const resetProfile = useCallback(async (profile: "desktop" | "phone") => {
    await resetUiProfile(profile);
  }, []);
  const saveView = useCallback(async (view: SavedView, pin = true) => {
    await saveCustomView(view, pin);
  }, []);
  const deleteView = useCallback(async (id: string) => {
    await deleteCustomView(id);
  }, []);
  return {
    prefs: state.prefs,
    loaded: state.loaded,
    reload,
    saveDesktop,
    savePhone,
    resetProfile,
    saveView,
    deleteView,
  };
}

/**
 * Call once at app root: loads `/api/views` on mount and keeps `<html data-density data-font>`
 * synchronized with the active profile (`phone` on phone viewports, `desktop` otherwise).
 */
export function useUiPrefsDom(isPhone: boolean) {
  const { prefs, loaded } = useUiPrefs();
  useEffect(() => {
    if (!loaded) void loadUiPrefs();
  }, [loaded]);
  const density = isPhone ? prefs.phone.density : prefs.desktop.density;
  const fontSize = isPhone ? prefs.phone.font_size : prefs.desktop.font_size;
  useEffect(() => {
    applyUiDom(density, fontSize);
  }, [density, fontSize]);
  return prefs;
}
