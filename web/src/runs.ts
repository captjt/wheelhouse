// Run milestones in the timeline (docs/fleet-v2.md §6.5, S7): each
// `observed` entry with `what: "run"` reads as one short line, as the hub's
// `diffs::run_label` writes it for `wh show`. Pure, so `npm test` runs it.

/** What a run milestone's `data` holds, as far as its line needs. */
export type RunData = {
  what?: string;
  event?: string;
  run?: string;
  alias?: string;
  attempt?: number;
  outcome?: string;
  reason?: string;
  by?: string;
};

const words = (s?: string) => (s ? s.replace(/_/g, " ") : undefined);

/**
 * A run milestone's line: "Run D-12/r2 requested", "Run D-12/r2 ended:
 * exited". `alias` is the run's (from its `requested` entry), else the
 * entry's own, else its ID's first 8; an attempt's own events name the
 * attempt (D-12/r2.1). Null for an entry that isn't one.
 */
export function runLine(data: RunData, alias?: string): string | null {
  if (data.what !== "run" || !data.event) return null;
  const run = alias ?? data.alias ?? data.run?.slice(0, 8);
  if (!run) return null;
  const attempt = data.attempt ? `${run}.${data.attempt}` : run;
  const by = data.by ? `, by ${data.by}` : "";
  const why = data.reason ? `: ${words(data.reason)}` : "";
  switch (data.event) {
    case "requested":
      return `Run ${run} requested`;
    case "retried":
      return data.attempt ? `Run ${run} retried: attempt ${data.attempt}${by}` : `Run ${run} retried${by}`;
    case "cancel-requested":
      return `Run ${run} cancel requested${by}`;
    case "ended":
      return `Run ${run} ended: ${words(data.outcome) ?? "?"}${by}`;
    case "uncertain":
      return `Run ${attempt} uncertain${why}`;
    case "reconciled":
      return `Run ${attempt} reconciled`;
    case "quarantined":
      return `Run ${attempt} quarantined${why}`;
    case "suspended":
      return `Run ${attempt} suspended`;
    case "resumed":
      return `Run ${attempt} resumed`;
    default:
      return `Run ${run} ${data.event.replace(/[_-]/g, " ")}`;
  }
}

const aliasCache = new WeakMap<object, Map<string, string>>();

/** Each run's alias on a docket, from its `requested` entry (kept per entries list). */
export function runAliases(entries: { data?: unknown }[]): Map<string, string> {
  const had = aliasCache.get(entries);
  if (had) return had;
  const out = new Map<string, string>();
  for (const e of entries) {
    const d = (e.data ?? {}) as RunData;
    if (d.what === "run" && d.event === "requested" && d.run && d.alias) out.set(d.run, d.alias);
  }
  aliasCache.set(entries, out);
  return out;
}
