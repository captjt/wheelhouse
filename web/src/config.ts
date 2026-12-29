// Settings, as the hub shows them (GET /api/settings, src/settings.rs), and
// the patches that change them. A patch is shaped like the Lua configs and
// laid over them: objects merge key by key, `null` takes a value set here
// away (back to build.lua's, review.lua's, or the default), and anything
// else replaces. Pure, so `npm test` runs it without a browser.

export type Gate = { key: string; label: string; value: string; ask: string; auto: string };
export type CheckSpec = { name: string; run: string; required: boolean; timeout: number };
export type BuildRepo = { checkout: string; notes: string; base: string | null; plan: string | null; checks: CheckSpec[] };
export type BuildConfig = {
  gates: Gate[];
  builder: string;
  checker: string;
  prereview: string[];
  prereview_loops: number;
  fix_loops: number;
  max_tasks: number;
  update: string;
  pr: { draft: boolean; reviewers: string[] };
  github_label: string | null;
  linear: unknown;
  guides: { plan_format: unknown; pr_style: unknown };
  repos: Record<string, BuildRepo>;
};
/** A posting rule's conditions, as review.lua and settings.json have them. */
export type AutoWhen = { verdict?: "approve"; merge_risk?: "low" | "medium"; max_lines?: number; authors?: string[]; labels?: string[]; not_touching?: string[] };
/** Who posts a checked review (src/review/posting.rs): `text` ends "A checked review …". */
export type PostRule = { mode: "ask" | "auto" | "rule"; auto: AutoWhen | null; fn: string | null; text: string };
export type ReviewRepo = { checkout: string; notes: string; guides: Record<string, unknown> | null; post: PostRule | null };
export type ReviewConfig = {
  reviewers: { name: string; agent: string }[];
  checker: string;
  /** What posting does now, by default: `ask`, `auto` or `rule`, after any override. */
  post: string;
  /** review.lua's (or Settings') posting for every repo, without the override. */
  post_rule: PostRule;
  /** `wh review post-mode ask|auto`, over every repo's rule. */
  post_override: "ask" | "auto" | null;
  max_rounds: number;
  enabled: boolean;
  guides: unknown;
  repos: Record<string, ReviewRepo>;
};
export type Part<C> = { lua: string; lua_exists: boolean; error: string | null; config: C | null };
export type Order = { protocol: "review" | "build" | "verify" | string; on: boolean; paused: boolean; text: string };
export type SettingsDoc = {
  id: string;
  kind: "guide" | "brief";
  protocol: "review" | "build" | "";
  title: string;
  about: string;
  builtin: boolean;
  overridden: boolean;
  path: string;
  used_by: string[];
};
export type DocText = SettingsDoc & { text: string; original: string | null; hash?: string };
export type Settings = {
  version?: number;
  file: string;
  set: Record<string, unknown>;
  set_error: string | null;
  build: Part<BuildConfig>;
  review: Part<ReviewConfig>;
  orders: Order[];
  docs: SettingsDoc[];
  history: string;
  /** Runtime status (Rex). Older hubs leave it out. */
  runtime?: { value: import("./api").RuntimeName; env?: string | null; runtimes: import("./api").RuntimeLink[] };
};

/** A path into the configs: `["build", "repos", "acme/api", "notes"]` (a slug has a slash, so not dots). */
export type Path = string[];

/** The patch that sets one value: `patchAt(["build", "gates", "open"], "auto")`. `null` takes it away. */
export function patchAt(path: Path, value: unknown): Record<string, unknown> {
  if (!path.length) throw new Error("a patch needs a path");
  let out: unknown = value;
  for (let i = path.length - 1; i >= 0; i--) out = { [path[i]]: out };
  return out as Record<string, unknown>;
}

/** Several patches, merged into one (later ones win where they meet). */
export function mergePatches(...ps: Record<string, unknown>[]): Record<string, unknown> {
  const merge = (a: Record<string, unknown>, b: Record<string, unknown>) => {
    for (const [k, v] of Object.entries(b)) {
      const cur = a[k];
      if (v && typeof v === "object" && !Array.isArray(v) && cur && typeof cur === "object" && !Array.isArray(cur)) merge(cur as Record<string, unknown>, v as Record<string, unknown>);
      else a[k] = v;
    }
    return a;
  };
  return ps.reduce<Record<string, unknown>>((acc, p) => merge(acc, structuredClone(p)), {});
}

