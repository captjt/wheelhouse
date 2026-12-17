// M4 web unit tests: M4 fixtures, effect & lineage change-feed sync in RunBook,
// effect commands/guidance, lineage preview/move/accept_loss/restore, run results & round grouping.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import {
  buildEffectCommandBody,
  docketCrumb,
  effectActionView,
  effectCommandDraft,
  effectCommandReady,
  effectFilterMatches,
  effectGuidance,
  effectKindLabel,
  effectNeedsAttention,
  effectStateLabel,
  effectTone,
  orderEffects,
  receiptSummary,
  sendEffectCommand,
} from "../src/effects.ts";
import { attentionKey, attentionShown, m4AttentionTarget } from "../src/evidence.ts";
import { addEvent, emptyChange } from "../src/follow.ts";
import {
  describeLostAttempt,
  excludeWhyLabel,
  isNonIgnoredExclusion,
  lineageGuidance,
  lineageStateLabel,
  lineageTone,
  sendMoveLineage,
  sendPreviewMove,
  sendRestoreFromBranch,
} from "../src/lineages.ts";
import {
  endWords,
  FEED_KINDS,
  formatBytes,
  groupRunsForDocket,
  RunBook,
  runRoleLabel,
  whyWords,
  type AttemptState,
  type EffectDetailResponse,
  type EffectView,
  type Fetcher,
  type LineageView,
  type PreviewMove,
  type RunState,
} from "../src/runs.ts";

const loadFixture = (name: string) => JSON.parse(readFileSync(new URL(`../../tests/fixtures/execution/v1/m4/${name}`, import.meta.url), "utf8"));

const sampleEffect = (overrides: Partial<EffectView> = {}): EffectView => ({
  effect: "5f2af97c7f55e80de20289756831369b",
  op_key: "build:D-40:open:pr:wh/D-40:v1",
  kind: "pr_create",
  controller: "build",
  docket: "D-40",
  run: "f94c9a505f809e136adb174d89c121f0",
  repo: "acme/api",
  target: "acme/api wh/D-40",
  payload: "sha256:fec2b2151c6e1d02eb51d310fcd29a0f6ffa209a7bbb1cf0b454c0c9c0099986",
  state: "unknown",
  basis: {
    kind: "approval",
    entry: "sha256:66cf4f028caff07a6abc233a609db241d4c964ce761e61654663db93fbb27dd2",
    detail: "you approved opening the PR at 4a5b6c7",
  },
  sends: 1,
  receipt: null,
  reason: "publisher_restarted",
  detail: null,
  resolved_by: null,
  parent: "5ff69b3ad5bb7e468bc7b922752f60d2",
  handled_at: null,
  revision: 3,
  permitted: ["resolve", "lookup"],
  created_at: "2026-12-13T11:30:00.000Z",
  updated_at: "2026-12-13T11:31:00.000Z",
  ...overrides,
});

const sampleLineage = (overrides: Partial<LineageView> = {}): LineageView => ({
  lineage: "build:D-40",
  repo: "acme/api",
  docket: "D-40",
  worker: "a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3",
  label: "mbp",
  generation: 1,
  state: "live",
  reason: null,
  last_writer: { run: "f94c9a505f809e136adb174d89c121f0", n: 1 },
  checkpoint: {
    digest: "sha256:150cebf5db8c8231611ee762c5fce3631f5ae2ec391ff8163a421167299186b7",
    tip: "4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b",
    tree: "sha256:0cd120a171e486595579241a10d135cdc6c730d2d959e7908883ebc4aac0bb92",
    excluded: [
      { path: ".env", why: "ignored" },
      { path: "vendor/model.bin", why: "oversized" },
    ],
    creator: { run: "f94c9a505f809e136adb174d89c121f0", n: 1 },
    at: "2026-12-13T11:20:00.000Z",
  },
  revision: 4,
  ...overrides,
});

