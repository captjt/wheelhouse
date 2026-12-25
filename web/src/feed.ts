// A docket's activity on a phone (src/PhoneFeed.tsx), without drawing it:
// which entries a filter keeps, the days they fall in, what a row says of a
// long one, and how much each agent did. A docket worked for weeks by many
// agents has a thousand entries and more, so a phone lists them all as short
// rows, newest first, and opens one to read it.
import { agentLabel, entryBlock, type Docket, type DocketAgent, type EntryView } from "./api.ts";
import { carriedBy } from "./images.ts";

export type FeedView = "all" | "key" | "you" | "turns" | "files";

export const FEED_VIEWS: readonly { id: FeedView; label: string; hint: string }[] = [
  { id: "all", label: "Everything", hint: "Every entry on the record" },
  { id: "key", label: "Key moments", hint: "Questions, decisions, notes, files and failures" },
  { id: "you", label: "From people", hint: "What was asked, answered and noted by a person" },
  { id: "turns", label: "Agent turns", hint: "What agents said when they finished" },
  { id: "files", label: "Files and links", hint: "What agents kept, and what was shared" },
];

/** Another Mac's words, or words that may be its, come as a person's prompt but aren't one's here. */
const relayed = (e: EntryView) => e.data?.via === "prompt" && (e.data?.from === "fleet" || e.data?.from === "unsure");

/** What a reader back after a week wants first: not each turn, prompt, join and leave. */
function isKey(e: EntryView): boolean {
  switch (e.kind) {
    case "turn":
    case "claim":
    case "release":
    case "subagents":
      return false;
    case "note":
      // A note on the record, or a message to you; not a prompt, nor agents talking among themselves.
      return e.data?.via !== "prompt" && (!e.data?.message || e.data?.to === "me");
    case "observed":
      return e.data?.what !== "run";
    default:
      return true;
  }
}

export function inView(e: EntryView, view: FeedView): boolean {
  switch (view) {
    case "key":
      return isKey(e);
    case "you":
      return e.actor.type === "person" && !relayed(e);
    case "turns":
      return e.kind === "turn";
    case "files":
      return e.kind === "artifact";
    default:
      return true;
  }
}

/** Entries the activity draws nothing for: they're shown with another, or said elsewhere. */
export const feedHides = (e: EntryView, entries: EntryView[]): boolean =>
  (e.kind === "claim" && e.data?.source === "leave") ||
  (e.kind === "observed" && e.data?.what === "review" && e.data?.source === "wheelhouse") ||
  (e.kind === "artifact" && carriedBy(e, entries));

/** Whose each entry is, by the agent's pane. An answer names no pane: it's the one's that asked. */
export function feedBlocks(entries: EntryView[]): Map<number, string> {
  const asked = new Map<string, string>();
  const out = new Map<number, string>();
  for (const e of entries) {
    const b = entryBlock(e) ?? (typeof e.data?.answers === "string" ? asked.get(e.data.answers) : undefined);
    if (!b) continue;
    out.set(e.seq, b);
    if (e.kind === "question") asked.set(e.id, b);
  }
  return out;
}

export type FeedFilter = { block: string | null; view: FeedView; find: string };
export const NO_FILTER: FeedFilter = { block: null, view: "all", find: "" };

/** The entries a filter keeps, in the record's order. */
export function feedEntries(entries: EntryView[], f: FeedFilter, blocks: Map<number, string>, names: Map<string, string>): EntryView[] {
  const words = f.find.toLowerCase().split(/\s+/).filter(Boolean);
  return entries.filter((e) => {
    const b = blocks.get(e.seq);
    if (f.block && b !== f.block) return false;
    if (!inView(e, f.view) || feedHides(e, entries)) return false;
    if (!words.length) return true;
    const text = `${e.body ?? ""} ${e.data?.subject ?? ""} ${e.data?.choice ?? ""} ${e.data?.name ?? ""} ${b ? (names.get(b) ?? "") : ""}`.toLowerCase();
    return words.every((w) => text.includes(w));
  });
}

export type FeedDay = { key: string; at: string; entries: EntryView[] };

const dayKey = (at: string) => {
  const d = new Date(at);
  return `${d.getFullYear()}-${d.getMonth() + 1}-${d.getDate()}`;
};

/** Newest first, by the day here. */
export function feedDays(entries: EntryView[]): FeedDay[] {
  const out: FeedDay[] = [];
  for (let i = entries.length - 1; i >= 0; i--) {
    const e = entries[i];
    const key = dayKey(e.at);
    const last = out[out.length - 1];
    if (last?.key === key) last.entries.push(e);
    else out.push({ key, at: e.at, entries: [e] });
  }
  return out;
}

export function dayLabel(at: string, now = new Date()): string {
  const d = new Date(at);
  const midnight = (x: Date) => new Date(x.getFullYear(), x.getMonth(), x.getDate()).getTime();
  const ago = Math.round((midnight(now) - midnight(d)) / 86_400_000);
  if (ago === 0) return "Today";
  if (ago === 1) return "Yesterday";
  const year = d.getFullYear() === now.getFullYear() ? undefined : "numeric";
  return d.toLocaleDateString([], { weekday: "short", month: "short", day: "numeric", year });
}

