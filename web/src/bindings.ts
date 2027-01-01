// A run's agent on another Mac, reached by its binding: its permission prompt answered from
// here, once per tap; and what's typed to it from a docket's Chat, with the
// T11 block when a message may have gone in. Pure: no React, no fetch.
import type { Ask, Docket, RemoteLive } from "./api.ts";
import type { Change } from "./follow.ts";
import { currentAttempt, errorOf, newCommandId, statusWord, type Fetcher, type Got, type Observation, type RunState, type WorkerView } from "./runs.ts";

// ---- which of a docket's agents run on another Mac ----

/** A live run's agent that another Mac's worker drives: typed to and answered by its binding. */
export type RemoteAgent = {
  run: string;
  alias: string;
  binding: string;
  generation: number;
  /** The worker's label: `mbp`. */
  worker: string;
  /** The pane's block ID on the worker's Rex, when bound. */
  block?: string | null;
  /** Agent app id (`claude-code`, `codex`, `agy`, `pi`), when known. */
  app?: string | null;
  /** Role label (`Build builder`, `claude reviewer`), when known. */
  role?: string | null;
  /** It takes a message now: running, its binding live, and reachable. */
  ready: boolean;
  /** Why not, when it doesn't: `S-61/r1 on mbp is uncertain: it takes no messages now`. */
  why: string | null;
  /** What `control::live` says the agent is doing now (`working`, `idle`, `blocked`, `waking`, `suspended`, …). */
  liveState?: string | null;
  /** Underlying attempt phase (`running`, `suspended`, `waking`, …), when known. */
  attemptPhase?: string | null;
  /** When `liveState` began (`state_since` / `since`). */
  stateSince?: string | null;
  /** The permission prompt waiting in this binding now, if any (`control::live`). */
  prompt?: PromptSeen | null;
  /** Non-current observation from `live.seen` or the current attempt. */
  observation?: Observation | null;
  /** Structured T11 block from the binding's `blocked_by` field, if an unclear delivery blocks typing. */
  blockedBy?: { delivery: string; state: string } | null;
  /** Whether the worker advertised `"interactive.v1"` (screen, picker, pick, focus, steer). */
  interactive?: boolean;
  /** Whether the remote binding supports interactive Ghostty (`"terminal.v1"` negotiated and reachable). */
  terminalInteractive?: boolean;
};

/** Whether a remote agent's app supports mid-turn steering. */
export const canSteerRemote = (r: Pick<RemoteAgent, "app" | "ready" | "liveState" | "prompt" | "observation" | "interactive">): boolean => {
  if (!r.ready || isUnreachable(r) || r.prompt || r.liveState === "blocked") return false;
  if (r.liveState !== "working" && r.liveState !== "starting") return false;
  if (r.interactive === false) return false;
  return r.app === "claude-code" || r.app === "claude" || r.app === "codex" || r.app === "agy" || r.app === "antigravity";
};

/** Whether a remote agent is currently waking a suspended sandbox. */
export const isRemoteWaking = (r: Pick<RemoteAgent, "liveState" | "attemptPhase" | "observation">): boolean =>
  r.liveState === "waking" || r.attemptPhase === "waking" || r.observation?.quality === "waking";

/** Whether a remote agent's sandbox is currently suspended. */
export const isRemoteSuspended = (r: Pick<RemoteAgent, "liveState" | "attemptPhase" | "observation">): boolean =>
  !isRemoteWaking(r) && (r.liveState === "suspended" || r.attemptPhase === "suspended" || r.observation?.quality === "suspended");