test("M4 fixtures match web client shapes for effects, checkpoints, results, and review runs", () => {
  const effects = loadFixture("effects.json");
  assert.ok(Array.isArray(effects.t15));
  const prStep = effects.t15.find((s: { step: string }) => s.step === "E9");
  const prSummary = receiptSummary(prStep.lookup.receipt);
  assert.deepEqual(prSummary, {
    text: "PR #88",
    url: "https://github.com/acme/api/pull/88",
    badge: undefined,
  });

  const cp = loadFixture("checkpoint.json");
  const preview = cp.preview.response.body as PreviewMove;
  assert.equal(preview.checkpoint, cp.checkpoint_digest);
  assert.equal(preview.expected_checkpoint, cp.checkpoint_digest);
  assert.equal(preview.excluded.length, 2);
  assert.equal(isNonIgnoredExclusion(preview.excluded[0]), false);
  assert.equal(isNonIgnoredExclusion(preview.excluded[1]), true);
  assert.equal(excludeWhyLabel(preview.excluded[1].why), "over 25 MiB limit");

  const results = loadFixture("results.json");
  assert.equal(results.exec_results.length, 2);
  assert.equal(results.exec_results[1].version, 2);
  assert.equal(formatBytes(results.exec_results[1].files[0].bytes), "34 B");

  const reviewRuns = loadFixture("review-runs.json");
  assert.equal(reviewRuns.runs.length, 3);
  assert.equal(reviewRuns.runs[0].request.spec.role.round, 2);
});

test("RunBook follows effect and lineage subjects through snapshot, changes, hints, and 410 resync", async () => {
  const calls: string[] = [];
  const eff1 = sampleEffect({ state: "unknown", revision: 3 });
  const eff1Confirmed = sampleEffect({
    state: "confirmed",
    revision: 4,
    permitted: [],
    receipt: { kind: "pr", number: 88, url: "https://github.com/acme/api/pull/88", reused: false },
  });
  const lin1 = sampleLineage({ state: "live", generation: 1, revision: 4 });
  const lin1Moving = sampleLineage({ state: "moving", worker: null, label: null, generation: 2, revision: 5 });

  let step = 0;
  const fetcher: Fetcher = async (path) => {
    calls.push(path);
    if (path.startsWith("/api/v1/snapshot")) {
      if (step === 0) {
        step = 1;
        return {
          status: 200,
          etag: null,
          body: {
            cursor: "c1.aaaa000011112222.10",
            items: [
              { seq: 10, subject: { kind: "effect", effect: eff1.effect }, op: "upsert", revision: 3, object: eff1 },
              { seq: 10, subject: { kind: "lineage", lineage: lin1.lineage }, op: "upsert", revision: 4, object: lin1 },
            ],
          },
        };
      }
      // Fresh snapshot after 410
      return {
        status: 200,
        etag: null,
        body: {
          cursor: "c1.bbbb000011112222.2",
          items: [{ seq: 2, subject: { kind: "effect", effect: eff1Confirmed.effect }, op: "upsert", revision: 4, object: eff1Confirmed }],
        },
      };
    }
    if (path.startsWith("/api/v1/changes")) {
      if (step === 1) {
        step = 2;
        return {
          status: 200,
          etag: null,
          body: {
            changes: [
              // Repeated seq 10 must be ignored; seq 11 updates effect and lineage
              { seq: 10, subject: { kind: "effect", effect: eff1.effect }, op: "upsert", revision: 99, object: { ...eff1, state: "denied" } },
              { seq: 11, subject: { kind: "effect", effect: eff1.effect }, op: "upsert", revision: 4, object: eff1Confirmed },
              { seq: 12, subject: { kind: "lineage", lineage: lin1.lineage }, op: "upsert", revision: 5, object: lin1Moving },
            ],
            next: "c1.aaaa000011112222.12",
            more: false,
          },
        };
      }
      // 410 cursor_expired triggers resync
      return { status: 410, etag: null, body: { error: { code: "cursor_expired", message: "Cursor expired" } } };
    }
    return { status: 404, etag: null, body: null };
  };

  const book = new RunBook(fetcher, { gap: 0 });
  await book.sync();
  assert.match(calls[0], new RegExp(`kinds=${encodeURIComponent(FEED_KINDS)}`));
  assert.equal(book.effect(eff1.effect)?.state, "unknown");
  assert.equal(book.lineage(lin1.lineage)?.state, "live");
  assert.equal(book.effectsForDocket("D-40")?.length, 1);
  assert.equal(book.lineagesForDocket("D-40")?.length, 1);

  // Changes hint wakes pullChanges
  const change = addEvent(emptyChange(), JSON.stringify({ type: "changes", seq: 12 }), 100);
  await Promise.all(book.follow(change));
  assert.equal(book.effect(eff1.effect)?.state, "confirmed");
  assert.equal(book.effect(eff1.effect)?.receipt?.kind, "pr");
  assert.equal(book.lineage(lin1.lineage)?.state, "moving");
  assert.equal(book.lineage(lin1.lineage)?.generation, 2);

  // 410 clears stale lineage and installs fresh snapshot
  await book.pullChanges();
  assert.equal(book.resyncing, false);
  assert.equal(book.cursor, "c1.bbbb000011112222.2");
  assert.equal(book.lineage(lin1.lineage), undefined);
  assert.equal(book.effect(eff1.effect)?.state, "confirmed");
  book.stop();
});

