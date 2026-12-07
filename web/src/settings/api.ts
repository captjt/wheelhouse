// Live settings schema, compare-and-set conflict helpers, doc changed-on-disk
// detection, broken-file banners, and backup history API. Pure logic is
// exported so `npm test` covers it without a browser.

import { get, getText, post, type ApiError } from "../api.ts";
import type { Change } from "../follow.ts";

export type SchemaSource = "settings" | "lua" | "default" | "db";

export type SchemaEntry = {
  key: string;
  section: string;
  label: string;
  help: string;
  type: { kind: string; [k: string]: unknown };
  default: unknown;
  access: "edit" | "read_only" | "hidden";
  restart: boolean;
  value?: unknown;
  source?: SchemaSource;
};

export type BrokenConfig = {
  file?: string;
  error: string;
  line?: number;
  column?: number;
};

export type SettingsSchema = {
  version: number;
  broken?: BrokenConfig[] | BrokenConfig | null;
  settings: SchemaEntry[];
};

export type FieldConflict = {
  key: string;
  now: unknown;
  label: string;
  /** Full formatted value, shown in a tooltip on desktop and on tap on phone. */
  fullValue: string;
  /** Patch to retry with updated `expect` if the user clicks "Keep mine". */
  retryPatch?: Record<string, unknown>;
  /** Toast text for the retried save. */
  done?: string | ((s: import("../config").Settings) => string);
};

export type DocNotice = {
  /** `"event"` while editing when the file changed on disk; `"conflict"` after a 409 on save. */
  kind: "event" | "conflict";
  /** Latest hash/text from a 409 response (used if the user chooses Keep mine or Reload). */
  hash?: string;
  text?: string;
};

export type HistoryEntry = {
  id: string;
  file: string;
  at: string;
  bytes: number;
  target_hash?: string;
};

/** Format a conflicting value for "Changed elsewhere to X". CSS truncates long values to one line. */
export function formatConflictValue(v: unknown): string {
  if (v === null || v === undefined) return "default";
  if (typeof v === "string") {
    const one = v.replace(/\s+/g, " ").trim();
    if (!one) return "(empty)";
    return `"${one}"`;
  }
  if (typeof v === "number" || typeof v === "boolean") return String(v);
  return JSON.stringify(v);
}

/** Look up a concrete setting's effective value from `/api/settings/schema`. */
export function schemaValue(schema: SettingsSchema | null | undefined, key: string): unknown {
  if (!schema) return undefined;
  const hit = schema.settings.find((e) => e.key === key && "value" in e);
  if (hit) return hit.value;
  if (key.startsWith("build.gates.")) {
    const gates = schema.settings.find((e) => e.key === "build.gates")?.value;
    if (gates && typeof gates === "object" && !Array.isArray(gates)) {
      return (gates as Record<string, unknown>)[key.slice("build.gates.".length)];
    }
  }
  return undefined;
}

/** Whether `key` is a concrete schema setting key (never a file/doc tag like `file:settings.json`). */
export function isSchemaExpectKey(schema: SettingsSchema | null | undefined, key: string): boolean {
  if (!key || key.startsWith("file:") || key.startsWith("doc:")) return false;
  if (!schema) return false;
  if (schema.settings.some((e) => e.key === key && "value" in e)) return true;
  if (key.startsWith("build.gates.")) {
    const gates = schema.settings.find((e) => e.key === "build.gates")?.value;
    return Boolean(gates && typeof gates === "object" && !Array.isArray(gates) && key.slice("build.gates.".length) in (gates as Record<string, unknown>));
  }
  return false;
}

/**
 * Build the `expectOverride` for "Keep mine" on a 409 conflict:
 * - For a concrete schema key conflict, send `{ [conflict.key]: conflict.now }`.
 * - For a file-level conflict (`file:settings.json`), return `undefined` so
 *   Keep mine re-reads the schema and re-pins the patched schema keys instead
 *   of sending a non-schema key (which would 400).
 */
export function keepMineExpect(
  schema: SettingsSchema | null | undefined,
  conflict: FieldConflict,
): Record<string, unknown> | undefined {
  if (!isSchemaExpectKey(schema, conflict.key)) return undefined;
  return { [conflict.key]: conflict.now };
}

/**
 * Walk a patch object (`{ build: { repos: { "acme/api": { notes: "..." } } } }`)
 * and build the `expect` map `{ [key]: currentValue }` from `schema`.
 * Keys present in `overrideExpect` take precedence (used when retrying "Keep mine").
 */
