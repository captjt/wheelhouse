// Verify, in words (as the hub works it out in src/evidence.rs): how a
// witnessed check went, how long it took, whether a docket's Verify section
// has anything to say, and which attention items aren't already asks. Pure,
// so `npm test` runs it without a browser.
import type { Attention, CheckRun, Evidence, EvidenceLine, VerdictView } from "./api";

/** Whether an evidence line satisfies the done gate (`witnessed` or `checkable`, never `said`). */
export function isVerifiedEvidence(e: Pick<EvidenceLine, "how">): boolean {
  return e.how === "witnessed" || e.how === "checkable";
}

/** Evidence lines that can satisfy done (`witnessed` or `checkable`). */
export function verifiedEvidence(ev?: Pick<Evidence, "evidence"> | null): EvidenceLine[] {
  return (ev?.evidence ?? []).filter(isVerifiedEvidence);
}

/** Evidence lines that are only reported (`said`), such as unrepeated worker checks. */
export function reportedEvidence(ev?: Pick<Evidence, "evidence"> | null): EvidenceLine[] {
  return (ev?.evidence ?? []).filter((e) => !isVerifiedEvidence(e));
}

/** Badge label for an evidence line's `how` mark. */
export function evidenceMarkLabel(how: string): string {
  if (how === "witnessed" || how === "checkable") return how;
  return "reported";
}

/** Tooltip text for an evidence line's `how` mark. */
export function evidenceTooltip(how: string): string {
  if (how === "witnessed") return "Wheelhouse saw it happen and wrote it down";
  if (how === "checkable") return "Read from a source anyone can read again";
  return "Reported by a worker or agent; not witnessed here yet";
}

/** How a check went, in a few words: "passed", "failed, exit 1", "timed out". */
export function checkWord(c: Pick<CheckRun, "ok" | "exit">): string {
  if (c.ok) return "passed";
  if (c.exit === null || c.exit === undefined) return "timed out";
  return `failed, exit ${c.exit}`;
}

/** A check's state, for its icon and color. */
export function checkState(c: Pick<CheckRun, "ok" | "exit" | "required">): "pass" | "fail" | "timeout" | "inform" {
  if (c.ok) return "pass";
  if (!c.required) return "inform";
  return c.exit === null || c.exit === undefined ? "timeout" : "fail";
}

/** How long something took: 153 → "0.2s", 64_000 → "1m 4s". */
export function duration(ms?: number | null): string {
  if (ms === null || ms === undefined || !Number.isFinite(ms)) return "";
  if (ms < 1000) return `${Math.max(0.1, Math.round(ms / 100) / 10)}s`;
  const s = Math.round(ms / 1000);
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  return s % 60 ? `${m}m ${s % 60}s` : `${m}m`;
}

/** A commit, short: the 7 characters git shows. */
export const shortSha = (h?: string | null) => (h ? h.slice(0, 7) : "");

/** Why a check ran, to follow "Ran because": "you asked". */
export function whyWord(why?: string | null): string {
  switch (why) {
    case "asked":
      return "you asked";
    case "build":
      return "the Build's checker passed";
    default:
      return why ?? "";
  }
}

/** Whether the Verify section has anything to say: hidden when it doesn't. */
export function verifyShown(ev?: Evidence | null): boolean {
  if (!ev) return false;
  return ev.needs || ev.evidence.length > 0 || ev.checks.length > 0 || ev.verdicts.length > 0 || !!ev.hold || !!ev.closed_on || ev.running;
}

/** Configured checks that haven't run on this docket yet. */
export function notRun(ev: Evidence): Evidence["configured"] {
  const ran = new Set(ev.checks.map((c) => c.name));
  return ev.configured.filter((c) => !ran.has(c.name));
}

/** Why Run checks can't run, or null when it can. */
export function cantRun(ev: Evidence): string | null {
  if (ev.running) return "They're running";
  if (!ev.repo) return "This docket isn't in a repo Wheelhouse knows, so there's nothing to run";
  if (!ev.configured.length) return `${ev.repo} has no checks yet: add them in Settings, under Repos`;
  return null;
}

/** Whether the checker was independent of the builder, in words; null when it can't say. */
export function independence(v: Pick<VerdictView, "independent">): string | null {
  if (v.independent === true) return "independent";
  if (v.independent === false) return "same session as the builder";
  return null;
}