test("effect helpers render Unknown/Failed guidance, receipts, ordering, and commands", async () => {
  const unknown = sampleEffect({ state: "unknown", sends: 1, permitted: ["resolve", "lookup"] });
  const unknownMax = sampleEffect({ state: "unknown", sends: 3, permitted: ["resolve", "lookup", "retry"] });
  const failed = sampleEffect({ state: "failed", kind: "push", target: "acme/api refs/heads/wh/D-40", detail: "non-fast-forward", permitted: ["retry"] });
  const confirmed = sampleEffect({ state: "confirmed", permitted: [], receipt: { kind: "pr", number: 88, url: "https://github.com/acme/api/pull/88", reused: true } });

  assert.equal(effectKindLabel("pr_create"), "Open pull request");
  assert.equal(effectStateLabel("unknown"), "unknown");
  assert.equal(effectTone("unknown"), "warn");
  assert.equal(effectTone("failed"), "error");
  assert.equal(effectTone("confirmed"), "working");

  const gUnknown = effectGuidance(unknown);
  assert.ok(gUnknown);
  assert.match(gUnknown.headline, /unknown/i);
  assert.match(gUnknown.next, /Look again/);
  assert.match(gUnknown.next, /Resolve/);

  const gMax = effectGuidance(unknownMax);
  assert.ok(gMax);
  assert.match(gMax.next, /Retry/);

  const gFailed = effectGuidance(failed);
  assert.ok(gFailed);
  assert.equal(gFailed.tone, "error");
  assert.match(gFailed.body, /non-fast-forward/);
  assert.match(gFailed.next, /Retry/);

  assert.deepEqual(receiptSummary(confirmed.receipt), {
    text: "PR #88",
    url: "https://github.com/acme/api/pull/88",
    badge: "reused",
  });

  // Ordering puts unknown -> failed -> confirmed
  const ordered = orderEffects([confirmed, failed, unknown]);
  assert.deepEqual(ordered.map((e) => e.state), ["unknown", "failed", "confirmed"]);
  assert.equal(effectNeedsAttention(unknown), true);
  assert.equal(effectNeedsAttention(confirmed), false);
  assert.equal(effectFilterMatches(confirmed, "settled"), true);
  assert.equal(effectFilterMatches(unknown, "attention"), true);

  // Resolve command readiness and PR receipt body
  const resolveDraft = effectCommandDraft("resolve");
  assert.equal(effectCommandReady(resolveDraft), false);
  assert.equal(effectActionView(unknown, "lookup").label, "Look again");

  const resolvedPr = { action: "resolve" as const, as: "confirmed" as const, reason: "Checked on GitHub", prNumber: "88", prUrl: "" };
  assert.equal(effectCommandReady(resolvedPr), true);
  const body = buildEffectCommandBody(unknown, resolvedPr, "0".repeat(32));
  assert.deepEqual(body, {
    command_id: "0".repeat(32),
    action: "resolve",
    expected_revision: 3,
    as: "confirmed",
    reason: "Checked on GitHub",
    receipt: { kind: "pr", number: 88, url: "https://github.com/acme/api/pull/88", reused: false },
  });

  // Command send handles 200 and 409 stale_revision with re-read
  let attempt = 0;
  const fetcher: Fetcher = async (_path, init) => {
    if (init?.method === "POST") {
      attempt++;
      if (attempt === 1) {
        return { status: 409, etag: null, body: { error: { code: "stale_revision", message: "Effect changed since rev 3" } } };
      }
      return { status: 200, etag: null, body: { ...unknown, revision: 5, state: "confirmed", permitted: [] } };
    }
    const detail: EffectDetailResponse = { ...unknown, revision: 4, lookups: [{ at: "2026-12-13T11:32:00.000Z", found: "absent" }] };
    return { status: 200, etag: null, body: detail };
  };

  const stale = await sendEffectCommand(fetcher, unknown, { action: "lookup" }, "1".repeat(32));
  assert.equal(stale.kind, "stale");
  if (stale.kind === "stale") {
    assert.equal(stale.again, true);
    assert.equal(stale.effect?.revision, 4);
    assert.equal(stale.effect?.lookups?.length, 1);
  }
  const ok = await sendEffectCommand(fetcher, { ...unknown, revision: 4 }, resolvedPr, "2".repeat(32));
  assert.equal(ok.kind, "done");
});

