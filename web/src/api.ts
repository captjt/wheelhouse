// The hub's API, as the app sees it. See src/server.rs.

import {
  docketNumber,
  isFleetDocket,
  type Fleet,
} from "./fleet.ts";
import { patientText } from "./patience.ts";

/** A terminal multiplexer Wheelhouse's agents run in. See docs/runtimes.md. */
export type RuntimeName = "rex";

/** A runtime as the hub follows it: `runtimes` in /api/state. */
export type RuntimeLink = {
  name: RuntimeName;
  title: string;
  connected: boolean;
  error?: string | null;
  installed: boolean;
  agents: number;
  spawn: boolean;
};

/** The runtime a pane id is in. Rex is the sole runtime. */
export const runtimeOf = (_block?: string | null): RuntimeName => "rex";
export const runtimeTitle = (_r?: RuntimeName | string | null): string => "Rex";

/** Put Rex first wherever runtimes are listed. */
export function orderRuntimes<T extends { name: string }>(
  rs: readonly T[],
): T[] {
  const rank = (n: string) => (n === "rex" ? 0 : 1);
  return [...rs].sort((a, b) => rank(a.name) - rank(b.name));
}

/** Where a docket's agent runs, for people: "Rex". */
export const paneRuntime = (
  d?: { live?: Live | null; agent?: AgentRef | null } | null,
): string => {
  if (d?.live?.runtime) return runtimeTitle(d.live.runtime);
  const block = d?.live?.block || d?.agent?.block;
  return block ? runtimeTitle(runtimeOf(block)) : "Rex";
};

/** The Open button's label for a pane: "Open in Rex". */
export const openLabel = (
  d?: { live?: Live | null; agent?: AgentRef | null } | null,
  block?: string | null,
): string =>
  `Open in ${block ? runtimeTitle(runtimeOf(block)) : paneRuntime(d)}`;

/** A live Fleet v2 remote binding attached to a docket in `/api/state` and `/api/dockets/{id}`. */
export type RemoteLive = {
  block: string;
  app: string;
  role?: string | null;
  state: string;
  attempt_phase?: string | null;
  state_since?: string | null;
  since?: string | null;
  msg?: string | null;
  worker: string;
  host: string;
  binding: string;
  run: string;
  alias: string;
  generation: number;
  remote: true;
  unreachable?: boolean;
  /** True when the remote worker negotiated `"terminal.v1"` and is reachable. */
  terminal_interactive?: boolean;
  prompt?: {
    record: string;
    updated_at: string;
    kind?: string | null;
    words?: string | null;
    digest: string;
    options?: PromptOption[];
  } | null;
  prompt_digest?: string | null;
  blocked_by?: { delivery: string; state: string } | null;
  last_turn?: string | null;
  turn_at?: string | null;
};

/** Extract the worker label from a `worker:<label>` host string, if it is one. */
export const workerFromHost = (host?: string | null): string | null =>
  host && host.startsWith("worker:") ? host.slice("worker:".length) || null : null;

/** Whether an agent app supports mid-turn steering (`Delivery { steer: true }`). */
export const supportsSteer = (app?: string | null): boolean =>
  app === "claude-code" || app === "claude" || app === "codex" || app === "agy" || app === "antigravity";

/** Project a docket's local `live` or Fleet v2 `remote_live` into a unified `Live` object. */
export function effectiveLive(d?: Pick<Docket, "live" | "remote_live"> | null): Live | null {
  if (!d) return null;
  if (d.live) return d.live;
  const rl = d.remote_live;
  if (!rl) return null;
  const unreachable = !!rl.unreachable;
  const kind = rl.prompt?.kind ?? null;
  const isPerm = (kind ?? "permission") === "permission";
  return {
    block: rl.binding || rl.block,
    runtime: "rex",
    host: rl.host,
    record: rl.prompt?.record ?? null,
    answerable: !unreachable && rl.state === "blocked" && !!rl.prompt?.digest && isPerm,
    short: !unreachable && rl.state === "blocked" && !!rl.prompt?.digest && isPerm && (rl.prompt?.words ? rl.prompt.words.split("\n").length <= 4 : false),
    pickable: !unreachable && rl.state === "blocked" && kind === "question",
    steer: !unreachable && supportsSteer(rl.app),
    stale: false,
    app: rl.app,
    state: rl.state,
    kind,
    msg: rl.msg ?? rl.prompt?.words ?? null,
    since: rl.since ?? rl.state_since ?? null,
    rex_session: rl.worker,
    pane: rl.alias,
    remote: true,
    worker: rl.worker,
    binding: rl.binding,
    run: rl.run,
    alias: rl.alias,
    generation: rl.generation,
    unreachable,
    options: rl.prompt?.options,
  };
}

/** The quiet badge on a stale pane ("Rex lost" or "<worker> unreachable"), or null when live. */
export const staleBadge = (
  live?: Pick<Live, "block" | "runtime" | "stale" | "host"> & { unreachable?: boolean; worker?: string | null } | null,
): string | null =>
  live?.unreachable
    ? `${live.worker || workerFromHost(live.host) || "worker"} unreachable`
    : live?.stale
      ? `${runtimeTitle(live.runtime ?? runtimeOf(live.block))} lost`
      : null;

/** Plain-text reason actions are disabled on a stale pane, from `runtimes[].error`. */
export function staleReason(
  s: Pick<HubState, "runtimes"> | null | undefined,
  live?: (Pick<Live, "block" | "runtime" | "stale" | "host"> & { unreachable?: boolean; worker?: string | null }) | null,
): string | null {
  if (live?.unreachable) {
    const w = live.worker || workerFromHost(live.host) || "the worker";
    return `Not heard from ${w}: actions come back once it reconnects`;
  }
  if (!live?.stale) return null;
  const name = live.runtime ?? runtimeOf(live.block);
  const title = runtimeTitle(name);
  const err =
    s?.runtimes?.find((r) => r.name === name)?.error?.trim() ||
    s?.runtimes?.find((r) => r.name === "rex")?.error?.trim() ||
    `${title} isn't running`;
  return err.endsWith("isn't running")
    ? `${err}: actions come back when it does`
    : `${err}: actions come back when ${title} reconnects`;
}