/** Build a `RemoteAgent` directly from `/api/state`'s `docket.remote_agents` entry. */
export function remoteAgentFromState(rl: RemoteLive): RemoteAgent {
  const unreachable = !!rl.unreachable;
  const waking = rl.state === "waking" || rl.attempt_phase === "waking";
  const suspended = !waking && (rl.state === "suspended" || rl.attempt_phase === "suspended");
  const item: RemoteAgent = {
    run: rl.run,
    alias: rl.alias,
    binding: rl.binding,
    generation: rl.generation ?? 1,
    worker: rl.worker,
    app: rl.app,
    role: rl.role ?? null,
    ready: !unreachable && !waking && !suspended,
    why: unreachable
      ? notHeardWords(rl.worker, rl.since ?? rl.state_since)
      : waking
        ? `Waking sandbox on ${rl.worker}…`
        : suspended
          ? `Suspended on ${rl.worker}: wake it to continue`
          : null,
    liveState: rl.state ?? null,
    attemptPhase: rl.attempt_phase ?? null,
    stateSince: rl.state_since ?? rl.since ?? null,
    terminalInteractive: !unreachable && !waking && !suspended && !!rl.terminal_interactive,
    prompt: rl.prompt
      ? {
          record: rl.prompt.record ?? "",
          updated_at: rl.prompt.updated_at,
          kind: rl.prompt.kind ?? "permission",
          words: rl.prompt.words ?? null,
          digest: rl.prompt.digest,
        }
      : null,
    blockedBy: rl.blocked_by?.delivery ? { delivery: rl.blocked_by.delivery, state: rl.blocked_by.state } : null,
  };
  if (rl.block) item.block = rl.block;
  if (unreachable) item.observation = { quality: "unreachable", since: rl.since ?? rl.state_since ?? undefined };
  else if (waking) item.observation = { quality: "waking", since: rl.since ?? rl.state_since ?? undefined };
  else if (suspended) item.observation = { quality: "suspended", since: rl.since ?? rl.state_since ?? undefined };
  return item;
}

/** Merge RunBook's `remoteAgents(runs, workers)` with fresh live overlays from `/api/state`'s `docket.remote_agents`. */
export function mergeRemoteState(base: RemoteAgent[], stateRemotes?: readonly RemoteLive[] | null): RemoteAgent[] {
  if (!stateRemotes?.length) return base;
  const byBinding = new Map<string, RemoteLive>();
  for (const rl of stateRemotes) byBinding.set(rl.binding, rl);
  const seen = new Set<string>();
  const out: RemoteAgent[] = [];
  for (const r of base) {
    seen.add(r.binding);
    const rl = byBinding.get(r.binding);
    if (!rl) {
      out.push(r);
      continue;
    }
    const unreachable = !!rl.unreachable || isUnreachable(r);
    const attemptPhase = rl.attempt_phase ?? r.attemptPhase ?? null;
    const liveState = rl.state ?? r.liveState;
    const waking = liveState === "waking" || attemptPhase === "waking" || r.observation?.quality === "waking";
    const suspended = !waking && (liveState === "suspended" || attemptPhase === "suspended" || r.observation?.quality === "suspended");
    const next: RemoteAgent = {
      ...r,
      app: rl.app || r.app,
      role: rl.role ?? r.role,
      liveState,
      attemptPhase,
      stateSince: rl.state_since ?? rl.since ?? r.stateSince,
      prompt: rl.prompt
        ? {
            record: rl.prompt.record ?? "",
            updated_at: rl.prompt.updated_at,
            kind: rl.prompt.kind ?? "permission",
            words: rl.prompt.words ?? null,
            digest: rl.prompt.digest,
          }
        : rl.prompt === null
          ? null
          : r.prompt,
      blockedBy: rl.blocked_by?.delivery ? { delivery: rl.blocked_by.delivery, state: rl.blocked_by.state } : rl.blocked_by === null ? null : r.blockedBy,
      ready: !unreachable && !waking && !suspended && r.ready,
      why: unreachable
        ? notHeardWords(r.worker, (r.observation && "since" in r.observation ? r.observation.since : null) ?? rl.since ?? rl.state_since)
        : waking
          ? `Waking sandbox on ${r.worker}…`
          : suspended
            ? `Suspended on ${r.worker}: wake it to continue`
            : r.why,
      terminalInteractive: !unreachable && !waking && !suspended && (rl.terminal_interactive ?? r.terminalInteractive ?? false),
    };
    if (unreachable && !next.observation) {
      next.observation = { quality: "unreachable", since: rl.since ?? rl.state_since ?? undefined };
    }
    out.push(next);
  }
  for (const rl of stateRemotes) {
    if (!seen.has(rl.binding)) out.push(remoteAgentFromState(rl));
  }
  return out;
}

