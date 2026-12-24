// Traffic's data: the messages between agents, and between agents and you, as the
// hub serves them (`GET /api/traffic`, src/traffic.rs). Pure, so `npm test`
// covers it (test/traffic.test.mts); Traffic.tsx draws it, traffic-graph.ts
// animates it. (Not traffic.ts: on a Mac's disk that is Traffic.tsx.)

/** A message as `/api/traffic` serves it. */
export type TrafficMessage = {
  id: number;
  docket?: string | null;
  from: string;
  from_block?: string | null;
  from_app?: string | null;
  from_member?: string | null;
  to: string;
  to_block?: string | null;
  to_app?: string | null;
  to_member?: string | null;
  subject?: string | null;
  excerpt: string;
  size: number;
  options?: string[];
  choice?: string | null;
  reply_to?: number | null;
  status: string;
  why?: string | null;
  created_at: string;
  updated_at: string;
  body?: string;
};

/** A prompt you queued for a working agent, or a Fleet v2 remote delivery, as `/api/traffic` serves it. */
export type TrafficPrompt = {
  id: number;
  docket: string;
  to?: string | null;
  to_block: string;
  to_app?: string | null;
  excerpt: string;
  size: number;
  status: string;
  state?: string | null;
  kind?: string | null;
  disposition?: string | null;
  delivery?: string | null;
  binding?: string | null;
  worker?: string | null;
  remote?: boolean;
  created_at: string;
  sent_at?: string | null;
  body?: string;
};

export type TrafficAnswer = {
  now: string;
  since: string;
  cursor: string;
  whole: boolean;
  /** Cut at the hub's row limit: ask again from `cursor` for the rest. */
  more?: boolean;
  messages: TrafficMessage[];
  /** Every prompt worth showing, each time: the window's, the waiting, and those sent since the cursor. */
  prompts: TrafficPrompt[];
};

/** One thing that moved: a message, or a prompt you queued. */
export type Item = {
  /** `m12` for message #12, `p3` for queued prompt 3. */
  uid: string;
  kind: "message" | "prompt";
  id: number;
  /** Node keys (see `keyOf`). */
  from: string;
  to: string;
  /** The addresses as the hub wrote them: the names shown for panes it no longer sees. */
  fromAddr: string;
  toAddr: string | null;
  fromApp: string | null;
  toApp: string | null;
  fromMember: string | null;
  docket: string | null;
  subject: string | null;
  excerpt: string;
  size: number;
  options: string[];
  choice: string | null;
  replyTo: number | null;
  status: string;
  why: string | null;
  /** Fleet v2 remote delivery metadata, when sent to a worker binding. */
  remote?: boolean;
  worker?: string | null;
  /** Milliseconds since the epoch. */
  created: number;
  updated: number;
};

/** You, and Wheelhouse itself, as nodes. */
export const YOU = "me";
export const HUB = "wheelhouse";

/** Still moving: waiting for a pane's gap between turns, for your answer, or for you to let a teammate's in. */
export const FLIGHT = new Set(["queued", "open", "waiting", "sending"]);
/** Arrived: typed into the pane, read, answered, or (for Wheelhouse's own asks) taken off the record. */
export const LANDED = new Set(["delivered", "read", "answered", "done", "sent"]);
/** Didn't arrive: given up on, dropped by you, or taken back. */
export const FAILED = new Set(["failed", "dropped", "cancelled"]);

export type Phase = "flight" | "landed" | "failed" | "elsewhere";
/** Where a status leaves a message. `remote`: a teammate's hub delivers it. */
export const phaseOf = (status: string): Phase => (FLIGHT.has(status) ? "flight" : LANDED.has(status) ? "landed" : FAILED.has(status) ? "failed" : "elsewhere");

/** A node's key: the pane's block when there is one, else the address (`me`, `wheelhouse`, `@D-12`). */
export function keyOf(addr: string, block?: string | null): string {
  if (block) return block;
  if (addr === YOU) return YOU;
  if (addr === HUB) return HUB;
  return addr || "?";
}

const ms = (s?: string | null) => (s ? Date.parse(s) : NaN);

export function fromMessage(m: TrafficMessage): Item {
  return {
    uid: `m${m.id}`,
    kind: "message",
    id: m.id,
    from: keyOf(m.from, m.from_block),
    to: keyOf(m.to, m.to_block),
    fromAddr: m.from,
    toAddr: m.to,
    fromApp: m.from_app ?? null,
    toApp: m.to_app ?? null,
    fromMember: m.from_member ?? null,
    docket: m.docket ?? null,
    subject: m.subject ?? null,
    excerpt: m.excerpt ?? "",
    size: m.size ?? 0,
    options: m.options ?? [],
    choice: m.choice ?? null,
    replyTo: m.reply_to ?? null,
    status: m.status,
    why: m.why ?? null,
    created: ms(m.created_at),
    updated: ms(m.updated_at),
  };
}

