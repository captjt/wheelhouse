import assert from "node:assert/strict";
import { test } from "node:test";
import { effectiveLive, groupAgents, staleBadge, staleReason, type Ask, type Docket, type HubAgent, type RemoteLive } from "../src/api.ts";
import {
  bindingFocusPath,
  bindingPickPath,
  bindingPickerPath,
  bindingScreenPath,
  canSteerRemote,
  mergeRemoteState,
  remoteAgentFromState,
  remotePromptFromAsk,
  remoteSendBody,
} from "../src/bindings.ts";
import { sourceLabel } from "../src/diffview.ts";
import { effectPayloadPath, fetchEffectPayload, reviewEventLabel, reviewersPrLabel } from "../src/effects.ts";
import {
  canEditProviderGrant,
  emptyProviderInvite,
  normalizeProviderPools,
  providerActions,
  providerCommandBody,
  providerGrantAskFrom,
  providerGrantCommandBody,
  providerGrantProblem,
  providerInviteBody,
  providerInviteProblem,
  providerSandboxes,
  sendProviderCommand,
  sendProviderGrantCommand,
  sendProviderInvite,
} from "../src/enroll.ts";
import { browsePath, hostKind, isWorkerHost, workerBrowsePath, workerIdFromHost } from "../src/hosts.ts";
import { GO_MAP, SIDEBAR_VIEWS, hasUrgent, inboxEntries, needsYouCount, remotePromptKey } from "../src/keymap.ts";
import {
  buildRawPlacement,
  buildRawRunSpec,
  emptyWhere,
  fetchPlacementRefs,
  fetchPlacementRepos,
  isValidGitRef,
  mergeKnownRepos,
  ownerFolderHosts,
  parseAgentWhere,
  whereProblem,
} from "../src/placement.ts";
import { FEED_KINDS, RunBook, resultFileName, runResultFilePath, type Fetcher, type ProviderView, type WorkerView } from "../src/runs.ts";
import {
  accountDraftFrom,
  accountNameOk,
  admissionDraftFrom,
  agingDraftFrom,
  parseAccountRows,
  parseDurationText,
  splitHubEntries,
  validateAccountDraft,
  validateAdmissionDraft,
  validateAgingDraft,
  type SchemaEntry,
} from "../src/settings/api.ts";
import { fromPrompt, nameOf } from "../src/traffic-data.ts";
import { ALL_PHONE_TABS, attentionGroupKey, docketNeedsYou, docketWorkers, matchesSavedView, sortDocketsByOrder, type SavedView } from "../src/uiPrefs.ts";

const BINDING = "1".repeat(32);
const RUN = "2".repeat(32);
const WORKER_ID = "3".repeat(32);
const PROVIDER_ID = "4".repeat(32);
const DIGEST = `sha256:${"a".repeat(64)}`;

const remoteLiveSample = (overrides: Partial<RemoteLive> = {}): RemoteLive => ({
  block: "block:9",
  app: "claude-code",
  role: "builder",
  state: "blocked",
  state_since: "2026-12-24T12:00:00.000Z",
  since: "2026-12-24T12:00:00.000Z",
  msg: "Run cargo test?",
  worker: "mbp",
  host: "worker:mbp",
  binding: BINDING,
  run: RUN,
  alias: "S-141/r1",
  generation: 2,
  remote: true,
  unreachable: false,
  prompt: {
    record: "Permission: Run cargo test?",
    updated_at: "2026-12-24T12:00:00.000Z",
    kind: "permission",
    words: "Run cargo test?",
    digest: DIGEST,
  },
  prompt_digest: DIGEST,
  blocked_by: null,
  ...overrides,
});

const docketSample = (overrides: Partial<Docket> = {}): Docket => ({
  id: "S-141",
  title: "Fleet v2 parity",
  title_source: "person",
  status: "in_progress",
  protocol: "agent",
  prompts: 1,
  turns: 1,
  notes: 0,
  created_at: "2026-12-24T10:00:00.000Z",
  updated_at: "2026-12-24T12:00:00.000Z",
  entries: 2,
  head: "abc123",
  short_head: "abc123",
  live: null,
  quick: false,
  ...overrides,
});

