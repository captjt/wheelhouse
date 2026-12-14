// What the hub's events say changed, and which of the app's reads each
// change reaches. Pure, so `npm test` covers it (test/follow.test.mts);
// live.tsx feeds it the event stream.
//
// Events (src/server.rs `events`, and whoever sends on `core.events`):
// `docket` {docket}, `turn` {docket, block}, `needs` {docket, block},
// `build` {docket}, `review` {docket?}, `live` {dockets?} (some agent's live
// state; at most every 300 ms), `message` {id, …}, `team`, `notify`
// {docket?}, `run` {run, docket, revision} (a run's new revision,
// docs/fleet-v2.md §9.2: only the views of runs read it again). `hello` is a
// named event the stream starts with; the app sees the stream open instead.

/** What changed over one burst of events. */
export type Change = {
  /** Everything (but reads that follow no events) fetches again: the stream (re)opened, or an event no one can place. */
  all: boolean;
  /** You asked (pull to refresh): every read fetches again, even those that follow no events. */
  refresh: boolean;
  /** Something any docket's page may show changed (`team`, a `review` without a docket). */
  anyDocket: boolean;
  /** A `live` event that didn't say whose: some agent's live state, on any docket. */
  live: boolean;
  /** The dockets events named. */
  dockets: Set<string>;
  /** The event types seen. */
  types: Set<string>;
  /** Keys and doc/file tags named in `settings` events (e.g. `review.max_rounds`, `doc:guide/pr-style.md`). */
  settingsChanged: Set<string>;
  /** Runs `run` events named, each with its docket and the newest revision said. Only reads of runs follow them. */
  runs: Map<string, { docket: string; revision: number }>;
  /** Highest change-feed sequence from `{"type": "changes", "seq": N}` hints (§21.4). Only RunBook follows it. */
  changesSeq: number | null;
  /** When the burst's last event arrived (performance.now()): a read begun after it has it all already. */
  at: number;
};

/** What a read follows: which changes make it fetch again.
 * - `"any"`: every event (the hub's state: the lists, the counts, live states).
 * - `"none"`: no event; it fetches on its own (`every`), when you reload it, or on pull to refresh.
 * - `{ docket }`: events naming that docket, `live` naming it (or anyone, unless
 *   `live: false`: then the caller follows live states another way), and events
 *   that can't be placed. Never another docket's.
 * - a function: decides for itself. */
export type Deps = "any" | "none" | { docket: string; live?: boolean } | ((c: Change) => boolean);

export const emptyChange = (at = 0): Change => ({ all: false, refresh: false, anyDocket: false, live: false, dockets: new Set(), types: new Set(), settingsChanged: new Set(), runs: new Map(), changesSeq: null, at });

/** Whether anything is in it. */
export const isEmpty = (c: Change) => !c.all && !c.refresh && !c.anyDocket && !c.live && c.dockets.size === 0 && c.types.size === 0 && c.settingsChanged.size === 0 && c.runs.size === 0 && c.changesSeq === null;

/** Whether it says anything beyond run/changes hints: what every read outside RunBook follows. */
const beyondRuns = (c: Change) =>
  c.all || c.refresh || c.anyDocket || c.live || c.dockets.size > 0 || c.settingsChanged.size > 0 || [...c.types].some((t) => t !== "run" && t !== "changes");

/** One change from two: `a` then `b` (`a` is changed and returned). */
export function merge(a: Change, b: Change): Change {
  if (isEmpty(a)) a.at = b.at;
  else if (!isEmpty(b)) a.at = Math.max(a.at, b.at);
  a.all ||= b.all;
  a.refresh ||= b.refresh;
  a.anyDocket ||= b.anyDocket;
  a.live ||= b.live;
  b.dockets.forEach((d) => a.dockets.add(d));
  b.types.forEach((t) => a.types.add(t));
  b.settingsChanged.forEach((k) => a.settingsChanged.add(k));
  b.runs.forEach((r, id) => {
    const had = a.runs.get(id);
    if (!had || had.revision < r.revision) a.runs.set(id, r);
  });
  if (b.changesSeq !== null) a.changesSeq = a.changesSeq === null ? b.changesSeq : Math.max(a.changesSeq, b.changesSeq);
  return a;
}

const docketOf = (v: unknown): string | null => (typeof v === "string" && v ? v : null);

/**
 * Add one event (the SSE message's data) to `c`, which arrived at `now`.
 * `peer`: it came from another Mac's hub (fleet phase 8). A peer's `run`
 * event names a run this hub doesn't have, so it reads nothing here.
 */
