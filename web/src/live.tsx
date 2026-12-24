import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { getText, paneRuntime, post, pressNonce, runtimeOf, runtimeTitle, type ApiError, type Docket, type HubState, type Live } from "./api";
import { addEvent, affects, cursorOf, emptyChange, foldPage, foldState, isEmpty, lastSeq, merge, share, stateDeps, type Change, type Cursored, type Deps, type Paged } from "./follow";
import { setFleet, type FleetMessage } from "./fleet";
import { mergeStates, onPeers, peers, phoneApp, readable, routed, setPeers, setRoutes, type AwayMac, type PeerRead } from "./hubs";
import { QUIET, QUIET_PAGE, quietFor, retryAfter, Stalled, unanswered } from "./patience";
import { useToast } from "./ui";
import { answerBody, answerPath, answeredFrom, type PromptAsk } from "./bindings";

// One stream of the hub's events for the whole app. Each burst of events
// becomes a Change (follow.ts), and each read decides whether it's one it
// follows: an open docket fetches again for its own events, not for every
// agent's. Ages ("4m") move on with a clock of their own, fetching nothing.
type Listener = (c: Change) => void;
const Bus = createContext<Set<Listener>>(new Set());
const Clock = createContext(0);

/** The least time between two fetches of one read for events: under a steady stream, once a second. */
const GAP = 1000;

/** Out of sight longer than this, the app may have slept through events: it fetches everything when it's back. */
const ASLEEP = 60_000;

/** A read on a clock this quick is asked again by it soon enough. */
const SOON = 10_000;

/**
 * A read that has heard nothing for this long is given up on for a new one
 * when the app comes back, its stream opens again, or you pull to refresh:
 * its connection may have died while the app slept. One still arriving,
 * however slowly, is left to finish.
 */
const SILENT = 3000;

/**
 * How long a tab out of sight keeps its event streams. A browser opens only
 * six connections to a hub over plain http (this Mac's own address), and a
 * stream holds one for as long as it's open: seven tabs, and the seventh
 * never loads. Nothing is fetched out of sight anyway, and a tab seen again
 * reads everything as its stream opens.
 */
const LINGER = typeof location !== "undefined" && location.protocol === "http:" ? 2000 : ASLEEP;

