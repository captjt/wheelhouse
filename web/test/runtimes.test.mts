// Runtimes as the apps show them (src/runtime/): which one a pane is in,
// where new agents open, stale panes, disabled actions, and the footer's line.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  connLine,
  effectiveLive,
  followedRuntimes,
  hasMultiOptions,
  lostRuntimes,
  openLabel,
  orderRuntimes,
  paneActions,
  paneRuntime,
  runtimeOf,
  runtimeTitle,
  spawnRuntime,
  staleAnswerReason,
  staleBadge,
  staleReason,
  type Live,
  type PromptOption,
  type RuntimeLink,
} from "../src/api.ts";
import { answerBody, answeredFrom, mergeRemoteState, promptOf, remoteAgentFromState, remotePromptFromAsk, Taps } from "../src/bindings.ts";
import { composeWarning } from "../src/compose.ts";

const rex = (o: Partial<RuntimeLink> = {}): RuntimeLink => ({ name: "rex", title: "Rex", connected: true, installed: true, agents: 2, spawn: true, ...o });
const off = { connected: false, error: null };

test("pane ids resolve to Rex and Open label says Open in Rex", () => {
  assert.equal(runtimeOf("block:01a20af7"), "rex");
  assert.equal(runtimeOf(undefined), "rex");
  assert.equal(runtimeTitle("rex"), "Rex");
  assert.equal(runtimeTitle("unexpected"), "Rex");
  assert.equal(paneRuntime({ live: { block: "block:01a2", runtime: "rex", app: "claude-code", state: "idle", rex_session: "s", pane: "p" } }), "Rex");
  assert.equal(paneRuntime({ agent: { app: "codex", host: "local", block: "block:01a2", rex_session: "wheelhouse", pane: "D-1" } }), "Rex");
  assert.equal(paneRuntime(null), "Rex");
  assert.equal(openLabel(null), "Open in Rex");
  assert.equal(openLabel({ agent: { app: "claude-code", host: "local", block: "block:01a2", rex_session: "s", pane: "p" } }), "Open in Rex");
  assert.equal(openLabel(null, "block:01a2"), "Open in Rex");
});

test("new agents open in Rex and followedRuntimes reports Rex", () => {
  assert.equal(spawnRuntime({ runtimes: [rex()] }), "Rex");
  assert.equal(spawnRuntime({}), "Rex");
  assert.equal(followedRuntimes({ runtimes: [rex()] }), "Rex");
  assert.equal(followedRuntimes({ runtimes: [rex({ connected: false })] }), "Rex");
  assert.equal(followedRuntimes({}), "Rex");
  assert.deepEqual(
    orderRuntimes([rex()]).map((r) => r.name),
    ["rex"],
  );
});

test("the footer reports Rex status, lost agents, and missing installs", () => {
  assert.deepEqual(connLine({ rex: off, runtimes: [rex()] }), {
    ok: true,
    text: "Following Rex",
    title: "Following Rex",
  });
  // Rex lost with 3 agents: compact single-line footer with full reason in tooltip.
  const rexLost = connLine({ rex: off, runtimes: [rex({ connected: false, agents: 3, error: "Rex isn't running" })] });
  assert.equal(rexLost.ok, false);
  assert.equal(rexLost.warn, true);
  assert.equal(rexLost.text, "Rex lost · 3 agents");
  assert.equal(rexLost.title, "Rex isn't running · 3 agents (open Settings › Runtime)");
  assert.deepEqual(
    lostRuntimes({ runtimes: [rex({ connected: false, agents: 3, error: "Rex isn't running" })] }),
    [{ name: "rex", title: "Rex", agents: 3, text: "Rex lost · 3 agents", detail: "Rex isn't running · 3 agents" }],
  );
  // Rex lost with 1 agent uses singular "agent".
  const oneLost = connLine({ rex: off, runtimes: [rex({ connected: false, agents: 1, error: "Rex isn't running" })] });
  assert.equal(oneLost.text, "Rex lost · 1 agent");
  assert.equal(oneLost.title, "Rex isn't running · 1 agent (open Settings › Runtime)");
  // Rex down with 0 agents: still flagged.
  const spawnDown = connLine({ rex: off, runtimes: [rex({ connected: false, agents: 0, error: "no server" })] });
  assert.equal(spawnDown.ok, false);
  assert.equal(spawnDown.text, "Rex: no server");
  assert.equal(
    connLine({ rex: off, runtimes: [rex({ connected: false, installed: false, agents: 0 })] }).text,
    "Rex isn't installed",
  );
  // An older hub says only Rex's.
  assert.deepEqual(connLine({ rex: { connected: true } }), { ok: true, text: "Following Rex", title: "Following Rex" });
});

