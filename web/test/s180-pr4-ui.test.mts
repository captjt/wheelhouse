import assert from "node:assert/strict";
import { test } from "node:test";
import {
  docketBudgetOverridePath,
  docketUsagePath,
  formatActiveDuration,
  formatCompactTokens,
  summarizeDocketUsage,
  type DocketUsage,
  type RemoteLive,
} from "../src/api.ts";
import {
  canSteerRemote,
  isRemoteSuspended,
  isRemoteWaking,
  mergeRemoteState,
  remoteAgentFromState,
  remoteAgents,
  remoteInspectorWords,
  remoteLiveIcon,
  remoteNowWords,
  remoteOptionLabel,
  remoteUrgency,
} from "../src/bindings.ts";
import {
  SUGGESTED_REQUIRES,
  formatIsolation,
  groupPlacementTargets,
  isSandboxPoolTarget,
  isValidAutoPool,
  placementSettingOptions,
  providerPoolOptions,
  sandboxCapacityLabel,
  targetBadges,
  targetNote,
  targetsForWorkspace,
  type PlacementTarget,
} from "../src/placement.ts";
import {
  actionView,
  actionsFor,
  canWakeRun,
  commandBody,
  commandFor,
  providerHealthSummary,
  runLine,
  runTone,
  seenNote,
  statusWord,
  wakeRun,
  type Fetcher,
  type ProviderHealth,
  type RunState,
  type WorkerView,
} from "../src/runs.ts";

const RUN_ID = "a".repeat(32);
const WORKER_EMBED = "b".repeat(32);
const WORKER_STUDIO = "c".repeat(32);
const BINDING_ID = "d".repeat(32);

const sampleTargets: PlacementTarget[] = [
  {
    kind: "auto",
    label: "Auto",
    reachable: true,
    note: "Best fit across fleet",
    auto_pools: ["yard-prod:review-gvisor"],
  },
  {
    kind: "worker",
    worker: WORKER_EMBED,
    label: "This Mac",
    reachable: true,
    slots: [1, 4],
    note: "3 of 4 free",
  },
  {
    kind: "worker",
    worker: WORKER_STUDIO,
    label: "studio",
    reachable: true,
    slots: [0, 4],
    note: "4 of 4 free",
  },
  {
    kind: "pool",
    pool: "macs",
    pool_kind: "host",
    label: "macs",
    reachable: true,
    members: ["This Mac", "studio"],
    slots: [1, 8],
    note: "7 of 8 free",
  },
  {
    kind: "pool",
    pool: "yard-prod:review-gvisor",
    pool_kind: "provider",
    provider_label: "yard-prod",
    isolation: "gvisor",
    egress_profile: "review",
    active_sandboxes: 2,
    max_sandboxes: 8,
    auto_eligible: true,
    label: "review-gvisor",
    reachable: true,
    note: "",
  },
  {
    kind: "pool",
    pool: "build-elastic",
    pool_kind: "provider",
    provider_label: "yard-prod",
    isolation: "runc",
    egress_profile: "build",
    active_sandboxes: 0,
    auto_eligible: false,
    label: "build-elastic",
    reachable: true,
    note: "",
  },
];

const sampleWorkers: Pick<WorkerView, "worker" | "kind" | "label" | "capabilities">[] = [
  {
    worker: WORKER_EMBED,
    label: "mbp-local",
    kind: "embedded",
  },
  {
    worker: WORKER_STUDIO,
    label: "studio",
    kind: "host",
  },
];

const sampleRun = (overrides: Partial<RunState> = {}): RunState => ({
  run: RUN_ID,
  alias: "S-180/r1",
  docket: "S-180",
  role: { kind: "reviewer" },
  desired: "run",
  status: "suspended",
  revision: 4,
  current: 1,
  outcome: null,
  priority: "interactive",
  project: "git:acme/api",
  created_at: "2026-12-24T12:00:00.000Z",
  updated_at: "2026-12-24T12:05:00.000Z",
  attempts: [
    {
      attempt: { run: RUN_ID, n: 1 },
      alias: "S-180/r1.1",
      worker: WORKER_STUDIO,
      worker_label: "yard-prod",
      phase: "suspended",
      activation: "not_required",
      observation: { quality: "suspended", since: "2026-12-24T12:04:00.000Z" },
      revision: 4,
      created_at: "2026-12-24T12:00:05.000Z",
    },
  ],
  permitted: ["wake", "cancel"],
  ...overrides,
});