/** One-line muted reason inside a stale ask callout or phone ask row. */
export function staleAnswerReason(
  s: Pick<HubState, "runtimes"> | null | undefined,
  live?: (Pick<Live, "block" | "runtime" | "stale" | "host"> & { unreachable?: boolean; worker?: string | null }) | null,
): string | null {
  if (live?.unreachable) {
    const w = live.worker || workerFromHost(live.host) || "the worker";
    return `Not heard from ${w}: you can answer once it reconnects.`;
  }
  if (!live?.stale) return null;
  const name = live.runtime ?? runtimeOf(live.block);
  const title = runtimeTitle(name);
  const err =
    s?.runtimes?.find((r) => r.name === name)?.error?.trim() ||
    s?.runtimes?.find((r) => r.name === "rex")?.error?.trim() ||
    `${title} isn't running`;
  return `${err}: you can answer once it's back.`;
}

/** Which pane actions are enabled right now, and why not when stale. */
export function paneActions(
  s: Pick<HubState, "runtimes"> | null | undefined,
  live?: Live | null,
) {
  const stale = !!live?.stale || !!live?.unreachable;
  const badge = staleBadge(live);
  const reason = staleReason(s, live);
  const state = live?.state;
  return {
    stale,
    badge,
    reason,
    canApprove: !!live?.answerable && !stale,
    canDeny: !!live?.answerable && !stale,
    canPick: !!live?.pickable && state === "blocked" && !stale,
    canSend: !!live && state !== "error" && !stale,
    canSteer:
      !!live &&
      (state === "working" || state === "starting") &&
      !!live.steer &&
      !stale,
    canOpen: !!live && !stale,
  };
}

/** The agents on a docket now. An older hub's docket: its one agent, when live. */
export const agentsOn = (d?: Docket | null): DocketAgent[] => {
  if (!d) return [];
  if (d.agents) return d.agents.filter((a) => a.on);
  return d.agent && d.live
    ? [
        {
          ...d.agent,
          session: d.session,
          joined_at: d.created_at,
          active_at: d.updated_at,
          on: true,
          live: d.live,
        },
      ]
    : [];
};

/** The agents on a docket whose panes are live now, the lead first. */
/** An agent in the hub's state: a live pane or Fleet v2 remote binding, and the docket it's on. */
export type HubAgent = Live & {
  docket?: string | null;
  title?: string | null;
  role?: string | null;
  remote?: boolean;
  worker?: string | null;
  binding?: string | null;
  run?: string | null;
  alias?: string | null;
  generation?: number | null;
  updated_at?: string | null;
  unreachable?: boolean;
  blocked_by?: { delivery: string; state: string } | null;
  prompt_digest?: string | null;
  plain?: boolean;
};

/** Where an agent sorts among others: what needs you, then what failed, then what's working, then the rest. */
export const agentStateRank = (state?: string | null) =>
  ({ blocked: 0, error: 1, working: 2, waking: 2, starting: 3, suspended: 4 })[state ?? ""] ?? 4;

/**
 * The Agents view's groups: by the session each pane is in (or worker for remote
 * bindings), or the docket each is on. In each group what needs you comes first.
 * Dockets with an agent that needs you (or failed) go on top, then those with the
 * most agents, then the newest; sessions go by name.
 */
export function groupAgents(
  agents: HubAgent[],
  by: "session" | "docket",
): [string, HubAgent[]][] {
  const keyOf = (a: HubAgent) =>
    by === "docket"
      ? a.docket || "—"
      : a.rex_session || (a.worker ? `on ${a.worker}` : "—");
  const m = new Map<string, HubAgent[]>();
  // A stable sort: agents of one rank keep the hub's order.
  for (const a of [...agents].sort(
    (x, y) => agentStateRank(x.state) - agentStateRank(y.state),
  )) {
    const k = keyOf(a);
    m.set(k, [...(m.get(k) ?? []), a]);
  }
  const n = docketNumber;
  // A group's first agent is its most pressing; working and the rest weigh the same.
  const urgent = (l: HubAgent[]) => Math.min(agentStateRank(l[0]?.state), 2);
  return [...m.entries()].sort((a, b) =>
    by === "docket"
      ? urgent(a[1]) - urgent(b[1]) ||
        b[1].length - a[1].length ||
        n(b[0]) - n(a[0])
      : a[0].localeCompare(b[0]),
  );
}

export const liveAgents = (d?: Docket | null): DocketAgent[] => {
  const on = agentsOn(d).filter((a) => a.live);
  return on.sort(
    (a, b) => Number(b.block === d?.lead) - Number(a.block === d?.lead),
  );
};

/** What an agent did when it came off a docket: "left", with the reason
 * when it gave one (`wh leave --reason`). With none, the hub writes "left". */
export const leftWords = (reason?: string | null): string =>
  reason && reason.trim() && reason.trim() !== "left" ? `left: ${reason.trim()}` : "left";

/** An agent, for people, beside others on its docket: its role, else its pane, else its app. */
export const agentLabel = (
  a?: { role?: string | null; pane?: string; app: string } | null,
): string => (a ? a.role || a.pane || appName(a.app) : "the agent");

/** The agent an entry names (`data.block`, or an agent actor's `block`), on a docket that may have several.
 * An entry from before agents were named (no pane) is the docket's agent's only when it has had one:
 * with several, it's no one's in particular, never the agent that happens to lead now. */
export const agentOfEntry = (
  d: Docket,
  e: { actor?: Record<string, unknown>; data?: Record<string, unknown> },
): DocketAgent | AgentRef | undefined => {
  const block = entryBlock(e);
  if (block)
    return (
      d.agents
        ?.slice()
        .reverse()
        .find((a) => a.block === block) ??
      ((d.agents?.length ?? 0) > 1 ? undefined : d.agent)
    );
  return (d.agents?.length ?? 0) > 1 ? undefined : d.agent;
};

