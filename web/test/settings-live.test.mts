// Live settings helpers (src/settings/api.ts and src/follow.ts):
// settings events, unedited live updates, field conflict notices (live event
// and 409), guide/brief changed-on-disk notices, and the broken-file banner.
import assert from "node:assert/strict";
import { test } from "node:test";
import type { ApiError } from "../src/api.ts";
import { addEvent, affects, emptyChange, merge } from "../src/follow.ts";
import {
  brokenBanner,
  brokenControlReason,
  canSaveDraft,
  captureExpect,
  controlLockReason,
  sectionBrokenReason,
  settingsFollow,
  settingsViewFollow,
  conflictFrom409,
  docChangedInEvent,
  docConflictFrom409,
  extractExpect,
  fieldConflictOnLiveUpdate,
  formatConflictValue,
  isSchemaExpectKey,
  keepMineExpect,
  type SettingsSchema,
} from "../src/settings/api.ts";

function apiError(status: number, message: string, body?: unknown): ApiError {
  return Object.assign(new Error(message), { status, body }) as ApiError;
}

const sampleSchema: SettingsSchema = {
  version: 7,
  broken: null,
  settings: [
    { key: "execution.rex", value: "auto", source: "settings", type: { kind: "choice", options: ["cli", "auto", "api"] }, default: "auto", access: "edit", restart: false, section: "Agents", label: "Worker drives Rex by", help: "" },
    { key: "build.max_tasks", value: 2, source: "default", type: { kind: "int" }, default: 2, access: "edit", restart: false, section: "Agents", label: "Builds at once", help: "" },
    { key: "build.gates", value: { plan: "ask", merge: "auto" }, source: "settings", type: { kind: "gates" }, default: {}, access: "edit", restart: false, section: "Standing Orders", label: "Gates", help: "" },
    { key: "build.repos.acme/api.notes", value: "Run cargo test.", source: "settings", type: { kind: "string" }, default: "", access: "edit", restart: false, section: "Repos", label: "Notes", help: "" },
  ],
};

test("follow collects changed keys from settings events and merges bursts", () => {
  const a = emptyChange();
  addEvent(a, JSON.stringify({ type: "settings", changed: ["build.max_tasks", "doc:guide/pr.md"], version: 2 }), 10);
  assert.ok(a.types.has("settings"));
  assert.ok(a.settingsChanged.has("build.max_tasks"));
  assert.ok(a.settingsChanged.has("doc:guide/pr.md"));
  assert.equal(a.anyDocket, false);

  const b = emptyChange();
  addEvent(b, JSON.stringify({ type: "settings", changed: ["execution.rex"], version: 3 }), 20);
  const m = merge(emptyChange(), a);
  merge(m, b);
  assert.ok(m.settingsChanged.has("build.max_tasks"));
  assert.ok(m.settingsChanged.has("doc:guide/pr.md"));
  assert.ok(m.settingsChanged.has("execution.rex"));
});

test("live update on an unedited field produces no conflict so it updates in place", () => {
  const c = fieldConflictOnLiveUpdate(
    ["build.repos.acme/api.notes"],
    new Set(["build.repos.acme/api.notes"]),
    null,
    "Run cargo test before every push.",
  );
  assert.equal(c, null);
});

test("live update on a field being edited keeps the draft and shows a conflict notice", () => {
  const c = fieldConflictOnLiveUpdate(
    ["build.repos.acme/api.notes"],
    new Set(["build.repos.acme/api.notes"]),
    "My unsaved edit",
    "Run cargo test before every push.",
  );
  assert.ok(c);
  assert.equal(c.key, "build.repos.acme/api.notes");
  assert.equal(c.now, "Run cargo test before every push.");
  assert.equal(c.label, 'Changed elsewhere to "Run cargo test before every push."');
  assert.equal(c.fullValue, '"Run cargo test before every push."');

  // Matching the server value clears the conflict.
  assert.equal(
    fieldConflictOnLiveUpdate(
      ["build.repos.acme/api.notes"],
      new Set(["build.repos.acme/api.notes"]),
      "Run cargo test before every push.",
      "Run cargo test before every push.",
    ),
    null,
  );
});