/** The value at `path`, or undefined when there's none. */
export function valueAt(obj: unknown, path: Path): unknown {
  let v: unknown = obj;
  for (const k of path) {
    if (!v || typeof v !== "object" || Array.isArray(v) || !(k in (v as object))) return undefined;
    v = (v as Record<string, unknown>)[k];
  }
  return v;
}

/** Whether Settings set this value (it's in settings.json), rather than the Lua or the default. */
export const setHere = (set: Record<string, unknown> | null | undefined, path: Path) => valueAt(set ?? {}, path) !== undefined;

/** The agents, by their config names. */
export const AGENTS: { key: string; label: string }[] = [
  { key: "claude", label: "Claude Code" },
  { key: "codex", label: "Codex" },
  { key: "agy", label: "Antigravity" },
  { key: "pi", label: "Pi" },
];
export const agentLabel = (a?: string | null) => AGENTS.find((x) => x.key === a)?.label ?? a ?? "";

/**
 * A role (builder, checker) set to an agent: as a table, so an effort
 * function build.lua gives the role stays with it.
 */
export const rolePatch = (part: "build" | "review", role: string, agent: string) => patchAt([part, role], { agent });

/** How much of the plan goes on the PR, and what each means. */
export const PLAN_MODES: { key: "full" | "summary" | "off"; label: string; text: string }[] = [
  { key: "full", label: "Full", text: "The plan goes on the PR as written: Intent, Acceptance, Out of scope and Notes." },
  { key: "summary", label: "Summary", text: "The builder writes the plan in its own words, without quoting the issue: for a public repo." },
  { key: "off", label: "Off", text: "No plan on the PR." },
];
/** A plan mode as build.lua writes it: `full`, `summary`, or `false`. */
export const planValue = (mode: string) => (mode === "off" ? false : mode);

/** The default for a check's timeout, in seconds, and its bounds. */
export const CHECK_TIMEOUT = 1200;
export const TIMEOUT_MIN = 10;
export const TIMEOUT_MAX = 7200;

/**
 * A check as the patch writes it: just its command when it's required with
 * the default timeout (`test = "cargo test"`), or the whole table. The whole
 * table, never a part: laid over build.lua's, nothing of the old one stays.
 */
export function checkValue(c: Pick<CheckSpec, "run" | "required" | "timeout">): string | { run: string; required: boolean; timeout: number } {
  const run = c.run.trim();
  if (c.required && c.timeout === CHECK_TIMEOUT) return run;
  return { run, required: c.required, timeout: c.timeout };
}

/** What's wrong with a check before it's sent, in a sentence, or null. */
export function checkProblem(c: Pick<CheckSpec, "name" | "run" | "timeout">, others: string[] = []): string | null {
  const name = c.name.trim();
  if (!name) return "Give it a name, like test or lint.";
  if (!/^[A-Za-z0-9][A-Za-z0-9_-]*$/.test(name)) return "A check's name is letters, digits, dashes and underscores.";
  if (others.includes(name)) return `There's already a check named ${name}.`;
  if (!c.run.trim()) return "Give it a command to run, like cargo test.";
  if (!Number.isInteger(c.timeout) || c.timeout < TIMEOUT_MIN || c.timeout > TIMEOUT_MAX) return `Its timeout is ${TIMEOUT_MIN} to ${TIMEOUT_MAX} seconds.`;
  return null;
}

/** A timeout, readably: 1200 → "20m", 90 → "1m 30s". */
export function timeoutWord(s: number): string {
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  return s % 60 ? `${m}m ${s % 60}s` : `${m}m`;
}

/** Every repo either protocol knows, sorted. */
export function repoSlugs(s: Pick<Settings, "build" | "review">): string[] {
  return [...new Set([...Object.keys(s.build.config?.repos ?? {}), ...Object.keys(s.review.config?.repos ?? {})])].sort();
}