/** The pane an entry names as its agent's, if any. */
export const entryBlock = (e: {
  actor?: Record<string, unknown>;
  data?: Record<string, unknown>;
}): string | undefined =>
  (e.data?.block as string | undefined) ||
  (e.data?.agent as { block?: string } | undefined)?.block ||
  (e.actor?.block as string | undefined) ||
  undefined;

/** Whether a prompt can be answered where it's shown cut short: an older hub doesn't say, so answerable. */
export const quick = (l?: Live | null): boolean =>
  !!l?.answerable && (l.short ?? true);

/** A permission prompt that says nothing of what it asks, said plainly
 *  (never a blank card); null when it has words. */
export function wordlessAsk(
  l?: Live | null,
  app?: string | null,
): string | null {
  if (
    !l ||
    l.state !== "blocked" ||
    l.kind !== "permission" ||
    (l.msg ?? "").trim()
  )
    return null;
  const host = workerFromHost(l.host) ?? l.host;
  return `${host ? `${host}'s agent` : appName(app ?? l.app)} asks permission; it didn't say for what`;
}

/** The runtime the hub follows now, for people: "Rex". */
export const followedRuntimes = (
  s?: { runtimes?: RuntimeLink[] } | null,
): string => {
  const on = s?.runtimes
    ? orderRuntimes(s.runtimes)
        .filter((r) => r.connected)
        .map((r) => r.title)
    : ["Rex"];
  return on.length ? on.join(" and ") : "Rex";
};

/** Where new agents open, for people. */
export const spawnRuntime = (s?: { runtimes?: RuntimeLink[] } | null): string =>
  s?.runtimes?.find((r) => r.spawn)?.title ?? "Rex";

export type PromptOptionKind = "approve" | "always_allow" | "deny" | "always_deny";

/** One selectable numbered option on an agent's permission prompt (e.g. Antigravity's 1..=N). */
export type PromptOption = {
  n: number;
  label: string;
  kind: PromptOptionKind;
};

/** True when a permission prompt offers more than binary Approve/Deny (e.g. Antigravity's 4 numbered options). */
export const hasMultiOptions = (opts?: PromptOption[] | null): opts is PromptOption[] =>
  !!opts && opts.length > 0 && (opts.length > 2 || opts.some((o) => o.kind === "always_allow" || o.kind === "always_deny"));

export type Live = {
  block: string;
  /** The runtime the pane is in (older hubs leave it out: Rex). */
  runtime?: RuntimeName;
  /** The machine it runs on (a Rex host or worker), none for this Mac. */
  host?: string | null;
  record?: string | null;
  /** Wheelhouse can answer this prompt with a key (a Claude Code permission). */
  answerable?: boolean;
  /** It can also be answered where it's shown cut short (a menu, a row, the palette): one short line. */
  short?: boolean;
  /** It's a question picker the hub reads and answers (Claude Code's): GET /api/dockets/{id}/picker. */
  pickable?: boolean;
  /** It takes a message mid-turn (steering): Claude Code, Codex. */
  steer?: boolean;
  /** The runtime that owns this pane is disconnected: its state is kept, actions wait for it to come back. */
  stale?: boolean;
  app: string;
  state: string;
  kind?: string | null;
  msg?: string | null;
  since?: string | null;
  rex_session: string;
  pane: string;
  cwd?: string | null;
  /** Fleet v2 remote binding fields when projected from `/api/state` `remote_live` or `agents[]`. */
  remote?: boolean;
  worker?: string | null;
  binding?: string | null;
  run?: string | null;
  alias?: string | null;
  generation?: number | null;
  unreachable?: boolean;
  /** Numbered permission options read off the pane's screen (e.g. Antigravity's 1..=N). */
  options?: PromptOption[];
};

export type AgentRef = {
  app: string;
  host: string;
  block: string;
  rex_session: string;
  pane: string;
  cwd?: string | null;
};

/** One agent on a docket (src/record/fold.rs `DocketAgent`), as the hub serves it. */
export type DocketAgent = AgentRef & {
  session?: string | null;
  /** What it's there for: `Build builder`, `claude reviewer`, `tests`. */
  role?: string | null;
  round?: number | null;
  joined_at: string;
  active_at: string;
  left_at?: string | null;
  left?: string | null;
  /** Still on the docket. */
  on: boolean;
  runtime?: RuntimeName;
  /** What it's doing now, when its pane is live. */
  live?: Live | null;
  /** Fleet v2 remote live state when this agent runs on an enrolled worker. */
  remote_live?: RemoteLive | null;
  /** Its message address, when live. */
  addr?: string | null;
  /** On a shared docket, the workspace member whose agent it is; none for this hub's own dockets. */
  member?: string | null;
};

/** Per-model breakdown inside `DocketUsage`. */
export type DocketUsageModel = {
  provider: string;
  model: string;
  tokens: number;
  cost_micros: number;
  cost_usd: number;
};

/** Per-docket cost & sandbox budget state (`DocketUsage.budget`). */
export type DocketBudget = {
  warn_usd?: number | null;
  cap_usd?: number | null;
  max_sandboxes?: number | null;
  override_cap_usd?: number | null;
  unlimited?: boolean;
  effective_cap_usd?: number | null;
  warn_exceeded?: boolean;
  cap_exceeded?: boolean;
  sandbox_cap_exceeded?: boolean;
};

/** Per-docket usage & budget telemetry (`docket.usage` and `GET /api/v1/dockets/{id}/usage`). */
export type DocketUsage = {
  docket: string;
  tokens: number;
  input_tokens?: number;
  output_tokens?: number;
  cache_read_tokens?: number;
  cache_write_tokens?: number;
  cost_micros: number;
  cost_usd: number;
  unpriced_tokens?: number;
  by_model?: DocketUsageModel[];
  sandbox_runs: number;
  sandbox_active_runs?: number;
  sandbox_active_secs?: number;
  budget?: DocketBudget | null;
};

/** Sandboxes breakdown on `GET /api/recap`. */
export type RecapSandboxes = {
  runs: number;
  dockets: number;
  active_secs: number;
  tokens: number;
  cost_micros: number;
  cost_usd: number;
};

/** Compact token count formatter (`420`, `14k`, `1.2M`, `1.5B`). */
export function formatCompactTokens(n?: number | null): string {
  if (!n || !Number.isFinite(n) || n <= 0) return "0";
  if (n >= 1e9) return `${(n / 1e9).toFixed(1)}B`;
  if (n >= 1e6) return `${(n / 1e6).toFixed(n >= 1e7 ? 0 : 1)}M`;
  if (n >= 1e4) return `${Math.round(n / 1e3)}k`;
  return Math.round(n).toLocaleString();
}

/** Compact active duration formatter (`0s`, `45s`, `12m`, `2h 15m`, `1d 3h`). */
export function formatActiveDuration(secs?: number | null): string {
  if (secs == null || !Number.isFinite(secs) || secs <= 0) return "0s";
  const s = Math.round(secs);
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.round(s / 60)}m`;
  if (s < 86400) {
    const h = Math.floor(s / 3600);
    const m = Math.round((s % 3600) / 60);
    return m > 0 ? `${h}h ${m}m` : `${h}h`;
  }
  const d = Math.floor(s / 86400);
  const h = Math.round((s % 86400) / 3600);
  return h > 0 ? `${d}d ${h}h` : `${d}d`;
}