/** Format an unreachable timestamp as a short readable phrase (`Not heard from mbp since …`). */
export function notHeardWords(worker: string, sinceIso?: string | null): string {
  const s = sinceIso?.trim();
  if (!s) return `Not heard from ${worker}`;
  const t = Date.parse(s);
  if (Number.isNaN(t)) return `Not heard from ${worker} since ${s}`;
  const d = new Date(t);
  const hh = String(d.getUTCHours()).padStart(2, "0");
  const mm = String(d.getUTCMinutes()).padStart(2, "0");
  return `Not heard from ${worker} since ${hh}:${mm} UTC`;
}

/** Whether a remote agent's observation marks its worker/attempt unreachable. */
export const isUnreachable = (r: Pick<RemoteAgent, "observation">): boolean => r.observation?.quality === "unreachable";

/**
 * A docket's live runs whose current attempt is bound on a worker that
 * isn't this hub's own (`kind` other than `embedded`). With the workers not
 * read yet, none: a local agent is never taken for a remote one.
 */
export function remoteAgents(
  runs: RunState[] | undefined,
  workers: (Pick<WorkerView, "worker" | "kind" | "label" | "capabilities"> & { link?: WorkerView["link"] })[] | null | undefined,
): RemoteAgent[] {
  if (!runs || !workers) return [];
  const out: RemoteAgent[] = [];
  for (const r of runs) {
    if (r.status === "ended") continue;
    const a = currentAttempt(r);
    const b = a?.binding;
    if (!a || !b?.binding || b.state === "released") continue;
    const w = workers.find((x) => x.worker === a.worker);
    if (!w || w.kind === "embedded") continue;
    const obs = r.live?.seen ?? a.observation;
    const unreachable = obs?.quality === "unreachable";
    const waking = r.status === "waking" || a.phase === "waking" || obs?.quality === "waking";
    const suspended = !waking && (r.status === "suspended" || a.phase === "suspended" || obs?.quality === "suspended");
    const ready = !unreachable && !waking && !suspended && a.phase === "running" && b.state === "live";
    const worker = w.label || a.worker_label;
    const why = ready
      ? null
      : unreachable
        ? notHeardWords(worker, "since" in obs ? obs.since : null)
        : waking
          ? `Waking sandbox on ${worker}…`
          : suspended
            ? `Suspended on ${worker}: wake it to continue`
            : a.phase !== "running"
              ? `${r.alias} on ${worker} is ${statusWord(r)}: it takes no messages now`
              : `${r.alias} on ${worker} is still opening its pane: it takes no messages yet`;
    const item: RemoteAgent = {
      run: r.run,
      alias: r.alias,
      binding: b.binding,
      generation: b.generation ?? 1,
      worker,
      ready,
      why,
    };
    if (waking || suspended) item.attemptPhase = a.phase;
    if (b.block) item.block = b.block;
    const features = w.link?.features ?? w.capabilities?.features;
    if (features) {
      item.interactive = features.includes("interactive.v1");
      item.terminalInteractive = !unreachable && !waking && !suspended && features.includes("terminal.v1");
    }
    if (obs && obs.quality !== "current") item.observation = obs;
    if (r.live) {
      item.liveState = r.live.state ?? (waking ? "waking" : suspended ? "suspended" : null);
      if (r.live.state_since) item.stateSince = r.live.state_since;
      item.prompt = r.live.prompt
        ? {
            record: r.live.prompt.record ?? "",
            updated_at: r.live.prompt.updated_at,
            kind: r.live.prompt.kind ?? "permission",
            words: r.live.prompt.words ?? null,
            digest: r.live.prompt.digest,
          }
        : null;
    } else if (waking) {
      item.liveState = "waking";
    } else if (suspended) {
      item.liveState = "suspended";
    }
    if (b.blocked_by?.delivery) {
      item.blockedBy = { delivery: b.blocked_by.delivery, state: b.blocked_by.state };
    }
    out.push(item);
  }
  return out;
}

/** Pick which remote agent a Chat message goes to: the chosen binding if still present, else the first ready one. */
export function pickRemoteAgent(remote: RemoteAgent[], chosen: string | null): RemoteAgent | undefined {
  if (chosen) {
    const hit = remote.find((r) => r.binding === chosen);
    if (hit) return hit;
  }
  return remote.find((r) => r.ready) ?? remote[0];
}

export function remoteUrgency(r: RemoteAgent): number {
  if (isUnreachable(r)) return 2;
  if (r.prompt || r.liveState === "blocked") return 5;
  if (r.liveState === "error") return 4;
  if (isRemoteWaking(r)) return 3.5;
  if (r.liveState === "working" || r.liveState === "starting") return 3;
  if (isRemoteSuspended(r)) return 1.5;
  if (r.ready) return 1;
  return 0;
}

