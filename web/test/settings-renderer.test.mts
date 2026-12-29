// Phase 3.3 registry-driven Settings renderer unit tests:
// 18 Kind coverage, EffortRule draft/validation/$fn handling, locked_by env locks,
// via_tailnet and test-hub disabled_reason locks, unhandledSchemaEntries auto-rendering,
// dotted repo paths, Lua editor events/conflicts, repo & price validation.
import assert from "node:assert/strict";
import { test } from "node:test";
import type { ApiError } from "../src/api.ts";
import {
  effortDraft,
  effortSummary,
  effortValue,
  isLuaFn,
  pathFromKey,
  priceDraftValidate,
  repoSlugProblem,
} from "../src/config.ts";
import {
  SUPPORTED_SCHEMA_KINDS,
  canRenderSchemaEntry,
  controlLockReason,
  luaChangedInEvent,
  luaConflictFrom409,
  renderableSections,
  secretLockReason,
  setupActionLockReason,
  unhandledSchemaEntries,
  type SchemaEntry,
  type SettingsSchema,
} from "../src/settings/api.ts";

function mkEntry(partial: Partial<SchemaEntry> & Pick<SchemaEntry, "key" | "type">): SchemaEntry {
  return {
    section: "Build",
    label: partial.key,
    help: "Help text.",
    default: null,
    access: "edit",
    restart: false,
    value: null,
    source: "default",
    ...partial,
  };
}

test("canRenderSchemaEntry covers every single one of the 22 registry Kinds", () => {
  const allKinds: SchemaEntry["type"][] = [
    { kind: "bool" },
    { kind: "int", min: 0, max: 10 },
    { kind: "float", min: 0, max: 1 },
    { kind: "choice", options: ["a", "b"] },
    { kind: "text", multiline: false },
    { kind: "list", item: { kind: "text", multiline: false } },
    { kind: "agent", options: ["claude", "codex", "agy", "pi"] },
    { kind: "agent_cfg", options: ["claude", "codex", "agy", "pi"] },
    { kind: "path", dir: true },
    { kind: "duration", min_s: 30, max_s: 3600 },
    { kind: "post_rule" },
    { kind: "effort_rule", levels: ["low", "medium", "high", "xhigh", "max"] },
    { kind: "gates", keys: ["start", "plan"] },
    { kind: "checks" },
    { kind: "prices" },
    { kind: "doc" },
    { kind: "secret" },
    { kind: "lua_file" },
    { kind: "saved_views" },
    // Fleet v2's object settings, read-only for now.
    { kind: "accounts" },
    { kind: "aging", keys: ["normal", "background"] },
    { kind: "admission", keys: ["submit_per_s", "submit_burst", "queued_max", "queued_per_project"] },
  ];

  assert.equal(SUPPORTED_SCHEMA_KINDS.size, 22);
  for (const t of allKinds) {
    assert.ok(SUPPORTED_SCHEMA_KINDS.has(t.kind), `missing ${t.kind} in SUPPORTED_SCHEMA_KINDS`);
    assert.equal(canRenderSchemaEntry(mkEntry({ key: `test.${t.kind}`, type: t })), true, `should render ${t.kind}`);
  }

  // Hidden entries and unknown kinds are rejected.
  assert.equal(canRenderSchemaEntry(mkEntry({ key: "internal.x", type: { kind: "text" }, access: "hidden" })), false);
  assert.equal(canRenderSchemaEntry(mkEntry({ key: "future.x", type: { kind: "unknown_future_kind" } })), false);
  assert.equal(canRenderSchemaEntry(mkEntry({ key: "future.list", type: { kind: "list", item: { kind: "unknown_item" } } })), false);
});