export type DocketUsageSummary = {
  visible: boolean;
  tone: "idle" | "warn" | "error";
  costPct: number | null;
  sandboxPct: number | null;
  effectiveCapUsd: number | null;
  maxSandboxes: number | null;
  warnExceeded: boolean;
  capExceeded: boolean;
  sandboxCapExceeded: boolean;
  unlimited: boolean;
  hasOverride: boolean;
};

/** Derive display visibility, cap progress fractions, and warning/error tone for `DocketUsage`. */
export function summarizeDocketUsage(u?: DocketUsage | null): DocketUsageSummary {
  if (!u) {
    return {
      visible: false,
      tone: "idle",
      costPct: null,
      sandboxPct: null,
      effectiveCapUsd: null,
      maxSandboxes: null,
      warnExceeded: false,
      capExceeded: false,
      sandboxCapExceeded: false,
      unlimited: false,
      hasOverride: false,
    };
  }
  const b = u.budget ?? null;
  const unlimited = Boolean(b?.unlimited);
  const effectiveCapUsd =
    !unlimited && typeof b?.effective_cap_usd === "number" && b.effective_cap_usd > 0
      ? b.effective_cap_usd
      : !unlimited && typeof b?.override_cap_usd === "number" && b.override_cap_usd > 0
        ? b.override_cap_usd
        : !unlimited && typeof b?.cap_usd === "number" && b.cap_usd > 0
          ? b.cap_usd
          : null;
  const maxSandboxes = !unlimited && typeof b?.max_sandboxes === "number" && b.max_sandboxes > 0 ? b.max_sandboxes : null;
  const costPct = effectiveCapUsd ? Math.min(1, Math.max(0, (u.cost_usd ?? 0) / effectiveCapUsd)) : null;
  const sandboxPct = maxSandboxes ? Math.min(1, Math.max(0, (u.sandbox_runs ?? 0) / maxSandboxes)) : null;
  const capExceeded = Boolean(b?.cap_exceeded);
  const sandboxCapExceeded = Boolean(b?.sandbox_cap_exceeded);
  const warnExceeded = Boolean(b?.warn_exceeded);
  const hasOverride = unlimited || (typeof b?.override_cap_usd === "number" && b.override_cap_usd > 0);
  const visible =
    u.tokens > 0 ||
    u.cost_micros > 0 ||
    u.cost_usd > 0 ||
    u.sandbox_runs > 0 ||
    effectiveCapUsd !== null ||
    maxSandboxes !== null ||
    capExceeded ||
    warnExceeded ||
    sandboxCapExceeded ||
    hasOverride;
  const tone: "idle" | "warn" | "error" =
    capExceeded || sandboxCapExceeded ? "error" : warnExceeded ? "warn" : "idle";
  return {
    visible,
    tone,
    costPct,
    sandboxPct,
    effectiveCapUsd,
    maxSandboxes,
    warnExceeded,
    capExceeded,
    sandboxCapExceeded,
    unlimited,
    hasOverride,
  };
}

export const docketUsagePath = (id: string) => `/api/v1/dockets/${encodeURIComponent(id)}/usage`;
export const docketBudgetOverridePath = (id: string) => `/api/v1/dockets/${encodeURIComponent(id)}/budget-override`;

/** Request body for `POST /api/v1/dockets/{id}/budget-override`. */
export type BudgetOverrideRequest = {
  cap_usd: number | null;
  unlimited: boolean;
};

/** Update a docket's owner cost-cap override (`POST /api/v1/dockets/{id}/budget-override`). */
export function setDocketBudgetOverride(id: string, body: BudgetOverrideRequest): Promise<DocketUsage> {
  return post<DocketUsage>(docketBudgetOverridePath(id), body);
}