// ---- 1. Grouped Start-Sheet Targets & Sandbox Pool Badges ----

test("groupPlacementTargets groups into Auto, Macs, Host pools, Sandbox pools (Yard) and omits empty groups", () => {
  const groups = groupPlacementTargets(sampleTargets);
  assert.deepEqual(
    groups.map((g) => g.title),
    ["Auto", "Macs", "Host pools", "Sandbox pools (Yard)"],
  );
  assert.equal(groups[0].targets.length, 1);
  assert.deepEqual(groups[1].targets.map((t) => t.label), ["This Mac", "studio"]);
  assert.deepEqual(groups[2].targets.map((t) => t.pool), ["macs"]);
  assert.deepEqual(groups[3].targets.map((t) => t.pool), ["yard-prod:review-gvisor", "build-elastic"]);

  // Local folder workspaces filter out sandbox provider pools (and pools/auto) leaving only Macs
  const folderTargets = targetsForWorkspace(sampleTargets, "folder");
  assert.equal(folderTargets.some((t) => isSandboxPoolTarget(t)), false);
  const folderGroups = groupPlacementTargets(folderTargets);
  assert.deepEqual(
    folderGroups.map((g) => g.title),
    ["Macs"],
  );
});

test("sandbox pool helpers format isolation, capacity, badges, and auto hint cleanly", () => {
  assert.equal(formatIsolation("gvisor"), "gVisor");
  assert.equal(formatIsolation("runc"), "runc");
  assert.equal(formatIsolation("  "), null);

  const gvisorPool = sampleTargets[4];
  const elasticPool = sampleTargets[5];
  assert.equal(isSandboxPoolTarget(gvisorPool), true);
  assert.equal(isSandboxPoolTarget(sampleTargets[3]), false);
  assert.equal(sandboxCapacityLabel(gvisorPool), "2/8");
  assert.equal(sandboxCapacityLabel(elasticPool), "elastic");

  const autoBadges = targetBadges(sampleTargets[0]);
  assert.deepEqual(
    autoBadges.map((b) => ({ label: b.label, tone: b.tone })),
    [{ label: "Includes sandbox pools", tone: "done" }],
  );

  const gvisorBadges = targetBadges(gvisorPool);
  assert.deepEqual(
    gvisorBadges.map((b) => ({ label: b.label, tone: b.tone })),
    [
      { label: "gVisor", tone: "working" },
      { label: "review", tone: "idle" },
      { label: "auto", tone: "done" },
      { label: "2/8", tone: "idle" },
    ],
  );

  const elasticBadges = targetBadges(elasticPool);
  assert.deepEqual(
    elasticBadges.map((b) => ({ label: b.label, tone: b.tone })),
    [
      { label: "runc", tone: "idle" },
      { label: "build", tone: "idle" },
      { label: "elastic", tone: "idle" },
    ],
  );

  assert.equal(targetNote(gvisorPool), "yard-prod");
  assert.equal(targetNote(sampleTargets[3]), "7 of 8 free (This Mac, studio)");
});

// ---- 2. Structured Review/Build Placement Pickers & auto_pools ----