test("lineage helpers preview, name lost attempts with owner, move with accept_loss, and restore from branch", async () => {
  const lin = sampleLineage({ state: "parked", reason: "checkpoint_incomplete" });
  assert.equal(lineageStateLabel("parked"), "parked");
  assert.equal(lineageTone("parked"), "warn");
  const guide = lineageGuidance(lin);
  assert.ok(guide);
  assert.match(guide.body, /mbp/);

  const builderRun: RunState = {
    run: "f94c9a505f809e136adb174d89c121f0",
    alias: "D-40/r1",
    docket: "D-40",
    role: { kind: "builder", label: "builder" },
    desired: "run",
    status: "ended",
    outcome: "exited",
    revision: 5,
    created_at: "2026-12-13T11:00:00.000Z",
    updated_at: "2026-12-13T11:20:00.000Z",
    attempts: [
      {
        attempt: { run: "f94c9a505f809e136adb174d89c121f0", n: 1 },
        alias: "D-40/r1.1",
        worker: "a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3",
        worker_label: "mbp",
        phase: "ended",
        observation: { quality: "unreachable", since: "2026-12-13T11:25:00.000Z" },
        revision: 3,
        created_at: "2026-12-13T11:00:00.000Z",
      },
    ],
  };

  const lost = describeLostAttempt({ run: builderRun.run, n: 1 }, lin, [builderRun]);
  assert.equal(lost.alias, "D-40/r1.1");
  assert.equal(lost.owner, "builder on mbp");
  assert.equal(lost.summary, "Attempt D-40/r1.1 (builder on mbp)");

  // Scripted transport for preview_move, move with accept_loss, and restore_from_branch
  const postedBodies: Record<string, unknown>[] = [];
  const fetcher: Fetcher = async (_path, init) => {
    const body = (init?.body ?? {}) as Record<string, unknown>;
    postedBodies.push(body);
    if (body.action === "preview_move") {
      return {
        status: 200,
        etag: null,
        body: {
          checkpoint: lin.checkpoint!.digest,
          tip: lin.checkpoint!.tip,
          excluded: lin.checkpoint!.excluded,
          lost_attempt: { run: builderRun.run, n: 1 },
          expected_checkpoint: lin.checkpoint!.digest,
        },
      };
    }
    return {
      status: 200,
      etag: null,
      body: { ...lin, state: "moving", worker: null, label: null, generation: 2, revision: 5 },
    };
  };

  const prev = await sendPreviewMove(fetcher, lin, "a".repeat(32));
  assert.equal(prev.ok, true);
  assert.equal("to" in postedBodies[0], false, "preview_move omits `to` per control/lineages.rs");
  if (prev.ok) {
    assert.deepEqual(prev.preview.lost_attempt, { run: builderRun.run, n: 1 });
  }

  const moved = await sendMoveLineage(
    fetcher,
    lin,
    {
      expectedCheckpoint: lin.checkpoint!.digest,
      acceptLoss: { checkpoint: lin.checkpoint!.digest, lost_attempt: { run: builderRun.run, n: 1 } },
      reason: "mbp is offline",
    },
    "b".repeat(32),
  );
  assert.equal(moved.kind, "done");
  assert.equal("to" in postedBodies[1], false);
  assert.deepEqual(postedBodies[1].accept_loss, {
    checkpoint: lin.checkpoint!.digest,
    lost_attempt: { run: builderRun.run, n: 1 },
  });

  const restored = await sendRestoreFromBranch(
    fetcher,
    lin,
    { branch: "wh/D-40", acceptLoss: { lost_attempt: { run: builderRun.run, n: 1 } }, reason: "rebuild from pushed tip" },
    "c".repeat(32),
  );
  assert.equal(restored.kind, "done");
  assert.equal(postedBodies[2].action, "restore_from_branch");
  assert.equal(postedBodies[2].branch, "wh/D-40");
});