export type Docket = {
  id: string;
  title: string;
  title_source: string;
  status: "todo" | "in_progress" | "done" | "dropped";
  protocol: string;
  agent?: AgentRef;
  session?: string;
  prompts: number;
  turns: number;
  notes: number;
  last_prompt?: string;
  last_turn?: string;
  released?: string;
  created_at: string;
  updated_at: string;
  ended_at?: string;
  entries: number;
  head: string;
  short_head: string;
  live: Live | null;
  /** Lead active Fleet v2 remote binding on this docket, when any. */
  remote_live?: RemoteLive | null;
  /** All active Fleet v2 remote bindings on this docket. */
  remote_agents?: RemoteLive[];
  /** Every agent that's been on it (on /api/state, only those on it now). Older hubs leave it out. */
  agents?: DocketAgent[];
  /** The pane of the agent shown first: the one that needs you most. */
  lead?: string | null;
  quick: boolean;
  intent?: {
    body: string;
    source: string;
    by: string;
    at: string;
    seq: number;
  };
  intent_versions?: number;
  linear?: LinearRef;
  /** Other issues linked beside it: a PR can address more than one. */
  linear_also?: { key: string; url?: string | null; title?: string | null }[];
  review?: ReviewRef;
  /** Why it's on hold (Build and Review take no steps), or null. */
  hold?: string | null;
  /** Closed with nothing witnessed behind it: your reason. */
  closed_on?: string | null;
  /** Its witnessed checks, the latest of each. */
  checks?: Record<
    string,
    { ok: boolean; head: string; at: string; required: boolean }
  > | null;
  /** A local docket that was shared: the shared docket it went on as (`ACME-31`). */
  shared_as?: string | null;
  /** A shared docket: who shared it, and from which of their dockets (`jordan/D-12`). */
  shared_from?: string | null;
  /** A shared docket's owners and members, by handle. */
  owners?: string[];
  members?: string[];
  /** Per-docket usage & budget cap summary (`GET /api/dockets/{id}`). */
  usage?: DocketUsage | null;
};

/** One witnessed check: the hub ran it itself, at a commit (src/checks.rs). */
export type CheckRun = {
  name: string;
  command: string;
  required: boolean;
  /** null: it timed out. */
  exit: number | null;
  ok: boolean;
  ms: number;
  head: string;
  dirty?: boolean;
  /** `sha256:<hex>` of what it printed. */
  output?: string | null;
  run?: string;
  why?: string | null;
  seq: number;
  at: string;
  repo?: string | null;
  mark?: "witnessed" | "checkable" | "said" | string;
};

/** A checker's judgment, said by the checker. */
export type VerdictView = {
  seq: number;
  at: string;
  n?: number | null;
  verdict?: string | null;
  findings?: number | null;
  summary?: string | null;
  by: string;
  role?: string | null;
  /** From a session other than the builder's; null when it can't say. */
  independent?: boolean | null;
  head?: string | null;
  mark: Mark;
};

export type EvidenceLine = {
  how: "witnessed" | "checkable" | "said";
  what: string;
  seq?: number | null;
  at?: string | null;
};

/** What a docket's done rests on, and what checks it (src/evidence.rs). */
export type Evidence = {
  /** Its intent has acceptance items, so done needs evidence. */
  needs: boolean;
  evidence: EvidenceLine[];
  checks: CheckRun[];
  repo?: string | null;
  configured: { name: string; run: string; required: boolean }[];
  running: boolean;
  verdicts: VerdictView[];
  hold?: string | null;
  closed_on?: string | null;
};

/** What needs your attention beyond your asks, worst first. */
export type Attention = {
  docket?: string | null;
  title: string;
  kind:
    | "build"
    | "review"
    | "failing"
    | "held"
    | "long"
    | "quiet"
    | "word"
    | string;
  text: string;
  at?: string | null;
  /** Where it's settled, when that isn't a docket (a memory conflict: its memory). */
  href?: string | null;
  /** A quarantined run's (kind `quarantined`): its ID. One item per attempt. */
  run?: string | null;
  /**
   * A remote agent's permission prompt (kind `prompt`, from
   * `control::live`). Its run's alias, binding and
   * generation, its worker's label, and the prompt as seen with its digest.
   */
  alias?: string | null;
  binding?: string | null;
  generation?: number | null;
  worker?: string | null;
  prompt?: { record?: string; updated_at?: string; kind?: string | null; words?: string | null; digest?: string; options?: PromptOption[] } | null;
  /** Fleet attention item check name (`workers_reporting`, `duplicate_rex`, `rotation`, `stopped_streams`). */
  check?: string | null;
  /** Fleet attention item subject (`worker:<id>` or `run:<id>`). */
  subject?: string | null;
  /** M4 effect attention item fields (`evidence::attention`). */
  effect?: string | null;
  alert?: "auth_expired" | "rate_limit" | "local_failure" | string | null;
  state?: string | null;
  op_key?: string | null;
  effect_kind?: string | null;
  target?: string | null;
  permitted?: string[] | null;
  /** M4 lineage attention item fields (`evidence::attention`). */
  lineage?: string | null;
  reason?: string | null;
  /** The commands that settle it, as `wh attention` prints them. */
  actions?: string[] | null;
};

export type LinearRef = {
  key: string;
  id?: string | null;
  url?: string | null;
  title?: string | null;
  state?: string | null;
  state_type?: string | null;
  priority?: string | null;
  assignee?: string | null;
  branch?: string | null;
  updated_at?: string | null;
  description?: string | null;
};

export type LinearIssue = {
  id: string;
  identifier: string;
  title: string;
  url: string;
  state?: string | null;
  state_type?: string | null;
  priority?: string | null;
  assignee?: string | null;
  team?: string | null;
  updated_at: string;
};

/** Linear's state type as a docket status, for the icon. */
export const linearStatus = (t?: string | null) =>
  t === "started"
    ? "in_progress"
    : t === "completed"
      ? "done"
      : t === "canceled"
        ? "dropped"
        : "todo";

export type Ask = {
  docket: string;
  /** The asking agent's pane (older hubs leave it out). */
  block?: string;
  title?: string | null;
  what: "blocked" | "failed";
  kind?: string | null;
  msg?: string | null;
  since?: string | null;
  stale?: boolean;
  app: string;
  remote?: boolean;
  host?: string | null;
  worker?: string | null;
  binding?: string | null;
  run?: string | null;
  alias?: string | null;
  generation?: number | null;
  record?: string | null;
  updated_at?: string | null;
  prompt_digest?: string | null;
  unreachable?: boolean;
  blocked_by?: { delivery: string; state: string } | null;
  options?: PromptOption[];
};