test("EffortRule draft, parse, validate, and $fn read-only note", () => {
  // Default / null
  const def = effortDraft(null);
  assert.equal(def.mode, "default");
  assert.deepEqual(effortValue(def), { value: null });
  assert.equal(effortSummary(null), "Agent default");

  // Fixed level
  const fixed = effortDraft("high");
  assert.equal(fixed.mode, "fixed");
  assert.equal(fixed.fixed, "high");
  assert.deepEqual(effortValue(fixed), { value: "high" });
  assert.equal(effortSummary("high"), "Fixed: high");

  // By PR size tiers: sorts ascending by max_lines
  const bySize = effortDraft({
    by_size: [
      { max_lines: 800, level: "high" },
      { max_lines: 200, level: "medium" },
    ],
    default: "xhigh",
  });
  assert.equal(bySize.mode, "by_size");
  assert.deepEqual(effortValue(bySize), {
    value: {
      by_size: [
        { max_lines: 200, level: "medium" },
        { max_lines: 800, level: "high" },
      ],
      default: "xhigh",
    },
  });

  // Invalid tiers rejected
  assert.ok("error" in effortValue({ ...bySize, tiers: [] }));
  assert.ok("error" in effortValue({ ...bySize, tiers: [{ maxLines: "0", level: "low" }] }));
  assert.ok("error" in effortValue({ ...bySize, tiers: [{ maxLines: "12.5", level: "low" }] }));
  assert.ok(
    "error" in
      effortValue({
        ...bySize,
        tiers: [
          { maxLines: "200", level: "low" },
          { maxLines: "200", level: "high" },
        ],
      }),
  );

  // Lua function `$fn` detected cleanly, summary uses fn_note, draft never emits `$fn`
  const luaVal = { $fn: "by_size" };
  assert.equal(isLuaFn(luaVal), true);
  assert.equal(effortSummary(luaVal, "set by a function in review.lua"), "set by a function in review.lua");
  const fromFn = effortDraft(luaVal);
  const out = effortValue({ ...fromFn, mode: "fixed", fixed: "medium" });
  assert.deepEqual(out, { value: "medium" });
  assert.equal(isLuaFn((out as { value: unknown }).value), false);
});

test("locked_by disables control and returns Set by WH_... reason", () => {
  const schema: SettingsSchema = {
    version: 1,
    settings: [
      mkEntry({
        key: "memory.mode",
        section: "Memory",
        type: { kind: "choice", options: ["recall", "index", "digest", "off"] },
        value: "index",
        source: "env",
        env: "WH_MEMORY_MODE",
        locked_by: "WH_MEMORY_MODE",
      }),
      mkEntry({
        key: "memory.auto",
        section: "Memory",
        type: { kind: "bool" },
        value: true,
        source: "default",
        locked_by: null,
      }),
      mkEntry({
        key: "hub.http",
        section: "Hub",
        type: { kind: "text", multiline: false },
        access: "read_only",
        value: "127.0.0.1:7500",
        source: "default",
      }),
    ],
  };

  assert.equal(controlLockReason(schema, null, "memory.mode"), "Set by WH_MEMORY_MODE");
  assert.equal(controlLockReason(schema, null, "memory.auto"), null);
  assert.equal(controlLockReason(schema, null, "hub.http"), "Read-only hub setting");
});

test("via_tailnet and test-hub disabled_reason disable secrets and Setup actions with exact reason", () => {
  // Tailnet blocks secret writes even when local env is unlocked.
  assert.equal(
    secretLockReason({ locked_by: null }, true, null),
    "Secrets can only be changed on this Mac, never over the tailnet.",
  );

  // Test hub disabled_reason disables secret writes and surfaces exact reason.
  assert.equal(
    secretLockReason({ locked_by: null }, false, "This is a test hub; it doesn't change the Keychain"),
    "This is a test hub; it doesn't change the Keychain",
  );

  // Env locked_by disables secret writes when local and not a test hub.
  assert.equal(secretLockReason({ locked_by: "WH_LINEAR_KEY" }, false, null), "Set by WH_LINEAR_KEY");

  // Local non-test hub with no env override allows secret writes.
  assert.equal(secretLockReason({ locked_by: null }, false, null), null);

  // Setup actions (Tailnet, Hooks, Skill) honor disabled_reason on test hubs.
  assert.equal(
    setupActionLockReason("This is a test hub; it doesn't change the tailnet"),
    "This is a test hub; it doesn't change the tailnet",
  );
  assert.equal(
    setupActionLockReason("This is a test hub; it doesn't change your Claude Code hooks"),
    "This is a test hub; it doesn't change your Claude Code hooks",
  );
  assert.equal(
    setupActionLockReason("This is a test hub; it doesn't change your agent skill"),
    "This is a test hub; it doesn't change your agent skill",
  );
  assert.equal(setupActionLockReason(null), null);
  assert.equal(setupActionLockReason(undefined), null);
});