test("groupRunsForDocket groups Review rounds newest first with reviewers before checker", () => {
  const mk = (alias: string, kind: string, label: string, round: number | null, status: RunState["status"]): RunState => ({
    run: alias,
    alias,
    docket: "D-42",
    role: { kind, label, round },
    desired: "run",
    status,
    revision: 1,
    created_at: "2026-12-13T12:00:00.000Z",
    updated_at: "2026-12-13T12:00:00.000Z",
  });
  const groups = groupRunsForDocket([
    mk("D-42/r1", "reviewer", "claude reviewer", 1, "ended"),
    mk("D-42/r2", "checker", "checker", 2, "running"),
    mk("D-42/r3", "reviewer", "codex reviewer", 2, "ended"),
    mk("D-42/r4", "reviewer", "claude reviewer", 2, "ended"),
  ]);
  assert.deepEqual(groups.map((g) => g.label), ["Round 2", "Round 1"]);
  assert.deepEqual(
    groups[0].runs.map((r) => runRoleLabel(r)),
    ["codex reviewer", "claude reviewer", "checker"],
  );
});

test("M4 effect and lineage attention items stay distinct and route cleanly", () => {
  const items = [
    { docket: null, title: "Publisher", kind: "effect", alert: "auth_expired", text: "GitHub sign-in expired" },
    { docket: "D-40", title: "Retry bound", kind: "effect", effect: "5f2af97c", state: "unknown", text: "PR may have opened" },
    { docket: "D-40", title: "Retry bound", kind: "effect", effect: "837c47bd", state: "failed", text: "Reply failed" },
    { docket: "D-40", title: "Retry bound", kind: "lineage", lineage: "build:D-40", state: "parked", text: "Lineage parked" },
  ];
  const shown = attentionShown(items, []);
  assert.equal(shown.length, 4);
  assert.equal(new Set(shown.map(attentionKey)).size, 4);
  assert.deepEqual(m4AttentionTarget(items[0]), { href: "/effects", primaryLabel: "Open effects" });
  assert.deepEqual(m4AttentionTarget(items[1]), { href: "/effects/5f2af97c", primaryLabel: "Inspect effect" });
  assert.deepEqual(m4AttentionTarget(items[3]), { href: "/d/D-40", primaryLabel: "Inspect lineage" });
});

// ---- Round 2 behavior regression tests (r1-6, r1-7, nits) ----

test("r1-6: effectNeedsAttention ignores suppressed invalidated reasons and superseded op_key versions", async () => {
  const { effectPermittedActions, isEffectSuperseded, parseOpKey } = await import("../src/effects.ts");
  assert.deepEqual(parseOpKey("pr_create:D-40:v2"), { base: "pr_create:D-40", version: 2 });
  assert.equal(parseOpKey("pr_create:D-40:v0"), null);
  assert.equal(parseOpKey("pr_create:D-40:v01"), null);

  const suppressedReasons = ["retried", "newer_version", "draft_changed", "docket_closed", "head_moved", "parent_failed"];
  for (const reason of suppressedReasons) {
    const eff = sampleEffect({
      effect: `eff-${reason}`,
      state: "invalidated",
      reason,
      permitted: ["retry"],
    });
    assert.equal(effectNeedsAttention(eff), false, `invalidated reason=${reason} must not trigger attention`);
    assert.deepEqual(effectPermittedActions(eff), [], `invalidated reason=${reason} must not offer retry`);
  }
  const retriedFailed = sampleEffect({
    effect: "eff-failed-retried",
    state: "failed",
    reason: "retried",
    permitted: ["retry"],
  });
  assert.equal(effectNeedsAttention(retriedFailed), false, "failed effect with reason=retried must not trigger attention");
  assert.deepEqual(effectPermittedActions(retriedFailed), [], "failed effect with reason=retried must not offer retry");
  const older = sampleEffect({
    effect: "eff-v1",
    op_key: "pr_create:D-40:v1",
    state: "failed",
    permitted: ["retry"],
  });
  const newer = sampleEffect({
    effect: "eff-v2",
    op_key: "pr_create:D-40:v2",
    state: "confirmed",
    permitted: [],
  });
  assert.equal(isEffectSuperseded(older, [older, newer]), true);
  assert.equal(effectNeedsAttention(older, [older, newer]), false, "superseded :v1 effect must not trigger attention when :v2 exists");
  assert.deepEqual(effectPermittedActions(older, [older, newer]), [], "superseded :v1 effect must not offer retry");
  assert.equal(effectNeedsAttention(older, [older]), true, "newest failed :v1 effect still needs attention");
  assert.deepEqual(effectPermittedActions(older, [older]), ["retry"]);
});

