// Pure helpers and types for the Subagents view (Subagents.tsx), shared with
// unit tests (web/test/subagents.test.mts) without requiring a DOM.

export type Sub = {
  id: string;
  name: string;
  task?: string | null;
  title?: string | null;
  model?: string | null;
  effort?: string | null;
  state: "running" | "done" | "idle" | "stopped";
  tokens?: number;
  started_at?: string | null;
  last_at?: string | null;
  words?: string | null;
  parent?: string | null;
  depth?: number;
  background?: boolean;
};

export type Agent = {
  app: string;
  label: string;
  round?: number | null;
  session?: string | null;
  cwd: string;
  began_at?: string | null;
  worker?: string | null;
  tracking?: string | null;
  tracking_note?: string | null;
  subagents: Sub[];
};

export type Answer = {
  agents: Agent[];
  running: number;
  total: number;
  tokens: number;
};

export type AgentGroup = {
  key: string;
  round: number | null;
  agents: Agent[];
};

/** Trim whitespace and return null when empty (matches Mac's JSON.text). */
export function trimmed(s?: string | null): string | null {
  if (typeof s !== "string") return null;
  const t = s.trim();
  return t ? t : null;
}

/** Count with grammatically accurate singular or plural noun. */
export function plural(n: number, singular: string, pluralWord = `${singular}s`): string {
  return `${n} ${n === 1 ? singular : pluralWord}`;
}

/** Stable key for an agent card, supporting anonymous remote agents without a session. */
export function agentKey(a: Pick<Agent, "app" | "label" | "session" | "worker" | "round">): string {
  const s = trimmed(a.session);
  if (s) return a.round != null ? `${s}:r${a.round}` : s;
  return `${a.app}:${a.label}:${trimmed(a.worker) ?? "local"}:${a.round ?? "now"}`;
}

/** Keep agents that have subagents or an explicit tracking note (such as Pi's extension notice). */
export function visibleAgents(agents: Agent[]): Agent[] {
  return agents.filter((a) => a.subagents.length > 0 || trimmed(a.tracking_note) !== null);
}

/** Group agents by review round (`r<n>`) or `"now"`, preserving backend order. */
export function groupAgents(agents: Agent[]): AgentGroup[] {
  const groups: AgentGroup[] = [];
  for (const a of agents) {
    const key = a.round != null ? `r${a.round}` : "now";
    const g = groups.find((x) => x.key === key);
    if (g) g.agents.push(a);
    else groups.push({ key, round: a.round ?? null, agents: [a] });
  }
  return groups;
}

/** Compact token count: rounded thousands (`1900 -> "2k"`), tenths of millions (`1_500_000 -> "1.5M"`), empty for 0/null. */
export function formatTokens(n?: number | null): string {
  if (!n || n <= 0) return "";
  if (n >= 1e6) return `${(n / 1e6).toFixed(1)}M`;
  if (n >= 1e3) return `${Math.round(n / 1e3)}k`;
  return String(n);
}

/** Display name of the parent that spawned `sub`: parent subagent's name for nested rows, else the agent's label. */
export function callerName(agent: Pick<Agent, "label" | "subagents">, sub: Pick<Sub, "depth" | "parent">): string {
  const depth = sub.depth ?? 1;
  const parent = trimmed(sub.parent);
  if (depth > 1 && parent) {
    const found = agent.subagents.find((s) => s.id === parent);
    return trimmed(found?.name) ?? parent;
  }
  return trimmed(agent.label) ?? "agent";
}

/** Section summary header; empty when total is 0 (for example, only a Pi tracking note). */
export function summaryText(data: Pick<Answer, "running" | "total" | "tokens">): string {
  if (!data.total) return "";
  const parts: string[] = [];
  if (data.running > 0) parts.push(`${data.running} running`);
  parts.push(`${data.total} in all`);
  const tok = formatTokens(data.tokens);
  if (tok) parts.push(`${tok} tokens`);
  return parts.join(" · ");
}

/** Toggle label for earlier review rounds. */
export function earlierLabel(earlier: boolean, earlierRounds: number, restSubagents: number): string {
  if (earlier) return "Show the latest only";
  return `Show ${plural(earlierRounds, "earlier round")} · ${plural(restSubagents, "subagent")}`;
}