export function fromPrompt(p: TrafficPrompt): Item {
  const why =
    p.state === "uncertain"
      ? "may have gone in"
      : p.state === "refused"
        ? "nothing was typed"
        : p.state === "stale"
          ? "pane moved on"
          : null;
  const item: Item = {
    uid: `p${p.id}`,
    kind: "prompt",
    id: p.id,
    from: YOU,
    to: p.to_block,
    fromAddr: YOU,
    toAddr: p.to ?? null,
    fromApp: null,
    toApp: p.to_app ?? null,
    fromMember: null,
    docket: p.docket,
    subject: null,
    excerpt: p.excerpt ?? "",
    size: p.size ?? 0,
    options: [],
    choice: null,
    replyTo: null,
    status: p.status,
    why,
    created: ms(p.created_at),
    updated: ms(p.sent_at ?? p.created_at),
  };
  if (p.remote) item.remote = true;
  if (p.worker) item.worker = p.worker;
  return item;
}

/** What one answer changed in the items held. */
export type Fold = {
  /** New since the last answer (not on a whole read: those were already there). */
  arrived: Item[];
  /** Held already, with another status now. */
  moved: { item: Item; was: string }[];
  /** Whether anything shown changed. */
  changed: boolean;
};

/**
 * Fold an answer into `held` (changed in place). On a whole read (`first`)
 * nothing counts as arrived: it was there before the view opened. A row
 * that comes again unchanged (the cursor's own millisecond) changes nothing.
 */
export function fold(held: Map<string, Item>, a: TrafficAnswer, first: boolean): Fold {
  const out: Fold = { arrived: [], moved: [], changed: false };
  const rows = [...a.messages.map(fromMessage), ...a.prompts.map(fromPrompt)].sort((x, y) => x.created - y.created || x.id - y.id);
  // Prompts come whole every time (src/traffic.rs): one that was waiting and
  // isn't in this answer was taken back; one that wasn't is out of the window.
  const came = new Set(a.prompts.map((q) => `p${q.id}`));
  for (const [uid, was] of held) {
    if (was.kind !== "prompt" || came.has(uid)) continue;
    out.changed = true;
    if (FLIGHT.has(was.status)) {
      const it = { ...was, status: "cancelled" };
      held.set(uid, it);
      out.moved.push({ item: it, was: was.status });
    } else held.delete(uid);
  }
  for (const it of rows) {
    const was = held.get(it.uid);
    if (was) {
      if (was.status === it.status && was.updated === it.updated && was.toApp === it.toApp && was.fromApp === it.fromApp) continue;
      held.set(it.uid, it);
      out.changed = true;
      if (was.status !== it.status) out.moved.push({ item: it, was: was.status });
    } else {
      held.set(it.uid, it);
      out.changed = true;
      if (!first) out.arrived.push(it);
    }
  }
  return out;
}

/**
 * Forget what's out of the window and done with: an after-read brings any
 * message that changed, however old, and a view can stay open for days.
 * In-flight ones stay, whatever their age. Returns how many went.
 */
export function prune(held: Map<string, Item>, now: number, windowMs: number): number {
  let n = 0;
  for (const [uid, it] of held)
    if (!FLIGHT.has(it.status) && it.created < now - windowMs) {
      held.delete(uid);
      n++;
    }
  return n;
}

/** Whether an item shows in a window ending now: sent in it, or still in flight; your prompts only when asked for. */
export function shows(it: Item, now: number, windowMs: number, prompts: boolean): boolean {
  if (it.kind === "prompt" && !prompts) return false;
  return it.created >= now - windowMs || FLIGHT.has(it.status);
}

/** A line between two nodes: how many went either way, and when the last went. */
export type Edge = { key: string; a: string; b: string; n: number; last: number };

export function edgesOf(items: Iterable<Item>): Edge[] {
  const m = new Map<string, Edge>();
  for (const it of items) {
    if (it.from === it.to) continue;
    const [a, b] = it.from < it.to ? [it.from, it.to] : [it.to, it.from];
    const key = `${a}|${b}`;
    const e = m.get(key) ?? { key, a, b, n: 0, last: 0 };
    e.n++;
    e.last = Math.max(e.last, it.created || 0);
    m.set(key, e);
  }
  return [...m.values()];
}

