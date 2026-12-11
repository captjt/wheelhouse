// Recap across Macs (src/fleet/recap.rs): each Mac's part of the totals,
// the Macs whose part isn't in them and why, and what another Mac counted
// but doesn't share. The same words as the hub's Markdown and the Mac app.

import { costOf } from "./cost.ts";

/** One Mac's own part of the totals. */
export type FleetMac = { node: string; name: string; me: boolean; tokens: number; cost: number; unpriced: number; reviews: number; started: number; finished: number; turns: number };
/** A Mac whose part isn't in the recap: why (`asleep`, `no_answer`, `older`, `refused`, `unreadable`, `busy`, `too_long`, `not_ready`), and the hub's words. */
export type FleetMissing = { node: string; name: string; why: string; last_heard?: number | null; words: string };
/** What another Mac counted but doesn't share with this one: counts only. */
export type FleetUnnamed = { node: string; name: string; prs: { merged: number; open: number; closed: number; all: number }; done: number; builds: number; decisions: number };
export type Fleet = { macs: FleetMac[]; missing: FleetMissing[]; unnamed: FleetUnnamed[]; only?: string | null };

/** A time today as the clock shows it, else with its day. */
export function clock(ms: number, now: Date = new Date()): string {
  const t = new Date(ms);
  const time = t.toLocaleTimeString(undefined, { hour: "numeric", minute: "2-digit" });
  return t.toDateString() === now.toDateString() ? time : `${t.toLocaleDateString(undefined, { weekday: "short", month: "short", day: "numeric" })} ${time}`;
}

/** Why a Mac's part isn't in the recap. A Mac asleep says since when, in this device's time; the rest as the hub says it. */
export function missingWords(m: FleetMissing, at: (ms: number) => string = clock): string {
  if (m.why === "asleep" && m.last_heard != null && Number.isFinite(m.last_heard)) return `${m.name}'s part isn't included: asleep since ${at(m.last_heard)}`;
  return m.words;
}

/** The lines above the tiles: each Mac missing, then whose the totals are. None when every Mac's part is in. */
export function missingLines(f?: Fleet | null, at?: (ms: number) => string): string[] {
  if (!f) return [];
  const lines = f.missing.map((m) => missingWords(m, at));
  if (f.only) lines.push(f.only);
  return lines;
}

/** Each Mac's tokens and cost, when more than one Mac's part is in the recap. */
export function byMac(f: Fleet | null | undefined, count: (n: number) => string): { node: string; name: string; me: boolean; tokens: string; cost: string; reviews: string; work: string }[] {
  if (!f || f.macs.length < 2) return [];
  return f.macs.map((m) => ({
    node: m.node,
    name: m.name,
    me: m.me,
    tokens: `${count(m.tokens)} tokens`,
    cost: costOf({ tokens: m.tokens, cost: m.cost, unpriced: m.unpriced }),
    reviews: `${m.reviews} review${m.reviews === 1 ? "" : "s"}`,
    work: `${m.finished} done · ${m.turns} turn${m.turns === 1 ? "" : "s"}`,
  }));
}

type More = "merged" | "open" | "closed" | "done" | "builds" | "decisions";

/** Under a list: what each other Mac counted in it but doesn't share, by its name. */
export function moreLines(f: Fleet | null | undefined, what: More): string[] {
  return (f?.unnamed ?? [])
    .map((u) => ({ name: u.name, n: what === "merged" || what === "open" || what === "closed" ? u.prs[what] : u[what] }))
    .filter((x) => x.n > 0)
    .map((x) => `… and ${x.n} more on ${x.name}, not shared`);
}