test("Task 2B.1: RunBook subscribes to provider subjects and applies upsert/remove", async () => {
  assert.ok(FEED_KINDS.split(",").includes("provider"), `FEED_KINDS should include provider: ${FEED_KINDS}`);
  const pv: ProviderView = {
    provider: PROVIDER_ID,
    label: "yard",
    kind: "sandbox",
    state: "active",
    enrollment: 1,
    revision: 3,
    observation: { quality: "current", age_ms: 100 },
    grant: { trust: "sandbox", roles: ["builder"], pools: ["yard:default"], max_slots: 8 },
    pools: [],
    link: null,
    attempts: [],
  };
  const fetcher: Fetcher = async (path) => {
    if (path.startsWith("/api/v1/snapshot")) {
      return {
        status: 200,
        etag: null,
        body: {
          cursor: "c1.1.10",
          items: [{ seq: 10, subject: { kind: "provider", provider: PROVIDER_ID }, op: "upsert", revision: 3, object: pv }],
        },
      };
    }
    return { status: 200, etag: null, body: { changes: [], next: "c1.1.10", more: false } };
  };
  const book = new RunBook(fetcher, { gap: 0 });
  await book.sync();
  assert.equal(book.providers()?.length, 1);
  assert.equal(book.provider(PROVIDER_ID)?.label, "yard");
  assert.equal(book.providerSeq(PROVIDER_ID), 10);

  // Newer seq removes provider cleanly.
  assert.equal(
    book.applyChange({ seq: 11, subject: { kind: "provider", provider: PROVIDER_ID }, op: "remove", revision: 4 }),
    true,
  );
  assert.equal(book.provider(PROVIDER_ID), undefined);
  assert.equal(book.providers()?.length, 0);
});

test("Task 2B.1: unified remote projection drives effectiveLive, Saved Views worker filter, priority sort, and groupAgents", () => {
  const rl = remoteLiveSample();
  const d = docketSample({ remote_live: rl, remote_agents: [rl] });

  const eff = effectiveLive(d);
  assert.ok(eff);
  assert.equal(eff.remote, true);
  assert.equal(eff.worker, "mbp");
  assert.equal(eff.state, "blocked");
  assert.equal(eff.answerable, true);
  assert.equal(eff.steer, true);

  assert.equal(docketNeedsYou(d, null), true);
  assert.equal(attentionGroupKey(d, null), "blocked");
  assert.deepEqual(docketWorkers(d), ["mbp"]);

  const view: SavedView = {
    id: "mbp-only",
    name: "On mbp",
    builtin: false,
    filters: { worker: "mbp", needs_me: true, stalled: false },
    group_by: "attention",
    order_by: "priority",
    layout: "list",
  };
  assert.equal(matchesSavedView(d, view, null), true);
  assert.equal(matchesSavedView(d, { ...view, filters: { ...view.filters, worker: "other-mac" } }, null), false);

  const idleDocket = docketSample({ id: "S-142", updated_at: "2026-12-24T13:00:00.000Z" });
  const ordered = sortDocketsByOrder([idleDocket, d], "priority");
  assert.equal(ordered[0].id, "S-141", "remote blocked docket sorts ahead of non-live docket");

  const unreachableLive = effectiveLive(docketSample({ remote_live: remoteLiveSample({ unreachable: true }) }));
  assert.equal(staleBadge(unreachableLive), "mbp unreachable");
  assert.match(staleReason(null, unreachableLive) ?? "", /Not heard from mbp/);

  const agents: HubAgent[] = [
    {
      block: "block:9",
      app: "claude-code",
      state: "working",
      rex_session: "",
      pane: "S-141/r1",
      docket: "S-141",
      remote: true,
      worker: "mbp",
      binding: BINDING,
      run: RUN,
      alias: "S-141/r1",
    },
  ];
  const grouped = groupAgents(agents, "session");
  assert.equal(grouped[0][0], "on mbp");
});

