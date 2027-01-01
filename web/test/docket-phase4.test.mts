// Phase 4 Docket slice unit tests:
// - defaultDocketView: agent dockets open on Chat, non-agent on Docket
// - prepareComposePayload: agent mode targets @leadHandle, note mode keeps plain note, explicit @ and / preserved
// - docketTabCounts: tab badge counts and Verify status derivation
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { test } from "node:test";
import ts from "typescript";
import type { ComposeMode, DocketTabCounts } from "../src/Docket.tsx";

type DocketHelpers = {
  defaultDocketView: (d: { protocol?: string; agent?: unknown } | null | undefined) => "chat" | "docket";
  docketTabCounts: (page: unknown) => DocketTabCounts;
  prepareComposePayload: (text: string, mode: ComposeMode, leadHandle?: string | null) => string;
};

function loadDocketHelpers(): DocketHelpers {
  const filePath = path.resolve(import.meta.dirname, "../src/Docket.tsx");
  const src = fs.readFileSync(filePath, "utf8");
  const sf = ts.createSourceFile(filePath, src, ts.ScriptTarget.ES2022, true, ts.ScriptKind.TSX);
  const wanted = new Set(["defaultDocketView", "docketTabCounts", "prepareComposePayload"]);
  const snippets: string[] = [];
  const found = new Set<string>();

  for (const stmt of sf.statements) {
    const exported = ts.canHaveModifiers(stmt) && ts.getModifiers(stmt)?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword);
    if (!exported) continue;
    if (ts.isFunctionDeclaration(stmt) && stmt.name && wanted.has(stmt.name.text)) {
      found.add(stmt.name.text);
      snippets.push(src.slice(stmt.getStart(sf), stmt.getEnd()));
    } else if (ts.isTypeAliasDeclaration(stmt)) {
      snippets.push(src.slice(stmt.getStart(sf), stmt.getEnd()));
    }
  }

  for (const name of wanted) {
    assert.ok(found.has(name), `web/src/Docket.tsx must export ${name}`);
  }

  const transpiled = ts.transpileModule(snippets.join("\n\n"), {
    compilerOptions: {
      module: ts.ModuleKind.CommonJS,
      target: ts.ScriptTarget.ES2022,
    },
  });
  const mod: Record<string, unknown> = {};
  const fn = new Function("exports", transpiled.outputText);
  fn(mod);
  return mod as unknown as DocketHelpers;
}

const { defaultDocketView, docketTabCounts, prepareComposePayload } = loadDocketHelpers();

test("defaultDocketView opens agent dockets on chat and non-agent dockets on docket", () => {
  assert.equal(defaultDocketView({ protocol: "agent", agent: { app: "claude-code", block: "block:1" } }), "chat");
  assert.equal(defaultDocketView({ protocol: "agent", agent: { app: "codex" } }), "chat");
  assert.equal(defaultDocketView({ protocol: "agent" }), "docket");
  assert.equal(defaultDocketView({ protocol: "agent", agent: null }), "docket");
  assert.equal(defaultDocketView({ protocol: "none" }), "docket");
  assert.equal(defaultDocketView({ protocol: "none", agent: { app: "claude-code" } }), "docket");
  assert.equal(defaultDocketView({ protocol: "review", agent: { app: "claude-code" } }), "docket");
  assert.equal(defaultDocketView({ protocol: "call" }), "docket");
  assert.equal(defaultDocketView({}), "docket");
  assert.equal(defaultDocketView(null), "docket");
  assert.equal(defaultDocketView(undefined), "docket");
});

test("prepareComposePayload routes plain text to the lead agent in agent mode and keeps plain notes in note mode", () => {
  // Agent mode targets lead agent
  assert.equal(prepareComposePayload("run the test suite", "agent", "builder"), "@builder run the test suite");
  assert.equal(prepareComposePayload("  check the failing build  ", "agent", "claude"), "@claude check the failing build");
  assert.equal(prepareComposePayload("hello", "agent", "@claude"), "@claude hello");
  // Empty / whitespace stays empty
  assert.equal(prepareComposePayload("   ", "agent", "claude"), "");
  assert.equal(prepareComposePayload("", "note", "claude"), "");
  // Agent mode without lead handle falls back gracefully
  assert.equal(prepareComposePayload("hello", "agent", null), "hello");
  assert.equal(prepareComposePayload("hello", "agent", ""), "hello");

  // Note mode leaves plain text as a note
  assert.equal(prepareComposePayload("Verified manually on staging", "note", "builder"), "Verified manually on staging");
  assert.equal(prepareComposePayload("  looks good  ", "note", "claude"), "looks good");

  // Explicit @ and / commands are always preserved in both modes
  assert.equal(prepareComposePayload("@reviewer check line 42", "agent", "builder"), "@reviewer check line 42");
  assert.equal(prepareComposePayload("@all pause work", "agent", "builder"), "@all pause work");
  assert.equal(prepareComposePayload("/decide Retries: 5xx only", "agent", "builder"), "/decide Retries: 5xx only");
  assert.equal(prepareComposePayload("/ask Which DB? | Postgres | SQLite", "agent", "builder"), "/ask Which DB? | Postgres | SQLite");
  assert.equal(prepareComposePayload("/task add unit tests", "agent", "builder"), "/task add unit tests");
  assert.equal(prepareComposePayload("/note @all keep this as a note", "agent", "builder"), "/note @all keep this as a note");
  assert.equal(prepareComposePayload("@builder ping", "note", "builder"), "@builder ping");
  assert.equal(prepareComposePayload("/decide Cache: Redis", "note", "builder"), "/decide Cache: Redis");
});