test("providerPoolOptions, isValidAutoPool, and placementSettingOptions emit valid placement values", () => {
  assert.ok(SUGGESTED_REQUIRES.includes("os:macos"));
  assert.ok(SUGGESTED_REQUIRES.includes("gvisor"));

  assert.equal(isValidAutoPool("yard-prod:review-gvisor"), true);
  assert.equal(isValidAutoPool("yard-prod:"), false);
  assert.equal(isValidAutoPool(":review"), false);
  assert.equal(isValidAutoPool("a:b:c"), false);
  assert.equal(isValidAutoPool("yard prod:review"), false);

  const pools = providerPoolOptions(sampleTargets);
  assert.deepEqual(
    pools.map((p) => p.name),
    ["yard-prod:review-gvisor", "yard-prod:build-elastic"],
  );
  assert.equal(pools[0].subtitle, "gVisor · review · 2/8");
  assert.equal(pools[1].subtitle, "runc · build · elastic");

  const opts = placementSettingOptions(sampleTargets, {
    allowInherit: true,
    currentValue: "pool:offline-pool",
    workers: sampleWorkers,
  });
  // First option is inherit repo default
  assert.deepEqual(opts[0], { value: "", label: "Inherit repo default", group: "inherit" });
  // Auto is present
  assert.ok(opts.some((o) => o.value === "auto" && o.group === "auto"));
  // Sandbox pools have rich subtitles
  const sbOpt = opts.find((o) => o.value === "pool:yard-prod:review-gvisor");
  assert.ok(sbOpt);
  assert.equal(sbOpt.group, "sandbox_pools");
  assert.ok(sbOpt.label.includes("gVisor") && sbOpt.label.includes("review") && sbOpt.label.includes("2/8"));
  // Embedded "This Mac" resolves to non-whitespace worker label (`mbp-local`), never invalid `pin:This Mac`
  assert.equal(opts.some((o) => o.value === "pin:This Mac"), false);
  assert.ok(opts.some((o) => o.value === "pin:mbp-local" && o.group === "workers"));
  assert.ok(opts.some((o) => o.value === "pin:studio" && o.group === "workers"));
  // Offline custom value preserved
  assert.ok(opts.some((o) => o.value === "pool:offline-pool" && o.group === "custom"));
});

// ---- 3. First-Class "waking" & "suspended" UI + Wake Command ----

test("waking and suspended run statuses, observations, runLine, and actions format cleanly", () => {
  const suspended = sampleRun();
  assert.equal(statusWord(suspended), "suspended");
  assert.equal(runTone(suspended), "idle");
  assert.equal(canWakeRun(suspended), true);
  assert.deepEqual(
    actionsFor(suspended).map((a) => a.action),
    ["wake", "cancel"],
  );
  assert.equal(actionView(suspended, "wake").label, "Wake");
  assert.equal(seenNote(suspended.attempts![0]), "suspended");

  const waking = sampleRun({
    status: "waking",
    revision: 5,
    permitted: ["cancel"],
    attempts: [
      {
        attempt: { run: RUN_ID, n: 1 },
        alias: "S-180/r1.1",
        worker: WORKER_STUDIO,
        worker_label: "yard-prod",
        phase: "waking",
        activation: "not_required",
        observation: { quality: "waking", since: "2026-12-24T12:06:00.000Z" },
        revision: 5,
        created_at: "2026-12-24T12:00:05.000Z",
      },
    ],
  });
  assert.equal(statusWord(waking), "waking");
  assert.equal(runTone(waking), "progress");
  assert.equal(canWakeRun(waking), false);
  assert.equal(seenNote(waking.attempts![0]), "waking");
  assert.equal(
    runLine({ what: "run", event: "waking", run: RUN_ID, attempt: 1 }, "S-180/r1"),
    "Run S-180/r1.1 waking",
  );

  // Command payload shape
  const cmd = commandBody(suspended, commandFor(suspended, "wake"), "cmd-uuid-1");
  assert.deepEqual(cmd, {
    command_id: "cmd-uuid-1",
    action: "wake",
    expected_revision: 4,
  });
});