/** Most urgent remote agent for a docket's pill and inspector (blocked > error > working > unreachable > idle). */
export function mostUrgentRemoteAgent(remote: RemoteAgent[]): RemoteAgent | undefined {
  let best: RemoteAgent | undefined;
  let score = -1;
  for (const r of remote) {
    const s = remoteUrgency(r);
    if (s > score) {
      score = s;
      best = r;
    }
  }
  return best;
}

/** Match a docket's `DocketAgent` row to its `RemoteAgent` by binding or block, never by worker label alone. */
export function remoteForAgent(a: { host?: string | null; block?: string | null; live?: unknown }, remote: RemoteAgent[]): RemoteAgent | undefined {
  if (a.live || !a.host?.startsWith("worker:") || !a.block) return undefined;
  const label = a.host.slice("worker:".length);
  return remote.find((r) => r.binding === a.block) ?? remote.find((r) => r.block === a.block && r.worker === label);
}

/** Result of resolving the Chat target picker (`local:<block>` / `remote:<binding>`) without silent fallback when a picked agent leaves. */
export type ChatTarget<L extends { block: string }> =
  | { kind: "local"; agent: L; key: string }
  | { kind: "remote"; agent: RemoteAgent; key: string }
  | { kind: "gone"; key: string; was: "remote" | "local" }
  | { kind: "none" };

export function resolveChatTarget<L extends { block: string }>(live: L[], remote: RemoteAgent[], toKey: string | null): ChatTarget<L> {
  if (toKey?.startsWith("remote:")) {
    const id = toKey.slice(7);
    const hit = remote.find((r) => r.binding === id);
    return hit ? { kind: "remote", agent: hit, key: toKey } : { kind: "gone", key: toKey, was: "remote" };
  }
  if (toKey?.startsWith("local:")) {
    const block = toKey.slice(6);
    const hit = live.find((a) => a.block === block);
    if (hit) return { kind: "local", agent: hit, key: toKey };
    return live.length === 0 && remote.length === 0 ? { kind: "none" } : { kind: "gone", key: toKey, was: "local" };
  }
  if (live.length > 0) return { kind: "local", agent: live[0], key: `local:${live[0].block}` };
  const ra = pickRemoteAgent(remote, null);
  if (ra) return { kind: "remote", agent: ra, key: `remote:${ra.binding}` };
  return { kind: "none" };
}

/** Whether a docket's remote-run list should re-read `GET /api/v1/runs?docket=…&status=live` on SSE change `c`. */
export function shouldReloadRemote(c: Change, docket: string, runIds: ReadonlySet<string>): boolean {
  if (c.all || c.refresh) return true;
  if (c.dockets.has(docket)) return true;
  for (const [id, info] of c.runs) {
    if (runIds.has(id) || info.docket === docket) return true;
  }
  return false;
}

/** The LiveIcon state key for a remote agent, from `control::live` and observation. */
export function remoteLiveIcon(r: Pick<RemoteAgent, "liveState" | "attemptPhase" | "prompt" | "ready" | "observation">): string {
  if (isUnreachable(r)) return "idle";
  if (r.prompt || r.liveState === "blocked") return "blocked";
  if (isRemoteWaking(r)) return "waking";
  if (isRemoteSuspended(r)) return "suspended";
  if (r.liveState === "working" || r.liveState === "starting") return "working";
  if (r.liveState === "error") return "error";
  if (r.liveState === "done") return "done";
  return "idle";
}

