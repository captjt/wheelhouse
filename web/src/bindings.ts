// A run's agent on another Mac, reached by its binding (docs/fleet-v2.md
// §9.2's binding rows, §10.6, M2-D): its permission prompt answered from
// here, once per tap. Pure: no React, no fetch.
import { errorOf, newCommandId, type Fetcher, type Got } from "./runs.ts";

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