test("409 compare-and-set response turns into a field conflict notice", () => {
  const err = apiError(409, "conflict", {
    error: "conflict",
    conflicts: [{ key: "build.max_tasks", expected: 2, now: 4 }],
  });
  const c = conflictFrom409(err);
  assert.ok(c);
  assert.equal(c.key, "build.max_tasks");
  assert.equal(c.now, 4);
  assert.equal(c.label, "Changed elsewhere to 4");

  assert.equal(conflictFrom409(apiError(400, "bad value", { error: "bad" })), null);
});

test("extractExpect reads current values from the schema for every patched key", () => {
  assert.deepEqual(extractExpect(sampleSchema, { build: { max_tasks: 5 } }), { "build.max_tasks": 2 });
  assert.deepEqual(extractExpect(sampleSchema, { build: { gates: { plan: "auto" } } }), { "build.gates.plan": "ask" });
  assert.deepEqual(extractExpect(sampleSchema, { execution: { rex: "api" } }, { "execution.rex": "auto" }), { "execution.rex": "auto" });
  assert.equal(formatConflictValue(null), "default");
  assert.equal(formatConflictValue(""), "(empty)");
});

test("doc changed-on-disk detection and 409 doc conflict notice", () => {
  const changed = new Set(["doc:guide/plan-format.md", "build.max_tasks"]);
  assert.equal(docChangedInEvent("guide/plan-format.md", changed), true);
  assert.equal(docChangedInEvent("guide/other.md", changed), false);

  const err = apiError(409, "conflict", {
    error: "conflict",
    id: "guide/plan-format.md",
    hash: "abc123",
    text: "# Updated on disk\n",
  });
  const notice = docConflictFrom409(err);
  assert.deepEqual(notice, { kind: "conflict", hash: "abc123", text: "# Updated on disk\n" });
  assert.equal(docConflictFrom409(apiError(422, "invalid", { error: "bad" })), null);
});

test("broken banner names the file once and trims repeated location from detail", () => {
  const jsonBroken = brokenBanner({
    file: "settings.json",
    line: 4,
    column: 18,
    error: "settings.json doesn't parse: expected value at line 4 column 18",
  });
  assert.deepEqual(jsonBroken, {
    file: "settings.json",
    heading: "settings.json has an error at line 4, column 18",
    detail: "expected value",
    canHistory: true,
  });

  // No duplicate detail when the message adds nothing beyond the heading.
  const noExtra = brokenBanner({
    file: "settings.json",
    line: 4,
    column: 18,
    error: "settings.json has an error at line 4, column 18",
  });
  assert.equal(noExtra?.heading, "settings.json has an error at line 4, column 18");
  assert.equal(noExtra?.detail, null);

  const luaBroken = brokenBanner({
    file: "review.lua",
    line: 0,
    column: 0,
    error: "syntax error near 'end'",
  });
  assert.deepEqual(luaBroken, {
    file: "review.lua",
    heading: "review.lua has an error",
    detail: "syntax error near 'end'",
    canHistory: false,
  });

  const buildBroken = brokenBanner({
    file: "build.lua",
    line: 12,
    column: 0,
    error: "unexpected symbol",
  });
  assert.deepEqual(buildBroken, {
    file: "build.lua",
    heading: "build.lua has an error at line 12",
    detail: "unexpected symbol",
    canHistory: false,
  });

  assert.equal(brokenBanner(null), null);
});