test("wakeRun posts POST /api/v1/runs/{run}/commands with action=wake and handles 200 and 409 stale_revision", async () => {
  const suspended = sampleRun();
  const woke = sampleRun({ status: "waking", revision: 5, permitted: ["cancel"] });

  const calls: { url: string; method?: string; body?: unknown }[] = [];
  const okFetch: Fetcher = async (url, init) => {
    calls.push({ url, method: init?.method, body: init?.body });
    return { status: 200, etag: null, body: { run: woke } };
  };

  const res = await wakeRun(okFetch, suspended, "wake-cmd-1");
  assert.equal(res.kind, "done");
  assert.equal(res.run.status, "waking");
  assert.equal(calls.length, 1);
  assert.equal(calls[0].url, `/api/v1/runs/${RUN_ID}/commands`);
  assert.equal(calls[0].method, "POST");
  assert.deepEqual(calls[0].body, {
    command_id: "wake-cmd-1",
    action: "wake",
    expected_revision: 4,
  });

  // 409 stale_revision triggers reread
  let step = 0;
  const staleFetch: Fetcher = async () => {
    step += 1;
    if (step === 1) {
      return {
        status: 409,
        etag: null,
        body: { error: { code: "stale_revision", message: "Run changed.", revision: 5 } },
      };
    }
    return { status: 200, etag: null, body: woke };
  };
  const staleRes = await wakeRun(staleFetch, suspended, "wake-cmd-2");
  assert.equal(staleRes.kind, "stale");
  assert.equal(staleRes.run?.revision, 5);
  assert.equal(staleRes.again, false);
});

test("remote agents render waking and suspended distinctly across bindings helpers", () => {
  const wakingLive: RemoteLive = {
    block: "block:1",
    app: "claude-code",
    state: "waking",
    attempt_phase: "waking",
    worker: "yard-prod",
    host: "worker:yard-prod",
    binding: BINDING_ID,
    run: RUN_ID,
    alias: "S-180/r1",
    generation: 1,
    remote: true,
    unreachable: false,
    terminal_interactive: true,
  };
  const wakingAgent = remoteAgentFromState(wakingLive);
  assert.ok(wakingAgent);
  assert.equal(isRemoteWaking(wakingAgent), true);
  assert.equal(isRemoteSuspended(wakingAgent), false);
  // Wake-on-message stays enabled while terminal VT streaming and mid-turn steering stay disabled
  assert.equal(wakingAgent.ready, true);
  assert.equal(wakingAgent.why, null);
  assert.equal(wakingAgent.terminalInteractive, false);
  assert.equal(canSteerRemote(wakingAgent), false);
  assert.equal(remoteLiveIcon(wakingAgent), "waking");
  assert.equal(remoteInspectorWords(wakingAgent), "Waking sandbox on yard-prod…");
  assert.equal(remoteNowWords(wakingAgent), "Waking sandbox on yard-prod… · send a message to queue it");
  assert.equal(remoteOptionLabel(wakingAgent), "S-180/r1 · yard-prod · waking");

  const suspendedLive: RemoteLive = {
    ...wakingLive,
    state: "suspended",
    attempt_phase: "suspended",
  };
  const suspendedAgent = remoteAgentFromState(suspendedLive);
  assert.ok(suspendedAgent);
  assert.equal(isRemoteSuspended(suspendedAgent), true);
  assert.equal(suspendedAgent.ready, true);
  assert.equal(suspendedAgent.why, null);
  assert.equal(suspendedAgent.terminalInteractive, false);
  assert.equal(canSteerRemote(suspendedAgent), false);
  assert.equal(remoteLiveIcon(suspendedAgent), "suspended");
  assert.equal(remoteInspectorWords(suspendedAgent), "Suspended on yard-prod");
  assert.equal(remoteNowWords(suspendedAgent), "S-180/r1 on yard-prod is suspended · send a message to wake it");
  assert.equal(remoteOptionLabel(suspendedAgent), "S-180/r1 · yard-prod · suspended");
  assert.ok(remoteUrgency(wakingAgent) > remoteUrgency(suspendedAgent));

  // Unreachable suspended sandbox still refuses compose
  const unreachableSuspended = remoteAgentFromState({ ...suspendedLive, unreachable: true });
  assert.equal(unreachableSuspended.ready, false);
  assert.ok(unreachableSuspended.why);

  // Merging stateRemotes preserves waking phase, keeps ready=true for wake-on-message, and disables terminalInteractive
  const wakingRun = sampleRun({
    status: "waking",
    attempts: [
      {
        attempt: { run: RUN_ID, n: 1 },
        alias: "S-180/r1.1",
        worker: WORKER_STUDIO,
        worker_label: "studio",
        phase: "waking",
        activation: "not_required",
        observation: { quality: "waking" },
        revision: 5,
        created_at: "2026-12-24T12:00:05.000Z",
        binding: { binding: BINDING_ID, state: "live", generation: 1 },
      },
    ],
  });
  const fromRuns = remoteAgents([wakingRun], sampleWorkers);
  assert.equal(fromRuns.length, 1);
  assert.equal(isRemoteWaking(fromRuns[0]), true);
  assert.equal(fromRuns[0].ready, true);
  assert.equal(fromRuns[0].why, null);
  const merged = mergeRemoteState(fromRuns, [wakingLive]);
  assert.equal(isRemoteWaking(merged[0]), true);
  assert.equal(merged[0].ready, true);
  assert.equal(merged[0].why, null);
  assert.equal(merged[0].terminalInteractive, false);
  assert.equal(canSteerRemote(merged[0]), false);
});

