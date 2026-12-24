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
import { GO_MAP, SIDEBAR_VIEWS, hasUrgent, inboxEntries, needsYouCount, remotePromptKey } from "../src/keymap.ts";
import { FEED_KINDS, RunBook, type Fetcher, type ProviderView } from "../src/runs.ts";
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
  void WORKER_ID;
});