test("broken config disables controls in the broken file while leaving DB toggles enabled", () => {
  const brokenSettings = { file: "settings.json" };
  assert.equal(brokenControlReason(brokenSettings, "build.gates.plan"), "Fix settings.json first");
  assert.equal(brokenControlReason(brokenSettings, "execution.rex"), "Fix settings.json first");
  assert.equal(brokenControlReason(brokenSettings, "review.post"), "Fix settings.json first");
  assert.equal(brokenControlReason(brokenSettings, "build.repos.acme/api.notes"), "Fix settings.json first");
  assert.equal(brokenControlReason(brokenSettings, "review.paused"), null);
  assert.equal(brokenControlReason(brokenSettings, "build.paused"), null);
  assert.equal(brokenControlReason(brokenSettings, "review.enabled", "db"), null);
  assert.equal(brokenControlReason(brokenSettings, "review.post_override", "db"), null);

  const brokenReview = { file: "review.lua" };
  assert.equal(brokenControlReason(brokenReview, "review.post"), "Fix review.lua first");
  assert.equal(brokenControlReason(brokenReview, "review.checker"), "Fix review.lua first");
  assert.equal(brokenControlReason(brokenReview, "review.repos.acme/api.guides.review"), "Fix review.lua first");
  assert.equal(brokenControlReason(brokenReview, "build.gates.plan"), null);
  assert.equal(brokenControlReason(brokenReview, "execution.rex"), null);
  assert.equal(brokenControlReason(brokenReview, "review.paused"), null);

  const brokenBuild = { file: "build.lua" };
  assert.equal(brokenControlReason(brokenBuild, "build.gates.plan"), "Fix build.lua first");
  assert.equal(brokenControlReason(brokenBuild, "build.max_tasks"), "Fix build.lua first");
  assert.equal(brokenControlReason(brokenBuild, "build.repos.acme/api.base"), "Fix build.lua first");
  assert.equal(brokenControlReason(brokenBuild, "review.post"), null);
  assert.equal(brokenControlReason(brokenBuild, "execution.rex"), null);
  assert.equal(brokenControlReason(brokenBuild, "build.paused"), null);

  assert.equal(brokenControlReason(null, "build.gates.plan"), null);

  // Phone section-level notice shows once per affected section.
  assert.equal(sectionBrokenReason(brokenSettings, "orders"), "Fix settings.json first");
  assert.equal(sectionBrokenReason(brokenSettings, "gates"), "Fix settings.json first");
  assert.equal(sectionBrokenReason(brokenSettings, "execution"), "Fix settings.json first");
  assert.equal(sectionBrokenReason(brokenSettings, "runtimes"), null);
  assert.equal(sectionBrokenReason(brokenSettings, "agents"), "Fix settings.json first");
  assert.equal(sectionBrokenReason(brokenSettings, "repos"), "Fix settings.json first");
  assert.equal(sectionBrokenReason(brokenSettings, "guides"), null);
  assert.equal(sectionBrokenReason(brokenReview, "orders"), "Fix review.lua first");
  assert.equal(sectionBrokenReason(brokenReview, "gates"), null);
  assert.equal(sectionBrokenReason(brokenReview, "runtimes"), null);
  assert.equal(sectionBrokenReason(brokenBuild, "gates"), "Fix build.lua first");
  assert.equal(sectionBrokenReason(brokenBuild, "orders"), null);
  assert.equal(sectionBrokenReason(null, "gates"), null);
});

test("settings controls are locked before schema loads, while DB toggles stay open", () => {
  assert.equal(controlLockReason(null, null, "build.max_tasks"), "Loading settings...");
  assert.equal(controlLockReason(null, null, "execution.rex"), "Loading settings...");
  assert.equal(controlLockReason(null, null, "review.paused"), null);
  assert.equal(controlLockReason(null, null, "build.paused"), null);
  assert.equal(controlLockReason(sampleSchema, null, "build.max_tasks"), null);
  assert.equal(controlLockReason(sampleSchema, [{ file: "settings.json" }], "build.max_tasks"), "Fix settings.json first");
});