// ---- 4. Provider Health Display ----

test("providerHealthSummary formats healthy, unreachable Yard, invalid/expiring Codex, and Tailscale down", () => {
  assert.equal(providerHealthSummary(null), null);
  assert.equal(providerHealthSummary(undefined), null);

  const healthy: ProviderHealth = {
    yard_ok: true,
    codex_auth: "ok",
    tailscale_socks5_ok: true,
    checked_at: "2026-12-24T12:00:00.000Z",
  };
  const okSummary = providerHealthSummary(healthy);
  assert.ok(okSummary);
  assert.equal(okSummary.ok, true);
  assert.deepEqual(
    okSummary.chips.map((c) => ({ label: c.label, tone: c.tone })),
    [{ label: "Yard OK", tone: "working" }],
  );
  assert.equal(okSummary.banners.length, 0);

  const broken: ProviderHealth = {
    yard_ok: false,
    yard_error: "connection refused on https://yard.internal",
    codex_auth: "permanently_invalid",
    codex_auth_detail: "refresh token revoked",
    tailscale_socks5_ok: false,
    tailscale_error: "dial tcp 127.0.0.1:1055 failed",
  };
  const badSummary = providerHealthSummary(broken);
  assert.ok(badSummary);
  assert.equal(badSummary.ok, false);
  assert.deepEqual(
    badSummary.chips.map((c) => `${c.label}:${c.tone}`),
    ["Yard unreachable:error", "Codex auth invalid:error", "Tailscale SOCKS5 down:error"],
  );
  assert.equal(badSummary.banners.length, 3);
  assert.ok(badSummary.banners[0].detail.includes("connection refused"));
  assert.ok(badSummary.banners[1].detail.includes("refresh token revoked") && badSummary.banners[1].detail.includes("Re-seed"));
  assert.ok(badSummary.banners[2].detail.includes("127.0.0.1:1055"));

  const expiring = providerHealthSummary({ yard_ok: true, codex_auth: "expiring" });
  assert.ok(expiring);
  assert.equal(expiring.ok, false);
  assert.deepEqual(
    expiring.chips.map((c) => ({ label: c.label, tone: c.tone })),
    [{ label: "Codex auth expiring", tone: "warn" }],
  );
  assert.equal(expiring.banners[0].tone, "warn");
});

// ---- 5. Per-Docket Usage, Budget Caps, and Duration/Token Formatting ----