export function LiveProvider({ children }: { children: ReactNode }) {
  const [listeners] = useState(() => new Set<Listener>());
  const [clock, setClock] = useState(0);
  useEffect(() => {
    let timer: number | undefined;
    let es: EventSource | null = null;
    let retry: number | undefined;
    let linger: number | undefined;
    // Out of sight, past LINGER: no stream is open, and none is tried.
    let dark = false;
    // Events come in bursts: fetch 150 ms after the last, or at most a
    // second after the first, so a steady stream can't starve the app.
    // While the app is hidden nothing fetches; what changed meanwhile is
    // kept, and fetched when it's seen.
    let pending = emptyChange();
    let first = 0;
    let hiddenAt = document.hidden ? performance.now() : 0;
    const emit = (c: Change) => listeners.forEach((f) => f(c));
    const fire = () => {
      first = 0;
      if (document.hidden || isEmpty(pending)) return;
      const c = pending;
      pending = emptyChange();
      emit(c);
    };
    const schedule = () => {
      window.clearTimeout(timer);
      const now = Date.now();
      if (!first) first = now;
      timer = window.setTimeout(fire, now - first > 1000 ? 0 : 150);
    };
    const tick = () => setClock((n) => n + 1);
    const seen = () => {
      window.clearTimeout(linger);
      if (document.hidden) {
        hiddenAt = performance.now();
        linger = window.setTimeout(darken, LINGER);
        return;
      }
      if (hiddenAt && performance.now() - hiddenAt > ASLEEP) merge(pending, { ...emptyChange(hiddenAt), all: true });
      hiddenAt = 0;
      if (dark) {
        dark = false;
        connect();
        for (const o of others.values()) o.open();
      }
      tick();
      fire();
    };
    document.addEventListener("visibilitychange", seen);
    const darken = () => {
      dark = true;
      es?.close();
      es = null;
      window.clearTimeout(retry);
      for (const o of others.values()) {
        o.es?.close();
        o.es = null;
        o.up = false;
        window.clearTimeout(o.retry);
      }
    };
    const connect = () => {
      es = new EventSource("/api/events");
      es.onmessage = (m: MessageEvent<string>) => {
        addEvent(pending, m.data, performance.now());
        schedule();
      };
      // (Re)connected: what happened while it wasn't could be anything.
      es.onopen = () => {
        merge(pending, { ...emptyChange(performance.now()), all: true });
        schedule();
      };
      es.onerror = () => {
        es?.close();
        retry = window.setTimeout(connect, 2000);
      };
    };
    // Each other Mac's hub the app reads (fleet phase 8): its events too,
    // on the one stream. One that drops is tried again, slower.
    const others = new Map<string, { es: EventSource | null; retry?: number; up?: boolean; open: () => void }>();
    // A tab opened out of sight waits to be seen.
    if (document.hidden) dark = true;
    else connect();
    const follow = () => {
      const want = new Map(peers().map((p) => [`${p.node}=${p.base}`, p.base]));
      for (const [k, o] of others)
        if (!want.has(k)) {
          o.es?.close();
          window.clearTimeout(o.retry);
          others.delete(k);
        }
      for (const [k, base] of want) {
        if (others.has(k)) continue;
        const o: { es: EventSource | null; retry?: number; up?: boolean; open: () => void } = { es: null, open: () => open() };
        others.set(k, o);
        const open = () => {
          if (others.get(k) !== o || dark) return;
          const es = new EventSource(`${base}/api/events`);
          o.es = es;
          es.onmessage = (m: MessageEvent<string>) => {
            addEvent(pending, m.data, performance.now(), true);
            schedule();
          };
          // Everything read again only as it comes or goes, never on each failed retry.
          es.onopen = () => {
            if (o.up) return;
            o.up = true;
            merge(pending, { ...emptyChange(performance.now()), all: true });
            schedule();
          };
          es.onerror = () => {
            es.close();
            if (o.up) {
              // Gone away: read again, so the app shows it away and its copies stand in.
              o.up = false;
              merge(pending, { ...emptyChange(performance.now()), all: true });
              schedule();
            }
            o.retry = window.setTimeout(open, 10_000);
          };
        };
        open();
      }
    };
    follow();
    const unfollow = onPeers(follow);
    // A pull to refresh: everything fetches again, now, even what follows no events.
    const refresh = () => {
      emit({ ...emptyChange(performance.now()), refresh: true });
      tick();
    };
    window.addEventListener("wh:refresh", refresh);
    // Ages ("4m") move on even when nothing happens: a render, not a fetch.
    const ages = window.setInterval(() => document.hidden || tick(), 30000);
    return () => {
      document.removeEventListener("visibilitychange", seen);
      window.removeEventListener("wh:refresh", refresh);
      es?.close();
      unfollow();
      for (const o of others.values()) {
        o.es?.close();
        window.clearTimeout(o.retry);
      }
      window.clearTimeout(timer);
      window.clearTimeout(retry);
      window.clearTimeout(linger);
      window.clearInterval(ages);
    };
  }, [listeners]);
  return (
    <Bus.Provider value={listeners}>
      <Clock.Provider value={clock}>{children}</Clock.Provider>
    </Bus.Provider>
  );
}

/** The ages' clock. What shows an age ("4m") and skips renders (memo) reads it, to move on with it. */
export const useClock = () => useContext(Clock);

/** Around what shows no ages: the clock moving on doesn't render it again. */
export const StillClock = ({ children }: { children: ReactNode }) => <Clock.Provider value={0}>{children}</Clock.Provider>;