test("Task 2B.1: Inbox unified remote prompts deduplicate attention + asks and respect snooze", () => {
  const ask: Ask = {
    docket: "S-141",
    block: "block:9",
    title: "Fleet v2 parity",
    what: "blocked",
    kind: "permission",
    msg: "Run cargo test?",
    since: "2026-12-24T12:00:00.000Z",
    app: "claude-code",
    remote: true,
    worker: "mbp",
    binding: BINDING,
    run: RUN,
    alias: "S-141/r1",
    generation: 2,
    record: "Permission: Run cargo test?",
    updated_at: "2026-12-24T12:00:00.000Z",
    prompt_digest: DIGEST,
    unreachable: false,
  };
  const att = {
    docket: "S-141",
    title: "Fleet v2 parity",
    kind: "prompt",
    text: "Run cargo test?",
    at: "2026-12-24T12:00:00.000Z",
    run: RUN,
    alias: "S-141/r1",
    binding: BINDING,
    generation: 2,
    worker: "mbp",
    prompt: { record: "Permission: Run cargo test?", updated_at: "2026-12-24T12:00:00.000Z", kind: "permission", words: "Run cargo test?", digest: DIGEST },
  };
  const state = { dockets: [], messages: [], attention: [att], asks: [ask] };
  const entries = inboxEntries([], [], [], null, [att], [ask]);
  assert.equal(entries.length, 1, "same remote binding in attention + asks must deduplicate");
  assert.equal(entries[0].key, remotePromptKey({ binding: BINDING }));
  assert.equal(needsYouCount(state, 1000, {}), 1);
  assert.equal(hasUrgent(state, 1000, {}), true);
  // Snoozing a remote prompt hides it from both Inbox and badge count.
  const snoozed = { [remotePromptKey({ binding: BINDING })]: 999_999 };
  assert.equal(needsYouCount(state, 1000, snoozed), 0);
  assert.equal(hasUrgent(state, 1000, snoozed), false);

  const promptAsk = remotePromptFromAsk(ask);
  assert.ok(promptAsk);
  assert.equal(promptAsk.binding, BINDING);
  assert.equal(promptAsk.prompt.digest, DIGEST);
});

test("Task 2B.1: remote steering, interactive binding URLs, Traffic remote delivery, remote Diff label, and Effects nav", () => {
  const rl = remoteLiveSample({ state: "working", prompt: null, prompt_digest: null });
  const ra = remoteAgentFromState(rl);
  assert.equal(canSteerRemote(ra), true);
  assert.deepEqual(remoteSendBody(ra, "Check the lock", "n1", true), {
    text: "Check the lock",
    block: BINDING,
    nonce: "n1",
    queue: false,
    steer: true,
  });
  const merged = mergeRemoteState(
    [{ run: RUN, alias: "S-141/r1", binding: BINDING, generation: 2, worker: "mbp", ready: true, why: null, liveState: "idle" }],
    [rl],
  );
  assert.equal(merged[0].liveState, "working");
  assert.equal(merged[0].app, "claude-code");

  assert.equal(bindingScreenPath(BINDING, 200), `/api/v1/bindings/${BINDING}/screen?lines=200`);
  assert.equal(bindingPickerPath(BINDING), `/api/v1/bindings/${BINDING}/picker`);
  assert.equal(bindingPickPath(BINDING), `/api/v1/bindings/${BINDING}/pick`);
  assert.equal(bindingFocusPath(BINDING), `/api/v1/bindings/${BINDING}/focus`);

  const p = fromPrompt({
    id: -7,
    docket: "S-141",
    to: "mbp/S-141",
    to_block: `binding:${BINDING}`,
    to_app: "claude-code",
    excerpt: "Run tests",
    size: 9,
    status: "sent",
    state: "delivered",
    worker: "mbp",
    remote: true,
    created_at: "2026-12-24T12:00:00.000Z",
    sent_at: "2026-12-24T12:00:01.000Z",
  });
  assert.equal(p.remote, true);
  assert.equal(p.worker, "mbp");
  assert.equal(p.toAddr, "mbp/S-141");
  assert.equal(nameOf(`binding:${BINDING}`, undefined, { block: "block:9", binding: BINDING, remote: true, worker: "mbp", alias: "S-141/r1" }), "mbp/S-141/r1");

  assert.equal(sourceLabel({ source: "worktree", dir: "/tmp/wt", remote: true, worker: "mbp" }), "Worktree on mbp · /tmp/wt");

  assert.ok(SIDEBAR_VIEWS.some((v) => v.id === "effects" && v.goKey === "e"));
  assert.equal(GO_MAP.e, "/effects");
  assert.ok(ALL_PHONE_TABS.some((t) => t.id === "effects"));
});