/** A new guide's id from the name you type: `API review` won't do, `api-review` → `guide/api-review.md`. */
export function guideId(name: string): { id: string } | { error: string } {
  const n = name.trim().replace(/\.md$/, "");
  if (!n) return { error: "Name it: lowercase letters, digits and dashes, like api-review." };
  if (!/^[a-z0-9][a-z0-9-]*$/.test(n)) return { error: "A guide's name is lowercase letters, digits and dashes, like api-review." };
  if (n.length > 61) return { error: "That name is too long: keep it under 60 characters." };
  return { id: `guide/${n}.md` };
}

/** The `{{VARIABLES}}` a brief uses, in order, once each. */
export function briefVars(text: string): string[] {
  return [...new Set(text.match(/\{\{[A-Z][A-Z0-9_]*\}\}/g) ?? [])];
}

/** What an edit to a brief does to its variables: ones it lost, and ones Wheelhouse won't fill. */
export function varChanges(original: string, text: string): { missing: string[]; unknown: string[] } {
  const was = briefVars(original);
  const now = briefVars(text);
  return { missing: was.filter((v) => !now.includes(v)), unknown: now.filter((v) => !was.includes(v)) };
}

export type DocGroup = { key: string; label: string; note?: string; docs: SettingsDoc[] };

/** Guides and briefs, grouped: yours, built-in guides, Build's briefs, Review's briefs. */
export function docGroups(docs: SettingsDoc[]): DocGroup[] {
  const parts = (d: SettingsDoc) => d.id.split("/").length;
  const briefs = (p: string) => docs.filter((d) => d.kind === "brief" && d.protocol === p).sort((a, b) => parts(a) - parts(b));
  return [
    { key: "own", label: "Your guides", docs: docs.filter((d) => d.kind === "guide" && !d.builtin) },
    { key: "guides", label: "Built-in guides", docs: docs.filter((d) => d.kind === "guide" && d.builtin) },
    { key: "build", label: "Build's briefs", docs: briefs("build") },
    { key: "review", label: "Review's briefs", docs: briefs("review") },
  ];
}

/** A guide's slot, in words. */
const SLOTS: Record<string, string> = { review: "review", style: "style", merge_risk: "merge-risk", check: "checker's", plan_format: "plan format", pr_style: "PR style" };
const slotWord = (s: string) => SLOTS[s] ?? s.replace(/_/g, " ");

/** Where a guide is used, in words: `review: repos.acme/api.guides.review` → `acme/api's review guide`. */
export function usedWord(u: string): string {
  const m = /^(review|build): (.*)$/.exec(u);
  if (!m) return u;
  const [, part, at] = m;
  const repo = /^repos\.(.+)\.guides\.(\w+)$/.exec(at);
  if (repo) return `${repo[1]}'s ${slotWord(repo[2])} guide`;
  const slot = /^guides\.(\w+)$/.exec(at);
  if (slot) return `${part === "review" ? "Review" : "Build"}'s ${slotWord(slot[1])} guide`;
  return `${part}.lua: ${at}`;
}

/** A posting rule as you edit it: lists as you type them, comma-separated. */
export type WhenDraft = { approve: boolean; risk: "" | "low" | "medium"; maxLines: string; authors: string; labels: string; notTouching: string };

/** A rule's form, from the rule (or, for a new one, approvals at low merge risk). */
export function whenDraft(a: AutoWhen | null | undefined): WhenDraft {
  if (!a) return { approve: true, risk: "low", maxLines: "", authors: "", labels: "", notTouching: "" };
  return {
    approve: a.verdict === "approve",
    risk: a.merge_risk ?? "",
    maxLines: a.max_lines ? String(a.max_lines) : "",
    authors: (a.authors ?? []).join(", "),
    labels: (a.labels ?? []).join(", "),
    notTouching: (a.not_touching ?? []).join(", "),
  };
}

const items = (s: string) =>
  s
    .split(/[,\n]/)
    .map((x) => x.trim())
    .filter(Boolean);

/** The `post` a form saves as, or what's wrong with it. */
export function whenValue(d: WhenDraft): { value: { auto: AutoWhen } } | { error: string } {
  const auto: AutoWhen = {};
  if (d.approve) auto.verdict = "approve";
  if (d.risk) auto.merge_risk = d.risk;
  const n = d.maxLines.trim();
  if (n) {
    if (!/^\d+$/.test(n) || Number(n) < 1) return { error: "Lines: a whole number, 1 or more." };
    auto.max_lines = Number(n);
  }
  for (const [k, v] of [
    ["authors", d.authors],
    ["labels", d.labels],
    ["not_touching", d.notTouching],
  ] as const) {
    const xs = items(v);
    if (xs.length) auto[k] = xs;
  }
  if (!Object.keys(auto).length) return { error: "Pick at least one condition. For a review that always posts itself, choose Auto." };
  return { value: { auto } };
}

