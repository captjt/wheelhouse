import assert from "node:assert/strict";
import { test } from "node:test";
import {
  canEditWorkerConfig,
  checkoutKeyOk,
  commitsDiffer,
  controlPlaneCommit,
  getWorkerConfig,
  patchWorkerConfig,
  probedAgents,
  shortCommit,
  WORKER_UPDATE_COMMAND,
  workerBuildSkew,
  workerConfigKeySource,
  workerConfigPatchProblem,
  workerConfigPath,
  workerConfigSourceLabel,
  workerConfigSourceTone,
  workerConfigSyncStatus,
  workerVersionText,
} from "../src/enroll.ts";
import { WORKER_CONFIG_KEYS, type Fetcher, type WorkerConfigView } from "../src/runs.ts";

function sampleConfigView(overrides: Partial<WorkerConfigView> = {}): WorkerConfigView {
  return {
    worker: "w-mbp",
    label: "mbp",
    revision: 3,
    desired: {
      revision: 3,
      slots: 6,
      checkouts: { "acme/api": "/Users/jordan/git/acme/api" },
      path_dirs: ["/blocked/by/lock"],
    },
    report: {
      applied_revision: 3,
      local: {
        revision: 0,
        min_disk_mb: 512,
        checkouts: { "acme/web": "/Users/jordan/git/acme/web" },
        path_dirs: ["/opt/homebrew/bin"],
      },
      effective: {
        revision: 3,
        slots: 4,
        min_disk_mb: 512,
        register_deadline_s: 60,
        rex: "auto",
        power_keep_awake: true,
        power_on_battery: false,
        checkouts: {
          "acme/api": "/Users/jordan/git/acme/api",
          "acme/web": "/Users/jordan/git/acme/web",
        },
        path_dirs: ["/opt/homebrew/bin"],
      },
      locked_keys: ["path_dirs"],
      slots_ceiling: 4,
      version: "0.9.0-test",
      rex_backend: "api",
      rex_reason: "unix socket",
    },
    effective: {
      revision: 3,
      slots: 4,
      min_disk_mb: 512,
      register_deadline_s: 60,
      rex: "auto",
      power_keep_awake: true,
      power_on_battery: false,
      checkouts: {
        "acme/api": "/Users/jordan/git/acme/api",
        "acme/web": "/Users/jordan/git/acme/web",
      },
      path_dirs: ["/opt/homebrew/bin"],
    },
    locked_keys: ["path_dirs"],
    capabilities: {
      os: "macos",
      arch: "aarch64",
      agents: [
        { app: "claude-code", version: "1.2.3", hooks: true },
        { app: "codex", hooks: false },
      ],
      tools: ["git", "rust", "xcode"],
    },
    ...overrides,
  };
}

test("workerConfigKeySource respects locked > control_plane > worker_local > default", () => {
  const view = sampleConfigView();
  assert.equal(WORKER_CONFIG_KEYS.length, 10);
  assert.equal(workerConfigKeySource(view, "path_dirs"), "locked");
  assert.equal(workerConfigKeySource(view, "slots"), "control_plane");
  assert.equal(workerConfigKeySource(view, "checkouts"), "control_plane");
  assert.equal(workerConfigKeySource(view, "min_disk_mb"), "worker_local");
  assert.equal(workerConfigKeySource(view, "register_deadline_s"), "default");
  assert.equal(workerConfigKeySource(view, "report_unmanaged"), "default");

  assert.equal(workerConfigSourceLabel("locked"), "Locked by worker");
  assert.equal(workerConfigSourceLabel("control_plane"), "Control plane");
  assert.equal(workerConfigSourceLabel("worker_local"), "Worker local");
  assert.equal(workerConfigSourceLabel("default"), "Default");
  assert.equal(workerConfigSourceTone("locked"), "warn");
  assert.equal(workerConfigSourceTone("control_plane"), "progress");

  // When control-plane checkouts are cleared, worker_local checkouts surface as Worker local.
  const localOnly = sampleConfigView({ desired: { revision: 4 } });
  assert.equal(workerConfigKeySource(localOnly, "checkouts"), "worker_local");
});