test("a stale pane disables every action and reports the runtime's plain reason", () => {
  const state = {
    runtimes: [rex({ connected: false, agents: 2, error: "Rex isn't running" })],
  };
  const liveBlocked: Live = {
    block: "block:t2",
    runtime: "rex",
    app: "claude-code",
    state: "blocked",
    answerable: true,
    pickable: true,
    steer: true,
    stale: false,
    rex_session: "acme-web",
    pane: "a11y",
  };
  const staleBlocked: Live = { ...liveBlocked, stale: true };
  const staleWorking: Live = { ...liveBlocked, state: "working", stale: true };
  const liveWorking: Live = { ...liveBlocked, state: "working", stale: false };

  assert.equal(staleBadge(liveBlocked), null);
  assert.equal(staleBadge(staleBlocked), "Rex lost");
  assert.equal(staleBadge({ block: "block:1", runtime: "rex", stale: true }), "Rex lost");
  assert.equal(staleReason(state, liveBlocked), null);
  assert.equal(staleReason(state, staleBlocked), "Rex isn't running: actions come back when it does");
  assert.equal(staleAnswerReason(state, liveBlocked), null);
  assert.equal(staleAnswerReason(state, staleBlocked), "Rex isn't running: you can answer once it's back.");

  // Live pane: actions enabled.
  const onBlocked = paneActions(state, liveBlocked);
  assert.equal(onBlocked.canApprove, true);
  assert.equal(onBlocked.canDeny, true);
  assert.equal(onBlocked.canPick, true);
  assert.equal(onBlocked.canSend, true);
  assert.equal(onBlocked.canOpen, true);
  assert.equal(paneActions(state, liveWorking).canSteer, true);

  // Stale pane: Approve, Deny, picker, Send, Send now, and Open all disabled with reason.
  const offBlocked = paneActions(state, staleBlocked);
  assert.equal(offBlocked.stale, true);
  assert.equal(offBlocked.badge, "Rex lost");
  assert.equal(offBlocked.reason, "Rex isn't running: actions come back when it does");
  assert.equal(offBlocked.canApprove, false);
  assert.equal(offBlocked.canDeny, false);
  assert.equal(offBlocked.canPick, false);
  assert.equal(offBlocked.canSend, false);
  assert.equal(offBlocked.canOpen, false);

  const offWorking = paneActions(state, staleWorking);
  assert.equal(offWorking.canSend, false);
  assert.equal(offWorking.canSteer, false);
  assert.equal(offWorking.canOpen, false);

  // Composer @agent instruction targeting a stale pane is blocked with the reason.
  const docket = {
    id: "D-11",
    title: "Fix a11y",
    title_source: "person",
    status: "in_progress" as const,
    protocol: "agent",
    prompts: 1,
    turns: 0,
    notes: 0,
    created_at: "",
    updated_at: "",
    entries: 1,
    head: "",
    short_head: "",
    quick: false,
    live: staleBlocked,
    agents: [
      {
        app: "claude-code",
        host: "local",
        block: "block:t2",
        rex_session: "acme-web",
        pane: "a11y",
        joined_at: "",
        active_at: "",
        on: true,
        runtime: "rex" as const,
        live: staleBlocked,
      },
    ],
  };
  assert.deepEqual(
    composeWarning("@a11y run the tests", docket, (a) => staleReason(state, a.live)),
    { text: "Rex isn't running: actions come back when it does", blocked: true },
  );
  // A plain note isn't blocked by a stale pane.
  assert.equal(
    composeWarning("Just a local note", docket, (a) => staleReason(state, a.live)),
    null,
  );
});