test("Task 2B.2: Start Agent Git repo/branch resolution without requiring SHA, plus optional SHA override", async () => {
  // Default branch (neither gitRef nor head set) is valid and omits both so server resolves default branch.
  const defaultWhere = { ...emptyWhere(), workspace: "git" as const, repo: "acme/api", target: { mode: "auto" as const } };
  assert.equal(whereProblem(defaultWhere), null);
  assert.deepEqual(buildRawRunSpec({ docket: "S-141", app: "claude-code", where: defaultWhere })?.workspace, {
    kind: "git",
    repo: "acme/api",
    mode: "isolated",
  });

  // Explicit branch sends `ref` (not `head`).
  const branchWhere = { ...defaultWhere, gitRef: "feat/fleet-v2" };
  assert.equal(whereProblem(branchWhere), null);
  assert.deepEqual(buildRawRunSpec({ docket: "S-141", app: "claude-code", where: branchWhere })?.workspace, {
    kind: "git",
    repo: "acme/api",
    ref: "feat/fleet-v2",
    mode: "isolated",
  });

  // Explicit commit SHA overrides branch and sends `head`.
  const sha = "a".repeat(40);
  const shaWhere = { ...branchWhere, head: sha.toUpperCase() };
  assert.equal(whereProblem(shaWhere), null);
  assert.deepEqual(buildRawRunSpec({ docket: "S-141", app: "claude-code", where: shaWhere })?.workspace, {
    kind: "git",
    repo: "acme/api",
    head: sha,
    mode: "isolated",
  });

  // Invalid git ref is rejected cleanly when no SHA override is set.
  assert.equal(isValidGitRef("main"), true);
  assert.equal(isValidGitRef("bad..ref"), false);
  assert.equal(isValidGitRef("-flag"), false);
  assert.match(whereProblem({ ...defaultWhere, gitRef: "bad ref" }) ?? "", /invalid characters/i);

  // Placement repos & refs helpers + repo merging.
  const f: Fetcher = async (path) => {
    if (path === "/api/v1/placement/repos") {
      return {
        status: 200,
        etag: null,
        body: {
          repos: [{ repo: "acme/api", configured: true, mirror: false, workers: ["mbp"], default_branch: "main" }],
        },
      };
    }
    if (path === "/api/v1/placement/refs?repo=acme%2Fapi") {
      return {
        status: 200,
        etag: null,
        body: {
          repo: "acme/api",
          default_branch: "main",
          head: sha,
          branches: [
            { name: "main", head: sha },
            { name: "feat/v2", head: "b".repeat(40) },
          ],
        },
      };
    }
    return { status: 404, etag: null, body: { error: { code: "not_found", message: "No mirror" } } };
  };
  const repos = await fetchPlacementRepos(f);
  assert.equal(repos.length, 1);
  const merged = mergeKnownRepos(repos, ["acme/api", "acme/web", "invalid-slug"]);
  assert.deepEqual(
    merged.map((r) => r.repo),
    ["acme/api", "acme/web"],
  );
  const refs = await fetchPlacementRefs(f, "acme/api");
  assert.equal(refs.ok, true);
  if (refs.ok) {
    assert.equal(refs.refs.default_branch, "main");
    assert.equal(refs.refs.branches.length, 2);
  }
  const missing = await fetchPlacementRefs(f, "acme/missing");
  assert.equal(missing.ok, false);
  if (!missing.ok) assert.equal(missing.code, "not_found");
});