/** Called with each burst of changes the hub's events describe. */
export function useChanges(on: (c: Change) => void) {
  const listeners = useContext(Bus);
  const latest = useRef(on);
  latest.current = on;
  useEffect(() => {
    const f: Listener = (c) => latest.current(c);
    listeners.add(f);
    return () => {
      listeners.delete(f);
    };
  }, [listeners]);
}

/**
 * A read of the hub's API that follows its events: it fetches again when a
 * change it follows comes (`on`: see `Deps` in follow.ts), and with
 * `every`, that often while the app is seen. An answer the same as the
 * last is kept as it was; one that differs keeps the parts that didn't
 * (`share`), so only what changed renders again. `gap`: the least time
 * between two fetches for events (a second when not given). `paged`: a
 * docket's page, which after its first read asks only for the entries past
 * the last it holds (`?after=`, see `foldPage`); a reconnect or a pull to
 * refresh reads it whole again. `delta`: the hub's state, which after its
 * first read asks only for what changed since (`?since=`, see `foldState`).
 * A read whose hub says nothing is given up on and asked again by itself
 * (patience.ts), so a connection that died can't leave a page blank.
 * `quiet`: how long this one may say nothing, when it isn't the usual.
 */
export function useData<T>(
  asked: string | null,
  on: Deps = "any",
  opts: { every?: number; gap?: number; paged?: boolean; delta?: boolean; quiet?: number } = {},
): { data: T | null; error: string | null; reload: () => void } {
  // At the hub it's read from (hubs.ts): a docket's page moves to this
  // hub's copy when its own Mac is away, and back, read whole each time.
  const path = asked && routed(asked);
  const [data, setData] = useState<T | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [nonce, setNonce] = useState(0);
  // One fetch at a time; what changes meanwhile is fetched once after it.
  // A fetch that's in flight when another is asked for still lands, and
  // the one asked for runs after it, as the newest ask (`f.run`): neither
  // is dropped because the effect re-ran.
  const flight = useRef<{ busy: boolean; again: boolean; text: string | null; data: T | null; path: string | null; run: (() => void) | null; mounted: boolean; started: number; whole: boolean; stop: AbortController | null; failed: number; stalls: number; retry?: number; heard: number }>({
    whole: true,
    busy: false,
    again: false,
    text: null,
    data: null,
    path: null,
    run: null,
    mounted: true,
    started: -Infinity,
    stop: null,
    failed: 0,
    stalls: 0,
    heard: 0,
  });
  const deps = useRef(on);
  deps.current = on;
  const paged = !!opts.paged;
  const delta = !!opts.delta;
  const every = opts.every;
  const quiet = opts.quiet ?? QUIET;
  useEffect(() => {
    const f = flight.current;
    f.mounted = true;
    return () => {
      f.mounted = false;
      window.clearTimeout(f.retry);
      f.stop?.abort();
    };
  }, []);
  useEffect(() => {
    if (!path) return;
    const f = flight.current;
    if (f.path !== path) {
      f.path = path;
      f.text = null;
      f.data = null;
      f.started = -Infinity;
      f.failed = 0;
      f.stalls = 0;
      // What's still on its way is for the path before: nothing waits for it.
      f.stop?.abort();
    }
    const run = () => {
      window.clearTimeout(f.retry);
      const stop = new AbortController();
      f.stop = stop;
      f.busy = true;
      f.again = false;
      f.started = f.heard = performance.now();
      // A page held asks only for what's past it, the state only for what
      // changed since, unless it's to be read whole.
      const asked = paged && !f.whole && f.data ? lastSeq(f.data as unknown as Paged) : null;
      const since = delta && !f.whole ? cursorOf(f.data as unknown as { cursor?: string } | null) : null;
      f.whole = false;
      const join = path.includes("?") ? "&" : "?";
      const url = asked !== null ? `${path}${join}after=${asked}` : since !== null ? `${path}${join}since=${encodeURIComponent(since)}` : path;
      getText(url, { quiet: quietFor(f.stalls, quiet), signal: stop.signal, onHeard: () => (f.heard = performance.now()) })
        .then((text) => {
          f.failed = 0;
          f.stalls = 0;
          // The same answer to the same ask: nothing to do.
          const said = `${url}\n${text}`;
          if (f.mounted && f.path === path && said !== f.text) {
            f.text = said;
            const got = JSON.parse(text) as T;
            const folded = paged
              ? (foldPage(f.data as unknown as Paged | null, got as unknown as Paged, asked) as unknown as T)
              : delta
                ? (foldState(f.data as unknown as Cursored | null, got as unknown as Cursored) as unknown as T | null)
                : share(f.data, got);
            if (folded === null) {
              // A change it can't place over what it holds: read it whole, now.
              f.text = null;
              f.whole = true;
              f.again = true;
            } else {
              f.data = folded;
              setData(f.data);
            }
          }
          if (f.mounted && f.path === path) setError(null);
        })
        .catch((e: Error) => {
          // After a failure, the next read is whole.
          f.whole = true;
          // Dropped here, for a newer read: nothing failed.
          if (stop.signal.aborted) return;
          f.failed++;
          f.stalls = e instanceof Stalled ? f.stalls + 1 : 0;
          if (!f.mounted || f.path !== path) return;
          setError(e.message);
          // No answer at all: ask again, unless its own clock is about to.
          if (unanswered(e) && !(every && every <= SOON)) f.retry = window.setTimeout(() => f.mounted && !f.busy && f.path === path && f.run?.(), retryAfter(f.failed));
        })
        .finally(() => {
          f.busy = false;
          if (f.mounted && f.again) f.run?.();
        });
    };
    f.run = run;
    if (f.busy) f.again = true;
    else run();
  }, [path, nonce]);
  const reload = useCallback(() => setNonce((n) => n + 1), []);
  // The changes it follows. A fetch begun after the last of them came has
  // them already; one begun less than `gap` ago waits out the rest of it,
  // so a busy hub's reads come at most that often (yours, `reload`, don't wait).
  const gap = opts.gap ?? GAP;
  const later = useRef<number | undefined>(undefined);
  useEffect(() => () => window.clearTimeout(later.current), []);
  useChanges((c) => {
    if (!path || !affects(deps.current, c)) return;
    const f = flight.current;
    // Reconnected, or asked to: read it whole, so a page always recovers.
    if (c.all || c.refresh) {
      f.whole = true;
      if (f.busy && performance.now() - f.heard > SILENT) {
        f.again = true;
        f.stop?.abort();
        return;
      }
    }
    if (c.refresh) return reload();
    if (f.started >= c.at || later.current !== undefined) return;
    const wait = f.started + gap - performance.now();
    if (wait <= 0) return reload();
    later.current = window.setTimeout(() => {
      later.current = undefined;
      reload();
    }, wait);
  });
  // On its own, while it's seen: every so often, and when it's back after longer than that.
  useEffect(() => {
    if (!path || !every) return;
    const due = () => !document.hidden && performance.now() - flight.current.started >= every;
    const t = window.setInterval(() => due() && reload(), Math.min(every, 5000));
    const back = () => due() && reload();
    document.addEventListener("visibilitychange", back);
    return () => {
      window.clearInterval(t);
      document.removeEventListener("visibilitychange", back);
    };
  }, [path, every, reload]);
  return { data, error, reload };
}