/** Short live state for the docket inspector and header pill (e.g. "Working on mbp", "Waking sandbox on yard…", "Suspended on yard"). */
export function remoteInspectorWords(r: Pick<RemoteAgent, "liveState" | "attemptPhase" | "prompt" | "ready" | "worker" | "observation">): string {
  if (isUnreachable(r)) {
    const sinceIso = r.observation && "since" in r.observation ? r.observation.since : null;
    return notHeardWords(r.worker, sinceIso);
  }
  if (r.prompt || r.liveState === "blocked") {
    if (isRemoteWaking(r)) return `Waiting · waking sandbox on ${r.worker}…`;
    if (isRemoteSuspended(r)) return `Waiting (suspended) on ${r.worker}`;
    return `Waiting on ${r.worker}`;
  }
  if (isRemoteWaking(r)) return `Waking sandbox on ${r.worker}…`;
  if (isRemoteSuspended(r)) return `Suspended on ${r.worker}`;
  if (r.liveState === "working" || r.liveState === "starting") return `Working on ${r.worker}`;
  if (r.liveState === "error") return `Error on ${r.worker}`;
  if (r.liveState === "idle" || r.liveState === "done") return `Idle on ${r.worker}`;
  if (r.ready) return `Running on ${r.worker}`;
  return `Starting on ${r.worker}`;
}

/** Status line at the bottom of the Chat for a remote agent, preferring attempt/live observation and wording blocked states by kind. */
export function remoteNowWords(r: Pick<RemoteAgent, "alias" | "worker" | "liveState" | "attemptPhase" | "prompt" | "ready" | "why" | "observation">): string {
  if (isUnreachable(r)) {
    const sinceIso = r.observation && "since" in r.observation ? r.observation.since : null;
    return notHeardWords(r.worker, sinceIso);
  }
  if (isRemoteWaking(r)) return `Waking sandbox on ${r.worker}…`;
  if (isRemoteSuspended(r)) return `${r.alias} on ${r.worker} is suspended · wake it to send messages`;
  if (!r.ready) return r.why ?? `${r.alias} on ${r.worker} takes no messages now`;
  if (r.prompt) {
    if (r.prompt.kind === "question") return `${r.alias} on ${r.worker} has a question: answer it in its pane`;
    return `${r.alias} on ${r.worker} is waiting on a permission prompt`;
  }
  if (r.liveState === "blocked") return `${r.alias} on ${r.worker} is waiting: answer it in its pane`;
  if (r.liveState === "working" || r.liveState === "starting") return `${r.alias} on ${r.worker} is working · messages go in between its turns, never queued`;
  if (r.liveState === "idle" || r.liveState === "done") return `${r.alias} on ${r.worker} is idle · messages go in between its turns, never queued`;
  if (r.liveState === "error") return `${r.alias} on ${r.worker} stopped with an error`;
  return `${r.alias} runs on ${r.worker}: messages go in between its turns, never queued`;
}

/** Label for a remote agent in the Chat's target picker. */
export function remoteOptionLabel(r: Pick<RemoteAgent, "alias" | "worker" | "liveState" | "attemptPhase" | "prompt" | "ready" | "observation">): string {
  const suffix = isUnreachable(r)
    ? "unreachable"
    : r.prompt || r.liveState === "blocked"
      ? "waiting"
      : isRemoteWaking(r)
        ? "waking"
        : isRemoteSuspended(r)
          ? "suspended"
          : r.liveState === "working" || r.liveState === "starting"
            ? "working"
            : r.liveState === "idle" || r.liveState === "done"
              ? "idle"
              : !r.ready
                ? "not ready"
                : null;
  return suffix ? `${r.alias} · ${r.worker} · ${suffix}` : `${r.alias} · ${r.worker}`;
}

/** Build an answerable `PromptAsk` from a remote agent's `control::live` prompt, only when reachable and permission-kind. */
export function remotePromptAsk(docket: string, r: RemoteAgent): PromptAsk | null {
  if (isUnreachable(r)) return null;
  if (!r.prompt?.digest || (r.prompt.kind ?? "permission") !== "permission") return null;
  return {
    docket,
    run: r.run,
    alias: r.alias,
    binding: r.binding,
    generation: r.generation,
    worker: r.worker,
    prompt: r.prompt,
    at: r.prompt.updated_at ?? null,
  };
}

/** Build a Chat T11 block callout from `binding.blocked_by`, if present. */
export function remoteBlockOf(r: RemoteAgent): { binding: string; delivery: string; alias: string; worker: string; words: string } | null {
  if (!r.blockedBy?.delivery) return null;
  return {
    binding: r.binding,
    delivery: r.blockedBy.delivery,
    alias: r.alias,
    worker: r.worker,
    words: deliveryState(r.blockedBy.state).words,
  };
}

// ---- a remote prompt (Lines for others: the attention item that carries it) ----