export type Msg = {
  id: number;
  docket?: string | null;
  from: string;
  from_app?: string | null;
  /** A teammate's agent's message (docs/teams.md): whose agent it is. */
  from_member?: string | null;
  to: string;
  subject?: string | null;
  body: string;
  options: string[];
  reply_to?: number | null;
  choice?: string | null;
  status: string;
  created_at: string;
  preview?: {
    url: string;
    local: string;
    https_port: number;
    app_port: number;
    down?: string;
  } | null;
};

/** One round of a PR's review, as its history records it. */
export type ReviewRound = {
  round: number;
  verdict: string;
  by?: string;
  head?: string;
  at?: string;
  url?: string | null;
  blocking?: number;
  non_blocking?: number;
  merge_risk?: string | null;
  checker_effort?: string | null;
  tokens?: { total?: number } | null;
  reviewers?: Record<
    string,
    {
      drafted?: number;
      kept?: number;
      only?: number;
      effort?: string | null;
      tokens?: number;
    }
  > | null;
};

/** A PR in the Review protocol. */
export type ReviewPr = {
  key: string;
  full_key: string;
  repo: string;
  pr: number;
  url?: string | null;
  title?: string | null;
  author?: string | null;
  state: string;
  phase?: string | null;
  round: number;
  verdict?: string | null;
  merge_risk?: string | null;
  review_url?: string | null;
  implementation?: string | null;
  docket?: string | null;
  head?: string | null;
  round_head?: string | null;
  reviewers_done?: number | null;
  reviewers_total?: number | null;
  reviewers: { name: string; agent: string; effort?: string | null }[];
  checker_effort?: string | null;
  start_error?: string | null;
  attention?: { kind: string; text: string; round: number } | null;
  posted_at?: string | null;
  updated_at?: string | null;
  history: ReviewRound[];
  /** The checked review of the round in progress, once it's written. */
  /** The checked review, in brief; `digest` names its exact text, so a post is of what you saw. */
  draft?: {
    event: string;
    verdict?: string | null;
    blocking: number;
    non_blocking: number;
    merge_risk?: string | null;
    digest?: string;
  } | null;
  /** How a checked review posts in this PR's repo now: `ask`, `auto` or `rule`. */
  post?: "ask" | "auto" | "rule" | null;
  /** Under a rule, what the hub decided for this round's checked review, and why; `refused` if its post was. */
  post_decision?: {
    auto: boolean;
    why: string;
    refused?: string | null;
  } | null;
};

/** A docket's Build. */
export type BuildTask = {
  docket: string;
  key: string;
  title: string;
  url?: string | null;
  source: string;
  repo: string;
  state: string;
  phase?: string | null;
  branch?: string | null;
  base?: string | null;
  plan_version: number;
  check_n: number;
  fix_used: number;
  last_check?: {
    n: number;
    verdict: string;
    summary?: string;
    findings?: { id: string; severity: string; what: string }[];
  } | null;
  checked_head?: string | null;
  pushed_head?: string | null;
  pr_number?: number | null;
  pr_url?: string | null;
  builder: { agent?: string; effort?: string | null };
  checker: { agent?: string; effort?: string | null };
  decisions: {
    id: string;
    question: string;
    answered: boolean;
    label?: string | null;
  }[];
  asks: string[];
  why?: string | null;
  start_error?: string | null;
  updated_at?: string | null;
  tokens?: number | null;
  attention?: { kind: string; text: string } | null;
  /** Address rounds since the PR opened, and the one in progress. */
  rounds?: number;
  round?: { n: number; summary?: string | null; update?: string | null } | null;
  /** Things open on the PR waiting on "address it?". */
  pending?: number | null;
  /** Reviewers who review the branch blind before the PR opens. */
  prereview?: {
    n: number;
    reviewers?: string[] | null;
    blocking?: number | null;
    non_blocking?: number | null;
  } | null;
};

export type BuildStatus = {
  paused: boolean;
  doing?: string | null;
  config?: {
    path?: string | null;
    repos: string[];
    builder: string;
    checker: string;
    gates: Record<string, string>;
    max_tasks: number;
  } | null;
  config_error?: string | null;
  tasks: BuildTask[];
};

export type ReviewStatus = {
  enabled: boolean;
  paused: boolean;
  /** What posting does now, by default, after any override. */
  post?: "ask" | "auto" | "rule" | null;
  /** `text` ends "A checked review …". */
  post_rule?: { mode: string; text: string } | null;
  /** `wh review post-mode ask|auto`, over every repo's rule. */
  post_override?: "ask" | "auto" | null;
  config?: {
    path: string;
    repos: string[];
    reviewers: { name: string; agent: string }[];
    checker: string;
    /** The config's own posting by default, without the override. */
    post: string;
    /** Repos that post their own way. */
    repo_posts?: Record<string, { mode: string; text: string }>;
    max_rounds: number;
    poll_seconds: number;
  } | null;
  config_error?: string | null;
  last_scan_at?: string | null;
  scan_error?: string | null;
  doing?: string | null;
  rex_reviewer_running: boolean;
  prs: ReviewPr[];
};

export type ReviewRef = {
  key: string;
  repo: string;
  pr: number;
  url?: string | null;
  title?: string | null;
  author?: string | null;
  state?: string | null;
  phase?: string | null;
  round?: number | null;
  verdict?: string | null;
  merge_risk?: string | null;
  review_url?: string | null;
  implementation?: string | null;
};

/** A second hub beside the daily one (Wheelhouse Dev), and the build it runs; null on the daily hub. */
export type Flavor = { name: string; commit: string; branch: string };