test("workerConfigSyncStatus distinguishes Applied rev N vs Pending sync vs unreported", () => {
  const view = sampleConfigView();
  const synced = workerConfigSyncStatus({ desired: view.desired, report: view.report });
  assert.equal(synced.synced, true);
  assert.equal(synced.label, "Applied rev 3");
  assert.equal(synced.tone, "working");

  const pending = workerConfigSyncStatus({
    desired: { revision: 5 },
    report: { applied_revision: 3 },
  });
  assert.equal(pending.synced, false);
  assert.equal(pending.label, "Pending sync…");
  assert.equal(pending.tone, "warn");
  assert.match(pending.detail ?? "", /applied rev 3/);

  const unreportedDesired = workerConfigSyncStatus({ desired: { revision: 2 }, report: null });
  assert.equal(unreportedDesired.synced, false);
  assert.equal(unreportedDesired.label, "Pending sync…");

  const pristine = workerConfigSyncStatus({ desired: { revision: 0 }, report: null });
  assert.equal(pristine.synced, true);
  assert.equal(pristine.label, "Not reported yet");
});

test("workerConfigPatchProblem validates bounds, rex backend, checkouts, and lists", () => {
  assert.equal(workerConfigPatchProblem({ slots: 0, min_disk_mb: 2048, register_deadline_s: 60, rex: "api" }), null);
  assert.equal(workerConfigPatchProblem({ slots: null, checkouts: null, allowed_folders: null, path_dirs: null }), null);
  assert.match(workerConfigPatchProblem({ slots: 10001 }) ?? "", /10,000/);
  assert.match(workerConfigPatchProblem({ slots: -1 }) ?? "", /whole number/);
  assert.match(workerConfigPatchProblem({ min_disk_mb: 2_000_000 }) ?? "", /1,048,576/);
  assert.match(workerConfigPatchProblem({ register_deadline_s: 5 }) ?? "", /10 and 600/);
  assert.match(workerConfigPatchProblem({ rex: "tmux" }) ?? "", /auto, api, or cli/);
  assert.equal(checkoutKeyOk("acme/demo"), true);
  assert.equal(checkoutKeyOk("acme/*"), false);
  assert.equal(checkoutKeyOk("../evil"), false);
  assert.match(workerConfigPatchProblem({ checkouts: { "bad*slug": "/tmp/a" } }) ?? "", /owner\/name/);
  assert.match(workerConfigPatchProblem({ checkouts: { "acme/demo": "  " } }) ?? "", /cannot be empty/);
  assert.match(workerConfigPatchProblem({ allowed_folders: [""] }) ?? "", /cannot be empty/);
  assert.match(workerConfigPatchProblem({ path_dirs: [""] }) ?? "", /cannot be empty/);
});

test("getWorkerConfig and patchWorkerConfig handle success, null clear, 409 stale_revision re-read, and 422", async () => {
  const calls: { path: string; method?: string; body?: unknown }[] = [];
  const initial = sampleConfigView();
  const updated = sampleConfigView({ revision: 4, desired: { revision: 4, slots: null } });

  const f: Fetcher = async (path, init) => {
    calls.push({ path, method: init?.method, body: init?.body });
    if (init?.method === "PATCH") {
      const b = init.body as { expected_revision: number; patch: Record<string, unknown> };
      if (b.expected_revision === 1) {
        return {
          status: 409,
          etag: null,
          body: { error: { code: "stale_revision", message: "Config changed; reload.", revision: 3 } },
        };
      }
      if (b.patch.rex === "bad") {
        return {
          status: 422,
          etag: null,
          body: { error: { code: "invalid_spec", message: "rex must be auto, api, or cli." } },
        };
      }
      return { status: 200, etag: null, body: updated };
    }
    return { status: 200, etag: null, body: initial };
  };

  assert.equal(workerConfigPath("w/1"), "/api/v1/workers/w%2F1/config");
  assert.equal(canEditWorkerConfig({ state: "active" }), true);
  assert.equal(canEditWorkerConfig({ state: "revoked" }), false);

  const got = await getWorkerConfig(f, "w-mbp");
  assert.equal(got.ok, true);
  if (got.ok) assert.equal(got.view.revision, 3);

  // Null reset clears control-plane override via PATCH.
  const sent = await patchWorkerConfig(f, "w-mbp", 3, { slots: null }, "0123456789abcdef0123456789abcdef");
  assert.equal(sent.kind, "done");
  if (sent.kind === "done") assert.equal(sent.view.revision, 4);
  assert.equal(calls.at(-1)?.method, "PATCH");
  assert.deepEqual(calls.at(-1)?.body, {
    expected_revision: 3,
    patch: { slots: null },
    command_id: "0123456789abcdef0123456789abcdef",
  });

  // 409 stale_revision triggers an automatic fresh GET.
  const stale = await patchWorkerConfig(f, "w-mbp", 1, { slots: 2 });
  assert.equal(stale.kind, "stale");
  if (stale.kind === "stale") {
    assert.equal(stale.view?.revision, 3);
  }

  // 422 invalid_spec returns refused.
  const bad = await patchWorkerConfig(f, "w-mbp", 3, { rex: "bad" });
  assert.equal(bad.kind, "refused");
  if (bad.kind === "refused") assert.equal(bad.code, "invalid_spec");
});

