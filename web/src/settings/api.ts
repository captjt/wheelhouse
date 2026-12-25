// Live settings schema, compare-and-set conflict helpers, doc changed-on-disk
// detection, broken-file banners, and backup history API. Pure logic is
// exported so `npm test` covers it without a browser.

import { get, getText, post, type ApiError } from "../api.ts";
import type { Change } from "../follow.ts";

export type SchemaSource =
  "settings" | "lua" | "default" | "db" | "env" | "keychain" | "none";

export type SchemaType = {
  kind: string;
  min?: number;
  max?: number;
  min_s?: number;
  max_s?: number;
  options?: string[];
  multiline?: boolean;
  dir?: boolean;
  item?: SchemaType;
  levels?: string[];
  keys?: string[];
  [k: string]: unknown;
};

export type SchemaEntry = {
  key: string;
  section: string;
  label: string;
  help: string;
  type: SchemaType;
  default: unknown;
  access: "edit" | "read_only" | "hidden";
  restart: boolean;
  env?: string;
  value?: unknown;
  source?: SchemaSource;
  locked_by?: string | null;
  readonly_reason?: string | null;
  lua_fn?: boolean;
  fn_note?: string;
};

/** Every `Kind::type_json().kind` emitted by `src/settings/registry.rs`. */
export const SUPPORTED_SCHEMA_KINDS: ReadonlySet<string> = new Set([
  "bool",
  "int",
  "float",
  "choice",
  "text",
  "list",
  "agent",
  "agent_cfg",
  "path",
  "duration",
  "post_rule",
  "effort_rule",
  "gates",
  "checks",
  "prices",
  "doc",
  "secret",
  "lua_file",
  "saved_views",
  // Fleet v2 structured execution object editors.
  "accounts",
  "aging",
  "admission",
]);

/** Whether the generic registry renderer can display and/or edit `entry`. */
export function canRenderSchemaEntry(
  entry: SchemaEntry | null | undefined,
): boolean {
  if (!entry || entry.access === "hidden") return false;
  const kind = entry.type?.kind;
  if (!kind || !SUPPORTED_SCHEMA_KINDS.has(kind)) return false;
  if (kind === "list" && entry.type.item) {
    const inner = entry.type.item.kind;
    if (!inner || !SUPPORTED_SCHEMA_KINDS.has(inner)) return false;
  }
  return true;
}

/** Concrete, visible schema entries (excluding pattern templates and hidden entries). */
export function concreteSchemaEntries(
  schema: SettingsSchema | null | undefined,
): SchemaEntry[] {
  if (!schema) return [];
  return schema.settings.filter(
    (e) => e.access !== "hidden" && !e.key.includes("*") && "value" in e,
  );
}

/** Unique section names present in `schema` that have at least one renderable entry. */
export function renderableSections(
  schema: SettingsSchema | null | undefined,
): string[] {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const e of concreteSchemaEntries(schema)) {
    if (!canRenderSchemaEntry(e)) continue;
    if (!seen.has(e.section)) {
      seen.add(e.section);
      out.push(e.section);
    }
  }
  return out;
}

/**
 * Concrete visible schema entries not handled by a bespoke section control,
 * optionally filtered to one section. Guarantees any new entry added to
 * `REGISTRY` renders automatically with no extra app code.
 */
export function unhandledSchemaEntries(
  schema: SettingsSchema | null | undefined,
  handledKeys: ReadonlySet<string>,
  section?: string,
): SchemaEntry[] {
  return concreteSchemaEntries(schema).filter((e) => {
    if (!canRenderSchemaEntry(e)) return false;
    if (section !== undefined && e.section !== section) return false;
    return !handledKeys.has(e.key);
  });
}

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
export function schemaValue(
  schema: SettingsSchema | null | undefined,
  key: string,
): unknown {
  if (!schema) return undefined;
  const hit = schema.settings.find((e) => e.key === key && "value" in e);
  if (hit) return hit.value;
  if (key.startsWith("build.gates.")) {
    const gates = schema.settings.find((e) => e.key === "build.gates")?.value;
    if (gates && typeof gates === "object" && !Array.isArray(gates)) {
      return (gates as Record<string, unknown>)[
        key.slice("build.gates.".length)
      ];
    }
  }
  return undefined;
}