/** What the person saw: the prompt as Rex's record had it on the worker, and its digest (`approve::digest_of`). */
export type PromptSeen = { record: string; updated_at: string; kind?: string | null; words?: string | null; digest: string; options?: import("./api").PromptOption[] };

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
  text?: string | null;
  at?: string | null;
  actions?: string[] | null;
};

/** The prompt an attention item carries, when it has all an answer needs and actions aren't empty; else null (never a guess). */
export function promptOf(a: AttentionLike): PromptAsk | null {
  if (Array.isArray(a.actions) && a.actions.length === 0) return null;
  const p = a.prompt;
  if (a.kind !== "prompt" || !a.docket || !a.run || !a.binding || typeof a.generation !== "number" || !p?.digest || typeof p.updated_at !== "string") return null;
  return {
    docket: a.docket,
    run: a.run,
    alias: a.alias || a.docket,
    binding: a.binding,
    generation: a.generation,
    worker: a.worker || "another Mac",
    prompt: { record: p.record ?? "", updated_at: p.updated_at, kind: p.kind ?? "permission", words: p.words ?? null, digest: p.digest, ...(p.options?.length ? { options: p.options } : {}) },
    at: a.at ?? null,
  };
}

/**
 * Prompts and read-only waiting notices for `RunDetail`: follows the
 * same rule as `remoteNowWords` and `remotePromptAsk` so actions never appear for unreachable workers
 * or unanswerable blocked panes.
 */
export function runDetailPrompts(r: RunState | undefined, attention: AttentionLike[]): { asks: PromptAsk[]; notices: string[] } {
  const asks: PromptAsk[] = [];
  const notices: string[] = [];
  if (!r) return { asks, notices };
  const covered = new Set<string>();
  for (const a of attention) {
    if (a.kind !== "prompt" || a.run !== r.run) continue;
    if (a.binding) covered.add(a.binding);
    const p = promptOf(a);
    if (p) {
      asks.push(p);
    } else if (a.text?.trim()) {
      notices.push(a.text.trim());
    }
  }
  const cur = currentAttempt(r);
  const binding = cur?.binding?.binding;
  if (!cur || !binding || cur.binding?.state === "released" || r.status === "ended" || covered.has(binding)) {
    return { asks, notices };
  }
  if (cur.phase !== "running" && cur.phase !== "waiting") {
    return { asks, notices };
  }
  const obs = r.live?.seen ?? cur.observation;
  const unreachable = obs?.quality === "unreachable";
  const worker = cur.worker_label || "another Mac";
  const lp = r.live?.prompt;
  const blocked = r.live?.state === "blocked";
  if (unreachable) {
    if (lp || blocked) {
      const sinceIso = obs && "since" in obs ? obs.since : null;
      notices.push(notHeardWords(worker, sinceIso));
    }
    return { asks, notices };
  }
  if (lp?.digest && (lp.kind ?? "permission") === "permission") {
    asks.push({
      docket: r.docket,
      run: r.run,
      alias: r.alias,
      binding,
      generation: cur.binding?.generation ?? 1,
      worker,
      prompt: { record: lp.record ?? "", updated_at: lp.updated_at, kind: lp.kind ?? "permission", words: lp.words ?? null, digest: lp.digest, ...(lp.options?.length ? { options: lp.options } : {}) },
      at: lp.updated_at ?? null,
    });
  } else if (blocked) {
    notices.push(`${r.alias} on ${worker} is waiting: answer it in its pane`);
  }
  return { asks, notices };
}

/** Build a `PromptAsk` from a remote `Ask` in `/api/state`'s `asks[]` (or return null if unreachable/incomplete). */
export function remotePromptFromAsk(a: Ask, d?: Pick<Docket, "remote_agents">): PromptAsk | null {
  if (!a.remote || a.unreachable || !a.binding || !a.run || typeof a.generation !== "number") return null;
  const fromDocket = d?.remote_agents?.find((r) => r.binding === a.binding);
  const digest = a.prompt_digest ?? fromDocket?.prompt?.digest ?? null;
  const updatedAt = a.updated_at ?? fromDocket?.prompt?.updated_at ?? a.since ?? null;
  if (!digest || !updatedAt) return null;
  const kind = a.kind ?? fromDocket?.prompt?.kind ?? "permission";
  if (kind !== "permission") return null;
  return {
    docket: a.docket,
    run: a.run,
    alias: a.alias || a.docket,
    binding: a.binding,
    generation: a.generation,
    worker: a.worker || "another Mac",
    prompt: {
      record: a.record ?? fromDocket?.prompt?.record ?? "",
      updated_at: updatedAt,
      kind,
      words: a.msg ?? fromDocket?.prompt?.words ?? null,
      digest,
      ...((a.options?.length ? a.options : fromDocket?.prompt?.options)?.length ? { options: a.options?.length ? a.options : fromDocket?.prompt?.options } : {}),
    },
    at: updatedAt,
  };
}