// ---- the hub's state, and what you can do to it ----

type Hub = {
  state: HubState | null;
  error: string | null;
  reload: () => void;
  byId: Map<string, Docket>;
  /** With `undo`, the toast offers to put it back to that status. */
  setStatus: (id: string, status: Docket["status"], undo?: Docket["status"]) => Promise<void>;
  rename: (id: string, title: string) => Promise<void>;
  note: (id: string, body: string) => Promise<void>;
  /** `block`: which of the docket's agents; its lead when left out. */
  openInRex: (id: string, block?: string) => Promise<void>;
  /** `live`: which agent's prompt; the docket's lead's when left out. */
  answer: (d: Docket, approve: boolean, live?: Live | null) => Promise<void>;
  replyTo: (id: number, body: string, choice?: string) => Promise<void>;
  /** Answer another Mac's agent's message to you: sent to that Mac's hub now, never queued. */
  replyThere: (m: FleetMessage, body: string, choice?: string) => Promise<void>;
  fileMessage: (id: number) => Promise<void>;
  create: (title: string, note?: string) => Promise<string>;
  /** Hold it (Build and Review take no steps) with why, or resume it. */
  hold: (id: string, reason?: string) => Promise<void>;
  resume: (id: string) => Promise<void>;
  /** Run its repo's witnessed checks now; the results arrive as entries. */
  runChecks: (id: string) => Promise<void>;
  /** Close it with nothing witnessed behind it, on your word, with why. */
  closeOnWord: (id: string, reason: string) => Promise<void>;
  /** The other Macs the app can't show whole now, and why (fleet phase 8). */
  away: AwayMac[];
  /** A dialog the app shows: done refused for want of evidence, or asking why to hold. */
  dialog: HubDialog;
  setDialog: (d: HubDialog) => void;
};