test("formatCompactTokens, formatActiveDuration, usage paths, and summarizeDocketUsage cover all cap states", () => {
  assert.equal(formatCompactTokens(0), "0");
  assert.equal(formatCompactTokens(420), "420");
  assert.equal(formatCompactTokens(14_200), "14k");
  assert.equal(formatCompactTokens(1_250_000), "1.3M");
  assert.equal(formatCompactTokens(15_000_000), "15M");
  assert.equal(formatCompactTokens(1_500_000_000), "1.5B");

  assert.equal(formatActiveDuration(0), "0s");
  assert.equal(formatActiveDuration(45), "45s");
  assert.equal(formatActiveDuration(720), "12m");
  assert.equal(formatActiveDuration(8100), "2h 15m");
  assert.equal(formatActiveDuration(97_200), "1d 3h");

  assert.equal(docketUsagePath("S-180"), "/api/v1/dockets/S-180/usage");
  assert.equal(docketBudgetOverridePath("S-180"), "/api/v1/dockets/S-180/budget-override");

  // Null / empty usage stays hidden
  assert.equal(summarizeDocketUsage(null).visible, false);
  const zeroUsage: DocketUsage = {
    docket: "S-180",
    tokens: 0,
    cost_micros: 0,
    cost_usd: 0,
    sandbox_runs: 0,
    budget: null,
  };
  assert.equal(summarizeDocketUsage(zeroUsage).visible, false);

  // Under cap -> idle tone with costPct
  const underCap = summarizeDocketUsage({
    ...zeroUsage,
    tokens: 250_000,
    cost_micros: 2_500_000,
    cost_usd: 2.5,
    sandbox_runs: 2,
    budget: { warn_usd: 4, cap_usd: 10, effective_cap_usd: 10, max_sandboxes: 5 },
  });
  assert.equal(underCap.visible, true);
  assert.equal(underCap.tone, "idle");
  assert.equal(underCap.costPct, 0.25);
  assert.equal(underCap.sandboxPct, 0.4);
  assert.equal(underCap.hasOverride, false);

  // Warn exceeded -> warn tone
  const warnCap = summarizeDocketUsage({
    ...zeroUsage,
    tokens: 800_000,
    cost_micros: 8_000_000,
    cost_usd: 8.0,
    sandbox_runs: 3,
    budget: { warn_usd: 7.5, cap_usd: 10, effective_cap_usd: 10, warn_exceeded: true },
  });
  assert.equal(warnCap.tone, "warn");
  assert.equal(warnCap.warnExceeded, true);
  assert.equal(warnCap.capExceeded, false);

  // Cap exceeded -> error tone, costPct clamped at 1
  const overCap = summarizeDocketUsage({
    ...zeroUsage,
    tokens: 1_500_000,
    cost_micros: 12_000_000,
    cost_usd: 12.0,
    sandbox_runs: 4,
    budget: { cap_usd: 10, effective_cap_usd: 10, cap_exceeded: true },
  });
  assert.equal(overCap.tone, "error");
  assert.equal(overCap.capExceeded, true);
  assert.equal(overCap.costPct, 1);

  // Sandbox cap exceeded -> error tone
  const overSandbox = summarizeDocketUsage({
    ...zeroUsage,
    tokens: 100_000,
    cost_micros: 500_000,
    cost_usd: 0.5,
    sandbox_runs: 5,
    budget: { max_sandboxes: 5, sandbox_cap_exceeded: true },
  });
  assert.equal(overSandbox.tone, "error");
  assert.equal(overSandbox.sandboxCapExceeded, true);

  // Unlimited override -> no effective cap, idle tone, hasOverride true
  const unlimited = summarizeDocketUsage({
    ...zeroUsage,
    tokens: 2_000_000,
    cost_micros: 25_000_000,
    cost_usd: 25.0,
    sandbox_runs: 6,
    budget: { cap_usd: 10, max_sandboxes: 5, unlimited: true },
  });
  assert.equal(unlimited.unlimited, true);
  assert.equal(unlimited.hasOverride, true);
  assert.equal(unlimited.effectiveCapUsd, null);
  assert.equal(unlimited.maxSandboxes, null);
  assert.equal(unlimited.costPct, null);
  assert.equal(unlimited.tone, "idle");
});