/** Interactive `"interactive.v1"` / `"terminal.v1"` binding routes (`src/control/bindings.rs`). */
export const bindingScreenPath = (binding: string, lines = 400, format?: "text" | "vt") =>
  `/api/v1/bindings/${encodeURIComponent(binding)}/screen?lines=${encodeURIComponent(String(lines))}${format ? `&format=${encodeURIComponent(format)}` : ""}`;
export const bindingPickerPath = (binding: string) => `/api/v1/bindings/${encodeURIComponent(binding)}/picker`;
export const bindingPickPath = (binding: string) => `/api/v1/bindings/${encodeURIComponent(binding)}/pick`;
export const bindingFocusPath = (binding: string) => `/api/v1/bindings/${encodeURIComponent(binding)}/focus`;

/** Focus a remote binding's pane in Rex on its worker (`POST /api/v1/bindings/{binding}/focus`). */
export async function focusBinding(f: Fetcher, binding: string): Promise<{ ok: true } | { ok: false; error: string }> {
  try {
    const g = await f(bindingFocusPath(binding), { method: "POST", body: {} });
    if (g.status >= 200 && g.status < 300) return { ok: true };
    return { ok: false, error: errorOf(g).message };
  } catch (e) {
    return { ok: false, error: (e as Error).message || "The hub didn't answer" };
  }
}

/** What a prompt asks, to show: its words, or that it has none (many of Claude Code's permission reports). */
export const promptWords = (p: PromptAsk) => (p.prompt.words?.trim() ? p.prompt.words.trim() : "A permission prompt with no words: look at its pane before approving.");

// ---- answering it (`POST /api/v1/bindings/{binding}/answer`) ----

export type Choice = "approve" | "deny";

export const answerPath = (binding: string) => `/api/v1/bindings/${encodeURIComponent(binding)}/answer`;

/** The answer route's body: the tap's nonce, the generation seen, the digest of the prompt as shown, the choice, and optional explicit numbered option. */
export const answerBody = (p: PromptAsk, choice: Choice, nonce: string, option?: import("./api").PromptOption | null) => ({
  nonce,
  generation: p.generation,
  prompt: p.prompt.digest,
  choice,
  ...(option ? { option: option.n, option_label: option.label } : {}),
});

/** What an answer came to, said honestly. `error`: the hub refused the request itself (no answer was tried). */
export type Answered =
  | { result: "confirmed"; cleared: boolean; headline: string; detail: string | null }
  | { result: "stale" | "unavailable" | "uncertain" | "error"; headline: string; detail: string | null };

const verb = (c: Choice) => (c === "approve" ? "Approved" : "Denied");