export function extractExpect(
  schema: SettingsSchema | null | undefined,
  patch: Record<string, unknown>,
  overrideExpect?: Record<string, unknown>,
): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  const filterOverride = (src?: Record<string, unknown>) => {
    if (!src) return;
    for (const [k, v] of Object.entries(src)) {
      if (!k || k.startsWith("file:") || k.startsWith("doc:")) continue;
      out[k] = v;
    }
  };
  if (!schema) {
    filterOverride(overrideExpect);
    return out;
  }
  const known = new Set(schema.settings.filter((e) => "value" in e).map((e) => e.key));
  const walk = (obj: Record<string, unknown>, at: string[]) => {
    for (const [k, v] of Object.entries(obj)) {
      if (at.length === 0 && k === "expect") continue;
      const next = [...at, k];
      const key = next.join(".");
      // Special-case `build.gates.<name>` so two different gates never conflict.
      if (next.length === 2 && next[0] === "build" && next[1] === "gates" && v && typeof v === "object" && !Array.isArray(v)) {
        for (const gk of Object.keys(v as Record<string, unknown>)) {
          const gkey = `build.gates.${gk}`;
          const cur = schemaValue(schema, gkey);
          if (cur !== undefined) out[gkey] = cur;
        }
        continue;
      }
      if (known.has(key)) {
        out[key] = schemaValue(schema, key) ?? null;
        continue;
      }
      if (v && typeof v === "object" && !Array.isArray(v) && Object.keys(v).length > 0) {
        walk(v as Record<string, unknown>, next);
      } else {
        const cur = schemaValue(schema, key);
        if (cur !== undefined) out[key] = cur;
      }
    }
  };
  walk(patch, []);
  filterOverride(overrideExpect);
  return out;
}

/** Parse a 409 conflict response from `POST /api/settings` into a `FieldConflict`. */
export function conflictFrom409(
  err: ApiError,
  retryPatch?: Record<string, unknown>,
  done?: FieldConflict["done"],
): FieldConflict | null {
  if (err.status !== 409) return null;
  const body = err.body as { conflicts?: { key: string; now: unknown }[] } | undefined;
  const first = body?.conflicts?.[0];
  if (!first || typeof first.key !== "string") return null;
  const formatted = formatConflictValue(first.now);
  return {
    key: first.key,
    now: first.now,
    label: `Changed elsewhere to ${formatted}`,
    fullValue: formatted,
    retryPatch,
    done,
  };
}

/**
 * Decide what happens when a `settings` event updates a field's server value:
 * - If the user is NOT editing (`draft === null`), the field updates in place (returns `null`).
 * - If the user IS editing and the key changed elsewhere to a value different
 *   from their draft, keeps the draft and returns a `FieldConflict` notice.
 */
export function fieldConflictOnLiveUpdate(
  keys: string[],
  changed: Set<string>,
  draft: string | null,
  serverValue: string,
): FieldConflict | null {
  if (draft === null) return null;
  const hit = keys.find((k) => changed.has(k));
  if (!hit) return null;
  if (draft === serverValue) return null;
  const formatted = formatConflictValue(serverValue);
  return {
    key: hit,
    now: serverValue,
    label: `Changed elsewhere to ${formatted}`,
    fullValue: formatted,
  };
}

/** Whether a `settings` event's `changed` set names the open guide/brief `docId`. */
export function docChangedInEvent(docId: string, changed: Set<string>): boolean {
  return changed.has(`doc:${docId}`);
}

/** Parse a 409 response from `POST /api/settings/doc` into a `DocNotice`. */
export function docConflictFrom409(err: ApiError): DocNotice | null {
  if (err.status !== 409) return null;
  const body = err.body as { hash?: string; text?: string } | undefined;
  if (!body || typeof body.hash !== "string" || typeof body.text !== "string") return null;
  return { kind: "conflict", hash: body.hash, text: body.text };
}

