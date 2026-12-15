// M2-E phase 2 (docs/fleet-v2.md §9.2, §10.3, M2-B, M2-D): an invite's code
// shown once, drain, undrain and revoke as `wh workers` asks them, a remote
// prompt's answer said honestly with one nonce per tap, a message to a
// remote agent and T11's block, and the runs placed here by another control
// plane.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  answerBody,
  answeredFrom,
  blockedBy,
  deliveredFrom,
  deliveryState,
  pickRemoteAgent,
  promptOf,
  promptWords,
  readDelivery,
  remoteAgents,
  remoteBlockOf,
  remoteInspectorWords,
  remoteLiveIcon,
  remoteNowWords,
  remoteOptionLabel,
  remotePromptAsk,
  remoteSendBody,
  resolveDelivery,
  sendAnswer,
  sendRemote,
  Taps,
  type PromptAsk,
} from "../src/bindings.ts";
import {
  elsewhereWords,
  emptyInvite,
  enrollCommand,
  inviteBody,
  inviteProblem,
  inviteStep,
  inviteWords,
  sendInvite,
  sendWorkerCommand,
  workerActions,
  workerActionView,
  workerCommandBody,
  workerCommandReady,
  workerDoneWords,
  type Invited,
  type InviteStep,
} from "../src/enroll.ts";
import type { Fetcher, Got, RunState, WorkerView } from "../src/runs.ts";

// ---- a fake hub --------------------------------------------------------------

type Call = { path: string; method: string; body: unknown };
function hub(answer: (c: Call) => Got | Promise<Got> | "throw" | "timeout"): { f: Fetcher; calls: Call[] } {
  const calls: Call[] = [];
  const f: Fetcher = async (path, init = {}) => {
    const c = { path, method: init.method ?? "GET", body: init.body };
    calls.push(c);
    const a = await answer(c);
    if (a === "throw") throw new Error("Failed to fetch");
    if (a === "timeout") throw Object.assign(new Error("The operation timed out."), { name: "TimeoutError" });
    return a;
  };
  return { f, calls };
}
const got = (status: number, body: unknown): Got => ({ status, etag: null, body });

const CODE = "whinv1_Zm9vYmFyYmF6cXV4cXV1eGNvcmdlZ3JhdWx0Z2FycGx5d2FsZG8.4f1c2a9be1d84f7aa0c3e6d1b2f49a77";
const INVITED: Invited = {
  invite: "a3c5e7f9a3c5e7f9a3c5e7f9a3c5e7f9",
  code: CODE,
  expires_at: "2026-12-13T18:15:00.000Z",
  control: { id: "c0ffee00c0ffee00c0ffee00c0ffee00", fingerprint: "4f1c2a9be1d84f7aa0c3e6d1b2f49a77", endpoint: "https://studio.tail1.ts.net:7500" },
};

// ---- the invite ---------------------------------------------------------------

test("an invite asks as wh workers invite does: name, projects, roles and how long", () => {
  assert.equal(inviteProblem(emptyInvite()), "Name the worker: the other Mac's name, like mbp.");
  assert.match(inviteProblem({ ...emptyInvite(), label: "mbp pro" }) ?? "", /1 to 40 letters/);
  assert.match(inviteProblem({ ...emptyInvite(), label: "x".repeat(41) }) ?? "", /1 to 40 letters/);
  assert.equal(inviteProblem({ ...emptyInvite(), label: "mbp", roles: [] }), "Pick at least one role it may run.");
  assert.equal(inviteProblem({ ...emptyInvite(), label: "mbp" }), null);
  assert.deepEqual(inviteBody({ label: " mbp ", projects: "captjt/*, acme/api", roles: ["agent", "reviewer"], ttl_s: 3600 }), {
    label: "mbp",
    kind: "host",
    grant: { projects: ["captjt/*", "acme/api"], roles: ["agent", "reviewer"] },
    ttl_s: 3600,
  });
  // No projects named: the grant leaves them out, as the CLI does (the hub's default).
  assert.deepEqual(inviteBody({ ...emptyInvite(), label: "mbp" }).grant, { roles: ["agent"] });
  assert.equal(emptyInvite().ttl_s, 900, "15 minutes, the CLI's default");
});

test("an invite's code is shown once: Done drops it, and opening again starts a new invite", () => {
  let s: InviteStep = { at: "closed" };
  s = inviteStep(s, { e: "open" });
  assert.equal(s.at, "form");
  s = inviteStep(s, { e: "send" });
  assert.equal(s.at, "form");
  assert.equal(s.at === "form" && s.error, "Name the worker: the other Mac's name, like mbp.", "nothing is sent without a name");
  s = inviteStep(s, { e: "edit", ask: { ...emptyInvite(), label: "mbp" } });
  s = inviteStep(s, { e: "send" });
  assert.equal(s.at, "sending");
  s = inviteStep(s, { e: "sent", invited: INVITED });
  assert.equal(s.at, "shown");
  assert.equal(s.at === "shown" && s.invited.code, CODE);
  // Opening again while it shows never hides it unread.
  assert.equal(inviteStep(s, { e: "open" }), s);
  s = inviteStep(s, { e: "copied", ok: false });
  assert.equal(s.at === "shown" && s.copied, "failed", "a clipboard that refuses is said, so it's selected by hand");
  // Done: the code is gone from the flow's state, and a new invite has none.
  s = inviteStep(s, { e: "done" });
  assert.deepEqual(s, { at: "closed" });
  assert.ok(!JSON.stringify(s).includes("whinv1_"));
  const again = inviteStep(s, { e: "open" });
  assert.ok(!JSON.stringify(again).includes("whinv1_"));
  assert.equal(again.at === "form" && again.ask.label, "", "a new invite, not the last one");
  // A late answer for a flow that was closed is dropped, never shown.
  assert.deepEqual(inviteStep({ at: "closed" }, { e: "sent", invited: INVITED }), { at: "closed" });
});