test("multi-option Antigravity prompts propagate options and key remote answer taps per option", () => {
  const opts: PromptOption[] = [
    { n: 1, label: "Yes, run command", kind: "approve" },
    { n: 2, label: "Yes, and always allow in this conversation for commands that start with 'echo hi'", kind: "always_allow" },
    { n: 3, label: "Yes, and always allow for commands that start with 'echo hi' (Persist to settings.json)", kind: "always_allow" },
    { n: 4, label: "No, cancel", kind: "deny" },
  ];
  assert.equal(hasMultiOptions(undefined), false);
  assert.equal(hasMultiOptions([opts[0], opts[3]]), false);
  assert.equal(hasMultiOptions(opts), true);

  const live = effectiveLive({
    live: null,
    remote_live: {
      block: "block:1",
      app: "agy",
      state: "blocked",
      worker: "mbp",
      host: "worker:mbp",
      binding: "b-1",
      run: "r-1",
      alias: "agy",
      generation: 2,
      remote: true,
      prompt: { record: "", updated_at: "2026-12-30T20:00:00Z", kind: "permission", words: "Approve Bash: echo hi", digest: "sha256:abc", options: opts },
    },
  });
  assert.equal(live?.options?.length, 4);
  assert.equal(live?.options?.[1].kind, "always_allow");

  const ask = promptOf({
    kind: "prompt",
    docket: "D-9",
    run: "r-1",
    alias: "agy",
    binding: "b-1",
    generation: 2,
    worker: "mbp",
    prompt: { record: "", updated_at: "2026-12-30T20:00:00Z", kind: "permission", words: "Approve Bash: echo hi", digest: "sha256:abc", options: opts },
    actions: ["approve", "deny"],
  });
  assert.equal(ask?.prompt.options?.length, 4);

  const askFromState = remotePromptFromAsk({
    docket: "D-9",
    what: "blocked",
    kind: "permission",
    msg: "Approve Bash: echo hi",
    app: "agy",
    remote: true,
    binding: "b-1",
    run: "r-1",
    alias: "agy",
    generation: 2,
    worker: "mbp",
    updated_at: "2026-12-30T20:00:00Z",
    prompt_digest: "sha256:abc",
    options: opts,
  });
  assert.equal(askFromState?.prompt.options?.length, 4);

  const fromState = remoteAgentFromState({
    block: "block:1",
    app: "agy",
    state: "blocked",
    worker: "mbp",
    host: "worker:mbp",
    binding: "b-1",
    run: "r-1",
    alias: "agy",
    generation: 2,
    remote: true,
    prompt: { record: "", updated_at: "2026-12-30T20:00:00Z", kind: "permission", words: "Approve Bash: echo hi", digest: "sha256:abc", options: opts },
  });
  assert.equal(fromState.prompt?.options?.length, 4);
  const merged = mergeRemoteState([{ ...fromState, prompt: null }], [
    {
      block: "block:1",
      app: "agy",
      state: "blocked",
      worker: "mbp",
      host: "worker:mbp",
      binding: "b-1",
      run: "r-1",
      alias: "agy",
      generation: 2,
      remote: true,
      prompt: { record: "", updated_at: "2026-12-30T20:00:00Z", kind: "permission", words: "Approve Bash: echo hi", digest: "sha256:abc", options: opts },
    },
  ]);
  assert.equal(merged[0]?.prompt?.options?.length, 4);

  const body = answerBody(ask!, "approve", "nonce-1", opts[1]);
  assert.deepEqual(body, {
    nonce: "nonce-1",
    generation: 2,
    prompt: "sha256:abc",
    choice: "approve",
    option: 2,
    option_label: opts[1].label,
  });

  const confirmed = answeredFrom({ status: 200, etag: null, body: { result: "confirmed", cleared: true } }, ask!, "approve", opts[1]);
  assert.equal(confirmed.result, "confirmed");
  assert.equal(confirmed.headline, `Approved (${opts[1].label})`);

  let seq = 0;
  const taps = new Taps(() => `n-${++seq}`);
  const n1 = taps.tap(ask!, "approve", opts[1]);
  assert.equal(n1, "n-1");
  taps.done();
  assert.equal(taps.again(ask!, "approve", opts[1]), "n-1");
  taps.done();
  assert.equal(taps.again(ask!, "approve", opts[2]), null, "different option cannot replay old nonce");
  assert.equal(taps.tap(ask!, "approve", opts[2]), "n-2");
});