test("Task 2B.2: Start Agent enrolled Owner worker folder browse and pinned placement", () => {
  const mkWorker = (overrides: Partial<WorkerView>): WorkerView => ({
    worker: WORKER_ID,
    label: "mbp",
    kind: "host",
    state: "active",
    enrollment: 1,
    revision: 1,
    observation: { quality: "current", age_ms: 100 },
    capacity: null,
    attempts: [],
    grant: { trust: "owner", roles: ["agent"] },
    capabilities: { workspace: { folder: true, modes: ["isolated"], local_clone: true, bundles: true } },
    ...overrides,
  });

  const hosts = ownerFolderHosts([
    mkWorker({ worker: "a".repeat(32), label: "studio", kind: "embedded" }), // excluded: embedded uses This Mac
    mkWorker({ worker: WORKER_ID, label: "mbp", kind: "host", state: "active" }), // included, ready
    mkWorker({ worker: "b".repeat(32), label: "sandbox-1", kind: "host", grant: { trust: "sandbox" } }), // excluded: not owner trust
    mkWorker({ worker: "c".repeat(32), label: "mini", kind: "host", state: "draining" }), // included, not ready
    mkWorker({ worker: "d".repeat(32), label: "old", kind: "host", state: "revoked" }), // excluded: revoked
  ]);
  assert.deepEqual(
    hosts.map((h) => ({ id: h.id, name: h.name, kind: h.kind, ready: h.ready, note: h.note })),
    [
      { id: `worker:${WORKER_ID}`, name: "mbp", kind: "worker", ready: true, note: null },
      { id: `worker:${"c".repeat(32)}`, name: "mini", kind: "worker", ready: false, note: "draining" },
    ],
  );
  assert.equal(hostKind(hosts[0]), "enrolled worker");
  assert.equal(isWorkerHost(hosts[0].id), true);
  assert.equal(workerIdFromHost(hosts[0].id), WORKER_ID);
  assert.equal(workerBrowsePath(WORKER_ID, "~/git"), `/api/v1/workers/${WORKER_ID}/browse?path=%7E%2Fgit`);
  assert.equal(browsePath(`worker:${WORKER_ID}`, "/Users/jordan/git"), `/api/v1/workers/${WORKER_ID}/browse?path=%2FUsers%2Fjordan%2Fgit`);
  assert.deepEqual(parseAgentWhere("worker:mbp:/Users/jordan/repo", null), { host: "worker:mbp", cwd: "/Users/jordan/repo" });

  // Folder on enrolled worker pins placement to that WorkerId.
  const workerWhere = { ...emptyWhere("~/git/app", `worker:${WORKER_ID}`), requires: "rust" };
  assert.equal(whereProblem(workerWhere), null);
  assert.deepEqual(buildRawPlacement(workerWhere), { mode: "pin", worker: WORKER_ID, requires: ["rust"] });
  const spec = buildRawRunSpec({ docket: "S-141", app: "claude-code", where: workerWhere });
  assert.deepEqual(spec?.workspace, { kind: "folder", path: "~/git/app" });
  assert.deepEqual(spec?.placement, { mode: "pin", worker: WORKER_ID, requires: ["rust"] });
});

