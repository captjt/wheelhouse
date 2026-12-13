// A run's agent on another Mac, reached by its binding (docs/fleet-v2.md
// §9.2's binding rows, §10.6, M2-D): its permission prompt answered from
// here, once per tap; and what's typed to it from a docket's Chat, with the
// T11 block when a message may have gone in. Pure: no React, no fetch.
import { currentAttempt, errorOf, newCommandId, statusWord, type Fetcher, type Got, type RunState, type WorkerView } from "./runs.ts";

// ---- which of a docket's agents run on another Mac ----

/** A live run's agent that another Mac's worker drives: typed to and answered by its binding. */
export type RemoteAgent = {
  run: string;
  alias: string;
  binding: string;
  generation: number;
  /** The worker's label: `mbp`. */
  worker: string;
  /** It takes a message now: running, its binding live. */
  ready: boolean;
  /** Why not, when it doesn't: `S-61/r1 on mbp is uncertain: it takes no messages now`. */
  why: string | null;
};

/**
 * A docket's live runs whose current attempt is bound on a worker that
 * isn't this hub's own (`kind` other than `embedded`). With the workers not
 * read yet, none: a local agent is never taken for a remote one.
 */
export function remoteAgents(runs: RunState[] | undefined, workers: Pick<WorkerView, "worker" | "kind" | "label">[] | null | undefined): RemoteAgent[] {
  if (!runs || !workers) return [];
  const out: RemoteAgent[] = [];
  for (const r of runs) {
    if (r.status === "ended") continue;
    const a = currentAttempt(r);
    const b = a?.binding;
    if (!a || !b?.binding || b.state === "released") continue;
    const w = workers.find((x) => x.worker === a.worker);
    if (!w || w.kind === "embedded") continue;
    const ready = a.phase === "running" && b.state === "live";
    const worker = w.label || a.worker_label;
    const why = ready ? null : a.phase !== "running" ? `${r.alias} on ${worker} is ${statusWord(r)}: it takes no messages now` : `${r.alias} on ${worker} is still opening its pane: it takes no messages yet`;
    out.push({ run: r.run, alias: r.alias, binding: b.binding, generation: b.generation ?? 1, worker, ready, why });
  }
  return out;
}

// ---- a remote prompt (Lines for others: the attention item that carries it) ----

/** What the person saw: the prompt as Rex's record had it on the worker, and its digest (`approve::digest_of`). */
export type PromptSeen = { record: string; updated_at: string; kind?: string | null; words?: string | null; digest: string };

/**
 * A remote binding's permission prompt, as the web needs it: an attention
 * item of kind `prompt` (proposed in the report, Lines for others), with
 * its run, binding, generation and the prompt as seen.
 */
export type PromptAsk = { docket: string; run: string; alias: string; binding: string; generation: number; worker: string; prompt: PromptSeen; at: string | null };

type AttentionLike = {
  kind: string;
  docket?: string | null;
  run?: string | null;
  alias?: string | null;
  binding?: string | null;
  generation?: number | null;
  worker?: string | null;
  prompt?: Partial<PromptSeen> | null;
  at?: string | null;
};

/** The prompt an attention item carries, when it has all an answer needs; else null (never a guess). */
export function promptOf(a: AttentionLike): PromptAsk | null {
  const p = a.prompt;
  if (a.kind !== "prompt" || !a.docket || !a.run || !a.binding || typeof a.generation !== "number" || !p?.digest || typeof p.updated_at !== "string") return null;
  return {
    docket: a.docket,
    run: a.run,
    alias: a.alias || a.docket,
    binding: a.binding,
    generation: a.generation,
    worker: a.worker || "another Mac",
    prompt: { record: p.record ?? "", updated_at: p.updated_at, kind: p.kind ?? "permission", words: p.words ?? null, digest: p.digest },
    at: a.at ?? null,
  };
}

/** What a prompt asks, to show: its words, or that it has none (many of Claude Code's permission reports). */
export const promptWords = (p: PromptAsk) => (p.prompt.words?.trim() ? p.prompt.words.trim() : "A permission prompt with no words: look at its pane before approving.");

// ---- answering it (`POST /api/v1/bindings/{binding}/answer`) ----

export type Choice = "approve" | "deny";

export const answerPath = (binding: string) => `/api/v1/bindings/${encodeURIComponent(binding)}/answer`;

/** §9.2's body: the tap's nonce, the generation seen, the digest of the prompt as shown, and the choice. */
export const answerBody = (p: PromptAsk, choice: Choice, nonce: string) => ({ nonce, generation: p.generation, prompt: p.prompt.digest, choice });

/** What an answer came to, said honestly. `error`: the hub refused the request itself (no answer was tried). */
export type Answered =
  | { result: "confirmed"; cleared: boolean; headline: string; detail: string | null }
  | { result: "stale" | "unavailable" | "uncertain" | "error"; headline: string; detail: string | null };

const verb = (c: Choice) => (c === "approve" ? "Approved" : "Denied");