test("the code's words: what to run on the other Mac never holds the code", () => {
  const w = inviteWords("mbp", INVITED);
  assert.equal(w.enroll, "wh worker enroll --server https://studio.tail1.ts.net:7500");
  assert.ok(!w.enroll.includes("whinv1_") && !w.enroll.includes("--code"), "the code never goes in argv (V14b)");
  assert.equal(w.asks, "It asks for the code: paste it there. The code never goes on the command line.");
  assert.match(w.once, /won't be shown again/);
  assert.equal(w.fingerprint, "4f1c2a9be1d84f7aa0c3e6d1b2f49a77");
  assert.equal(w.until, "2026-12-13 18:15:00Z");
  assert.equal(enrollCommand(""), "wh worker enroll --server https://<this Mac>.<tailnet>.ts.net:7500");
});

test("an invite is made once per Invite press, and a refusal is the hub's words", async () => {
  const ok = hub(() => got(201, INVITED));
  const r = await sendInvite(ok.f, { ...emptyInvite(), label: "mbp" });
  assert.deepEqual(r, { ok: true, invited: INVITED });
  assert.equal(ok.calls.length, 1);
  assert.deepEqual(ok.calls[0], { path: "/api/v1/workers/invites", method: "POST", body: { label: "mbp", kind: "host", grant: { roles: ["agent"] }, ttl_s: 900 } });
  const taken = hub(() => got(409, { error: { code: "label_taken", message: "A worker is enrolled as mbp already: pick another name, or revoke it first (wh workers revoke mbp).", retry: "never", correlation: "1" } }));
  assert.deepEqual(await sendInvite(taken.f, { ...emptyInvite(), label: "mbp" }), { ok: false, message: "A worker is enrolled as mbp already: pick another name, or revoke it first (wh workers revoke mbp)." });
  const gone = hub(() => "throw");
  const r2 = await sendInvite(gone.f, { ...emptyInvite(), label: "mbp" });
  assert.equal(r2.ok, false);
  assert.match(!r2.ok ? r2.message : "", /No code came back: make the invite again/);
});

// ---- drain, undrain, revoke -------------------------------------------------------

const MBP: WorkerView = {
  worker: "5f0c2a9be1d84f7aa0c3e6d1b2f49a77",
  label: "mbp",
  kind: "host",
  state: "active",
  enrollment: 2,
  observation: { quality: "current", age_ms: 1200 },
  capacity: { slots_free: 2, slots_total: 4 },
  attempts: [
    { run: "7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c", n: 1 },
    { run: "8d2f6b1cae304f7b9c4d2e1f0a9b8c7d", n: 1 },
  ],
};

test("a worker's actions: none on this hub's own or a revoked one; a clone is only revoked", () => {
  assert.deepEqual(workerActions({ kind: "embedded", state: "active" }), []);
  assert.deepEqual(workerActions({ kind: "host", state: "revoked" }), []);
  assert.deepEqual(workerActions({ kind: "host", state: "active" }), ["drain", "revoke"]);
  assert.deepEqual(workerActions({ kind: "host", state: "draining" }), ["undrain", "revoke"]);
  assert.deepEqual(workerActions({ kind: "host", state: "quarantined" }), ["revoke"]);
  assert.equal(workerDoneWords("mbp", "drain"), "mbp is draining: it gets no new runs.");
  assert.equal(workerDoneWords("mbp", "undrain"), "mbp takes runs again.");
  assert.equal(workerDoneWords("mbp", "revoke"), "mbp is revoked: its key stops working, and its live runs go uncertain until they're settled.");
});

test("revoke asks for a reason and confirmation, and says its live runs go uncertain", () => {
  const v = workerActionView(MBP, "revoke");
  assert.equal(v.label, "Revoke");
  assert.equal(v.ask, "Revoke mbp?");
  assert.equal(v.needsReason, true);
  assert.equal(v.detail, "Its key stops working at once, and it can't come back without a new invite. Its 2 live runs go uncertain until they're settled.");
  assert.match(workerActionView({ ...MBP, attempts: [MBP.attempts[0]] }, "revoke").detail, /Its 1 live run goes uncertain until it's settled\./);
  assert.match(workerActionView({ ...MBP, attempts: [] }, "revoke").detail, /No run is live on it\./);
  assert.equal(workerCommandReady("revoke", ""), false, "no reason, no revoke");
  assert.equal(workerCommandReady("revoke", "   "), false);
  assert.equal(workerCommandReady("revoke", "Sold the Mac"), true);
  assert.equal(workerCommandReady("drain", ""), true, "a drain's reason is optional");
  assert.equal(workerActionView(MBP, "drain").detail, "It gets no new runs. Its 2 live runs go on.");
  assert.deepEqual(workerCommandBody(MBP, "revoke", " Sold the Mac ", "c".repeat(32)), { command_id: "c".repeat(32), action: "revoke", expected_enrollment: 2, reason: "Sold the Mac" });
  assert.deepEqual(workerCommandBody(MBP, "drain", "", "d".repeat(32)).reason, null);
});

test("a worker command names the enrollment seen; a stale one reads the worker again to ask again", async () => {
  const revoked = { ...MBP, state: "revoked" };
  const ok = hub(() => got(200, revoked));
  assert.deepEqual(await sendWorkerCommand(ok.f, MBP, "revoke", "Sold the Mac", "e".repeat(32)), { kind: "done", worker: revoked });
  assert.equal(ok.calls[0].path, `/api/v1/workers/${MBP.worker}/commands`);
  const again = { ...MBP, enrollment: 3 };
  const stale = hub((c) =>
    c.method === "POST"
      ? got(409, { error: { code: "stale_revision", message: "mbp enrolled again since enrollment 2: it's at 3 now. Look again first.", revision: 3 } })
      : got(200, again),
  );
  const s = await sendWorkerCommand(stale.f, MBP, "revoke", "Sold the Mac", "e".repeat(32));
  assert.deepEqual(s, { kind: "stale", message: "mbp enrolled again since enrollment 2: it's at 3 now. Look again first.", worker: again });
  assert.deepEqual(stale.calls.map((c) => c.method), ["POST", "GET"], "asked again, never resent");
  const lost = hub(() => "timeout");
  const u = await sendWorkerCommand(lost.f, MBP, "revoke", "Sold the Mac", "e".repeat(32));
  assert.deepEqual(u, { kind: "unknown", message: "The hub didn't answer in 30 s. It may have gone through: look at mbp again." });
});

// ---- a remote prompt and its answer ------------------------------------------------

const ITEM = {
  docket: "S-61",
  title: "Fix the flaky retry test",
  kind: "prompt",
  run: "7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c",
  alias: "S-61/r1",
  binding: "0b1c2d3e4f5061728394a5b6c7d8e9f0",
  generation: 1,
  worker: "mbp",
  prompt: { record: "perm-2", updated_at: "2026-12-13T10:00:02Z", kind: "permission", words: "Bash: rm -rf build", digest: "sha256:9f2c0d1e" },
  text: "S-61/r1 on mbp asks: Bash: rm -rf build",
  at: "2026-12-13T10:00:02Z",
};
const P = promptOf(ITEM) as PromptAsk;

test("a remote prompt's attention item: only one with all an answer needs is offered", () => {
  assert.ok(P);
  assert.equal(P.worker, "mbp");
  assert.equal(promptWords(P), "Bash: rm -rf build");
  assert.equal(promptOf({ ...ITEM, kind: "quarantined" }), null);
  assert.equal(promptOf({ ...ITEM, binding: null }), null, "no binding: nothing to answer by");
  assert.equal(promptOf({ ...ITEM, generation: null }), null, "no generation: never a guess");
  assert.equal(promptOf({ ...ITEM, prompt: { ...ITEM.prompt, digest: "" } }), null, "no digest: nothing to check the prompt by");
  assert.equal(promptWords({ ...P, prompt: { ...P.prompt, words: "  " } }), "A permission prompt with no words: look at its pane before approving.");
  assert.deepEqual(answerBody(P, "approve", "f".repeat(32)), { nonce: "f".repeat(32), generation: 1, prompt: "sha256:9f2c0d1e", choice: "approve" });
});

test("an answer's four results, each said honestly", async () => {
  const at = (status: number, body: unknown) => answeredFrom(got(status, body), P, "approve");
  assert.deepEqual(at(200, { result: "confirmed", nonce: "n", cleared: true }), { result: "confirmed", cleared: true, headline: "Approved: Bash: rm -rf build", detail: null });
  assert.deepEqual(answeredFrom(got(200, { result: "confirmed", cleared: false }), P, "deny"), {
    result: "confirmed",
    cleared: false,
    headline: "Denied, but the prompt is still showing.",
    detail: "Look at the pane.",
  });
  assert.deepEqual(at(409, { result: "stale", why: "The prompt changed since you saw it, or was answered already. Nothing was sent.", error: { code: "stale_revision", message: "…" } }), {
    result: "stale",
    headline: "It changed: look again.",
    detail: "The prompt changed since you saw it, or was answered already. Nothing was sent.",
  });
  // Unavailable: the hub's own words, e.g. a second tap after an uncertain one.
  const twice = "That prompt was answered from Wheelhouse already, and the key may not have gone in. Answer it in Rex.";
  assert.deepEqual(at(200, { result: "unavailable", why: twice }), { result: "unavailable", headline: twice, detail: null });
  assert.deepEqual(at(200, { result: "unavailable", why: "Wheelhouse doesn't answer Codex's prompts yet. Answer it in Rex." }).headline, "Wheelhouse doesn't answer Codex's prompts yet. Answer it in Rex.");
  assert.deepEqual(at(502, { result: "uncertain", why: "The key's reply was lost.", error: { code: "outcome_unknown", message: "…" } }), {
    result: "uncertain",
    headline: "It may have gone in.",
    detail: "The key's reply was lost. Check again before answering it another way.",
  });
  // Not an answer at all: the hub refused the request, in its words.
  assert.deepEqual(at(404, { error: { code: "not_found", message: "No binding 0b1c2d3e." } }), { result: "error", headline: "No binding 0b1c2d3e.", detail: null });
  // Nothing came back: uncertain, never "failed".
  const t = await sendAnswer(hub(() => "timeout").f, P, "approve", "f".repeat(32));
  assert.deepEqual(t, { result: "uncertain", headline: "It may have gone in.", detail: "The hub didn't answer in 30 s. Check again before answering it another way." });
});

test("one tap is one nonce: a double tap sends once, and Check again sends that tap's nonce", async () => {
  let n = 0;
  const taps = new Taps(() => `nonce-${++n}`);
  const first = taps.tap(P, "approve");
  assert.equal(first, "nonce-1");
  assert.equal(taps.tap(P, "approve"), null, "a second tap while the first is out sends nothing");
  assert.equal(taps.tap(P, "deny"), null);
  assert.equal(taps.again(P, "approve"), null, "nor does Check again");
  taps.done();
  // The same tap again: its own nonce, so the hub answers with the first one's word.
  assert.equal(taps.again(P, "approve"), "nonce-1");
  taps.done();
  assert.equal(taps.again(P, "deny"), null, "another choice is never the same tap");
  assert.equal(taps.again({ ...P, prompt: { ...P.prompt, digest: "sha256:other" } }, "approve"), null, "nor another prompt");
  // A new tap is a new nonce.
  assert.equal(taps.tap(P, "deny"), "nonce-2");
  taps.done();

  // Through the hub: two taps at once make one request; Check again resends that nonce.
  let release: () => void = () => {};
  const slow = new Promise<void>((r) => (release = r));
  const h = hub(async (c) => {
    if (h.calls.length === 1) await slow;
    return c.method === "POST" && h.calls.length === 1 ? got(502, { result: "uncertain", why: "The key's reply was lost." }) : got(200, { result: "confirmed", cleared: true });
  });
  const t2 = new Taps(() => "a".repeat(32));
  const press = async (again = false) => {
    const nonce = again ? t2.again(P, "approve") : t2.tap(P, "approve");
    if (!nonce) return null;
    try {
      return await sendAnswer(h.f, P, "approve", nonce);
    } finally {
      t2.done();
    }
  };
  const [a, b] = [press(), press()];
  release();
  assert.equal((await a)?.result, "uncertain");
  assert.equal(await b, null);
  assert.equal(h.calls.length, 1, "one tap, one request");
  assert.equal((await press(true))?.result, "confirmed");
  assert.deepEqual(
    h.calls.map((c) => (c.body as { nonce: string }).nonce),
    ["a".repeat(32), "a".repeat(32)],
    "Check again is the same tap",
  );
});

// ---- a message to a remote agent, and T11 ---------------------------------------------

const AGENT = { binding: "0b1c2d3e4f5061728394a5b6c7d8e9f0" };
const NONCE = "1".repeat(32);
const BLOCKER = "2".repeat(32);

test("a message to a remote agent: delivered, refused with its reason, unclear, or blocked by an earlier one", () => {
  assert.deepEqual(remoteSendBody(AGENT, "Run the tests", NONCE), { text: "Run the tests", block: AGENT.binding, nonce: NONCE, queue: false });
  assert.deepEqual(deliveredFrom(got(200, { ok: true, delivery: NONCE, binding: AGENT.binding }), AGENT, NONCE), { kind: "delivered", delivery: NONCE });
  assert.deepEqual(deliveredFrom(got(409, { error: "Its agent is in a turn. Send it again when the turn ends. Nothing was typed." }), AGENT, NONCE), {
    kind: "refused",
    words: "Its agent is in a turn. Send it again when the turn ends. Nothing was typed.",
  });
  const maybe = "The paste's reply was lost. It may have gone in: look at the pane. More messages to it wait until you resolve this one.";
  assert.deepEqual(deliveredFrom(got(502, { error: maybe }), AGENT, NONCE), { kind: "unclear", words: maybe, binding: AGENT.binding, delivery: NONCE });
  const t11 = `The last message to S-61/r1 (${BLOCKER}) may have gone in. Look at its pane, then resolve that one before typing more. Nothing was sent.`;
  assert.deepEqual(deliveredFrom(got(409, { error: t11 }), AGENT, NONCE), { kind: "blocked", words: t11, binding: AGENT.binding, delivery: BLOCKER });
  assert.equal(blockedBy(`The last message to S-61/r1 (${BLOCKER}) is still being typed. Look at its pane…`), BLOCKER);
  assert.equal(blockedBy("Its agent is in a turn."), null);
  assert.deepEqual(deliveredFrom(got(503, { error: "mbp isn't linked now: nothing is kept for later." }), AGENT, NONCE), { kind: "refused", words: "mbp isn't linked now: nothing is kept for later." });
});

test("nothing back from a send blocks too: it may have gone in", async () => {
  const r = await sendRemote(hub(() => "timeout").f, "S-61", { ...AGENT, run: "r", alias: "S-61/r1", generation: 1, worker: "mbp", ready: true, why: null }, "Run the tests", NONCE);
  assert.deepEqual(r, { kind: "unclear", words: "The hub didn't answer in 30 s. It may have gone in: look at the pane.", binding: AGENT.binding, delivery: NONCE });
});

test("an unclear delivery's state, and resolving it", async () => {
  assert.deepEqual(deliveryState("uncertain"), { words: "It may have gone in.", blocks: true });
  assert.deepEqual(deliveryState("expired"), { words: "Its Mac didn't take it in time, and may still type it.", blocks: true });
  assert.deepEqual(deliveryState("delivered"), { words: "It went in.", blocks: false });
  assert.equal(deliveryState("queued").blocks, true);
  assert.equal(deliveryState("resolved").blocks, false);
  const read = await readDelivery(hub(() => got(200, { delivery: BLOCKER, binding: AGENT.binding, generation: 1, kind: "message", state: "delivered" })).f, AGENT.binding, BLOCKER);
  assert.deepEqual(read, { state: "delivered", words: "It went in.", blocks: false });
  assert.deepEqual(await readDelivery(hub(() => got(404, { error: { code: "not_found", message: "No delivery" } })).f, AGENT.binding, BLOCKER), {
    state: "missing",
    words: "The hub has no such message: nothing of it was typed.",
    blocks: false,
  });
  const h = hub(() => got(200, { delivery: BLOCKER, state: "resolved", note: "Its Mac has it already and hasn't said how it went, so it may still type it. Look at the pane." }));
  assert.deepEqual(await resolveDelivery(h.f, AGENT.binding, BLOCKER), { ok: true, note: "Its Mac has it already and hasn't said how it went, so it may still type it. Look at the pane." });
  assert.deepEqual(h.calls[0], { path: `/api/v1/bindings/${AGENT.binding}/deliveries/${BLOCKER}/resolve`, method: "POST", body: {} });
  assert.deepEqual(await resolveDelivery(hub(() => got(200, { delivery: BLOCKER, state: "resolved" })).f, AGENT.binding, BLOCKER), { ok: true, note: null });
  // Its word came meanwhile: nothing left to resolve, and nothing blocks.
  const settled = await resolveDelivery(hub(() => got(409, { error: { code: "invalid_state", message: "That delivery is delivered: there's nothing to resolve." } })).f, AGENT.binding, BLOCKER);
  assert.deepEqual(settled, { ok: true, note: "That delivery is delivered: there's nothing to resolve." });
  assert.deepEqual(await resolveDelivery(hub(() => "throw").f, AGENT.binding, BLOCKER), { ok: false, words: "Failed to fetch. Try again." });
});

test("a docket's remote agents: only a live run bound on a worker that isn't this hub's own", () => {
  const run = (over: Partial<RunState>, a: Record<string, unknown>): RunState =>
    ({
      run: "7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c",
      alias: "S-61/r1",
      docket: "S-61",
      role: { kind: "agent" },
      desired: "run",
      status: "running",
      revision: 4,
      current: 1,
      created_at: "",
      updated_at: "",
      attempts: [{ attempt: { run: "7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c", n: 1 }, alias: "S-61/r1.1", worker_label: "mbp", phase: "running", observation: { quality: "current", age_ms: 0 }, revision: 4, created_at: "", ...a }],
      ...over,
    }) as RunState;
  const bound = { worker: MBP.worker, binding: { binding: AGENT.binding, generation: 2, state: "live", block: "block:1" } };
  const workers = [{ worker: MBP.worker, kind: "host", label: "mbp" }, { worker: "e".repeat(32), kind: "embedded", label: "this-mac" }];
  assert.deepEqual(remoteAgents([run({}, bound)], workers), [
    { run: "7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c", alias: "S-61/r1", binding: AGENT.binding, generation: 2, worker: "mbp", block: "block:1", ready: true, why: null },
  ]);
  assert.deepEqual(remoteAgents([run({}, { ...bound, worker: "e".repeat(32) })], workers), [], "this hub's own worker: the docket's own path");
  assert.deepEqual(remoteAgents([run({}, bound)], null), [], "workers not read yet: never taken for remote");
  assert.deepEqual(remoteAgents([run({ status: "ended" }, bound)], workers), []);
  assert.deepEqual(remoteAgents([run({}, { ...bound, binding: { ...bound.binding, state: "released" } })], workers), []);
  const starting = remoteAgents([run({ status: "starting" }, { ...bound, phase: "starting" })], workers)[0];
  assert.deepEqual([starting.ready, starting.why], [false, "S-61/r1 on mbp is starting: it takes no messages now"]);
  const opening = remoteAgents([run({}, { ...bound, binding: { ...bound.binding, state: "pending" } })], workers)[0];
  assert.deepEqual([opening.ready, opening.why], [false, "S-61/r1 on mbp is still opening its pane: it takes no messages yet"]);
  const unsure = remoteAgents([run({ status: "uncertain" }, { ...bound, phase: "unknown" })], workers)[0];
  assert.equal(unsure.why, "S-61/r1 on mbp is uncertain: it takes no messages now");
});

// ---- the runs another control plane placed here --------------------------------------

test("a run placed here by another control plane, as wh run ls lists it", () => {
  assert.deepEqual(
    elsewhereWords({ control: "c".repeat(32), name: "studio", endpoint: "http://127.0.0.1:7500", run: "6f8a0c2e1b2c3d4e5f60718293a4b5c6", attempt: 1, pane: "S-61", block: "block:9", state: "running", since: "2026-12-13T10:00:00Z" }),
    { id: "6f8a0c2e.1", state: "running", on: "on studio", pane: "pane S-61" },
  );
  assert.equal(elsewhereWords({ control: "c", name: "", run: "6f8a0c2e1b2c", attempt: 2, state: "starting" }).on, "on another control plane");
});

test("a remote agent's prompt counts as waiting on you, in the badge too", async () => {
  const { hasUrgent, needsYouCount, remotePrompts } = await import("../src/keymap.ts");
  const state = { dockets: [], messages: [], attention: [ITEM, { ...ITEM, kind: "quarantined" }] };
  assert.equal(remotePrompts(state), 1);
  assert.equal(needsYouCount(state, Date.now(), {}), 1);
  assert.equal(hasUrgent(state, Date.now(), {}), true);
  assert.equal(needsYouCount({ dockets: [], messages: [] }, Date.now(), {}), 0, "no attention: as before");
});

test("the block's words add only what its headline doesn't say", async () => {
  const { blockWords } = await import("../src/bindings.ts");
  const maybe = "The paste's reply was lost. It may have gone in: look at the pane. More messages to it wait until you resolve this one.";
  assert.equal(blockWords({ kind: "unclear", words: maybe, binding: AGENT.binding, delivery: NONCE }), "Why: The paste's reply was lost.");
  assert.equal(blockWords({ kind: "unclear", words: "The hub didn't answer in 30 s. It may have gone in: look at the pane.", binding: AGENT.binding, delivery: NONCE }), "Why: The hub didn't answer in 30 s.");
  assert.equal(blockWords({ kind: "unclear", words: "Something else.", binding: AGENT.binding, delivery: NONCE }), "Something else.");
  assert.equal(blockWords({ kind: "blocked", words: `The last message to S-61/r1 (${BLOCKER}) may have gone in. …`, binding: AGENT.binding, delivery: BLOCKER }), "Nothing was sent just now: that one comes first.");
});

// ---- M2-finish: structured T11 block, control::live state/prompt, and remote agent picker ----

test("T11's block reads structured delivery and binding first, falling back to word parsing for old hubs", () => {
  const OTHER_BINDING = "9".repeat(32);
  // Structured 502 from send (does not depend on nonce or words).
  assert.deepEqual(
    deliveredFrom(got(502, { error: "Lost reply. It may have gone in.", delivery: BLOCKER, binding: OTHER_BINDING }), AGENT, NONCE),
    { kind: "unclear", words: "Lost reply. It may have gone in.", binding: OTHER_BINDING, delivery: BLOCKER },
  );
  // Structured 409 from send (even if words carry no 32-hex ID).
  assert.deepEqual(
    deliveredFrom(got(409, { error: "Resolve the earlier message first.", delivery: BLOCKER, binding: OTHER_BINDING }), AGENT, NONCE),
    { kind: "blocked", words: "Resolve the earlier message first.", binding: OTHER_BINDING, delivery: BLOCKER },
  );
  // Structured 409 ApiError from deliver_in.
  assert.deepEqual(
    deliveredFrom(
      got(409, { error: { code: "invalid_state", message: "Earlier message pending.", delivery: BLOCKER, binding: OTHER_BINDING } }),
      AGENT,
      NONCE,
    ),
    { kind: "blocked", words: "Earlier message pending.", binding: OTHER_BINDING, delivery: BLOCKER },
  );
  // Old-hub fallback: no structured delivery, ID parsed from words.
  const legacy = `The last message to S-61/r1 (${BLOCKER}) may have gone in. Look at its pane.`;
  assert.deepEqual(deliveredFrom(got(409, { error: legacy }), AGENT, NONCE), {
    kind: "blocked",
    words: legacy,
    binding: AGENT.binding,
    delivery: BLOCKER,
  });
});

test("remoteAgents carries control::live state, prompt, and binding.blocked_by for the Chat and inspector", () => {
  const workers = [{ worker: MBP.worker, kind: "host", label: "mbp" }];
  const runWithLive: RunState = {
    run: "7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c",
    alias: "S-61/r1",
    docket: "S-61",
    role: { kind: "agent" },
    desired: "run",
    status: "running",
    revision: 4,
    current: 1,
    created_at: "",
    updated_at: "",
    live: { state: "working", prompt: null },
    attempts: [
      {
        attempt: { run: "7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c", n: 1 },
        alias: "S-61/r1.1",
        worker: MBP.worker,
        worker_label: "mbp",
        phase: "running",
        observation: { quality: "current", age_ms: 0 },
        revision: 4,
        created_at: "",
        binding: {
          binding: AGENT.binding,
          generation: 1,
          state: "live",
          block: "block:1",
          blocked_by: { delivery: BLOCKER, state: "uncertain" },
        },
      },
    ],
  };
  const [ra] = remoteAgents([runWithLive], workers);
  assert.equal(ra.liveState, "working");
  assert.equal(ra.prompt, null);
  assert.deepEqual(ra.blockedBy, { delivery: BLOCKER, state: "uncertain" });
  assert.equal(remoteLiveIcon(ra), "working");
  assert.equal(remoteInspectorWords(ra), "Working on mbp");
  assert.match(remoteNowWords(ra), /S-61\/r1 on mbp is working/);
  assert.deepEqual(remoteBlockOf(ra), {
    binding: AGENT.binding,
    delivery: BLOCKER,
    alias: "S-61/r1",
    worker: "mbp",
    words: "It may have gone in.",
  });

  // Idle state.
  const [idle] = remoteAgents([{ ...runWithLive, live: { state: "idle", prompt: null } }], workers);
  assert.equal(remoteLiveIcon(idle), "idle");
  assert.equal(remoteInspectorWords(idle), "Idle on mbp");
  assert.match(remoteNowWords(idle), /S-61\/r1 on mbp is idle/);

  // Blocked with a live permission prompt.
  const [blocked] = remoteAgents([{ ...runWithLive, live: { state: "blocked", prompt: ITEM.prompt } }], workers);
  assert.equal(remoteLiveIcon(blocked), "blocked");
  assert.equal(remoteInspectorWords(blocked), "Waiting on mbp");
  assert.match(remoteNowWords(blocked), /waiting on a permission prompt/);
  const ask = remotePromptAsk("S-61", blocked);
  assert.equal(ask?.prompt.digest, ITEM.prompt.digest);
  assert.equal(ask?.binding, AGENT.binding);
});

test("several remote agents on one docket: picker chooses the selected binding or falls back to the first ready one", () => {
  const a1 = { run: "r1", alias: "S-61/r1", binding: "a".repeat(32), generation: 1, worker: "mbp", ready: false, why: "starting", liveState: null };
  const a2 = { run: "r2", alias: "S-61/r2", binding: "b".repeat(32), generation: 1, worker: "mini", ready: true, why: null, liveState: "idle" };
  const a3 = { run: "r3", alias: "S-61/r3", binding: "c".repeat(32), generation: 1, worker: "air", ready: true, why: null, liveState: "working" };
  assert.equal(pickRemoteAgent([a1, a2, a3], null)?.binding, a2.binding, "default is first ready one");
  assert.equal(pickRemoteAgent([a1, a2, a3], a3.binding)?.binding, a3.binding, "chosen binding wins");
  assert.equal(pickRemoteAgent([a1, a2, a3], a1.binding)?.binding, a1.binding, "explicitly chosen unready one stays selected");
  assert.equal(pickRemoteAgent([a1, a2, a3], "d".repeat(32))?.binding, a2.binding, "missing binding falls back to first ready");
  assert.equal(remoteOptionLabel(a1), "S-61/r1 · mbp · not ready");
  assert.equal(remoteOptionLabel(a2), "S-61/r2 · mini · idle");
  assert.equal(remoteOptionLabel(a3), "S-61/r3 · air · working");
});

// ---- Round 2 (r1-S1, r1-S4, r1-S5, r1-N3, r1-N4, r1-N5) ----

test("r1-S1 & r1-S4: unreachable worker prefers observation and hides actions; blocked wording follows kind", () => {
  const workers = [{ worker: MBP.worker, kind: "host", label: "mbp" }];
  const since = "2026-12-14T19:00:00Z";
  const baseRun: RunState = {
    run: "7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c",
    alias: "S-61/r1",
    docket: "S-61",
    role: { kind: "agent" },
    desired: "run",
    status: "running",
    revision: 4,
    current: 1,
    created_at: "",
    updated_at: "",
    live: { state: "blocked", prompt: ITEM.prompt, seen: { quality: "unreachable", since } },
    attempts: [
      {
        attempt: { run: "7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c", n: 1 },
        alias: "S-61/r1.1",
        worker: MBP.worker,
        worker_label: "mbp",
        phase: "running",
        observation: { quality: "unreachable", since },
        revision: 4,
        created_at: "",
        binding: { binding: AGENT.binding, generation: 1, state: "live", block: "block:1" },
      },
    ],
  };
  const [unreach] = remoteAgents([baseRun], workers);
  assert.equal(unreach.ready, false, "unreachable remote agent is not ready");
  assert.match(remoteNowWords(unreach), /^Not heard from mbp/);
  assert.match(remoteInspectorWords(unreach), /^Not heard from mbp/);
  assert.equal(remotePromptAsk("S-61", unreach), null, "unreachable remote agent offers no prompt actions");
  assert.equal(promptOf({ ...ITEM, actions: [] }), null, "attention item with empty actions offers no prompt actions");

  // S4: Chat line worded by kind (question vs blocked without prompt vs permission).
  const [question] = remoteAgents(
    [{ ...baseRun, live: { state: "blocked", prompt: { ...ITEM.prompt, kind: "question" } }, attempts: [{ ...baseRun.attempts![0], observation: { quality: "current", age_ms: 0 } }] }],
    workers,
  );
  assert.match(remoteNowWords(question), /has a question: answer it in its pane/);

  const [noPrompt] = remoteAgents(
    [{ ...baseRun, live: { state: "blocked", prompt: null }, attempts: [{ ...baseRun.attempts![0], observation: { quality: "current", age_ms: 0 } }] }],
    workers,
  );
  assert.equal(remoteNowWords(noPrompt), "S-61/r1 on mbp is waiting: answer it in its pane");
});

test("r1-S5: shouldReloadRemote ignores unrelated events and reloads on this docket or its runs", async () => {
  const { shouldReloadRemote } = await import("../src/bindings.ts");
  const { emptyChange } = await import("../src/follow.ts");
  const runIds = new Set(["r1", "r2"]);

  assert.equal(shouldReloadRemote({ ...emptyChange(), live: true }, "S-61", runIds), false, "unscoped live event does not fan out");
  assert.equal(shouldReloadRemote({ ...emptyChange(), dockets: new Set(["S-99"]) }, "S-61", runIds), false, "other docket ignored");
  assert.equal(
    shouldReloadRemote({ ...emptyChange(), runs: new Map([["r9", { docket: "S-99", revision: 2 }]]) }, "S-61", runIds),
    false,
    "other run ignored",
  );
  assert.equal(shouldReloadRemote({ ...emptyChange(), changesSeq: 42 }, "S-61", runIds), false, "global changes seq does not fan out");
  assert.equal(shouldReloadRemote({ ...emptyChange(), dockets: new Set(["S-61"]) }, "S-61", runIds), true, "docket-scoped live or docket event reloads");
  assert.equal(shouldReloadRemote({ ...emptyChange(), runs: new Map([["r2", { docket: "S-61", revision: 3 }]]) }, "S-61", runIds), true, "run event for this docket reloads");
  assert.equal(shouldReloadRemote({ ...emptyChange(), all: true }, "S-61", runIds), true, "reconnect reloads");
  assert.equal(shouldReloadRemote({ ...emptyChange(), refresh: true }, "S-61", runIds), true, "manual refresh reloads");
});

test("r1-N3: mostUrgentRemoteAgent ranks blocked over working over idle; remoteForAgent matches by binding or block", async () => {
  const { mostUrgentRemoteAgent, remoteForAgent } = await import("../src/bindings.ts");
  const idle = { run: "r1", alias: "S-61/r1", binding: "a".repeat(32), generation: 1, worker: "mbp", block: "block:1", ready: true, why: null, liveState: "idle" };
  const working = { run: "r2", alias: "S-61/r2", binding: "b".repeat(32), generation: 1, worker: "mbp", block: "block:2", ready: true, why: null, liveState: "working" };
  const blocked = { run: "r3", alias: "S-61/r3", binding: "c".repeat(32), generation: 1, worker: "mbp", block: "block:3", ready: true, why: null, liveState: "blocked" };

  assert.equal(mostUrgentRemoteAgent([idle, working])?.binding, working.binding, "working beats idle");
  assert.equal(mostUrgentRemoteAgent([idle, working, blocked])?.binding, blocked.binding, "blocked beats working and idle");

  // Two agents on the same worker ("mbp"): match by exact block or binding, never by worker label alone.
  assert.equal(remoteForAgent({ host: "worker:mbp", block: "block:2", live: null }, [idle, working])?.binding, working.binding);
  assert.equal(remoteForAgent({ host: "worker:mbp", block: idle.binding, live: null }, [working, idle])?.binding, idle.binding);
  assert.equal(remoteForAgent({ host: "worker:mbp", block: "block:999", live: null }, [idle, working]), undefined, "never guesses by worker label");
});

test("r1-N4: resolveChatTarget tests local: and remote: keys and never silently falls back to local when picked remote disappears", async () => {
  const { resolveChatTarget } = await import("../src/bindings.ts");
  const local = [{ block: "block:local-1" }, { block: "block:local-2" }];
  const r1 = { run: "r1", alias: "S-61/r1", binding: "a".repeat(32), generation: 1, worker: "mbp", ready: true, why: null, liveState: "idle" };
  const r2 = { run: "r2", alias: "S-61/r2", binding: "b".repeat(32), generation: 1, worker: "mini", ready: true, why: null, liveState: "working" };

  assert.deepEqual(resolveChatTarget(local, [r1], null), { kind: "local", agent: local[0], key: "local:block:local-1" });
  assert.deepEqual(resolveChatTarget(local, [r1, r2], "local:block:local-2"), { kind: "local", agent: local[1], key: "local:block:local-2" });
  assert.deepEqual(resolveChatTarget(local, [r1, r2], `remote:${r2.binding}`), { kind: "remote", agent: r2, key: `remote:${r2.binding}` });
  // Picked remote binding went away while local agents are still live -> must return "gone", never fall back to local[0]!
  assert.deepEqual(resolveChatTarget(local, [r1], `remote:${r2.binding}`), { kind: "gone", key: `remote:${r2.binding}`, was: "remote" });
  // Picked local agent went away while remote agents are still live -> "gone", never silently switches.
  assert.deepEqual(resolveChatTarget([local[0]], [r1], "local:block:local-2"), { kind: "gone", key: "local:block:local-2", was: "local" });
  assert.deepEqual(resolveChatTarget([], [r1, r2], null), { kind: "remote", agent: r1, key: `remote:${r1.binding}` });
});

test("r1-N5: runDetailPrompts shows actions only when reachable and answerable (same rule as S1 and S4)", async () => {
  const { runDetailPrompts } = await import("../src/bindings.ts");
  const baseRun: RunState = {
    run: "7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c",
    alias: "S-61/r1",
    docket: "S-61",
    role: { kind: "agent" },
    desired: "run",
    status: "running",
    revision: 4,
    current: 1,
    created_at: "",
    updated_at: "",
    live: { state: "blocked", prompt: ITEM.prompt, seen: { quality: "current", age_ms: 0 } },
    attempts: [
      {
        attempt: { run: "7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c", n: 1 },
        alias: "S-61/r1.1",
        worker: MBP.worker,
        worker_label: "mbp",
        phase: "running",
        observation: { quality: "current", age_ms: 0 },
        revision: 4,
        created_at: "",
        binding: { binding: AGENT.binding, generation: 1, state: "live", block: "block:1" },
      },
    ],
  };

  // Reachable + answerable prompt -> answerable PromptAsk.
  const ok = runDetailPrompts(baseRun, []);
  assert.equal(ok.asks.length, 1);
  assert.equal(ok.notices.length, 0);

  // Unreachable worker -> read-only notice, no answerable PromptAsk.
  const unreach = runDetailPrompts(
    { ...baseRun, live: { ...baseRun.live!, seen: { quality: "unreachable", since: "2026-12-14T19:00:00Z" } } },
    [],
  );
  assert.equal(unreach.asks.length, 0);
  assert.equal(unreach.notices.length, 1);
  assert.match(unreach.notices[0], /Not heard from mbp/);

  // Blocked without answerable prompt (S4) -> read-only notice, no answerable PromptAsk.
  const noPrompt = runDetailPrompts({ ...baseRun, live: { state: "blocked", prompt: null, seen: { quality: "current", age_ms: 0 } } }, []);
  assert.equal(noPrompt.asks.length, 0);
  assert.equal(noPrompt.notices.length, 1);
  assert.match(noPrompt.notices[0], /answer it in its pane/);

  // Attention item with actions: [] overrides fallback -> read-only notice, no actions.
  const attNoAct = runDetailPrompts(baseRun, [{ ...ITEM, run: baseRun.run, binding: AGENT.binding, actions: [], text: "S-61/r1 on mbp asks: Bash: ls · last heard 2m ago" }]);
  assert.equal(attNoAct.asks.length, 0);
  assert.equal(attNoAct.notices.length, 1);
  assert.match(attNoAct.notices[0], /last heard 2m ago/);
});