test("Task 2B.2: Effect payload preview fetch/formatting and Run result download URLs", async () => {
  const effId = "5".repeat(32);
  assert.equal(effectPayloadPath(effId), `/api/v1/effects/${effId}/payload`);

  const f: Fetcher = async (path) => {
    if (path === `/api/v1/effects/${effId}/payload`) {
      return {
        status: 200,
        etag: null,
        body: {
          effect: effId,
          kind: "pr_create",
          docket: "S-141",
          repo: "acme/api",
          target: "acme/api wh/S-141 -> main",
          state: "proposed",
          digest: DIGEST,
          payload: {
            kind: "pr_create",
            repo: "acme/api",
            base: "main",
            branch: "wh/S-141",
            head: "1".repeat(40),
            title: "feat: Fleet v2 parity",
            body: DIGEST,
            draft: false,
            body_text: "## Summary\n- Ready",
            body_missing: false,
          },
        },
      };
    }
    return { status: 404, etag: null, body: { error: { code: "not_found", message: "missing" } } };
  };
  const res = await fetchEffectPayload(f, effId);
  assert.equal(res.ok, true);
  if (res.ok) {
    assert.equal(res.data.payload.kind, "pr_create");
    if (res.data.payload.kind === "pr_create") {
      assert.equal(res.data.payload.title, "feat: Fleet v2 parity");
      assert.equal(res.data.payload.body_text, "## Summary\n- Ready");
    }
  }
  assert.equal(reviewersPrLabel(42), "#42");
  assert.equal(reviewersPrLabel({ from_parent: "pr_number" }), "PR opened by parent effect");
  assert.deepEqual(reviewEventLabel("REQUEST_CHANGES"), { label: "Request changes", tone: "warn" });
  assert.deepEqual(reviewEventLabel("APPROVE"), { label: "Approve", tone: "working" });

  assert.equal(runResultFilePath(RUN, DIGEST), `/api/v1/runs/${RUN}/results/${encodeURIComponent(DIGEST)}`);
  assert.equal(runResultFilePath(RUN, DIGEST, true), `/api/v1/runs/${RUN}/results/${encodeURIComponent(DIGEST)}?download=1`);
  assert.equal(resultFileName("reports/review.md"), "review.md");
  assert.equal(resultFileName("summary.json"), "summary.json");
});