/** What the app asks you in a dialog, from anywhere a docket's actions are. */
export type HubDialog = { kind: "refused"; id: string; message: string } | { kind: "hold"; id: string } | { kind: "agent"; id: string; prompt?: string } | { kind: "pen"; id: string; to: string; agents: string[] } | null;

const HubCtx = createContext<Hub | null>(null);

/** Another Mac's hub's state, read at its address while the app shows (fleet phase 8). */
function PeerState({ node, base, onRead }: { node: string; base: string; onRead: (r: PeerRead) => void }) {
  const { data, error } = useData<HubState>(`${base}/api/state`, "any", { delta: true, every: 10_000, quiet: 2 * QUIET_PAGE });
  // Said once it's been tried: until then it's neither shown nor named away.
  useEffect(() => {
    if (data || error) onRead({ node, base, state: data, live: !!data && !error });
  }, [node, base, data, error, onRead]);
  return null;
}

export function HubProvider({ children }: { children: ReactNode }) {
  // Every event, and the runs' revisions that change it (follow.ts's stateDeps).
  const held = useRef<HubState | null>(null);
  const follows = useMemo(() => stateDeps(() => held.current), []);
  const { data: own, error, reload } = useData<HubState>("/api/state", follows, { delta: true, quiet: QUIET_PAGE });
  held.current = own;
  // Before anything renders a docket id from this state: which are this hub's own.
  setFleet(own?.fleet);
  // The other Macs read directly, each at its own address.
  const wantKey = readable(own)
    .map((p) => `${p.node}=${p.base}`)
    .join(" ");
  const want = useMemo(() => (wantKey ? wantKey.split(" ").map((k) => ({ node: k.slice(0, k.indexOf("=")), base: k.slice(k.indexOf("=") + 1) })) : []), [wantKey]);
  useEffect(() => setPeers(want), [want]);
  const [reads, setReads] = useState<Record<string, PeerRead>>({});
  const onRead = useCallback((r: PeerRead) => setReads((was) => (was[r.node]?.state === r.state && was[r.node]?.live === r.live && was[r.node]?.base === r.base ? was : { ...was, [r.node]: r })), []);
  const merged = useMemo(() => {
    if (!own) return null;
    const got = want.map((w) => reads[w.node]).filter((r): r is PeerRead => !!r && r.base === want.find((x) => x.node === r.node)?.base);
    // One not tried yet isn't named away: its first read is on its way.
    const m = mergeStates(own, got);
    const tried = new Set(got.map((r) => r.node));
    // Only the phone's app names a Mac away: anywhere else, this hub's own app shows its own, as before.
    if (!phoneApp(own)) return { ...m, away: [] };
    return { ...m, away: m.away.filter((a) => tried.has(a.node) || !want.some((w) => w.node === a.node)) };
  }, [own, reads, want]);
  // Before anything renders: where each docket and message is asked about.
  if (merged) setRoutes(merged.dockets, merged.msgs);
  const data = merged?.state ?? own;
  const toast = useToast();
  const [dialog, setDialog] = useState<HubDialog>(null);
  const byId = useMemo(() => new Map((data?.dockets ?? []).map((d) => [d.id, d])), [data]);
  const words = { todo: "To do", in_progress: "In progress", done: "Done", dropped: "Dropped" };
  const fail = (e: Error) => {
    toast(e.message, "error");
    throw e;
  };
  const hub: Hub = {
    state: data,
    error,
    reload,
    byId,
    away: merged?.away ?? [],
    setStatus: (id, status, undo) =>
      post(`/api/dockets/${id}/set`, { status }).then(
        () => {
          toast(
            `${id} moved to ${words[status]}`,
            undefined,
            undo && undo !== status
              ? { label: "Undo", run: () => void post(`/api/dockets/${id}/set`, { status: undo }).then(() => (toast(`${id} is back in ${words[undo]}`), reload()), fail) }
              : undefined,
          );
          reload();
        },
        (e: ApiError) => {
          // Done, refused: its acceptance items have nothing witnessed or
          // checkable behind them. The app explains, and offers the ways on.
          if (status === "done" && e.status === 409) return setDialog({ kind: "refused", id, message: e.message });
          return fail(e);
        },
      ),
    hold: (id, reason) =>
      post(`/api/dockets/${id}/hold`, reason?.trim() ? { reason: reason.trim() } : {}).then(() => {
        toast(`${id} is on hold: Build and Review take no steps on it until you resume`, undefined, { label: "Undo", run: () => void post(`/api/dockets/${id}/hold`, { off: true }).then(() => (toast(`${id} resumed`), reload()), fail) });
        reload();
      }, fail),
    resume: (id) =>
      post(`/api/dockets/${id}/hold`, { off: true }).then(() => {
        toast(`${id} resumed`);
        reload();
      }, fail),
    runChecks: (id) =>
      post<{ run?: string; remote?: boolean; worker?: string; checks: string[] }>(`/api/dockets/${id}/check`, {}).then((r) => {
        if (r.remote && r.worker) {
          toast(`Dispatched checks (${r.checks.join(", ")}) to ${r.worker}`);
        } else {
          toast(`Running ${r.checks.map((c) => c).join(", ")} on ${id}`);
        }
        reload();
      }, fail),
    closeOnWord: (id, reason) =>
      post(`/api/dockets/${id}/set`, { status: "done", anyway: true, reason }).then(() => {
        toast(`${id} closed on your word`, undefined, { label: "Undo", run: () => void post(`/api/dockets/${id}/set`, { status: "in_progress" }).then(() => (toast(`${id} is back in In progress`), reload()), fail) });
        reload();
      }, fail),
    dialog,
    setDialog,
    rename: (id, title) => post(`/api/dockets/${id}/set`, { title }).then(reload, fail),
    note: (id, body) => post(`/api/dockets/${id}/note`, { body }).then(reload, fail),
    openInRex: (id, block) =>
      post<{ remote?: boolean; worker?: string }>(`/api/dockets/${id}/open${block ? `?block=${encodeURIComponent(block)}` : ""}`).then(
        (r) =>
          toast(
            r?.remote
              ? `Focused ${id}'s pane in Rex${r.worker ? ` on ${r.worker}` : ""}`
              : `Showing ${id}'s pane in ${block ? runtimeTitle(runtimeOf(block)) : paneRuntime(byId.get(id))}`,
          ),
        (e: Error) => toast(e.message, "error"),
      ),
    answer: (d, approve, live) => {
      const l = live ?? d.live;
      if (!l) return Promise.resolve();
      const rem = l as Live & { remote?: boolean; binding?: string; run?: string; alias?: string; generation?: number; worker?: string };
      const rl = rem.remote ? d.remote_agents?.find((r) => r.binding === (rem.binding || l.block)) ?? d.remote_live : null;
      if (rem.remote && (rem.binding || rl?.binding)) {
        const binding = rem.binding || rl!.binding;
        const digest = rl?.prompt?.digest ?? rl?.prompt_digest ?? "";
        if (!digest) {
          toast("Wheelhouse can't verify this prompt's digest: open the pane to answer it.", "error");
          return Promise.resolve();
        }
        const ask: PromptAsk = {
          docket: d.id,
          run: rem.run || rl?.run || "",
          alias: rem.alias || rl?.alias || d.id,
          binding,
          generation: rem.generation ?? rl?.generation ?? 1,
          worker: rem.worker || rl?.worker || "remote worker",
          prompt: {
            record: rl?.prompt?.record ?? l.record ?? "",
            updated_at: rl?.prompt?.updated_at ?? l.since ?? new Date().toISOString(),
            kind: rl?.prompt?.kind ?? l.kind ?? "permission",
            words: rl?.prompt?.words ?? l.msg ?? null,
            digest,
          },
          at: rl?.prompt?.updated_at ?? l.since ?? null,
        };
        const choice = approve ? "approve" : "deny";
        return fetch(answerPath(binding), {
          method: "POST",
          headers: { Accept: "application/json", "Content-Type": "application/json", "X-Wheelhouse": "web" },
          body: JSON.stringify(answerBody(ask, choice, pressNonce())),
          signal: AbortSignal.timeout(30_000),
        })
          .then(async (res) => {
            const text = await res.text();
            let body: unknown = text;
            try {
              body = text ? JSON.parse(text) : null;
            } catch {
              /* plain text */
            }
            const a = answeredFrom({ status: res.status, etag: res.headers.get("ETag"), body }, ask, choice);
            toast(a.headline + (a.detail ? ` ${a.detail}` : ""), a.result === "confirmed" && a.cleared ? undefined : "error");
            reload();
          })
          .catch((e: Error) => {
            toast(`${e.message || "The hub didn't answer"}. It may have gone in: look at ${ask.alias}'s pane on ${ask.worker}.`, "error");
            reload();
          });
      }
      return post<{ cleared: boolean; now: string }>(`/api/dockets/${d.id}/${approve ? "approve" : "deny"}`, {
        record: l.record ?? "",
        updated_at: l.since ?? null,
        msg: l.msg ?? null,
        block: l.block,
        nonce: pressNonce(),
      }).then(
        (r) => {
          toast(r.cleared ? `${approve ? "Approved" : "Denied"}${l.msg ? `: ${l.msg}` : ""}` : "Sent, but the prompt is still showing. Look at the pane.", r.cleared ? undefined : "error");
          reload();
        },
        (e: Error) => {
          toast(e.message, "error");
          reload();
        },
      );
    },
    replyTo: (id, body, choice) =>
      post<{ to: string; choice?: string }>(`/api/messages/${id}/reply`, { body, choice }).then(
        (r) => {
          toast(`${choice ? `Chose ${choice}` : "Replied"} · it goes to ${r.to} between turns`);
          reload();
        },
        fail,
      ),
    replyThere: (m, body, choice) =>
      post<{ choice?: string }>("/api/fleet/reply", { docket: m.docket, entry: m.entry, body, choice, nonce: pressNonce() }).then(
        () => {
          toast(`${choice ? `Chose ${choice}` : "Replied"} · ${m.node} took it`);
          reload();
        },
        fail,
      ),
    fileMessage: (id) => post(`/api/messages/${id}/done`).then(reload, fail),
    create: async (title, note) => {
      const r = await post<{ docket: string; control?: string }>("/api/dockets", { title }).catch(fail);
      if (note?.trim()) await post(`/api/dockets/${r.docket}/note`, { body: note }).catch(fail);
      // Made on the Studio when this Mac's worker serves one.
      toast(r.control ? `${r.docket} created on ${r.control}` : `${r.docket} created`);
      reload();
      return r.docket;
    },
  };
  return (
    <HubCtx.Provider value={hub}>
      {want.map((w) => (
        <PeerState key={`${w.node}=${w.base}`} node={w.node} base={w.base} onRead={onRead} />
      ))}
      {children}
    </HubCtx.Provider>
  );
}