test("r1-7: pr_create resolve as confirmed requires a PR number when dependent children exist", async () => {
  const { effectHasChildren } = await import("../src/effects.ts");
  const parent = sampleEffect({ effect: "eff-pr", kind: "pr_create", state: "unknown" });
  const child = sampleEffect({ effect: "eff-rev", kind: "reviewers_request", parent: "eff-pr", state: "proposed" });
  assert.equal(effectHasChildren(parent, [parent, child]), true);
  assert.equal(effectHasChildren(child, [parent, child]), false);

  const draft = { action: "resolve" as const, as: "confirmed" as const, reason: "Verified PR on GitHub", prNumber: "", prUrl: "" };
  assert.equal(effectCommandReady(draft, { requirePrReceipt: true }), false, "confirming pr_create with child effects requires a PR number");
  assert.equal(effectCommandReady({ ...draft, prNumber: "42" }, { requirePrReceipt: true }), true, "valid PR number unlocks resolve");
  assert.equal(effectCommandReady({ ...draft, as: "failed" as const }, { requirePrReceipt: true }), true, "resolving as failed does not require a PR number");
});

test("endWords omits dangling colon when end.reason is empty", async () => {
  const { endWords } = await import("../src/runs.ts");
  assert.equal(endWords({ end: { outcome: "completed", reason: "", exit: null } } as any), "completed");
  assert.equal(endWords({ end: { outcome: "completed", reason: "", exit: 0 } } as any), "completed, exit 0");
  assert.equal(endWords({ end: { outcome: "canceled", reason: "canceled_by_owner", exit: 0 } } as any), "canceled: canceled by owner, exit 0");
});

test("RunBook feed remove tombstone blocks late putEffect and putLineage resurrection", () => {
  const book = new RunBook(async () => ({ status: 404, etag: null, body: null }));
  const eff = sampleEffect({ effect: "eff-rm", revision: 2 });
  const lin = sampleLineage({ lineage: "build:D-40", revision: 3 });

  book.applyChange({ seq: 1, subject: { kind: "effect", effect: eff.effect }, op: "upsert", revision: 2, object: eff });
  book.applyChange({ seq: 2, subject: { kind: "lineage", lineage: lin.lineage }, op: "upsert", revision: 3, object: lin });
  book.applyChange({ seq: 3, subject: { kind: "effect", effect: eff.effect }, op: "remove", revision: 2 });
  book.applyChange({ seq: 4, subject: { kind: "lineage", lineage: lin.lineage }, op: "remove", revision: 3 });

  // Late command answer must not re-add removed subjects.
  book.putEffect({ ...eff, revision: 3 });
  book.putLineage({ ...lin, revision: 4 });
  assert.equal(book.effect(eff.effect), undefined, "removed effect must stay removed after late putEffect");
  assert.equal(book.lineage(lin.lineage), undefined, "removed lineage must stay removed after late putLineage");

  // A newer feed upsert clears the tombstone.
  book.applyChange({ seq: 5, subject: { kind: "effect", effect: eff.effect }, op: "upsert", revision: 4, object: { ...eff, revision: 4 } });
  assert.equal(book.effect(eff.effect)?.revision, 4);
});