/** An ask the Inbox shows, as far as attention needs to know. */
export type AskKey = { docket: string; kind: string };

/** Stable deduplication key for an attention item (quarantined runs, workers, effects, lineages, and fleet checks). */
export function attentionKey(
  a: Pick<Attention, "docket" | "title" | "kind" | "run" | "worker" | "effect" | "alert" | "lineage" | "check" | "subject" | "text">,
): string {
  const parts = [a.docket ?? a.title, a.kind];
  if (a.run) parts.push(a.run);
  if (a.worker) parts.push(a.worker);
  if (a.effect) parts.push(a.effect);
  if (a.alert) parts.push(a.alert);
  if (a.lineage) parts.push(a.lineage);
  if (a.check) parts.push(a.check);
  if (a.subject) parts.push(a.subject);
  if (a.kind === "fleet" && a.text) parts.push(a.text);
  return parts.join(":");
}

/**
 * Attention that isn't already an ask: a Review that needs you is in the
 * Inbox as its review, and a Build's blocked or failed agent as that agent.
 */
export function attentionShown(att: Attention[] | null | undefined, asks: AskKey[]): Attention[] {
  const has = (docket: string | null | undefined, kinds: string[]) => !!docket && asks.some((a) => a.docket === docket && kinds.includes(a.kind));
  const seen = new Set<string>();
  return (att ?? []).filter((a) => {
    if (a.kind === "review" && (has(a.docket, ["review"]) || has(a.title, ["review"]))) return false;
    if (a.kind === "build" && has(a.docket, ["blocked", "error", "review"])) return false;
    const k = attentionKey(a);
    if (seen.has(k)) return false;
    seen.add(k);
    return true;
  });
}

/** Where a fleet or worker attention item opens (run detail or Settings › Workers). */
export type FleetAttentionTarget = {
  /** Primary route path without `#` (e.g. `/d/D-12/run/r2` or `/settings/workers/<id>`). */
  href: string;
  primaryLabel: string;
  /** Optional secondary route to the worker when the primary opens a run. */
  workerHref?: string;
  runAlias?: string;
};

/** Extract the run or worker route for M3-F's fleet and quarantined-worker attention items (§24.2). */
export function fleetAttentionTarget(a: Pick<Attention, "kind" | "worker" | "subject" | "actions" | "text">): FleetAttentionTarget | null {
  if (a.kind !== "worker" && a.kind !== "fleet") return null;
  const workerId = a.worker || (a.subject?.startsWith("worker:") ? a.subject.slice("worker:".length) : null);
  const workerHref = workerId ? `/settings/workers/${encodeURIComponent(workerId)}` : "/settings/workers";
  if (a.kind === "fleet") {
    const fromAction = (a.actions ?? []).map((x) => x.match(/wh run show ([A-Za-z0-9_-]+\/r\d+(?:\.\d+)?)/)?.[1]).find(Boolean);
    const fromText = a.text?.match(/\b([A-Za-z0-9_-]+\/r\d+(?:\.\d+)?)\b/)?.[1];
    const alias = fromAction ?? fromText ?? null;
    if (alias) {
      const i = alias.indexOf("/");
      const docket = alias.slice(0, i);
      const runN = alias.slice(i + 1).split(".")[0];
      return {
        href: `/d/${docket}/run/${runN}`,
        primaryLabel: "Inspect run",
        workerHref: workerId ? workerHref : undefined,
        runAlias: alias,
      };
    }
  }
  return {
    href: workerHref,
    primaryLabel: workerId ? "Open worker" : "Open workers",
  };
}

/** Route for an M4 effect or lineage attention item (M4-G `evidence::attention`). */
export function m4AttentionTarget(a: Pick<Attention, "kind" | "docket" | "effect" | "alert" | "lineage">): { href: string; primaryLabel: string } | null {
  if (a.kind === "effect") {
    if (a.effect) {
      return { href: `/effects/${encodeURIComponent(a.effect)}`, primaryLabel: "Inspect effect" };
    }
    return { href: "/effects", primaryLabel: "Open effects" };
  }
  if (a.kind === "lineage") {
    if (a.docket) {
      return { href: `/d/${encodeURIComponent(a.docket)}`, primaryLabel: "Inspect lineage" };
    }
    return null;
  }
  return null;
}