test("draft pins expect from when editing started and blocks plain Save while conflict is open", () => {
  const key = "build.repos.acme/api.notes";
  // User starts editing when server value is "Run cargo test."
  const captured = captureExpect(sampleSchema, [key], "Run cargo test.");
  assert.deepEqual(captured, { [key]: "Run cargo test." });

  // Remote edit arrives mid-edit and refreshes schema to "Run just check."
  const refreshedSchema: SettingsSchema = {
    ...sampleSchema,
    version: 8,
    settings: sampleSchema.settings.map((e) => (e.key === key ? { ...e, value: "Run just check." } : e)),
  };

  // Extracting expect with the captured base still sends the original value,
  // never the refreshed remote value.
  const expectSent = extractExpect(refreshedSchema, { build: { repos: { "acme/api": { notes: "My local edit" } } } }, captured);
  assert.deepEqual(expectSent, { [key]: "Run cargo test." });

  // While the conflict notice is open, plain Save is blocked; Keep mine passes
  // an explicit override with the fresh remote value.
  const conflict = fieldConflictOnLiveUpdate([key], new Set([key]), "My local edit", "Run just check.");
  assert.ok(conflict);
  assert.equal(canSaveDraft(conflict), false);
  assert.equal(canSaveDraft(conflict, true), true);
  assert.equal(canSaveDraft(null), true);
});

test("settingsFollow refetches on settings events and reconnect, never on docket bursts", () => {
  const burst = emptyChange();
  addEvent(burst, JSON.stringify({ type: "docket", docket: "D-1" }), 10);
  addEvent(burst, JSON.stringify({ type: "turn", docket: "D-1", block: "b1" }), 11);
  addEvent(burst, JSON.stringify({ type: "live", dockets: ["D-1"] }), 12);
  addEvent(burst, JSON.stringify({ type: "build", docket: "D-1" }), 13);
  addEvent(burst, JSON.stringify({ type: "review" }), 14);
  addEvent(burst, JSON.stringify({ type: "team" }), 15);
  assert.equal(affects(settingsFollow, burst), false);
  assert.equal(affects(settingsViewFollow, burst), false);

  // Runtime link / agent count changes emit an unattributed `live` event:
  // `/api/settings` (Runtimes section) refetches, while `/api/settings/schema` stays quiet.
  const mirrorLive = emptyChange();
  addEvent(mirrorLive, JSON.stringify({ type: "live" }), 18);
  assert.equal(affects(settingsFollow, mirrorLive), false);
  assert.equal(affects(settingsViewFollow, mirrorLive), true);

  const settingsEv = emptyChange();
  addEvent(settingsEv, JSON.stringify({ type: "settings", changed: ["execution.rex"], version: 9 }), 20);
  assert.equal(affects(settingsFollow, settingsEv), true);
  assert.equal(affects(settingsViewFollow, settingsEv), true);

  const reconnect = { ...emptyChange(), all: true };
  assert.equal(affects(settingsFollow, reconnect), true);
  assert.equal(affects(settingsViewFollow, reconnect), true);
});

test("Keep mine never sends file:settings.json in expect and re-pins from fresh schema", () => {
  const fileConflict = conflictFrom409(
    apiError(409, "conflict", {
      error: "settings.json changed on disk while validating",
      conflicts: [{ key: "file:settings.json", now: "raw" }],
    }),
    { build: { max_tasks: 5 } },
  );
  assert.ok(fileConflict);
  assert.equal(isSchemaExpectKey(sampleSchema, "file:settings.json"), false);
  assert.equal(keepMineExpect(sampleSchema, fileConflict), undefined);

  // Re-pinning from fresh schema produces only the patched schema key, never file:settings.json.
  const freshSchema: SettingsSchema = {
    ...sampleSchema,
    version: 9,
    settings: sampleSchema.settings.map((e) => (e.key === "build.max_tasks" ? { ...e, value: 3 } : e)),
  };
  assert.deepEqual(
    extractExpect(freshSchema, { build: { max_tasks: 5 } }, { "file:settings.json": "ignored" }),
    { "build.max_tasks": 3 },
  );

  // Normal schema-key conflict keeps its explicit override.
  const keyConflict = conflictFrom409(
    apiError(409, "conflict", { conflicts: [{ key: "build.max_tasks", now: 4 }] }),
    { build: { max_tasks: 5 } },
  );
  assert.ok(keyConflict);
  assert.deepEqual(keepMineExpect(sampleSchema, keyConflict), { "build.max_tasks": 4 });
});