export function addEvent(c: Change, data: string, now: number, peer = false): Change {
  c.at = Math.max(c.at, now);
  let ev: Record<string, unknown>;
  try {
    const v: unknown = JSON.parse(data);
    if (!v || typeof v !== "object" || Array.isArray(v)) throw new Error("not an event");
    ev = v as Record<string, unknown>;
  } catch {
    // Can't read it: it could be anything.
    c.all = true;
    return c;
  }
  const type = typeof ev.type === "string" ? ev.type : "";
  if (type) c.types.add(type);
  const docket = docketOf(ev.docket);
  switch (type) {
    case "docket":
    case "turn":
    case "needs":
    case "build":
      if (docket) c.dockets.add(docket);
      else c.all = true;
      break;
    case "review":
      // The review queue is in the hub's state; a docket's page shows its own.
      if (docket) c.dockets.add(docket);
      else c.anyDocket = true;
      break;
    case "live":
      if (Array.isArray(ev.dockets)) ev.dockets.forEach((d) => docketOf(d) && c.dockets.add(d as string));
      else c.live = true;
      break;
    case "notify":
      // A notification goes with the change that caused it, which has its own event.
      if (docket) c.dockets.add(docket);
      break;
    case "message":
      // Messages are in the hub's state; what one writes on a docket comes as that docket's event.
      if (docket) c.dockets.add(docket);
      break;
    case "team":
      c.anyDocket = true;
      break;
    case "settings":
      if (Array.isArray(ev.changed)) ev.changed.forEach((k) => typeof k === "string" && k && c.settingsChanged.add(k));
      break;
    case "run": {
      // A run's new revision: its views read it again, and nothing else
      // does. What it puts on the record comes as its docket's own event.
      if (peer) break;
      const run = typeof ev.run === "string" ? ev.run : "";
      const revision = typeof ev.revision === "number" ? ev.revision : 0;
      if (!run || !docket) {
        c.all = true;
        break;
      }
      const had = c.runs.get(run);
      if (!had || had.revision < revision) c.runs.set(run, { docket, revision });
      break;
    }
    case "changes": {
      // The change feed's hint (docs/fleet-v2.md §21.4): RunBook follows it.
      if (peer) break;
      const seq = typeof ev.seq === "number" ? ev.seq : 0;
      c.changesSeq = c.changesSeq === null ? seq : Math.max(c.changesSeq, seq);
      break;
    }
    default:
      c.all = true;
  }
  return c;
}

/** Whether a read that follows `deps` fetches again for `c`. */
export function affects(deps: Deps, c: Change): boolean {
  if (c.refresh) return true;
  if (deps === "none") return false;
  if (isEmpty(c)) return false;
  if (typeof deps === "function") return c.all || deps(c);
  // A run's revision is for the views of runs (runs.ts), which follow it with a function.
  if (!beyondRuns(c)) return false;
  if (deps === "any") return true;
  if (c.all) return true;
  if (c.anyDocket || c.dockets.has(deps.docket)) return true;
  return c.live && deps.live !== false;
}

/** As much of the hub's state as `stateDeps` reads. */
export type StateLike =
  | {
      attention?: { run?: string | null }[] | null;
      dockets?: { id: string; written_here?: boolean; writer?: string | null }[] | null;
    }
  | null
  | undefined;

/**
 * What the hub's state follows: every event but a run's revision, and a
 * run's revision when it can change the state with no `docket` event of its
 * own to say so:
 * - a run its attention list names: Mark lost or Retry takes its item away;
 * - a run on a docket whose pen is away (as fleet.ts's `penAway`): its
 *   record entries wait for the pen and send no `docket` event, so a
 *   quarantine's item comes only with the run's revision.
 * `get` gives the state as it's held now.
 */
export function stateDeps(get: () => StateLike): (c: Change) => boolean {
  return (c) => {
    if (beyondRuns(c)) return true;
    if (c.runs.size === 0) return false;
    const s = get();
    const named = new Set((s?.attention ?? []).map((a) => a.run).filter((r): r is string => !!r));
    const away = new Set((s?.dockets ?? []).filter((d) => d.written_here === false && !!d.writer).map((d) => d.id));
    for (const [run, r] of c.runs) if (named.has(run) || away.has(r.docket)) return true;
    return false;
  };
}

/** What Memory's pages follow: events on the repos' memory dockets (a
 * memory kept, changed or retired), on a docket `dockets` doesn't have yet (a
 * repo's first memory opens its memory docket, in the same burst), and what
 * reaches every docket. */
export function memoryDeps(dockets: { id: string; protocol?: string; title: string }[]): (c: Change) => boolean {
  const known = new Set(dockets.map((d) => d.id));
  const ids = new Set(dockets.filter((d) => d.protocol === "none" && d.title.startsWith("Memory: ")).map((d) => d.id));
  return (c) => c.anyDocket || [...c.dockets].some((id) => ids.has(id) || !known.has(id));
}

/** A docket's live state, as both the hub's state and its page carry it: what a
 * `live` event changes. Two that differ mean the page is behind. */
export function liveKey(d: { live?: unknown; lead?: unknown; agents?: { on?: boolean; block?: string; live?: unknown; addr?: unknown }[] | null } | null | undefined): string {
  if (!d) return "";
  const on = (d.agents ?? []).filter((a) => a.on !== false).map((a) => [a.block ?? null, a.live ?? null, a.addr ?? null]);
  return JSON.stringify([d.live ?? null, d.lead ?? null, on]);
}

// ---- keeping what didn't change ----

type Obj = Record<string, unknown>;
const isObj = (v: unknown): v is Obj => typeof v === "object" && v !== null && !Array.isArray(v);
const KEYS = ["id", "seq", "block", "key"];