test("unhandledSchemaEntries and renderableSections pick up any unknown new key automatically", () => {
  const schema: SettingsSchema = {
    version: 2,
    settings: [
      // Pattern template (no `value`) should never be rendered directly
      {
        key: "build.repos.*.notes",
        section: "Build",
        label: "Notes",
        help: "",
        type: { kind: "text", multiline: true },
        default: "",
        access: "edit",
        restart: false,
      },
      // Existing handled key
      mkEntry({ key: "build.builder", section: "Agents", type: { kind: "agent", options: ["claude", "codex", "agy", "pi"] }, value: "claude" }),
      // Brand new key added to an existing section in Rust REGISTRY
      mkEntry({ key: "build.brand_new_knob", section: "Build", type: { kind: "int", min: 1, max: 50 }, value: 12 }),
      // Brand new key in a brand new section in Rust REGISTRY
      mkEntry({ key: "telemetry.sample_rate", section: "Telemetry", type: { kind: "float", min: 0, max: 1 }, value: 0.5 }),
      // Hidden key must be excluded
      mkEntry({ key: "internal.secret_knob", section: "Hub", type: { kind: "text" }, access: "hidden", value: "x" }),
    ],
  };

  const handled = new Set(["build.builder"]);
  const buildUnhandled = unhandledSchemaEntries(schema, handled, "Build");
  assert.deepEqual(
    buildUnhandled.map((e) => e.key),
    ["build.brand_new_knob"],
  );

  const allUnhandled = unhandledSchemaEntries(schema, handled);
  assert.deepEqual(
    allUnhandled.map((e) => e.key),
    ["build.brand_new_knob", "telemetry.sample_rate"],
  );

  assert.deepEqual(renderableSections(schema), ["Agents", "Build", "Telemetry"]);
});

test("pathFromKey preserves dotted repo slugs and Lua/repo/price helpers validate cleanly", () => {
  assert.deepEqual(pathFromKey("memory.mode"), ["memory", "mode"]);
  assert.deepEqual(pathFromKey("build.repos.acme/my.service.notes"), ["build", "repos", "acme/my.service", "notes"]);
  assert.deepEqual(pathFromKey("review.repos.acme/my.service.effort.review"), ["review", "repos", "acme/my.service", "effort", "review"]);
  assert.deepEqual(pathFromKey("review.repos.acme/my.service.guides.merge_risk"), ["review", "repos", "acme/my.service", "guides", "merge_risk"]);
  assert.deepEqual(pathFromKey("review.repos.acme/my.service.reviewers"), ["review", "repos", "acme/my.service", "reviewers"]);
  assert.deepEqual(pathFromKey("review.repos.acme/my.service.checker"), ["review", "repos", "acme/my.service", "checker"]);
  assert.deepEqual(pathFromKey("review.repos.acme/my.service.placement"), ["review", "repos", "acme/my.service", "placement"]);
  assert.deepEqual(pathFromKey("review.repos.acme/my.service.requires"), ["review", "repos", "acme/my.service", "requires"]);

  assert.equal(luaChangedInEvent("review.lua", new Set(["file:review.lua"])), true);
  assert.equal(luaChangedInEvent("build.lua", new Set(["file:review.lua"])), false);
  const err409 = Object.assign(new Error("conflict"), { status: 409, body: { hash: "h2", text: "return {}\n" } }) as ApiError;
  assert.deepEqual(luaConflictFrom409(err409), { kind: "conflict", hash: "h2", text: "return {}\n" });

  assert.equal(repoSlugProblem("acme/api", "~/code/api", []), null);
  assert.ok(repoSlugProblem("not-a-slug", "~/code/api", []));
  assert.ok(repoSlugProblem("acme/api", "", []));
  assert.ok(repoSlugProblem("acme/api", "~/code/api", ["acme/api"]));

  assert.deepEqual(
    priceDraftValidate("Anthropic", "Opus 5", {
      input: "5",
      cache_read: "0.5",
      cache_write: "6.25",
      output: "25",
      cache_write_1h: "",
    }),
    { provider: "anthropic", model: "Opus 5", value: { input: 5, cache_read: 0.5, cache_write: 6.25, output: 25 } },
  );
  assert.ok("error" in priceDraftValidate("anthropic", "Opus 5", { input: "-1", cache_read: "", cache_write: "", output: "", cache_write_1h: "" }));
});

test("Keep awake's pill names what the hub holds", async () => {
  const { powerPill } = await import("../src/settings/api.ts");
  const base = { enabled: true, on_battery: false, source: "ac" as const, holding: false, note: "" };
  assert.deepEqual(powerPill({ ...base, holding: true, state: "awake" }), { text: "Awake", tone: "ok" });
  assert.deepEqual(powerPill({ ...base, source: "battery", state: "battery" }), { text: "On battery", tone: "warn" });
  assert.deepEqual(powerPill({ ...base, state: "failed" }), { text: "Not held", tone: "warn" });
  assert.deepEqual(powerPill({ ...base, enabled: false, state: "off" }), { text: "Sleeps as usual", tone: "off" });
});