/** The hub's answer in words: 200 confirmed or unavailable, 409 stale, 502 uncertain. */
export function answeredFrom(g: Got, p: PromptAsk, choice: Choice, option?: import("./api").PromptOption | null): Answered {
  const b = (g.body && typeof g.body === "object" ? g.body : {}) as { result?: string; why?: string; cleared?: boolean };
  const why = typeof b.why === "string" && b.why.trim() ? b.why.trim() : null;
  switch (b.result) {
    case "confirmed": {
      const words = p.prompt.words?.trim();
      const chosen = option?.label?.trim();
      if (b.cleared === false) {
        return { result: "confirmed", cleared: false, headline: `${verb(choice)}, but the prompt is still showing.`, detail: "Look at the pane." };
      }
      if (chosen && option?.kind !== "approve" && option?.kind !== "deny") {
        return { result: "confirmed", cleared: true, headline: `${verb(choice)} (${chosen})`, detail: null };
      }
      return { result: "confirmed", cleared: true, headline: `${verb(choice)}${words ? `: ${words}` : "."}`, detail: null };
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
export async function sendAnswer(f: Fetcher, p: PromptAsk, choice: Choice, nonce: string, option?: import("./api").PromptOption | null): Promise<Answered> {
  let g: Got;
  try {
    g = await f(answerPath(p.binding), { method: "POST", body: answerBody(p, choice, nonce, option) });
  } catch (e) {
    const err = e as Error;
    const why = err.name === "TimeoutError" ? `The hub didn't answer in ${ANSWER_TIMEOUT_MS / 1000} s.` : `${err.message || "The hub didn't answer"}.`;
    return { result: "uncertain", headline: "It may have gone in.", detail: `${why} Check again before answering it another way.` };
  }
  return answeredFrom(g, p, choice, option);
}

/** A tap's identity: the prompt seen, the choice, and any explicit numbered option. */
const tapKey = (p: PromptAsk, c: Choice, opt?: import("./api").PromptOption | null) =>
  JSON.stringify([p.binding, p.generation, p.prompt.digest, c, opt?.n ?? null, opt?.label ?? null]);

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
  /** A new tap on `choice` (and optional numbered `option`): its nonce, or null while a tap is in flight. */
  tap(p: PromptAsk, choice: Choice, option?: import("./api").PromptOption | null): string | null {
    if (this.flying) return null;
    this.flying = true;
    this.cur = { key: tapKey(p, choice, option), nonce: this.make() };
    return this.cur.nonce;
  }
  /** The last tap again, on the same prompt and choice: its own nonce. Null when there's none to repeat, or one is in flight. */
  again(p: PromptAsk, choice: Choice, option?: import("./api").PromptOption | null): string | null {
    if (this.flying || !this.cur || this.cur.key !== tapKey(p, choice, option)) return null;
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

/** The send route's body for a remote agent: by its binding, never queued for later; `steer: true` types mid-turn. */
export const remoteSendBody = (a: Pick<RemoteAgent, "binding">, text: string, nonce: string, steer = false) =>
  steer ? { text, block: a.binding, nonce, queue: false, steer: true } : { text, block: a.binding, nonce, queue: false };

/** Read structured `delivery` and `binding` from a 409/502 error body (top-level on `send`, or inside `error` on `deliver_in`). */
function structuredBlock(body: unknown): { delivery: string | null; binding: string | null } {
  if (!body || typeof body !== "object") return { delivery: null, binding: null };
  const b = body as { delivery?: unknown; binding?: unknown; error?: { delivery?: unknown; binding?: unknown } };
  const err = b.error && typeof b.error === "object" ? b.error : null;
  const delivery = typeof b.delivery === "string" && b.delivery ? b.delivery : typeof err?.delivery === "string" && err.delivery ? err.delivery : null;
  const binding = typeof b.binding === "string" && b.binding ? b.binding : typeof err?.binding === "string" && err.binding ? err.binding : null;
  return { delivery, binding };
}

/** `POST /api/dockets/{id}/send`'s answer for a remote agent: 200, 409 (nothing typed, or blocked), 502 (may have gone in). */
export function deliveredFrom(g: Got, a: Pick<RemoteAgent, "binding">, nonce: string): Delivered {
  const b = (g.body && typeof g.body === "object" ? g.body : {}) as { ok?: boolean; delivery?: string };
  if (g.status >= 200 && g.status < 300) return { kind: "delivered", delivery: typeof b.delivery === "string" ? b.delivery : nonce };
  const words = errorOf(g).message;
  const s = structuredBlock(g.body);
  if (g.status === 502) return { kind: "unclear", words, binding: s.binding ?? a.binding, delivery: s.delivery ?? nonce };
  // Structured `delivery` and `binding` first; word parsing kept only as a fallback for old hubs.
  const by = s.delivery ?? blockedBy(words);
  if (g.status === 409 && by) return { kind: "blocked", words, binding: s.binding ?? a.binding, delivery: by };
  return { kind: "refused", words };
}

/** Send what was typed to a remote agent. Nothing back is unclear: it may have gone in, so it blocks until resolved. */
export async function sendRemote(f: Fetcher, docket: string, a: RemoteAgent, text: string, nonce: string, steer = false): Promise<Delivered> {
  let g: Got;
  try {
    g = await f(`/api/dockets/${encodeURIComponent(docket)}/send`, { method: "POST", body: remoteSendBody(a, text, nonce, steer) });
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
