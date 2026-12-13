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
  promptOf,
  promptWords,
  sendAnswer,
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
import type { Fetcher, Got, WorkerView } from "../src/runs.ts";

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