export type HubState = {
  review?: ReviewStatus;
  build?: BuildStatus;
  messages: Msg[];
  owner: string;
  flavor?: Flavor | null;
  hooks: boolean;
  linear: boolean;
  rex: { connected: boolean; error?: string | null };
  /** Every runtime, followed or not (older hubs leave it out). */
  runtimes?: RuntimeLink[];
  /** The workspace this hub is a member of (docs/teams.md); `workspace` is null when it's in none. */
  team?: TeamStatus;
  /** Who this hub is in the fleet: its node id and docket prefix (docs/fleet.md). Older hubs leave it out. */
  fleet?: Fleet;
  dockets: Docket[];
  asks: Ask[];
  agents: HubAgent[];
  attention?: Attention[];
  /** What to ask with next, for only what changed since (`?since=`, src/listing.rs). Older hubs leave it out. */
  cursor?: string;
};

/** This hub's workspace, as `/api/team` and `/api/state` serve it (src/team/member.rs `status`). */
export type TeamStatus = {
  workspace: {
    name: string;
    prefix: string;
    url: string;
    id: string;
    you: string;
  } | null;
  online?: boolean;
  error?: string | null;
  members?: {
    handle: string;
    name: string;
    role: "admin" | "member";
    login?: string | null;
    active: boolean;
    joined_at: string;
    you: boolean;
  }[];
  dockets?: {
    id: string;
    title?: string | null;
    status?: Docket["status"] | null;
    owners: string[];
    members: string[];
    agents?:
      | {
          member?: string | null;
          app: string;
          pane: string;
          role?: string | null;
        }[]
      | null;
    halted?: string | null;
  }[];
  aliases?: Record<string, string>;
  outbox?: {
    n: number;
    docket: string;
    status: "queued" | "held" | "refused";
    why?: string | null;
    at: string;
  }[];
  halted?: Record<string, string>;
  log?: { entries: number; head: string };
};

export type Mark = "said" | "witnessed" | "checkable";

export type EntryView = {
  seq: number;
  id: string;
  chain: string;
  kind: string;
  at: string;
  actor: { type: string; id: string; [k: string]: unknown };
  body?: string | null;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  data: any;
  mark: Mark;
  key?: string | null;
};

/** The record as the record view reads it: each entry with its key, mark and problems. */
export type RecordEntry = EntryView & {
  blobs: string[];
  replaces?: string | null;
  keyid?: string | null;
  problems: string[];
};
export type RecordView = {
  docket: string;
  title: string;
  head: string;
  short_head: string;
  keys: { keyid: string; name?: string | null; entries: number }[];
  verify: Verify;
  entries: RecordEntry[];
};

export type Verify = {
  docket: string;
  ok: boolean;
  entries: number;
  head?: string | null;
  problems: string[];
};

/** A question an agent put to you, and the answer that stands, or a decision of your own from the composer (no `message`) (src/decisions.rs). */
export type Decision = {
  key: string;
  question: string;
  options: string[];
  asked_by: string;
  asked_at: string;
  message?: number | null;
  answer?: string | null;
  note?: string | null;
  /** `you`, an agent's app, or `stood` (the recommendation, with the plan). */
  by?: string | null;
  at?: string | null;
};

/** What a call proposes for a docket (src/calls.rs `Proposal`), and what became of it. */
export type Proposal = {
  n: number;
  seq: number;
  at: string;
  /** The call it came from: the number of the entry keeping its transcript. */
  call: number;
  kind: "intent" | "decide" | "instruct" | "ask" | "task";
  docket?: string | null;
  subject?: string | null;
  choice?: string | null;
  question?: string | null;
  options: string[];
  /** An instruction to the docket's agents. */
  text?: string | null;
  title?: string | null;
  /** A task's intent, or the docket's whole intent as the call revised it. */
  intent?: string | null;
  /** For an intent change: the intent version the call was read against. */
  base?: number | null;
  quote: string;
  quote_found: boolean;
  why?: string | null;
  status: "open" | "applied" | "ignored";
  outcome?: {
    seq: number;
    at: string;
    applied?: { docket?: string; did?: string } | null;
    edited?: Record<string, unknown> | null;
  };
};

/** A call kept on a docket: its proposals and how the Listener's reading went (src/calls.rs `view`). */
export type CallView = {
  /** The number of the entry keeping its transcript. */
  call: number;
  title: string;
  at: string;
  listening: {
    state: "started" | "done" | "failed" | "stopped" | null;
    at?: string;
    why?: string | null;
    left_out?: string[] | null;
    proposals?: number | null;
  };
  proposals: Proposal[];
};

export type DocketPage = {
  docket: Docket;
  entries: EntryView[];
  verify: Verify;
  queued?: { id: number; body: string; at: string }[];
  decisions?: Decision[];
  evidence?: Evidence;
  calls?: CallView[];
  usage?: DocketUsage | null;
};

/** A refusal from the hub: its sentence, and its status (409: not now, or not on what was said). */
export type ApiError = Error & { status?: number; body?: unknown };

/** A refusal's sentence: the hub's `{"error": "…"}`, or the owner API's `{"error": {code, message}}`. */
const errorText = (e: unknown): string =>
  e && typeof e === "object" && "message" in e ? String((e as { message: unknown }).message) : String(e);

async function handle<T>(res: Response): Promise<T> {
  const text = await res.text();
  let body: unknown = text;
  try {
    body = JSON.parse(text);
  } catch {
    /* not JSON */
  }
  if (!res.ok) {
    const msg =
      typeof body === "object" && body && "error" in body
        ? errorText((body as { error: unknown }).error)
        : text;
    const err: ApiError = new Error(msg || `${res.status}`);
    err.status = res.status;
    err.body = body;
    throw err;
  }
  return body as T;
}

/**
 * A GET's body as text, so a caller can tell an unchanged answer cheaply.
 * With `quiet`, a hub that says nothing for that long is given up on
 * (patience.ts), and `signal` drops the read at once.
 */
export async function getText(path: string, patience: { quiet?: number; signal?: AbortSignal; onHeard?: () => void } = {}): Promise<string> {
  const headers = { Accept: "application/json" };
  let res: Response;
  let text: string;
  if (patience.quiet !== undefined) {
    ({ res, text } = await patientText(path, { headers }, patience.quiet, patience.signal, patience.onHeard));
  } else {
    res = await fetch(path, { headers });
    text = await res.text();
  }
  if (!res.ok) {
    let msg = text;
    try {
      const b = JSON.parse(text);
      if (b && typeof b === "object" && "error" in b) msg = errorText(b.error);
    } catch {
      /* plain text */
    }
    throw new Error(msg || `${res.status}`);
  }
  return text;
}