test("RunBook.readEffects follows next pagination using after= (matching control/effects.rs)", async () => {
  const seenUrls: string[] = [];
  const e1 = sampleEffect({ effect: "eff-p1", created_at: "2026-12-13T12:00:00.000Z" });
  const e2 = sampleEffect({ effect: "eff-p2", created_at: "2026-12-13T11:00:00.000Z" });
  const book = new RunBook(async (url) => {
    seenUrls.push(url);
    if (!url.includes("after=eff-p1")) {
      return { status: 200, etag: null, body: { effects: [e1], next: "eff-p1" } };
    }
    return { status: 200, etag: null, body: { effects: [e2], next: null } };
  });

  const got = await book.readEffects({ docket: "D-40" });
  assert.equal(seenUrls.length, 2, "readEffects should request both pages");
  assert.ok(seenUrls[1].includes("after=eff-p1"), `expected after=eff-p1, got ${seenUrls[1]}`);
  assert.equal(seenUrls[1].includes("cursor="), false, "must not send cursor= instead of after=");
  assert.equal(got.effects.length, 2);
  assert.equal(book.effect("eff-p1")?.effect, "eff-p1");
  assert.equal(book.effect("eff-p2")?.effect, "eff-p2");
});

test("m4-q polish: endWords drops 'other' reason and keeps real reasons", () => {
  const mk = (outcome: string, reason: string, exit?: number): AttemptState => ({
    attempt: { run: "r1", n: 1 },
    alias: "D-2/r1.1",
    worker: "w1",
    worker_label: "this-mac",
    activation: "required",
    phase: "ended",
    observation: { quality: "current", age_ms: 0 },
    revision: 2,
    end: { outcome, reason, exit, at: "2026-12-16T12:00:00Z" },
    created_at: "2026-12-16T11:55:00Z",
  });
  assert.equal(endWords(mk("completed", "other")), "completed");
  assert.equal(endWords(mk("completed", "other", 0)), "completed, exit 0");
  assert.equal(endWords(mk("exited", "result_missing")), "exited: result missing");

  // whyWords: drops "other" only; missing/empty reason keeps returning null even with prior_phase.
  const mkWhy = (reason?: string | null, prior_phase?: AttemptState["prior_phase"]): AttemptState => ({
    attempt: { run: "r1", n: 1 },
    alias: "D-2/r1.1",
    worker: "w1",
    worker_label: "this-mac",
    activation: "required",
    phase: "unknown",
    prior_phase,
    reason,
    observation: { quality: "current", age_ms: 0 },
    revision: 2,
    created_at: "2026-12-16T11:55:00Z",
  });
  assert.equal(whyWords(mkWhy(null, "starting")), null);
  assert.equal(whyWords(mkWhy("", "starting")), null);
  assert.equal(whyWords(mkWhy("other", "starting")), "(was starting)");
  assert.equal(whyWords(mkWhy("other", null)), null);
  assert.equal(whyWords(mkWhy("create_unknown", "starting")), "create unknown (was starting)");
});

test("m4-q polish: phone Effects header hides desktop Refresh button so it never floats over LargeTitle", () => {
  const src = readFileSync(new URL("../src/EffectViews.tsx", import.meta.url), "utf8");
  const head = src.split("<header className=\"view-head\">")[1]?.split("</header>")[0] ?? "";
  assert.ok(head.includes("Refresh"), "expected desktop Refresh button in view-head");
  assert.match(head, /className="[^"]*\bm-hide\b[^"]*"[^>]*>\s*Refresh/, "Refresh button in view-head must carry m-hide on phone");
});

test("m4-q polish: docket opened from Effects uses the docket's own place in its breadcrumb", () => {
  const docketSrc = readFileSync(new URL("../src/Docket.tsx", import.meta.url), "utf8");
  assert.ok(docketSrc.includes("docketCrumb("), "Docket.tsx must resolve breadcrumb via docketCrumb()");

  const fromEffects = { path: "/effects", title: "Effects" };
  assert.deepEqual(docketCrumb({ status: "in_progress", protocol: "review" }, fromEffects), { path: "/reviews", title: "Reviews" });
  assert.deepEqual(docketCrumb({ status: "in_progress", protocol: "build" }, fromEffects), { path: "/builds", title: "Builds" });
  assert.deepEqual(docketCrumb({ status: "todo", protocol: "none" }, fromEffects), { path: "/view/active", title: "Active" });
  assert.deepEqual(docketCrumb({ status: "done", protocol: "none" }, fromEffects), { path: "/view/done", title: "Done" });
  assert.deepEqual(docketCrumb({ status: "todo", protocol: "none" }, { path: "/effects/eff-1", title: "Effects" }), { path: "/view/active", title: "Active" });
  assert.deepEqual(docketCrumb({ status: "todo", protocol: "none" }, { path: "/inbox", title: "Inbox" }), { path: "/inbox", title: "Inbox" });
});