function escapeRegex(s: string): string {
  return s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

/** Strip file/line/column phrasing already stated in the broken banner heading. */
export function cleanBrokenDetail(file: string, error: string, line?: number, column?: number): string | null {
  let d = error.trim();
  const f = escapeRegex(file);
  d = d.replace(new RegExp(`^${f}\\s+(?:doesn't parse|doesn't load|has an error)\\s*:?\\s*`, "i"), "");
  d = d.replace(new RegExp(`^${f}\\s*:\\s*`, "i"), "");
  if (typeof line === "number" && line > 0) {
    if (typeof column === "number" && column > 0) {
      d = d.replace(new RegExp(`\\s*at line ${line},?\\s+column ${column}\\.?$`, "i"), "");
    }
    d = d.replace(new RegExp(`\\s*at line ${line}\\.?$`, "i"), "");
  }
  d = d.trim();
  return d ? d : null;
}

/** Normalize `schema.broken` (list or legacy single object) into a list. */
export function normalizeBroken(broken: BrokenConfig[] | BrokenConfig | null | undefined): BrokenConfig[] {
  if (!broken) return [];
  return Array.isArray(broken) ? broken.filter((b) => Boolean(b && b.error)) : broken.error ? [broken] : [];
}

/** Format a single `broken` object from `/api/settings/schema` for the Settings banner. */
export function brokenBanner(broken: BrokenConfig | null | undefined): { file: string; heading: string; detail: string | null; canHistory: boolean } | null {
  if (!broken || !broken.error) return null;
  const file = broken.file || "settings.json";
  const where = typeof broken.line === "number" && broken.line > 0
    ? typeof broken.column === "number" && broken.column > 0
      ? ` at line ${broken.line}, column ${broken.column}`
      : ` at line ${broken.line}`
    : "";
  const heading = `${file} has an error${where}`;
  const detail = cleanBrokenDetail(file, broken.error, broken.line, broken.column);
  return {
    file,
    heading,
    detail: detail && detail.toLowerCase() !== heading.toLowerCase() ? detail : null,
    canHistory: file === "settings.json",
  };
}

/** Format all broken config entries from `/api/settings/schema`. */
export function brokenBanners(broken: BrokenConfig[] | BrokenConfig | null | undefined): { file: string; heading: string; detail: string | null; canHistory: boolean }[] {
  return normalizeBroken(broken)
    .map((b) => brokenBanner(b))
    .filter((b): b is { file: string; heading: string; detail: string | null; canHistory: boolean } => b !== null);
}

const DB_KEYS = new Set(["review.paused", "review.enabled", "review.post_override", "build.paused"]);

/** Only refetch `/api/settings/schema` on `settings` events (reconnect/refresh handled by `affects`). */
export function settingsFollow(c: Change): boolean {
  return c.types.has("settings");
}

/**
 * Refetch `/api/settings` on `settings` events and unattributed `live` mirror
 * updates (runtime link / agent count changes), never on docket/turn bursts.
 */
export function settingsViewFollow(c: Change): boolean {
  return c.types.has("settings") || c.live;
}

/** Capture the starting `expect` map when a user begins editing a field or form. */
export function captureExpect(
  schema: SettingsSchema | null | undefined,
  keys: string[],
  fallback: unknown,
): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const k of keys) {
    const v = schemaValue(schema, k);
    out[k] = v !== undefined ? v : fallback;
  }
  return out;
}

/** Plain Save is blocked while a "Changed elsewhere" notice is open; only Keep mine (with fresh expect) may proceed. */
export function canSaveDraft(
  conflict: FieldConflict | null | undefined,
  hasExplicitKeepOverride = false,
): boolean {
  if (hasExplicitKeepOverride) return true;
  return !conflict;
}

/** Reason a setting control is disabled: schema not loaded yet, or a broken config file. */
export function controlLockReason(
  schema: SettingsSchema | null | undefined,
  broken: { file?: string } | { file?: string }[] | null | undefined,
  key: string,
  source?: SchemaSource,
): string | null {
  if (source === "db" || DB_KEYS.has(key)) return null;
  if (!schema) return "Loading settings...";
  return brokenControlReason(broken, key, source);
}

/** Reason a setting control is disabled while any config file is broken, or null when editable. */
export function brokenControlReason(
  broken: { file?: string } | { file?: string }[] | null | undefined,
  key: string,
  source?: SchemaSource,
): string | null {
  if (!broken) return null;
  if (source === "db" || DB_KEYS.has(key)) return null;
  const list = Array.isArray(broken) ? broken : [broken];
  for (const b of list) {
    const file = b.file || "settings.json";
    if (file === "settings.json") return "Fix settings.json first";
  }
  for (const b of list) {
    const file = b.file || "settings.json";
    if (file === "review.lua" && key.startsWith("review.")) return "Fix review.lua first";
    if (file === "build.lua" && key.startsWith("build.")) return "Fix build.lua first";
  }
  return null;
}

/** Reason shown once under a Settings section heading on phone while any config file is broken. */
export function sectionBrokenReason(
  broken: { file?: string } | { file?: string }[] | null | undefined,
  sectionId: string,
): string | null {
  if (!broken) return null;
  const list = Array.isArray(broken) ? broken : [broken];
  const files = new Set(list.map((b) => b.file || "settings.json"));
  if (files.has("settings.json")) {
    return ["orders", "gates", "runtimes", "agents", "repos"].includes(sectionId) ? "Fix settings.json first" : null;
  }
  switch (sectionId) {
    case "orders":
      return files.has("review.lua") ? "Fix review.lua first" : null;
    case "gates":
      return files.has("build.lua") ? "Fix build.lua first" : null;
    case "runtimes":
      return null;
    case "agents":
    case "repos":
      if (files.has("review.lua") && files.has("build.lua")) return "Fix review.lua and build.lua first";
      if (files.has("review.lua")) return "Fix review.lua first";
      if (files.has("build.lua")) return "Fix build.lua first";
      return null;
    default:
      return null;
  }
}

// ---- History API ----

export function fetchHistory(file?: string): Promise<HistoryEntry[]> {
  const q = file ? `?file=${encodeURIComponent(file)}` : "";
  return get<HistoryEntry[]>(`/api/settings/history${q}`);
}

export function readHistory(id: string): Promise<string> {
  return getText(`/api/settings/history/${id.split("/").map(encodeURIComponent).join("/")}`);
}

export function restoreHistory(id: string, base?: string): Promise<{ file: string; version: number; changed: string[] }> {
  return post("/api/settings/history/restore", base !== undefined ? { id, base } : { id });
}