/** The hub's answer in words: 200 confirmed or unavailable, 409 stale, 502 uncertain (§9.2, M2-D). */
export function answeredFrom(g: Got, p: PromptAsk, choice: Choice): Answered {
  const b = (g.body && typeof g.body === "object" ? g.body : {}) as { result?: string; why?: string; cleared?: boolean };
  const why = typeof b.why === "string" && b.why.trim() ? b.why.trim() : null;
  switch (b.result) {
    case "confirmed": {
      const words = p.prompt.words?.trim();
      return b.cleared === false
        ? { result: "confirmed", cleared: false, headline: `${verb(choice)}, but the prompt is still showing.`, detail: "Look at the pane." }
        : { result: "confirmed", cleared: true, headline: `${verb(choice)}${words ? `: ${words}` : "."}`, detail: null };
    }
    case "stale":
      return { result: "stale", headline: "It changed: look again.", detail: why ?? "Nothing was sent." };
    case "unavailable":
      return { result: "unavailable", headline: why ?? "Wheelhouse can't answer that prompt. Answer it in Rex.", detail: null };
    case "uncertain":
      return { result: "uncertain", headline: "It may have gone in.", detail: `${why ?? "Its Mac hasn't said whether the key went in."} Check again before answering it another way.` };
  }
  return { result: "error", headline: errorOf(g).message, detail: null };
}

/** How long an answer waits for the hub: the hub waits 20 s for the worker's word. */
export const ANSWER_TIMEOUT_MS = 30_000;

/** Send one tap's answer. Nothing back (a timeout, the network) is uncertain: the same tap may be sent again. */
export async function sendAnswer(f: Fetcher, p: PromptAsk, choice: Choice, nonce: string): Promise<Answered> {
  let g: Got;
  try {
    g = await f(answerPath(p.binding), { method: "POST", body: answerBody(p, choice, nonce) });
  } catch (e) {
    const err = e as Error;
    const why = err.name === "TimeoutError" ? `The hub didn't answer in ${ANSWER_TIMEOUT_MS / 1000} s.` : `${err.message || "The hub didn't answer"}.`;
    return { result: "uncertain", headline: "It may have gone in.", detail: `${why} Check again before answering it another way.` };
  }
  return answeredFrom(g, p, choice);
}

/** A tap's identity: the prompt seen and the choice. */
const tapKey = (p: PromptAsk, c: Choice) => JSON.stringify([p.binding, p.generation, p.prompt.digest, c]);

/**
 * One nonce per tap. A tap makes a new nonce; while it's in flight another
 * tap gets none, so a double tap sends once. "Check again" after an answer
 * that didn't settle sends the same tap again with its own nonce, so the
 * hub answers with the first one's word and the key is never pressed twice.
 */
export class Taps {
  private cur: { key: string; nonce: string } | null = null;
  private flying = false;
  private make: () => string;
  constructor(make: () => string = newCommandId) {
    this.make = make;
  }
  /** A new tap on `choice`: its nonce, or null while a tap is in flight. */
  tap(p: PromptAsk, choice: Choice): string | null {
    if (this.flying) return null;
    this.flying = true;
    this.cur = { key: tapKey(p, choice), nonce: this.make() };
    return this.cur.nonce;
  }
  /** The last tap again, on the same prompt and choice: its own nonce. Null when there's none to repeat, or one is in flight. */
  again(p: PromptAsk, choice: Choice): string | null {
    if (this.flying || !this.cur || this.cur.key !== tapKey(p, choice)) return null;
    this.flying = true;
    return this.cur.nonce;
  }
  /** The tap's answer came back (whatever it was). */
  done(): void {
    this.flying = false;
  }
}

// ---- typing to it from the docket's Chat (`send_to`'s remote branch) and T11 ----

/** What a message to a remote agent came to. */
export type Delivered =
  | { kind: "delivered"; delivery: string }
  /** Nothing was typed: its agent was busy, on a prompt, a draft in its box, its Mac away. */
  | { kind: "refused"; words: string }
  /** It may have gone in: more typing into that pane waits until it's resolved (T11). */
  | { kind: "unclear"; words: string; binding: string; delivery: string }
  /** An earlier message may have gone in, and blocks this one: nothing was sent. */
  | { kind: "blocked"; words: string; binding: string; delivery: string | null };

/**
 * What the block adds to its headline ("A message … may have gone in. Look
 * at its pane, then resolve it"): for one that may have gone in now, the
 * hub's cause, without its own closing words that say the same; for an
 * earlier one that blocks this send, that nothing was sent.
 */
export function blockWords(d: Extract<Delivered, { kind: "unclear" | "blocked" }>): string {
  if (d.kind === "blocked") return "Nothing was sent just now: that one comes first.";
  const cause = d.words.split(/\.? It may have gone in/)[0].trim();
  return cause && cause !== d.words.trim() ? `Why: ${cause.replace(/\.$/, "")}.` : d.words;
}