test("docketTabCounts computes accurate badges and Verify status", () => {
  assert.deepEqual(docketTabCounts(null), {
    activity: 0,
    intent: false,
    calls: 0,
    decisions: 0,
    verify: 0,
    verifyStatus: "none",
    artifacts: 0,
  });

  // Whitespace-only intent counts as false
  assert.equal(
    docketTabCounts({
      docket: { status: "in_progress", intent: { body: "   \n  " } },
      entries: [],
    }).intent,
    false,
  );

  // Full docket with passing checks, artifacts, calls, decisions, and intent
  const full = docketTabCounts({
    docket: { status: "in_progress", intent: { body: "## Acceptance\n- [ ] works" } },
    entries: [
      { seq: 1, kind: "open" },
      { seq: 2, kind: "turn" },
      { seq: 3, kind: "artifact" },
      { seq: 4, kind: "artifact" },
    ],
    calls: [{ call: 10 }, { call: 11 }],
    decisions: [{ key: "D1" }],
    evidence: {
      needs: true,
      running: false,
      checks: [
        { name: "test", ok: true, required: true },
        { name: "lint", ok: false, required: false },
      ],
      verdicts: [{ seq: 9, verdict: "pass" }],
      evidence: [{ how: "witnessed", what: "test passed" }],
      configured: [],
    },
  });
  assert.deepEqual(full, {
    activity: 4,
    intent: true,
    calls: 2,
    decisions: 1,
    verify: 3,
    verifyStatus: "pass",
    artifacts: 2,
  });

  // Failing required check -> verifyStatus "fail"
  assert.equal(
    docketTabCounts({
      docket: { status: "in_progress" },
      entries: [],
      evidence: {
        needs: true,
        running: false,
        checks: [{ name: "test", ok: false, required: true }],
        verdicts: [],
        evidence: [],
        configured: [],
      },
    }).verifyStatus,
    "fail",
  );

  // Broken verifiable record -> verifyStatus "fail" even without failing checks
  assert.equal(
    docketTabCounts({
      docket: { status: "in_progress" },
      entries: [],
      verify: { ok: false, entries: 3, problems: ["#2: the chain breaks here"] },
      evidence: {
        needs: false,
        running: false,
        checks: [],
        verdicts: [],
        evidence: [],
        configured: [],
      },
    }).verifyStatus,
    "fail",
  );

  // Running checks -> verifyStatus "running"
  assert.equal(
    docketTabCounts({
      docket: { status: "in_progress" },
      entries: [],
      evidence: {
        needs: true,
        running: true,
        checks: [],
        verdicts: [],
        evidence: [],
        configured: [],
      },
    }).verifyStatus,
    "running",
  );

  // Needs evidence but nothing run yet -> verifyStatus "pending"
  assert.equal(
    docketTabCounts({
      docket: { status: "in_progress" },
      entries: [],
      evidence: {
        needs: true,
        running: false,
        checks: [],
        verdicts: [],
        evidence: [],
        configured: [],
      },
    }).verifyStatus,
    "pending",
  );

  // Evidence-only (e.g., merged PR checkable evidence, no checks) -> verify counts evidence and passes
  const evOnly = docketTabCounts({
    docket: { status: "in_progress" },
    entries: [],
    evidence: {
      needs: true,
      running: false,
      checks: [],
      verdicts: [],
      evidence: [{ how: "checkable", what: "PR #12 merged" }],
      configured: [],
    },
  });
  assert.equal(evOnly.verify, 1);
  assert.equal(evOnly.verifyStatus, "pass");

  // Reported-only (`how: "said"`) evidence never passes the Verify gate or counts as verified evidence
  const saidOnly = docketTabCounts({
    docket: { status: "in_progress" },
    entries: [],
    evidence: {
      needs: true,
      running: false,
      checks: [],
      verdicts: [],
      evidence: [{ how: "said", what: "`test` passed on mbp at 2222222, not repeated here yet" }],
      configured: [],
    },
  });
  assert.equal(saidOnly.verify, 0);
  assert.equal(saidOnly.verifyStatus, "pending");

  // A worker-reported (`mark: "said"`) passing check never turns Verify badge to "pass"
  const saidCheck = docketTabCounts({
    docket: { status: "in_progress" },
    entries: [],
    evidence: {
      needs: true,
      running: false,
      checks: [{ name: "test", required: true, ok: true, exit: 0, mark: "said", head: "abc", seq: 3, at: "t", command: "cargo test", ms: 100 }],
      verdicts: [],
      evidence: [{ how: "said", what: "`test` passed on mbp" }],
      configured: [],
    },
  });
  assert.notEqual(saidCheck.verifyStatus, "pass");
  assert.equal(saidCheck.verifyStatus, "pending");
});