/** The field a list's items are known by, when every one has its own. */
function keyField(a: unknown[]): string | null {
  if (a.length === 0 || !isObj(a[0])) return null;
  for (const k of KEYS) {
    const seen = new Set<unknown>();
    let ok = true;
    for (const x of a) {
      const v = isObj(x) ? x[k] : undefined;
      if ((typeof v !== "string" && typeof v !== "number") || seen.has(v)) {
        ok = false;
        break;
      }
      seen.add(v);
    }
    if (ok) return k;
  }
  return null;
}

/**
 * `next`, keeping `prev`'s objects wherever they're equal: an unchanged
 * docket, entry or agent is the same object as before, so what shows it
 * needn't render again. Items of a list are matched by their id (`id`,
 * `seq`, `block` or `key`) when they have one, so a list that reorders
 * keeps them too. `prev` itself when nothing changed.
 */
export function share<T>(prev: unknown, next: T): T {
  if (Object.is(prev, next)) return prev as T;
  if (Array.isArray(next)) {
    if (!Array.isArray(prev)) return next;
    const k = keyField(next);
    const before = k && keyField(prev) === k ? new Map(prev.map((x) => [(x as Obj)[k], x])) : null;
    let same = prev.length === next.length;
    const out = next.map((x, i) => {
      const was = before ? before.get((x as Obj)[k!]) : prev[i];
      const s = share(was, x);
      if (s !== prev[i]) same = false;
      return s;
    });
    return (same ? prev : out) as T;
  }
  if (isObj(next)) {
    if (!isObj(prev)) return next;
    const keys = Object.keys(next);
    let same = keys.length === Object.keys(prev).length;
    const out: Obj = {};
    for (const key of keys) {
      const s = share(prev[key], next[key]);
      if (s !== prev[key] || !(key in prev)) same = false;
      out[key] = s;
    }
    return (same ? prev : out) as T;
  }
  return next;
}

// ---- a docket's page, a part at a time ----

/** A docket's page as the hub sends it: `head`, its last seq; `after`, when it was asked for only the entries past one. */
export type Paged = { entries: { seq: number }[]; head?: number | null; after?: number | null };

/** The last seq a page holds, to ask for what's past it; none when it holds no entries. */
export function lastSeq(page: Paged | null | undefined): number | null {
  const e = page?.entries;
  if (!e || e.length === 0) return null;
  let n = -Infinity;
  for (const x of e) if (typeof x.seq === "number" && x.seq > n) n = x.seq;
  return Number.isFinite(n) ? n : null;
}

/**
 * The page held (`held`) with what came back (`got`) for `?after=asked`:
 * the new entries appended when the hub answered that very ask (`after`
 * equals it, and its head isn't behind what's held), else `got` whole, as
 * from a hub that doesn't page, or past a record that changed. Entries
 * never change once on the record, so the ones held stay as they are; with
 * `share`, so does everything else that didn't change.
 */
export function foldPage<P extends Paged>(held: P | null, got: P, asked: number | null): P {
  const { after, ...page } = got;
  const whole = page as unknown as P;
  if (!held || asked === null || after !== asked) return share(held, whole);
  const top = lastSeq(held);
  if (top !== asked || (typeof got.head === "number" && got.head < top)) return share(held, whole);
  const fresh = got.entries.filter((e) => e.seq > top);
  const entries = fresh.length ? [...held.entries, ...fresh] : held.entries;
  return share(held, { ...whole, entries });
}

// ---- the hub's state, by what changed ----

/** `/api/state` as the hub sends it: whole, or (`delta`) only what changed after the cursor asked with. */
export type Cursored = { cursor?: string; delta?: boolean; ids?: string[]; dockets: { id: string }[] };

/** The cursor to ask with next: the one the state held came with. */
export function cursorOf(held: { cursor?: string } | null | undefined): string | null {
  return typeof held?.cursor === "string" && held.cursor ? held.cursor : null;
}

/**
 * The state held (`held`) with what came back (`got`) for `?since=`: a
 * delta laid over it (src/listing.rs), or `got` whole when the hub sent the
 * whole state (another run's cursor, or a hub that doesn't answer by
 * cursor). In a delta, a part it leaves out is as it was; `dockets` are the
 * rows that changed; `ids`, when there, is every docket in order (one came
 * or went), else the order held stands. Null when the delta names a docket
 * held nowhere: read it whole then. With `share`, what didn't change stays
 * the same object.
 */
export function foldState<S extends Cursored>(held: S | null, got: S): S | null {
  const { delta, ids, ...rest } = got;
  if (!delta) return share(held, rest as unknown as S);
  if (!held) return null;
  const fresh = new Map(got.dockets.map((d) => [d.id, d]));
  const had = new Map(held.dockets.map((d) => [d.id, d]));
  const order = ids ?? held.dockets.map((d) => d.id);
  const dockets: S["dockets"] = [];
  for (const id of order) {
    const d = fresh.get(id) ?? had.get(id);
    if (!d) return null;
    dockets.push(d);
  }
  return share(held, { ...held, ...rest, dockets } as S);
}