export const clockOf = (at: string) => new Date(at).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", hour12: false });

export type FeedAgent = { block: string; agent: DocketAgent; name: string; count: number; lastAt: string };

/** A docket's agents with how much each did (as many as picking it shows): those on it first, then the latest at work. */
export function feedAgents(d: Pick<Docket, "agents">, entries: EntryView[], blocks: Map<number, string>): FeedAgent[] {
  const counts = new Map<string, number>();
  for (const e of entries) {
    const b = blocks.get(e.seq);
    if (b && !feedHides(e, entries)) counts.set(b, (counts.get(b) ?? 0) + 1);
  }
  // A pane that left and came back is listed once, as it is now.
  const byBlock = new Map<string, DocketAgent>();
  for (const a of d.agents ?? []) byBlock.set(a.block, a);
  return [...byBlock.values()]
    .map((agent) => ({ block: agent.block, agent, name: agentLabel(agent), count: counts.get(agent.block) ?? 0, lastAt: agent.active_at || agent.joined_at }))
    .sort((a, b) => Number(b.agent.on) - Number(a.agent.on) || (a.lastAt < b.lastAt ? 1 : a.lastAt > b.lastAt ? -1 : 0));
}

const PREVIEW = 200;

/** A line or two of Markdown as plain words; around what's looked for, when it's further in. */
export function previewOf(md: string, find = ""): string {
  const plain = (s: string) =>
    s
      .replace(/```[^\n]*/g, " ")
      .replace(/<\/?[a-z][^>\n]*>/gi, " ")
      .replace(/!?\[([^\]\n]*)\]\([^)\n]*\)/g, "$1")
      .replace(/^\s*\|?[\s:|-]{3,}\|?\s*$/gm, " ")
      .replace(/^\s{0,8}(#{1,6}|>|[-*+]|\d{1,3}[.)])\s+/gm, "")
      .replace(/\*\*|__|~~|`/g, "")
      .replace(/\s+/g, " ")
      .trim();
  const word = find.toLowerCase().split(/\s+/).find(Boolean);
  // Enough of it to fill a row, whatever the markup takes; all of it only to find a word.
  const text = plain(word ? md : md.slice(0, PREVIEW * 6));
  const at = word ? text.toLowerCase().indexOf(word) : -1;
  if (at > 60) return `…${text.slice(at - 30, at - 30 + PREVIEW)}`;
  return text.slice(0, PREVIEW);
}

/** `text` in runs, those that match any word looked for marked. */
export function marked(text: string, find: string): { text: string; hit: boolean }[] {
  const words = find.split(/\s+/).filter(Boolean).map((w) => w.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"));
  if (!words.length) return [{ text, hit: false }];
  return text
    .split(new RegExp(`(${words.join("|")})`, "gi"))
    .map((t, i) => ({ text: t, hit: i % 2 === 1 }))
    .filter((r) => r.text);
}

// ---- where every row is, without drawing it ----

/** How a row looks, so how tall it is: words, a file's name, or one line the hub saw. (`ActivityLine` in Docket.tsx draws them.) */
export type RowKind = "say" | "file" | "line";
export const ROW_H: Record<RowKind, number> = { say: 84, file: 64, line: 44 };
export const DAY_H = 44;

export function rowKind(e: EntryView): RowKind {
  switch (e.kind) {
    case "artifact":
      return "file";
    case "question":
    case "proposal":
    case "note":
      return "say";
    case "turn":
    case "verdict":
      return e.body ? "say" : "line";
    case "decision":
      return e.data?.proposal != null ? "line" : "say";
    case "observed":
      return e.data?.what === "linear-comment" ? "say" : "line";
    default:
      return "line";
  }
}

export type FeedPlan = {
  days: (FeedDay & { top: number; height: number; /** Each entry's top in its day. */ tops: number[] })[];
  height: number;
  /** Each entry's top in the list, by its number. */
  at: Map<number, number>;
};

/** A thousand rows aren't all on the page: this says where each goes, so only those in sight are drawn. */
export function feedPlan(days: FeedDay[]): FeedPlan {
  const at = new Map<number, number>();
  let top = 0;
  const out = days.map((d) => {
    let y = DAY_H;
    const tops = d.entries.map((e) => {
      const t = y;
      at.set(e.seq, top + t);
      y += ROW_H[rowKind(e)];
      return t;
    });
    const day = { ...d, top, height: y, tops };
    top += y;
    return day;
  });
  return { days: out, height: top, at };
}

/** The last of `tops` (rising) at or before `y`; 0 when none is. */
export function lastAt(tops: number[], y: number): number {
  let lo = 0;
  let hi = tops.length - 1;
  while (lo < hi) {
    const mid = (lo + hi + 1) >> 1;
    if (tops[mid] <= y) lo = mid;
    else hi = mid - 1;
  }
  return lo;
}