/** Valid effort levels (src/review/config.rs LEVELS). */
export const EFFORT_LEVELS = ["low", "medium", "high", "xhigh", "max"] as const;
export type EffortLevel = (typeof EFFORT_LEVELS)[number];

export type EffortTier = { max_lines: number; level: EffortLevel };
export type EffortBySize = { by_size: EffortTier[]; default: EffortLevel };
export type EffortRuleValue = null | false | EffortLevel | EffortBySize | { $fn: string };

export type EffortTierDraft = { maxLines: string; level: EffortLevel };
export type EffortDraft = {
  mode: "default" | "fixed" | "by_size";
  fixed: EffortLevel;
  tiers: EffortTierDraft[];
  fallback: EffortLevel;
};

/** True when a schema value represents a Lua function (`{ "$fn": "..." }`). */
export function isLuaFn(v: unknown): v is { $fn: string } {
  return Boolean(v && typeof v === "object" && !Array.isArray(v) && "$fn" in (v as Record<string, unknown>));
}

export function isEffortLevel(v: unknown): v is EffortLevel {
  return typeof v === "string" && (EFFORT_LEVELS as readonly string[]).includes(v);
}

/** Build an editor draft from an EffortRule schema value. Never emits `$fn`. */
export function effortDraft(v: unknown): EffortDraft {
  if (isEffortLevel(v)) {
    return {
      mode: "fixed",
      fixed: v,
      tiers: [{ maxLines: "200", level: "medium" }, { maxLines: "800", level: "high" }],
      fallback: "xhigh",
    };
  }
  if (v && typeof v === "object" && !Array.isArray(v) && !isLuaFn(v)) {
    const obj = v as { by_size?: unknown; default?: unknown };
    if (Array.isArray(obj.by_size) && obj.by_size.length > 0) {
      const tiers: EffortTierDraft[] = obj.by_size.map((t) => {
        const to = (t && typeof t === "object" ? t : {}) as { max_lines?: unknown; level?: unknown };
        return {
          maxLines: typeof to.max_lines === "number" ? String(to.max_lines) : "",
          level: isEffortLevel(to.level) ? to.level : "medium",
        };
      });
      return {
        mode: "by_size",
        fixed: "high",
        tiers,
        fallback: isEffortLevel(obj.default) ? obj.default : "high",
      };
    }
  }
  return {
    mode: "default",
    fixed: "high",
    tiers: [{ maxLines: "200", level: "medium" }, { maxLines: "800", level: "high" }],
    fallback: "xhigh",
  };
}

/** Validate and convert an EffortDraft into the JSON value for settings.json (never `$fn`). */
export function effortValue(d: EffortDraft): { value: null | EffortLevel | EffortBySize } | { error: string } {
  if (d.mode === "default") return { value: null };
  if (d.mode === "fixed") {
    if (!isEffortLevel(d.fixed)) return { error: `Effort level must be one of ${EFFORT_LEVELS.join(", ")}.` };
    return { value: d.fixed };
  }
  if (!d.tiers.length) return { error: "Add at least one PR size tier, or pick Fixed." };
  const tiers: EffortTier[] = [];
  const seen = new Set<number>();
  for (let i = 0; i < d.tiers.length; i++) {
    const t = d.tiers[i];
    const raw = t.maxLines.trim();
    if (!/^\d+$/.test(raw) || Number(raw) < 1) {
      return { error: `Tier ${i + 1}: max lines must be a whole number, 1 or more.` };
    }
    const maxLines = Number(raw);
    if (seen.has(maxLines)) {
      return { error: `Tier ${i + 1}: ${maxLines} lines is listed twice.` };
    }
    seen.add(maxLines);
    if (!isEffortLevel(t.level)) {
      return { error: `Tier ${i + 1}: level must be one of ${EFFORT_LEVELS.join(", ")}.` };
    }
    tiers.push({ max_lines: maxLines, level: t.level });
  }
  if (!isEffortLevel(d.fallback)) {
    return { error: `Default level must be one of ${EFFORT_LEVELS.join(", ")}.` };
  }
  tiers.sort((a, b) => a.max_lines - b.max_lines);
  return { value: { by_size: tiers, default: d.fallback } };
}