/** Whether `key` is a concrete schema setting key (never a file/doc tag like `file:settings.json`). */
export function isSchemaExpectKey(
  schema: SettingsSchema | null | undefined,
  key: string,
): boolean {
  if (!key || key.startsWith("file:") || key.startsWith("doc:")) return false;
  if (!schema) return false;
  if (schema.settings.some((e) => e.key === key && "value" in e)) return true;
  if (key.startsWith("build.gates.")) {
    const gates = schema.settings.find((e) => e.key === "build.gates")?.value;
    return Boolean(
      gates &&
      typeof gates === "object" &&
      !Array.isArray(gates) &&
      key.slice("build.gates.".length) in (gates as Record<string, unknown>),
    );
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
  const known = new Set(
    schema.settings.filter((e) => "value" in e).map((e) => e.key),
  );
  const walk = (obj: Record<string, unknown>, at: string[]) => {
    for (const [k, v] of Object.entries(obj)) {
      if (at.length === 0 && k === "expect") continue;
      const next = [...at, k];
      const key = next.join(".");
      // Special-case `build.gates.<name>` so two different gates never conflict.
      if (
        next.length === 2 &&
        next[0] === "build" &&
        next[1] === "gates" &&
        v &&
        typeof v === "object" &&
        !Array.isArray(v)
      ) {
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
      if (
        v &&
        typeof v === "object" &&
        !Array.isArray(v) &&
        Object.keys(v).length > 0
      ) {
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
  const body = err.body as
    { conflicts?: { key: string; now: unknown }[] } | undefined;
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
export function docChangedInEvent(
  docId: string,
  changed: Set<string>,
): boolean {
  return changed.has(`doc:${docId}`);
}

/** Whether a `settings` event's `changed` set names the open Lua file (`review.lua` or `build.lua`). */
export function luaChangedInEvent(file: string, changed: Set<string>): boolean {
  return changed.has(`file:${file}`);
}

/** Parse a 409 response from `POST /api/settings/doc` into a `DocNotice`. */
export function docConflictFrom409(err: ApiError): DocNotice | null {
  if (err.status !== 409) return null;
  const body = err.body as { hash?: string; text?: string } | undefined;
  if (!body || typeof body.hash !== "string" || typeof body.text !== "string")
    return null;
  return { kind: "conflict", hash: body.hash, text: body.text };
}

/** Parse a 409 response from `POST /api/settings/lua` into a `DocNotice`. */
export function luaConflictFrom409(err: ApiError): DocNotice | null {
  return docConflictFrom409(err);
}

function escapeRegex(s: string): string {
  return s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

/** Strip file/line/column phrasing already stated in the broken banner heading. */
export function cleanBrokenDetail(
  file: string,
  error: string,
  line?: number,
  column?: number,
): string | null {
  let d = error.trim();
  const f = escapeRegex(file);
  d = d.replace(
    new RegExp(
      `^${f}\\s+(?:doesn't parse|doesn't load|has an error)\\s*:?\\s*`,
      "i",
    ),
    "",
  );
  d = d.replace(new RegExp(`^${f}\\s*:\\s*`, "i"), "");
  if (typeof line === "number" && line > 0) {
    if (typeof column === "number" && column > 0) {
      d = d.replace(
        new RegExp(`\\s*at line ${line},?\\s+column ${column}\\.?$`, "i"),
        "",
      );
    }
    d = d.replace(new RegExp(`\\s*at line ${line}\\.?$`, "i"), "");
  }
  d = d.trim();
  return d ? d : null;
}

/** Normalize `schema.broken` (list or legacy single object) into a list. */
export function normalizeBroken(
  broken: BrokenConfig[] | BrokenConfig | null | undefined,
): BrokenConfig[] {
  if (!broken) return [];
  return Array.isArray(broken)
    ? broken.filter((b) => Boolean(b && b.error))
    : broken.error
      ? [broken]
      : [];
}

/** Format a single `broken` object from `/api/settings/schema` for the Settings banner. */
export function brokenBanner(
  broken: BrokenConfig | null | undefined,
): {
  file: string;
  heading: string;
  detail: string | null;
  canHistory: boolean;
} | null {
  if (!broken || !broken.error) return null;
  const file = broken.file || "settings.json";
  const where =
    typeof broken.line === "number" && broken.line > 0
      ? typeof broken.column === "number" && broken.column > 0
        ? ` at line ${broken.line}, column ${broken.column}`
        : ` at line ${broken.line}`
      : "";
  const heading = `${file} has an error${where}`;
  const detail = cleanBrokenDetail(
    file,
    broken.error,
    broken.line,
    broken.column,
  );
  return {
    file,
    heading,
    detail:
      detail && detail.toLowerCase() !== heading.toLowerCase() ? detail : null,
    canHistory: file === "settings.json",
  };
}

/** Format all broken config entries from `/api/settings/schema`. */
export function brokenBanners(
  broken: BrokenConfig[] | BrokenConfig | null | undefined,
): {
  file: string;
  heading: string;
  detail: string | null;
  canHistory: boolean;
}[] {
  return normalizeBroken(broken)
    .map((b) => brokenBanner(b))
    .filter(
      (
        b,
      ): b is {
        file: string;
        heading: string;
        detail: string | null;
        canHistory: boolean;
      } => b !== null,
    );
}

const DB_KEYS = new Set([
  "review.paused",
  "review.enabled",
  "review.post_override",
  "build.paused",
]);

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

/** Look up a concrete schema entry by key. */
export function schemaEntry(
  schema: SettingsSchema | null | undefined,
  key: string,
): SchemaEntry | null {
  if (!schema) return null;
  return schema.settings.find((e) => e.key === key && "value" in e) ?? null;
}

/** Reason a setting control is disabled: env lock, read-only, schema not loaded yet, or broken config file. */
export function controlLockReason(
  schema: SettingsSchema | null | undefined,
  broken: { file?: string } | { file?: string }[] | null | undefined,
  key: string,
  source?: SchemaSource,
): string | null {
  if (source === "db" || DB_KEYS.has(key)) return null;
  if (!schema) return "Loading settings...";
  const entry = schemaEntry(schema, key);
  if (entry?.locked_by) return `Set by ${entry.locked_by}`;
  if (entry?.access === "read_only")
    return entry.readonly_reason || "Read-only hub setting";
  return brokenControlReason(broken, key, source ?? entry?.source);
}

/** Reason a write-only secret control is disabled (tailnet, test hub, or env override). */
export function secretLockReason(
  entry: Pick<SchemaEntry, "locked_by"> | null | undefined,
  viaTailnet: boolean,
  disabledReason?: string | null,
): string | null {
  if (viaTailnet)
    return "Secrets can only be changed on this Mac, never over the tailnet.";
  if (disabledReason) return disabledReason;
  if (entry?.locked_by) return `Set by ${entry.locked_by}`;
  return null;
}

/** Reason a Setup action button (Tailnet, Hooks, Skill) is disabled, or null when enabled. */
export function setupActionLockReason(
  disabledReason?: string | null,
): string | null {
  return disabledReason && disabledReason.trim() ? disabledReason : null;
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
    if (file === "review.lua" && key.startsWith("review."))
      return "Fix review.lua first";
    if (file === "build.lua" && key.startsWith("build."))
      return "Fix build.lua first";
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
    return [
      "orders",
      "gates",
      "runtimes",
      "execution",
      "agents",
      "repos",
      "build",
      "review",
      "memory",
      "notifications",
      "costs",
      "setup",
      "lua",
      "hub",
    ].includes(sectionId)
      ? "Fix settings.json first"
      : null;
  }
  switch (sectionId) {
    case "orders":
    case "review":
      return files.has("review.lua") ? "Fix review.lua first" : null;
    case "gates":
    case "build":
      return files.has("build.lua") ? "Fix build.lua first" : null;
    case "runtimes":
      return null;
    case "agents":
    case "repos":
      if (files.has("review.lua") && files.has("build.lua"))
        return "Fix review.lua and build.lua first";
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
  return getText(
    `/api/settings/history/${id.split("/").map(encodeURIComponent).join("/")}`,
  );
}

export function restoreHistory(
  id: string,
  base?: string,
): Promise<{ file: string; version: number; changed: string[] }> {
  return post(
    "/api/settings/history/restore",
    base !== undefined ? { id, base } : { id },
  );
}

// ---- Lua viewer API (read-only) ----

export type LuaFileName = "review.lua" | "build.lua";

export type LuaFileData = {
  file: LuaFileName;
  path: string;
  exists: boolean;
  text: string;
  hash: string;
  readonly?: boolean;
  readonly_reason?: string;
};

export function fetchLua(file: LuaFileName): Promise<LuaFileData> {
  return get<LuaFileData>(`/api/settings/lua?file=${encodeURIComponent(file)}`);
}

// ---- Migration API ----

export type MigratePreview = {
  lua_exists: boolean;
  settings_base: string;
  lua_base: string;
  keys: string[];
  functions: string[];
  kept_in_lua?: string[];
  has_functions: boolean;
  lua_annotated: boolean;
  nothing_to_move: boolean;
  settings_patch: Record<string, unknown>;
};

export type MigrateResult = {
  applied: boolean;
  nothing_to_move: boolean;
  keys: string[];
  functions: string[];
  kept_in_lua?: string[];
  has_functions: boolean;
  lua_annotated: boolean;
  version: number;
};

export function previewMigrate(): Promise<MigratePreview> {
  return post<MigratePreview>("/api/settings/migrate", { apply: false });
}

export function applyMigrate(
  settings_base: string,
  lua_base: string,
): Promise<MigrateResult> {
  return post<MigrateResult>("/api/settings/migrate", {
    apply: true,
    settings_base,
    lua_base,
  });
}

// ---- Setup & write-only secrets API ----

export type SecretStatus = {
  configured: boolean;
  source: "env" | "keychain" | "none" | string;
  locked_by?: string | null;
  disabled_reason?: string | null;
};

export type PushSubInfo = {
  endpoint: string;
  agent: string | null;
  created_at: string;
  last_ok: string | null;
  failures: number;
};

export type PowerInfo = {
  enabled: boolean;
  on_battery: boolean;
  source: "ac" | "battery" | "unknown";
  holding: boolean;
  state: "awake" | "battery" | "failed" | "off";
  note: string;
  locked_by?: string | null;
};

/** The pill on Setup's Keep awake card: its words and tone. */
export function powerPill(p: PowerInfo): {
  text: string;
  tone: "ok" | "warn" | "off";
} {
  switch (p.state) {
    case "awake":
      return { text: "Awake", tone: "ok" };
    case "battery":
      return { text: "On battery", tone: "warn" };
    case "failed":
      return { text: "Not held", tone: "warn" };
    default:
      return { text: "Sleeps as usual", tone: "off" };
  }
}

export type SetupInfo = {
  via_tailnet: boolean;
  test_hub?: boolean;
  secrets: {
    linear: SecretStatus;
    anthropic: SecretStatus;
  };
  linear: {
    enabled: boolean;
    configured: boolean;
    source: string;
    locked_by?: string | null;
  };
  memory: {
    model: string;
    model_installed: boolean;
    model_downloading: boolean;
    model_error?: string | null;
    model_dir: string;
    anthropic_configured: boolean;
    anthropic_source: string;
  };
  hooks: {
    installed: boolean;
    claude: boolean;
    agy: boolean;
    pi: boolean;
    pi_present: boolean;
    claude_path: string;
    agy_path: string;
    pi_path: string;
    disabled_reason?: string | null;
  };
  skill: {
    installed: boolean;
    path: string;
    linked: string[];
    pi_linked: boolean;
    disabled_reason?: string | null;
  };
  tailnet: {
    installed: boolean;
    running: boolean;
    published: boolean;
    owner: string | null;
    host: string | null;
    url: string | null;
    https_enabled: boolean;
    disabled_reason?: string | null;
  };
  /** `power.keep_awake`: whether the hub holds the Mac awake (absent on an older hub). */
  power?: PowerInfo;
  push: {
    enabled: boolean;
    count: number;
    subscriptions: PushSubInfo[];
    /** Where this Mac's pushes go (`fleet.phone_origin`): absent when it pushes its own. */
    route?: string | null;
  };
  team: {
    joined: boolean;
    name?: string;
    me?: string;
    url?: string;
  };
  panes: {
    block: string;
    runtime: string;
    session: string;
    name: string;
    app: string;
  }[];
};

export function fetchSetup(): Promise<SetupInfo> {
  return get<SetupInfo>("/api/setup");
}

export function saveSecret(
  name: "linear" | "anthropic",
  value: string,
): Promise<{
  ok: boolean;
  name: string;
  configured: boolean;
  source: string;
  locked_by?: string | null;
  version: number;
}> {
  return post("/api/setup/secret", { name, value });
}

export function clearSecret(
  name: "linear" | "anthropic",
): Promise<{
  ok: boolean;
  name: string;
  configured: boolean;
  source: string;
  locked_by?: string | null;
  version: number;
}> {
  return post("/api/setup/secret", { name, clear: true });
}

export function runSetupHooks(
  action: "install" | "remove",
): Promise<{ ok: boolean; hooks: SetupInfo["hooks"] }> {
  return post("/api/setup/hooks", { action });
}

export function runSetupSkill(
  action: "install" | "remove",
): Promise<{ ok: boolean; skill: SetupInfo["skill"] }> {
  return post("/api/setup/skill", { action });
}

export function installMemoryModel(): Promise<{
  ok: boolean;
  installed: boolean;
  downloading: boolean;
}> {
  return post("/api/setup/memory/model", { action: "install" });
}

export function runSetupTailnet(
  action: "publish" | "unpublish",
): Promise<{ ok: boolean; tailnet: SetupInfo["tailnet"] }> {
  return post("/api/setup/tailnet", { action });
}

export function unsubscribePush(opts: {
  endpoint?: string;
  all?: boolean;
}): Promise<{
  ok: boolean;
  removed: number;
  count: number;
  subscriptions: PushSubInfo[];
}> {
  return post("/api/setup/push/unsubscribe", opts);
}

// ---- Fleet v2 execution object editors (`accounts`, `aging`, `admission`) ----

export const EXEC_AGENT_APPS = [
  { key: "claude-code", label: "Claude Code" },
  { key: "codex", label: "Codex" },
  { key: "agy", label: "Antigravity" },
  { key: "pi", label: "Pi" },
] as const;

export type ExecAgentApp = (typeof EXEC_AGENT_APPS)[number]["key"];
const EXEC_APP_SET: ReadonlySet<string> = new Set(EXEC_AGENT_APPS.map((a) => a.key));

export type AccountRow = {
  name: string;
  apps: ExecAgentApp[];
  workers: string[];
  max: number;
};

export type AccountDraft = {
  name: string;
  apps: ExecAgentApp[];
  workersText: string;
  maxText: string;
};

/** Account slug rule matching Rust `registry::name_ok`: `^[a-z0-9][a-z0-9-]{0,31}$`. */
export const accountNameOk = (name: string): boolean => /^[a-z0-9][a-z0-9-]{0,31}$/.test(name.trim());

/** Parse `execution.accounts` value from schema into normalized `AccountRow[]`. */
export function parseAccountRows(v: unknown): AccountRow[] {
  if (!Array.isArray(v)) return [];
  const out: AccountRow[] = [];
  for (const item of v) {
    if (!item || typeof item !== "object" || Array.isArray(item)) continue;
    const o = item as Record<string, unknown>;
    const name = typeof o.name === "string" ? o.name : "";
    const apps = Array.isArray(o.apps)
      ? o.apps.filter((a): a is ExecAgentApp => typeof a === "string" && EXEC_APP_SET.has(a))
      : [];
    const workers = Array.isArray(o.workers)
      ? o.workers.filter((w): w is string => typeof w === "string" && w.trim().length > 0)
      : [];
    const max = typeof o.max === "number" && Number.isInteger(o.max) && o.max >= 1 ? o.max : 1;
    if (name) out.push({ name, apps, workers, max });
  }
  return out;
}

export function accountDraftFrom(row?: AccountRow): AccountDraft {
  if (!row) {
    return { name: "", apps: ["claude-code"], workersText: "*", maxText: "4" };
  }
  return {
    name: row.name,
    apps: [...row.apps],
    workersText: row.workers.join(", "),
    maxText: String(row.max),
  };
}

export function validateAccountDraft(
  d: AccountDraft,
  existingNames: readonly string[],
  editingName?: string,
): { value: AccountRow } | { error: string } {
  const name = d.name.trim();
  if (!accountNameOk(name)) {
    return { error: "Account name must be 1–32 lowercase letters, digits, or dashes." };
  }
  if (name !== editingName && existingNames.includes(name)) {
    return { error: `An account named "${name}" already exists.` };
  }
  const apps = d.apps.filter((a): a is ExecAgentApp => EXEC_APP_SET.has(a));
  if (apps.length === 0) {
    return { error: "Pick at least one agent app for this account." };
  }
  const workers: string[] = [];
  for (const raw of d.workersText.split(/[\s,]+/)) {
    const t = raw.trim();
    if (t && !workers.includes(t)) workers.push(t);
  }
  if (workers.length === 0) {
    return { error: "Enter * for all workers, or one or more worker labels." };
  }
  const maxStr = d.maxText.trim();
  const max = Number(maxStr);
  if (!maxStr || !Number.isInteger(max) || max < 1) {
    return { error: "Max concurrent agents must be a whole number of at least 1." };
  }
  return { value: { name, apps: [...new Set(apps)], workers, max } };
}

/** Parse a duration string (`90s`, `10m`, `2h`, `7d`) or whole seconds, matching Rust `duration_secs`. */
export function parseDurationText(raw: string | number): number | null {
  if (typeof raw === "number") {
    return Number.isInteger(raw) && raw > 0 ? raw : null;
  }
  const s = raw.trim();
  if (!s) return null;
  if (/^\d+$/.test(s)) {
    const n = Number(s);
    return Number.isSafeInteger(n) && n > 0 ? n : null;
  }
  const m = /^(\d+)([smhd])$/.exec(s);
  if (!m) return null;
  const n = Number(m[1]);
  if (!Number.isSafeInteger(n) || n <= 0) return null;
  const per = m[2] === "s" ? 1 : m[2] === "m" ? 60 : m[2] === "h" ? 3600 : 86_400;
  return n * per;
}

/** Format a seconds count cleanly back to a compact duration token (`10m`, `2h`, `90s`). */
export function formatDurationToken(v: unknown, fallback: string): string {
  if (typeof v === "string" && v.trim()) return v.trim();
  if (typeof v === "number" && Number.isInteger(v) && v > 0) {
    if (v % 86_400 === 0) return `${v / 86_400}d`;
    if (v % 3600 === 0) return `${v / 3600}h`;
    if (v % 60 === 0) return `${v / 60}m`;
    return `${v}s`;
  }
  return fallback;
}

export type AgingDraft = {
  normal: string;
  background: string;
};

export function agingDraftFrom(v: unknown, def?: unknown): AgingDraft {
  const o = v && typeof v === "object" && !Array.isArray(v) ? (v as Record<string, unknown>) : {};
  const d = def && typeof def === "object" && !Array.isArray(def) ? (def as Record<string, unknown>) : {};
  return {
    normal: formatDurationToken(o.normal, formatDurationToken(d.normal, "10m")),
    background: formatDurationToken(o.background, formatDurationToken(d.background, "30m")),
  };
}

export function validateAgingDraft(
  d: AgingDraft,
): { value: { normal: string; background: string } } | { error: string } {
  const normRaw = d.normal.trim();
  const bgRaw = d.background.trim();
  const normSecs = parseDurationText(normRaw);
  if (!normSecs) {
    return { error: `Normal aging "${normRaw}" must be a positive duration such as 10m or 2h.` };
  }
  const bgSecs = parseDurationText(bgRaw);
  if (!bgSecs) {
    return { error: `Background aging "${bgRaw}" must be a positive duration such as 30m or 2h.` };
  }
  const toVal = (raw: string) => (/^\d+$/.test(raw) ? `${raw}s` : raw);
  return { value: { normal: toVal(normRaw), background: toVal(bgRaw) } };
}

export const ADMISSION_FIELDS = [
  { key: "submit_per_s", label: "Submits / sec" },
  { key: "submit_burst", label: "Submit burst" },
  { key: "queued_max", label: "Max queued (total)" },
  { key: "queued_per_project", label: "Max queued / project" },
] as const;

export type AdmissionKey = (typeof ADMISSION_FIELDS)[number]["key"];
export type AdmissionDraft = Record<AdmissionKey, string>;
export type AdmissionValue = Record<AdmissionKey, number>;

export function admissionDraftFrom(v: unknown, def?: unknown): AdmissionDraft {
  const o = v && typeof v === "object" && !Array.isArray(v) ? (v as Record<string, unknown>) : {};
  const d = def && typeof def === "object" && !Array.isArray(def) ? (def as Record<string, unknown>) : {};
  const pick = (k: AdmissionKey) => {
    const val = o[k] ?? d[k] ?? 0;
    return typeof val === "number" && Number.isFinite(val) ? String(val) : "0";
  };
  return {
    submit_per_s: pick("submit_per_s"),
    submit_burst: pick("submit_burst"),
    queued_max: pick("queued_max"),
    queued_per_project: pick("queued_per_project"),
  };
}

export function validateAdmissionDraft(
  d: AdmissionDraft,
): { value: AdmissionValue } | { error: string } {
  const out = {} as AdmissionValue;
  for (const f of ADMISSION_FIELDS) {
    const raw = d[f.key].trim();
    if (!raw || !/^\d+$/.test(raw)) {
      return { error: `${f.label} must be a whole number (0 turns the limit off).` };
    }
    const n = Number(raw);
    if (!Number.isSafeInteger(n) || n < 0) {
      return { error: `${f.label} must be a whole number (0 turns the limit off).` };
    }
    out[f.key] = n;
  }
  return { value: out };
}

/** Separate Hub section entries into editable settings (`Store::Settings`) and read-only env settings. */
export function splitHubEntries(entries: readonly SchemaEntry[]): {
  editable: SchemaEntry[];
  readOnly: SchemaEntry[];
} {
  const editable: SchemaEntry[] = [];
  const readOnly: SchemaEntry[] = [];
  for (const e of entries) {
    if (e.access === "edit") editable.push(e);
    else readOnly.push(e);
  }
  return { editable, readOnly };
}