test("probedAgents normalizes AgentCap and string entries and surfaces missing hooks", () => {
  const agents = probedAgents({
    agents: [
      { app: "claude-code", version: "1.0", hooks: true },
      { app: "codex", hooks: false },
      "pi",
    ],
  });
  assert.equal(agents.length, 3);
  assert.equal(agents[0].hooks, true);
  assert.equal(agents[1].app, "codex");
  assert.equal(agents[1].hooks, false);
  assert.deepEqual(agents[2], { app: "pi", hooks: true });
});

test("workerBuildSkew, controlPlaneCommit, and workerVersionText detect commit skew and legacy builds", () => {
  const emptyCfg = { revision: 0 };
  const studio = {
    kind: "embedded",
    config_report: { applied_revision: 0, local: emptyCfg, effective: emptyCfg, version: "0.1.0", commit: "f231cc413a", branch: "main" },
  };
  const mbpSkew = {
    kind: "host",
    config_report: { applied_revision: 0, local: emptyCfg, effective: emptyCfg, version: "0.1.0", commit: "b1c7cf6999", branch: "main" },
  };
  const mbpMatch = {
    kind: "host",
    config_report: { applied_revision: 0, local: emptyCfg, effective: emptyCfg, version: "0.1.0", commit: "f231cc4", branch: "main" },
  };
  const mbpLegacy = {
    kind: "host",
    config_report: { applied_revision: 0, local: emptyCfg, effective: emptyCfg, version: "0.1.0" },
  };
  const mbpUnknown = {
    kind: "host",
    config_report: { applied_revision: 0, local: emptyCfg, effective: emptyCfg, version: "0.1.0", commit: "unknown" },
  };

  assert.equal(WORKER_UPDATE_COMMAND, "git pull && just update");
  assert.equal(controlPlaneCommit([mbpSkew, studio]), "f231cc413a");
  assert.equal(controlPlaneCommit([mbpSkew], "f231cc413a"), "f231cc413a");
  assert.equal(controlPlaneCommit([mbpSkew], "unknown"), null);

  assert.equal(shortCommit("f231cc413a"), "f231cc4");
  assert.equal(shortCommit("unknown"), null);
  assert.equal(commitsDiffer("b1c7cf6999", "f231cc413a"), true);
  assert.equal(commitsDiffer("f231cc4", "f231cc413a"), false);
  assert.equal(commitsDiffer("unknown", "f231cc413a"), false);

  assert.equal(workerBuildSkew(studio, "f231cc413a").outdated, false);
  assert.equal(workerBuildSkew(mbpMatch, "f231cc413a").outdated, false);
  assert.equal(workerBuildSkew(mbpUnknown, "f231cc413a").outdated, false);
  assert.equal(workerBuildSkew({ kind: "host", config_report: null }, "f231cc413a").outdated, false);

  const skewed = workerBuildSkew(mbpSkew, "f231cc413a");
  assert.equal(skewed.outdated, true);
  assert.equal(skewed.status, "skewed");
  assert.equal(skewed.workerCommit, "b1c7cf6999");

  const legacy = workerBuildSkew(mbpLegacy, "f231cc413a");
  assert.equal(legacy.outdated, true);
  assert.equal(legacy.status, "legacy");

  assert.equal(workerVersionText(studio.config_report), "0.1.0 (f231cc4)");
  assert.equal(workerVersionText(mbpLegacy.config_report), "0.1.0");
  assert.equal(workerVersionText(mbpUnknown.config_report), "0.1.0");
});