/** How many are waiting for each node: queued for its pane, or open for you. */
export function waitingBy(items: Iterable<Item>): Map<string, number> {
  const m = new Map<string, number>();
  for (const it of items) if (FLIGHT.has(it.status)) m.set(it.to, (m.get(it.to) ?? 0) + 1);
  return m;
}

/** The median time from sent to typed in, over the messages delivered (null when none were). */
export function medianDelivery(items: Iterable<Item>): number | null {
  const d: number[] = [];
  for (const it of items) if (it.kind === "message" && it.status === "delivered" && Number.isFinite(it.updated - it.created)) d.push(Math.max(0, it.updated - it.created));
  if (!d.length) return null;
  d.sort((x, y) => x - y);
  return d.length % 2 ? d[(d.length - 1) / 2] : (d[d.length / 2 - 1] + d[d.length / 2]) / 2;
}

/** A span for people: `340 ms`, `2.1 s`, `4 min`, `1.5 h`. */
export function span(msIn: number): string {
  if (!Number.isFinite(msIn)) return "";
  const v = Math.max(0, msIn);
  if (v < 1000) return `${Math.round(v)} ms`;
  if (v < 60_000) return `${(v / 1000).toFixed(1)} s`;
  if (v < 3_600_000) return `${Math.round(v / 60_000)} min`;
  return `${(v / 3_600_000).toFixed(1)} h`;
}

/** What a row says about its timing: how long it's waited, or how long it took. */
export function timing(it: Item, now: number): string {
  if (FLIGHT.has(it.status)) return `waiting ${span(now - it.created)}`;
  if (it.status === "delivered" || it.status === "sent") return `in after ${span(it.updated - it.created)}`;
  if (it.status === "answered") return `answered after ${span(it.updated - it.created)}`;
  if (it.status === "read") return `read after ${span(it.updated - it.created)}`;
  return "";
}

/** A live agent as the graph needs it (a subset of `HubAgent`). */
export type AgentLite = {
  block: string;
  binding?: string | null;
  worker?: string | null;
  alias?: string | null;
  remote?: boolean;
  app?: string | null;
  state?: string | null;
  rex_session?: string | null;
  pane?: string | null;
  docket?: string | null;
  msg?: string | null;
};

/** A node's name: the address its messages used (what agents call it), else its live pane's, else its block's tail. */
export function nameOf(key: string, addr: string | undefined, agent: AgentLite | undefined): string {
  if (key === YOU) return "You";
  if (key === HUB) return "Wheelhouse";
  if (addr) return addr;
  if (agent?.remote && agent.worker) return `${agent.worker}/${agent.alias || agent.docket || agent.app || "agent"}`;
  if (agent?.pane) return agent.rex_session ? `${agent.rex_session}/${agent.pane}` : agent.pane;
  if (agent) return `${agent.app ?? "agent"} ${key.replace(/^(?:block:|binding:)/, "").slice(0, 8)}`;
  return key.replace(/^(?:block:|binding:)/, "").slice(0, 8);
}

/** The addresses each node was called by, latest last: what to name panes the hub no longer sees. */
export function addressesOf(items: Iterable<Item>): Map<string, string> {
  const m = new Map<string, string>();
  const sorted = [...items].sort((a, b) => a.created - b.created);
  for (const it of sorted) {
    if (it.from !== YOU && it.from !== HUB && !it.fromAddr.startsWith("@")) m.set(it.from, it.fromAddr);
    if (it.toAddr && it.to !== YOU && it.to !== HUB && !it.toAddr.startsWith("@")) m.set(it.to, it.toAddr);
  }
  return m;
}

/** The app a node runs: its live agent's, else what its messages said. */
export function appsOf(items: Iterable<Item>): Map<string, string> {
  const m = new Map<string, string>();
  for (const it of items) {
    if (it.fromApp) m.set(it.from, it.fromApp);
    if (it.toApp) m.set(it.to, it.toApp);
  }
  return m;
}

/** Replay timing: gaps between sends squeezed `speed` times, each within [min, max] ms. */
export function replayGaps(items: Item[], speed = 40, min = 120, max = 1400): number[] {
  return items.map((it, i) => (i === 0 ? 0 : Math.min(max, Math.max(min, (it.created - items[i - 1].created) / speed))));
}

/** The windows offered, in seconds. */
export const WINDOWS = [
  { secs: 900, label: "15 min" },
  { secs: 3600, label: "1 hour" },
  { secs: 21600, label: "6 hours" },
  { secs: 86400, label: "1 day" },
] as const;