export const useHub = () => {
  const h = useContext(HubCtx);
  if (!h) throw new Error("useHub outside HubProvider");
  return h;
};

// ---- routes ----

export function useRoute(): string[] {
  const read = () => decodeURIComponent(window.location.hash.replace(/^#\/?/, "")).split("/").filter(Boolean);
  const [route, setRoute] = useState(read);
  useEffect(() => {
    const on = () => setRoute(read());
    window.addEventListener("hashchange", on);
    return () => window.removeEventListener("hashchange", on);
  }, []);
  return route;
}

export const go = (path: string) => {
  window.location.hash = path;
};

/** The list you came from, so a docket page can step through it (j/k) and go back (Esc). */
export const lastList: { path: string; title: string; ids: string[] } = { path: "/view/active", title: "Active", ids: [] };

// ---- time ----

export function ago(iso?: string | null): string {
  if (!iso) return "";
  const s = Math.max(0, Math.round((Date.now() - new Date(iso).getTime()) / 1000));
  if (s < 60) return "now";
  if (s < 3600) return `${Math.floor(s / 60)}m`;
  if (s < 86400) return `${Math.floor(s / 3600)}h`;
  if (s < 86400 * 7) return `${Math.floor(s / 86400)}d`;
  return new Date(iso).toLocaleDateString([], { month: "short", day: "numeric" });
}

export function agoLong(iso?: string | null): string {
  const a = ago(iso);
  if (!a) return "";
  if (a === "now") return "just now";
  return /\d[mhd]$/.test(a) ? `${a} ago` : a;
}

export function stamp(iso: string): string {
  return new Date(iso).toLocaleString([], { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit", hour12: false });
}

export const isToday = (iso?: string | null) => !!iso && new Date(iso).toDateString() === new Date().toDateString();

export function store<T>(key: string, fallback: T): [T, (v: T) => void] {
  let v = fallback;
  try {
    const raw = localStorage.getItem(`wh:${key}`);
    if (raw) v = JSON.parse(raw) as T;
  } catch {
    /* no storage */
  }
  return [
    v,
    (nv: T) => {
      try {
        localStorage.setItem(`wh:${key}`, JSON.stringify(nv));
      } catch {
        /* no storage */
      }
    },
  ];
}

// ---- the theme: System (follow macOS), Light, or Dark ----

export type Theme = "system" | "light" | "dark";
const themeListeners = new Set<(t: Theme) => void>();

export function currentTheme(): Theme {
  const [t] = store<Theme>("theme", "system");
  return t === "light" || t === "dark" ? t : "system";
}

/** System leaves the mode to the OS; Light and Dark pin it (see index.html). */
export function setTheme(t: Theme) {
  const root = document.documentElement;
  if (t === "system") delete root.dataset.mode;
  else root.dataset.mode = t;
  store<Theme>("theme", "system")[1](t);
  themeListeners.forEach((f) => f(t));
}

export function useTheme(): [Theme, (t: Theme) => void] {
  const [t, setT] = useState<Theme>(currentTheme);
  useEffect(() => {
    themeListeners.add(setT);
    return () => {
      themeListeners.delete(setT);
    };
  }, []);
  return [t, setTheme];
}
