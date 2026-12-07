// Runtimes as the apps show them (src/runtime/): which one a pane is in,
// where new agents open, stale panes, disabled actions, and the footer's line.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  connLine,
  followedRuntimes,
  lostRuntimes,
  openLabel,
  orderRuntimes,
  paneActions,
  paneRuntime,
  runtimeOf,
  spawnRuntime,
  staleAnswerReason,
  staleBadge,
  staleReason,
  type Live,
  type RuntimeLink,
} from "../src/api.ts";
import { composeWarning } from "../src/compose.ts";

const rex = (o: Partial<RuntimeLink> = {}): RuntimeLink => ({ name: "rex", title: "Rex", connected: true, installed: true, agents: 2, spawn: true, ...o });
const herdr = (o: Partial<RuntimeLink> = {}): RuntimeLink => ({ name: "herdr", title: "Herdr", connected: true, installed: true, agents: 1, spawn: false, ...o });
const off = { connected: false, error: null };

test("a pane id names its runtime and Open label follows the pane, falling back to Herdr", () => {
  assert.equal(runtimeOf("block:01a20af7"), "rex");
  assert.equal(runtimeOf("herdr:t2h"), "herdr");
  assert.equal(runtimeOf(undefined), "herdr");
  assert.equal(paneRuntime({ agent: { app: "codex", host: "local", block: "herdr:t2h", rex_session: "wheelhouse", pane: "D-1" } }), "Herdr");
  assert.equal(paneRuntime({ live: { block: "herdr:t2h", runtime: "herdr", app: "codex", state: "idle", rex_session: "s", pane: "p" } }), "Herdr");
  assert.equal(paneRuntime({ live: { block: "block:01a2", runtime: "rex", app: "claude-code", state: "idle", rex_session: "s", pane: "p" } }), "Rex");
  assert.equal(paneRuntime(null), "Herdr");
  assert.equal(openLabel(null), "Open in Herdr");
  assert.equal(openLabel({ agent: { app: "claude-code", host: "local", block: "block:01a2", rex_session: "s", pane: "p" } }), "Open in Rex");
  assert.equal(openLabel({ agent: { app: "claude-code", host: "local", block: "herdr:t1", rex_session: "s", pane: "p" } }), "Open in Herdr");
  assert.equal(openLabel(null, "block:01a2"), "Open in Rex");
  assert.equal(openLabel(null, "herdr:t9"), "Open in Herdr");
});

test("new agents open where the hub says, Herdr first and as fallback", () => {
  assert.equal(spawnRuntime({ runtimes: [rex({ spawn: false }), herdr({ spawn: true })] }), "Herdr");
  assert.equal(spawnRuntime({}), "Herdr");
  assert.equal(followedRuntimes({ runtimes: [rex(), herdr()] }), "Herdr and Rex");
  assert.equal(followedRuntimes({ runtimes: [rex(), herdr({ connected: false })] }), "Rex");
  assert.deepEqual(
    orderRuntimes([rex(), herdr()]).map((r) => r.name),
    ["herdr", "rex"],
  );
});

test("the footer lists every lost runtime with its agents, and stays calm about uninstalled ones", () => {
  assert.deepEqual(connLine({ rex: off, runtimes: [rex(), herdr()] }), { ok: true, text: "Herdr · Rex", title: "Following Herdr and Rex" });
  assert.deepEqual(connLine({ rex: off, runtimes: [rex(), herdr({ connected: false, installed: false, agents: 0 })] }), {
    ok: true,
    text: "Following Rex",
    title: "Following Rex",
  });
  // Herdr installed and disconnected, with 0 agents, while new agents open in Rex: still fine.
  assert.equal(connLine({ rex: off, runtimes: [rex(), herdr({ connected: false, agents: 0 })] }).ok, true);
  // Herdr lost with 3 agents, even though Rex is the spawn runtime: compact single-line footer with full reason in tooltip.
  const herdrLost = connLine({ rex: off, runtimes: [rex(), herdr({ connected: false, agents: 3, error: "Herdr isn't running" })] });
  assert.equal(herdrLost.ok, false);
  assert.equal(herdrLost.warn, true);
  assert.equal(herdrLost.text, "Herdr lost · 3 agents");
  assert.equal(herdrLost.title, "Herdr isn't running · 3 agents (open Settings › Runtime)");
  assert.deepEqual(
    lostRuntimes({ runtimes: [rex(), herdr({ connected: false, agents: 3, error: "Herdr isn't running" })] }),
    [{ name: "herdr", title: "Herdr", agents: 3, text: "Herdr lost · 3 agents", detail: "Herdr isn't running · 3 agents" }],
  );
  // Both lost with agents: names both, Herdr first.
  const bothLost = connLine({
    rex: off,
    runtimes: [rex({ connected: false, agents: 2, error: "Rex isn't running" }), herdr({ connected: false, agents: 1, error: "Herdr isn't running" })],
  });
  assert.equal(bothLost.ok, false);
  assert.equal(bothLost.text, "Herdr lost · 1 agent; Rex lost · 2 agents");
  assert.equal(bothLost.title, "Herdr isn't running · 1 agent; Rex isn't running · 2 agents (open Settings › Runtime)");
  // Spawn runtime down with 0 agents: still flagged.
  const spawnDown = connLine({ rex: off, runtimes: [rex({ connected: false, agents: 0, error: "no server" }), herdr()] });
  assert.equal(spawnDown.ok, false);
  assert.equal(spawnDown.text, "Rex: no server");
  assert.equal(
    connLine({ rex: off, runtimes: [rex({ connected: false, installed: false, agents: 0 }), herdr({ connected: false, installed: false, agents: 0 })] }).text,
    "Rex isn't installed",
  );
  // An older hub says only Rex's.
  assert.deepEqual(connLine({ rex: { connected: true } }), { ok: true, text: "Following Rex", title: "Following Rex" });
});

test("a stale pane disables every action and reports the runtime's plain reason", () => {
  const state = {
    runtimes: [rex(), herdr({ connected: false, agents: 2, error: "Herdr isn't running" })],
  };
  const liveBlocked: Live = {
    block: "herdr:t2",
    runtime: "herdr",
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
  assert.equal(staleBadge(staleBlocked), "Herdr lost");
  assert.equal(staleBadge({ block: "block:1", runtime: "rex", stale: true }), "Rex lost");
  assert.equal(staleReason(state, liveBlocked), null);
  assert.equal(staleReason(state, staleBlocked), "Herdr isn't running: actions come back when it does");
  assert.equal(staleAnswerReason(state, liveBlocked), null);
  assert.equal(staleAnswerReason(state, staleBlocked), "Herdr isn't running: you can answer once it's back.");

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
  assert.equal(offBlocked.badge, "Herdr lost");
  assert.equal(offBlocked.reason, "Herdr isn't running: actions come back when it does");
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
        block: "herdr:t2",
        rex_session: "acme-web",
        pane: "a11y",
        joined_at: "",
        active_at: "",
        on: true,
        runtime: "herdr" as const,
        live: staleBlocked,
      },
    ],
  };
  assert.deepEqual(
    composeWarning("@a11y run the tests", docket, (a) => staleReason(state, a.live)),
    { text: "Herdr isn't running: actions come back when it does", blocked: true },
  );
  // A plain note isn't blocked by a stale pane.
  assert.equal(
    composeWarning("Just a local note", docket, (a) => staleReason(state, a.live)),
    null,
  );
});