/** The delivery a T11 refusal names: "The last message to S-61/r1 (<id>) may have gone in…". */
export function blockedBy(words: string): string | null {
  const m = /\(([0-9a-f]{32})\) (?:may have gone in|is still being typed)/.exec(words);
  return m ? m[1] : null;
}

/** The send route's body for a remote agent: by its binding, never queued for later (§10.6). */
export const remoteSendBody = (a: Pick<RemoteAgent, "binding">, text: string, nonce: string) => ({ text, block: a.binding, nonce, queue: false });

/** `POST /api/dockets/{id}/send`'s answer for a remote agent (M2-D): 200, 409 (nothing typed, or blocked), 502 (may have gone in). */
export function deliveredFrom(g: Got, a: Pick<RemoteAgent, "binding">, nonce: string): Delivered {
  const b = (g.body && typeof g.body === "object" ? g.body : {}) as { ok?: boolean; delivery?: string };
  if (g.status >= 200 && g.status < 300) return { kind: "delivered", delivery: typeof b.delivery === "string" ? b.delivery : nonce };
  const words = errorOf(g).message;
  if (g.status === 502) return { kind: "unclear", words, binding: a.binding, delivery: nonce };
  const by = blockedBy(words);
  if (g.status === 409 && by) return { kind: "blocked", words, binding: a.binding, delivery: by };
  return { kind: "refused", words };
}

/** Send what was typed to a remote agent. Nothing back is unclear: it may have gone in, so it blocks until resolved. */
export async function sendRemote(f: Fetcher, docket: string, a: RemoteAgent, text: string, nonce: string): Promise<Delivered> {
  let g: Got;
  try {
    g = await f(`/api/dockets/${encodeURIComponent(docket)}/send`, { method: "POST", body: remoteSendBody(a, text, nonce) });
  } catch (e) {
    const err = e as Error;
    const why = err.name === "TimeoutError" ? "The hub didn't answer in 30 s" : err.message || "The hub didn't answer";
    return { kind: "unclear", words: `${why}. It may have gone in: look at the pane.`, binding: a.binding, delivery: nonce };
  }
  return deliveredFrom(g, a, nonce);
}

export const deliveryPath = (binding: string, delivery: string) => `/api/v1/bindings/${encodeURIComponent(binding)}/deliveries/${encodeURIComponent(delivery)}`;

/** A delivery's state in words (`exec_deliveries.state`), and whether it still blocks typing. */
export function deliveryState(state: string): { words: string; blocks: boolean } {
  switch (state) {
    case "delivered":
      return { words: "It went in.", blocks: false };
    case "queued":
      return { words: "Its Mac hasn't said yet.", blocks: true };
    case "expired":
      return { words: "Its Mac didn't take it in time, and may still type it.", blocks: true };
    case "uncertain":
      return { words: "It may have gone in.", blocks: true };
    case "refused":
      return { words: "Nothing was typed.", blocks: false };
    case "stale":
      return { words: "Its agent moved on: nothing was typed.", blocks: false };
    case "resolved":
      return { words: "Resolved: you looked at the pane.", blocks: false };
    default:
      return { words: `It's ${state}.`, blocks: true };
  }
}

/** Read a delivery's state now (`GET …/deliveries/{delivery}`). Not found: nothing of it reached the hub, so nothing blocks. */
export async function readDelivery(f: Fetcher, binding: string, delivery: string): Promise<{ state: string; words: string; blocks: boolean } | { error: string }> {
  try {
    const g = await f(deliveryPath(binding, delivery));
    if (g.status === 404) return { state: "missing", words: "The hub has no such message: nothing of it was typed.", blocks: false };
    if (g.status !== 200) return { error: errorOf(g).message };
    const state = String((g.body as { state?: string } | null)?.state ?? "");
    return { state, ...deliveryState(state) };
  } catch (e) {
    return { error: (e as Error).message || "The hub didn't answer" };
  }
}

/** Resolve an unclear delivery: you looked at the pane (`POST …/resolve`). Its `note` says when its Mac may still type it. */
export async function resolveDelivery(f: Fetcher, binding: string, delivery: string): Promise<{ ok: true; note: string | null } | { ok: false; words: string }> {
  try {
    const g = await f(`${deliveryPath(binding, delivery)}/resolve`, { method: "POST", body: {} });
    if (g.status === 200) {
      const note = (g.body as { note?: string } | null)?.note;
      return { ok: true, note: typeof note === "string" && note.trim() ? note.trim() : null };
    }
    const e = errorOf(g);
    // Settled meanwhile (its word came): nothing to resolve, and nothing blocks.
    if (e.code === "invalid_state" && /nothing to resolve/.test(e.message)) return { ok: true, note: e.message };
    if (g.status === 404) return { ok: true, note: "The hub has no such message: nothing of it was typed." };
    return { ok: false, words: e.message };
  } catch (e) {
    return { ok: false, words: `${(e as Error).message || "The hub didn't answer"}. Try again.` };
  }
}