test("Task 2B.3: Providers invite, grant, drain/undrain/revoke commands, and sandbox grouping", async () => {
  const pv: ProviderView = {
    provider: PROVIDER_ID,
    label: "yard",
    kind: "sandbox",
    state: "active",
    enrollment: 1,
    revision: 4,
    observation: { quality: "current", age_ms: 50 },
    grant: {
      revision: 2,
      projects: ["acme/*"],
      roles: ["agent", "builder"],
      pools: ["yard:rex-claude"],
      labels: ["linux"],
      max_slots: 6,
      trust: "sandbox",
    },
    pools: [],
    link: null,
    attempts: [],
  };

  // Invite validation + body (bare templates auto-prefixed with `<label>:`).
  const inv = {
    ...emptyProviderInvite(),
    label: "yard",
    pools: "rex-claude, yard:codex-linux",
    projects: "acme/*",
    roles: ["agent" as const, "builder" as const],
    labels: "linux, cloud",
    max_slots: "8",
  };
  assert.equal(providerInviteProblem(inv), null);
  assert.deepEqual(normalizeProviderPools("yard", inv.pools), ["yard:rex-claude", "yard:codex-linux"]);
  assert.deepEqual(providerInviteBody(inv), {
    label: "yard",
    kind: "provider",
    grant: {
      projects: ["acme/*"],
      roles: ["agent", "builder"],
      pools: ["yard:rex-claude", "yard:codex-linux"],
      labels: ["linux", "cloud"],
      max_slots: 8,
    },
    ttl_s: 900,
  });
  assert.match(providerInviteProblem({ ...inv, pools: "other:bad" }) ?? "", /isn't a pool of provider yard/);

  // Provider grant & lifecycle commands use expected_revision (not expected_enrollment).
  assert.equal(canEditProviderGrant(pv), true);
  assert.deepEqual(providerActions(pv), ["drain", "revoke"]);
  assert.deepEqual(providerActions({ state: "draining" }), ["undrain", "revoke"]);
  assert.deepEqual(providerActions({ state: "revoked" }), []);

  const grantAsk = providerGrantAskFrom(pv);
  assert.equal(grantAsk.pools, "yard:rex-claude");
  assert.equal(providerGrantProblem("yard", grantAsk), null);
  assert.match(providerGrantProblem("yard", { ...grantAsk, pools: "other:pool" }) ?? "", /isn't a pool of provider yard/);
  const grantBody = providerGrantCommandBody(pv, { ...grantAsk, pools: "rex-claude, codex", reason: "add codex" }, "aa".repeat(16));
  assert.equal(grantBody.expected_revision, 4);
  assert.deepEqual(grantBody.grant.pools, ["yard:rex-claude", "yard:codex"]);

  const cmdBody = providerCommandBody(pv, "drain", "maintenance", "bb".repeat(16));
  assert.deepEqual(cmdBody, {
    command_id: "bb".repeat(16),
    action: "drain",
    expected_revision: 4,
    reason: "maintenance",
  });

  // HTTP round trips including stale_revision re-read.
  let callCount = 0;
  const f: Fetcher = async (path, init) => {
    callCount++;
    if (path === "/api/v1/workers/invites" && init?.method === "POST") {
      return {
        status: 201,
        etag: null,
        body: {
          invite: "11".repeat(16),
          code: "whinv1_provider_code",
          expires_at: "2026-12-25T00:00:00.000Z",
          control: { id: "c0".repeat(16), fingerprint: "fp123", endpoint: "https://studio:7500" },
        },
      };
    }
    if (path === `/api/v1/providers/${PROVIDER_ID}/commands`) {
      const b = init?.body as { action?: string; expected_revision?: number };
      if (b.expected_revision === 4 && b.action === "drain") {
        return { status: 409, etag: null, body: { error: { code: "stale_revision", message: "yard changed" } } };
      }
      return { status: 200, etag: null, body: { ...pv, state: b.action === "drain" ? "draining" : pv.state, revision: 5 } };
    }
    if (path === `/api/v1/providers/${PROVIDER_ID}`) {
      return { status: 200, etag: null, body: { ...pv, revision: 5 } };
    }
    return { status: 404, etag: null, body: null };
  };
  const invRes = await sendProviderInvite(f, inv);
  assert.equal(invRes.ok, true);
  const staleRes = await sendProviderCommand(f, pv, "drain", "", "cc".repeat(16));
  assert.equal(staleRes.kind, "stale");
  if (staleRes.kind === "stale") assert.equal(staleRes.provider?.revision, 5);
  const grantRes = await sendProviderGrantCommand(f, { ...pv, revision: 5 }, grantAsk, "dd".repeat(16));
  assert.equal(grantRes.kind, "done");
  assert.ok(callCount >= 4);

  // Active sandbox grouping matches `<provider.label>:` non-revoked sandbox workers only.
  const mkW = (label: string, kind: string, state = "active"): WorkerView => ({
    worker: label.padEnd(32, "0").slice(0, 32),
    label,
    kind,
    state,
    enrollment: 1,
    revision: 1,
    observation: { quality: "current" },
    capacity: null,
    attempts: [],
  });
  const sbx = providerSandboxes(pv, [
    mkW("yard:sbx-1", "sandbox", "active"),
    mkW("yard:sbx-old", "sandbox", "revoked"),
    mkW("other:sbx-2", "sandbox", "active"),
    mkW("yard:host-mac", "host", "active"),
  ]);
  assert.deepEqual(
    sbx.map((w) => w.label),
    ["yard:sbx-1"],
  );
});

test("Task 2B.3: Structured execution editors (accounts, aging, admission) and Hub editable/env split", () => {
  // execution.accounts
  assert.equal(accountNameOk("claude-main"), true);
  assert.equal(accountNameOk("Claude"), false);
  const parsed = parseAccountRows([
    { name: "claude", apps: ["claude-code"], workers: ["*"], max: 6 },
    { name: "codex-pro", apps: ["codex", "pi"], workers: ["studio", "mbp"], max: 3 },
  ]);
  assert.equal(parsed.length, 2);
  const d = accountDraftFrom(parsed[0]);
  assert.equal(d.workersText, "*");
  assert.equal(d.maxText, "6");

  assert.deepEqual(
    validateAccountDraft({ name: "claude-team", apps: ["claude-code", "codex"], workersText: "studio, mbp", maxText: "5" }, ["claude"]),
    { value: { name: "claude-team", apps: ["claude-code", "codex"], workers: ["studio", "mbp"], max: 5 } },
  );
  assert.ok("error" in validateAccountDraft({ name: "claude", apps: ["claude-code"], workersText: "*", maxText: "4" }, ["claude"]));
  // Editing existing name is allowed.
  assert.ok("value" in validateAccountDraft({ name: "claude", apps: ["claude-code"], workersText: "*", maxText: "8" }, ["claude"], "claude"));
  assert.ok("error" in validateAccountDraft({ name: "x", apps: [], workersText: "*", maxText: "2" }, []));
  assert.ok("error" in validateAccountDraft({ name: "x", apps: ["claude-code"], workersText: "   ", maxText: "2" }, []));
  assert.ok("error" in validateAccountDraft({ name: "x", apps: ["claude-code"], workersText: "*", maxText: "0" }, []));

  // execution.aging
  assert.equal(parseDurationText("10m"), 600);
  assert.equal(parseDurationText("2h"), 7200);
  assert.equal(parseDurationText("90s"), 90);
  assert.equal(parseDurationText("0m"), null);
  assert.equal(parseDurationText("soon"), null);
  assert.deepEqual(agingDraftFrom({ normal: 600, background: "2h" }), { normal: "10m", background: "2h" });
  assert.deepEqual(validateAgingDraft({ normal: "15m", background: "1h" }), { value: { normal: "15m", background: "1h" } });
  assert.deepEqual(validateAgingDraft({ normal: "300", background: "45m" }), { value: { normal: "300s", background: "45m" } });
  assert.ok("error" in validateAgingDraft({ normal: "0m", background: "30m" }));
  assert.ok("error" in validateAgingDraft({ normal: "10m", background: "bad" }));

  // execution.admission
  const adm = admissionDraftFrom({ submit_per_s: 10, submit_burst: 25, queued_max: 100, queued_per_project: 0 });
  assert.deepEqual(adm, { submit_per_s: "10", submit_burst: "25", queued_max: "100", queued_per_project: "0" });
  assert.deepEqual(validateAdmissionDraft(adm), {
    value: { submit_per_s: 10, submit_burst: 25, queued_max: 100, queued_per_project: 0 },
  });
  assert.ok("error" in validateAdmissionDraft({ ...adm, submit_per_s: "-1" }));
  assert.ok("error" in validateAdmissionDraft({ ...adm, queued_max: "2.5" }));

  // HubSection splits editable settings.json entries from read-only env entries.
  const mkHub = (key: string, access: "edit" | "read_only"): SchemaEntry => ({
    key,
    section: "Hub",
    label: key,
    help: "",
    type: { kind: "text" },
    default: null,
    access,
    restart: false,
    value: null,
    source: "default",
  });
  const split = splitHubEntries([
    mkHub("fleet.node", "edit"),
    mkHub("fleet.serve", "edit"),
    mkHub("hub.http", "read_only"),
  ]);
  assert.deepEqual(
    split.editable.map((e) => e.key),
    ["fleet.node", "fleet.serve"],
  );
  assert.deepEqual(
    split.readOnly.map((e) => e.key),
    ["hub.http"],
  );
});