export async function get<T>(path: string): Promise<T> {
  return handle<T>(
    await fetch(path, { headers: { Accept: "application/json" } }),
  );
}

export async function post<T>(path: string, body: unknown = {}): Promise<T> {
  return handle<T>(
    await fetch(path, {
      method: "POST",
      headers: { "Content-Type": "application/json", "X-Wheelhouse": "web" },
      body: JSON.stringify(body),
    }),
  );
}

export const appName = (app?: string | null) =>
  app === "claude-code"
    ? "Claude Code"
    : app === "codex"
      ? "Codex"
      : app === "agy"
        ? "Antigravity"
        : app === "pi"
          ? "Pi"
          : app || "Agent";

/** The agents Wheelhouse starts (src/start.rs), in the order its pickers show them. */
export const startApps = ["claude-code", "codex", "agy", "pi"] as const;
export type StartApp = (typeof startApps)[number];

/** The agent to start on a docket: the kind already on it, else Claude Code. */
export const startAppFor = (app?: string | null): StartApp =>
  app === "antigravity"
    ? "agy"
    : (startApps as readonly string[]).includes(app ?? "")
      ? (app as StartApp)
      : "claude-code";

/** An agent's app from the name a message gives it (`from_app`: "Codex"). */
export const appOfName = (name?: string | null): string =>
  startApps.find((a) => appName(a) === name) ?? "claude-code";

/** On a shared docket (docs/teams.md), the teammate an entry's writer
 * belongs to (`sam`, `hub@sam`, `codex@sam`); null when it's yours, or the
 * docket isn't shared. `me` is your handle in the workspace. */
export function mateOf(
  actor: { type: string; id: unknown },
  docket: string,
  me?: string | null,
): string | null {
  // On a fleet docket (`D-12`, `S-3`) what follows `@` is a Mac, never a teammate.
  if (isFleetDocket(docket)) return null;
  const id = String(actor.id);
  const member = id.includes("@")
    ? id.split("@").pop()
    : actor.type === "person"
      ? id
      : undefined;
  return member && member !== "local" && member !== me ? member : null;
}

/** Who wrote an entry, in words: "You", "sam", "Codex", "sam's Codex", "Wheelhouse". */
export function actorName(
  actor: { type: string; id: unknown },
  docket: string,
  me?: string | null,
): string {
  const mate = mateOf(actor, docket, me);
  if (actor.type === "person") return mate ?? "You";
  const whose = mate ? `${mate}'s ` : "";
  if (actor.type === "agent")
    return whose + appName(String(actor.id).split("@")[0]);
  return whose + "Wheelhouse";
}

/** Every lost runtime (installed, disconnected) that still has agents.
 * `text` fits one sidebar line ("Rex lost · 2 agents"); `detail` carries the full reason. */
export function lostRuntimes(
  s?: Pick<HubState, "runtimes"> | null,
): {
  name: RuntimeName;
  title: string;
  agents: number;
  text: string;
  detail: string;
}[] {
  if (!s?.runtimes) return [];
  return orderRuntimes(s.runtimes)
    .filter((r) => r.installed && !r.connected && r.agents > 0)
    .map((r) => {
      const count = `${r.agents} agent${r.agents === 1 ? "" : "s"}`;
      return {
        name: r.name,
        title: r.title,
        agents: r.agents,
        text: `${r.title} lost · ${count}`,
        detail: `${r.error?.trim() || `${r.title} isn't running`} · ${count}`,
      };
    });
}

/** The footer's line: every lost runtime that still has agents, else a down
 * spawn runtime (or all down), else the runtimes followed. Older hubs only say Rex's. */
export function connLine(s: Pick<HubState, "rex" | "runtimes">): {
  ok: boolean;
  text: string;
  title?: string;
  warn?: boolean;
} {
  const rs = orderRuntimes(
    s.runtimes ?? [
      {
        name: "rex" as const,
        title: "Rex",
        connected: s.rex.connected,
        error: s.rex.error,
        installed: true,
        agents: 0,
        spawn: true,
      },
    ],
  );
  const lost = lostRuntimes({ runtimes: rs });
  if (lost.length) {
    const text = lost.map((r) => r.text).join("; ");
    const detail = lost.map((r) => r.detail).join("; ");
    return {
      ok: false,
      warn: true,
      text,
      title: `${detail} (open Settings › Runtime)`,
    };
  }
  const down = rs.find(
    (r) =>
      r.installed && !r.connected && (r.spawn || rs.every((x) => !x.connected)),
  );
  if (down) {
    const err = down.error?.trim();
    const text =
      err && err.toLowerCase().includes(down.title.toLowerCase())
        ? err
        : `${down.title}: ${err || "connecting"}`;
    return {
      ok: false,
      warn: true,
      text,
      title: `${text} (open Settings › Runtime)`,
    };
  }
  const on = rs.filter((r) => r.connected).map((r) => r.title);
  if (!on.length)
    return {
      ok: false,
      text: `${spawnRuntime(s)} isn't installed`,
      title: "Open Settings › Runtime",
    };
  // Normally a single runtime ("Following Rex"); multiple still fit compactly if ever returned.
  return {
    ok: true,
    text: on.length > 1 ? on.join(" · ") : `Following ${on[0]}`,
    title: `Following ${on.join(" and ")}`,
  };
}

/**
 * A fresh mark for one press (32 hex digits): sent with an approve, a deny,
 * a pick or a message, so the same press sent twice (a double tap, a retry)
 * goes into another Mac's agent once.
 */
export function pressNonce(): string {
  const b = new Uint8Array(16);
  crypto.getRandomValues(b);
  return Array.from(b, (x) => x.toString(16).padStart(2, "0")).join("");
}