/** Human-readable summary of an EffortRule value. */
export function effortSummary(v: unknown, fnNote?: string): string {
  if (isLuaFn(v)) return fnNote || "Set by a function in review.lua";
  if (v === null || v === undefined || v === false) return "Agent default";
  if (isEffortLevel(v)) return `Fixed: ${v}`;
  if (v && typeof v === "object" && !Array.isArray(v)) {
    const obj = v as { by_size?: EffortTier[]; default?: string };
    if (Array.isArray(obj.by_size) && obj.by_size.length > 0) {
      const parts = obj.by_size.map((t) => `<=${t.max_lines} lines: ${t.level}`);
      if (obj.default) parts.push(`else ${obj.default}`);
      return parts.join(", ");
    }
  }
  return "Agent default";
}

/** Validate a new repo form (`owner/name` + checkout path). */
export function repoSlugProblem(slug: string, checkout: string, existing: string[] = []): string | null {
  const s = slug.trim();
  if (!s) return "Enter a repository as owner/name, like acme/api.";
  if (!/^[A-Za-z0-9._-]+\/[A-Za-z0-9._-]+$/.test(s)) {
    return "Repository must look like owner/name (letters, digits, dots, dashes, underscores).";
  }
  if (existing.includes(s)) return `${s} is already configured below.`;
  const c = checkout.trim();
  if (!c) return "Enter the local git checkout folder, like ~/code/api.";
  return null;
}

/** Token price fields in dollars per million tokens (src/pricing.rs FIELDS). */
export const PRICE_FIELDS = ["input", "cache_read", "cache_write", "output", "cache_write_1h"] as const;
export type PriceField = (typeof PRICE_FIELDS)[number];
export type PriceFields = Partial<Record<PriceField, number>>;
export type PricesMap = Record<string, Record<string, PriceFields>>;

export const PRICE_FIELD_LABELS: Record<PriceField, string> = {
  input: "Input",
  cache_read: "Cache read",
  cache_write: "Cache write",
  output: "Output",
  cache_write_1h: "Cache write 1h",
};

export function priceDraftValidate(
  provider: string,
  model: string,
  fields: Record<PriceField, string>,
): { provider: string; model: string; value: PriceFields } | { error: string } {
  const p = provider.trim().toLowerCase();
  const m = model.trim();
  if (!p) return { error: "Enter a provider name, like anthropic or openai." };
  if (p.length > 200) return { error: "Provider name must be 200 characters or fewer." };
  if (!m) return { error: "Enter a model name, like Opus 5." };
  if (m.length > 200) return { error: "Model name must be 200 characters or fewer." };
  const out: PriceFields = {};
  for (const f of PRICE_FIELDS) {
    const raw = fields[f].trim();
    if (!raw) continue;
    const n = Number(raw);
    if (!Number.isFinite(n) || n < 0 || n > 10000) {
      return { error: `${PRICE_FIELD_LABELS[f]} must be a number from 0 to 10000 ($/MTok).` };
    }
    out[f] = n;
  }
  if (Object.keys(out).length === 0) {
    return { error: "Enter at least one price in dollars per million tokens." };
  }
  return { provider: p, model: m, value: out };
}

/** Known repo key pattern preserving dotted repo slugs like `acme/my.service`. */
const REPO_KEY_RE = /^(build|review)\.repos\.(.+?)\.(checkout|notes|base|plan|checks|post|on_push|placement|requires|reviewers|checker|effort\.(?:review|check)|guides\.(?:review|style|merge_risk|check))$/;

/**
 * Convert a concrete schema key into a `Path` array for `patchAt`.
 * Preserves dotted repo slugs (e.g. `build.repos.acme/my.service.notes`).
 */
export function pathFromKey(key: string): Path {
  const m = REPO_KEY_RE.exec(key);
  if (m) {
    return [m[1], "repos", m[2], ...m[3].split(".")];
  }
  return key.split(".");
}
