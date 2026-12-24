import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { getText } from "./api";
import { AppAvatar, HubAvatar, IconTraffic, PersonAvatar } from "./icons";
import { useChanges, useClock, useHub } from "./live";
import { LargeTitle } from "./mobile";
import { TrafficGraph, type GraphNode } from "./traffic-graph";
import {
  FLIGHT,
  HUB,
  WINDOWS,
  YOU,
  addressesOf,
  appsOf,
  edgesOf,
  fold,
  medianDelivery,
  prune,
  nameOf,
  phaseOf,
  replayGaps,
  shows,
  span,
  timing,
  waitingBy,
  type AgentLite,
  type Item,
  type TrafficAnswer,
} from "./traffic-data";
import { Prose } from "./ui";

/** Between two reads for events, at least this long: a busy hub's `live` events come often. */
const GAP = 700;
/** With no events at all, read anyway this often: what the stream may have missed. */
const EVERY = 5000;
/** Rows the feed shows at most. */
const ROWS = 300;

function stored<T>(key: string, fallback: T, ok: (v: unknown) => v is T): T {
  try {
    const v: unknown = JSON.parse(localStorage.getItem(key) ?? "null");
    return ok(v) ? v : fallback;
  } catch {
    return fallback;
  }
}
function keep(key: string, v: unknown) {
  try {
    localStorage.setItem(key, JSON.stringify(v));
  } catch {
    /* private mode */
  }
}
const isWindow = (v: unknown): v is number => WINDOWS.some((w) => w.secs === v);
const isBool = (v: unknown): v is boolean => typeof v === "boolean";

const clockOf = (ms: number) => {
  const d = new Date(ms);
  const t = d.toLocaleTimeString([], { hour: "numeric", minute: "2-digit", second: "2-digit" });
  return d.toDateString() === new Date().toDateString() ? t : `${d.toLocaleDateString([], { month: "short", day: "numeric" })}, ${t}`;
};

const PILL: Record<string, string> = { open: "warn", waiting: "warn", queued: "warn", sending: "warn", delivered: "ok", read: "ok", answered: "ok", sent: "ok", failed: "err", done: "dim", dropped: "dim", cancelled: "dim", remote: "dim" };

/**
 * Traffic: who's talking to whom, live. Agents are nodes that pull toward
 * whoever they message; each message crosses the graph as it's sent, circles
 * its receiver while it waits for a gap between turns, and drops in when it's
 * typed in. Beside it, every message with its words. Read-only: nothing here
 * sends, answers, or marks a message read (src/traffic.rs).
 */
export function TrafficView() {
  const hub = useHub();
  useClock();
  const [win, setWin] = useState(() => stored("wh:traffic:window", 3600, isWindow));
  const [prompts, setPrompts] = useState(() => stored("wh:traffic:prompts", true, isBool));
  const [quiet, setQuiet] = useState(() => stored("wh:traffic:quiet", true, isBool));
  const [pick, setPick] = useState<string | null>(null);
  const [open, setOpen] = useState<string | null>(null);
  const [bodies, setBodies] = useState<Record<string, string>>({});
  const [bodyErr, setBodyErr] = useState<Record<string, string>>({});
  const [version, setVersion] = useState(0);
  const [error, setError] = useState<string | null>(null);
  const [loaded, setLoaded] = useState(false);
  const [replay, setReplay] = useState<{ at: number; i: number; n: number } | null>(null);

  const held = useRef(new Map<string, Item>());
  const host = useRef<HTMLDivElement>(null);
  const graph = useRef<TrafficGraph | null>(null);
  const reduce = useMemo(() => window.matchMedia("(prefers-reduced-motion: reduce)").matches, []);

  useEffect(() => keep("wh:traffic:window", win), [win]);
  useEffect(() => keep("wh:traffic:prompts", prompts), [prompts]);
  useEffect(() => keep("wh:traffic:quiet", quiet), [quiet]);

  // ---- reading the hub: whole on open and on a new window, then what changed since the cursor.
  // A reconnect, or a read that failed, reads on from the cursor too: it's
  // complete for messages, and prompts come whole every time (src/traffic.rs).
  const f = useRef({ busy: false, again: false, whole: true, cursor: null as string | null, last: 0, timer: 0, win, prompts, alive: true });
  f.current.prompts = prompts;
  const load = useCallback(() => {
    const s = f.current;
    if (s.busy) {
      s.again = true;
      return;
    }
    s.busy = true;
    s.again = false;
    s.last = performance.now();
    const whole = s.whole || !s.cursor;
    const asked = s.win;
    const url = `/api/traffic?window=${asked}${whole ? "" : `&after=${encodeURIComponent(s.cursor!)}`}`;
    getText(url)
      .then((text) => {
        if (!s.alive || asked !== s.win) return;
        const a = JSON.parse(text) as TrafficAnswer;
        const g = graph.current;
        const now = Date.now();
        const seen = (it: Item) => shows(it, now, asked * 1000, s.prompts);
        let changed: boolean;
        if (whole) {
          // Start over from what the window holds now: nothing kept from before
          // can go stale. What's in flight circles its receiver from the start.
          held.current.clear();
          fold(held.current, a, true);
          changed = true;
          if (g) {
            g.clearPackets();
            for (const it of held.current.values()) if (FLIGHT.has(it.status) && seen(it)) g.park(it);
          }
        } else {
          const r = fold(held.current, a, false);
          changed = r.changed;
          if (g) {
            for (const it of r.arrived) {
              if (!seen(it)) continue;
              const ph = phaseOf(it.status);
              // Settled already by the time we read it: it flies, then lands (or fails) at once.
              g.send(it, ph === "flight" ? null : 250, 0, ph === "failed" ? "fail" : "land");
            }
            for (const { item, was } of r.moved) {
              // Only what was on its way settles: delivered → read is no news.
              if (!FLIGHT.has(was)) continue;
              const ph = phaseOf(item.status);
              if (ph !== "flight") g.settle(item, ph === "failed" ? "fail" : "land");
            }
          }
          if (prune(held.current, now, asked * 1000)) changed = true;
        }
        s.cursor = a.cursor;
        s.whole = false;
        // Cut at the hub's limit: the rest straight away.
        if (a.more) s.again = true;
        setError(null);
        setLoaded(true);
        if (changed) setVersion((v) => v + 1);
      })
      .catch((e: Error) => {
        // The cursor still stands: the next read takes up from it.
        if (s.alive) setError(e.message);
      })
      .finally(() => {
        s.busy = false;
        if (s.alive && s.again) load();
      });
  }, []);

  useEffect(() => {
    const s = f.current;
    s.alive = true;
    s.win = win;
    s.whole = true;
    load();
    const poll = window.setInterval(() => {
      // A hair under EVERY: the interval fires on time, not after it.
      if (!document.hidden && performance.now() - s.last >= EVERY - 100) load();
    }, EVERY);
    return () => {
      s.alive = false;
      window.clearInterval(poll);
      window.clearTimeout(s.timer);
    };
  }, [win, load]);

  useChanges((c) => {
    const s = f.current;
    if (!c.all && !c.refresh && !c.types.has("message") && !c.types.has("live") && !c.live && !c.types.has("docket")) return;
    window.clearTimeout(s.timer);
    s.timer = window.setTimeout(load, Math.max(0, s.last + GAP - performance.now()));
  });

  // Your prompts on or off: their dots come or go with them.
  useEffect(() => {
    const g = graph.current;
    if (!g) return;
    for (const it of held.current.values()) {
      if (it.kind !== "prompt" || !FLIGHT.has(it.status)) continue;
      if (prompts) g.park(it);
      else g.drop(it.uid);
    }
  }, [prompts]);

  // ---- the graph
  useEffect(() => {
    if (!host.current) return;
    const g = new TrafficGraph(host.current, { onPick: (k) => setPick((p) => (k === null || p === k ? null : k)), reduce });
    graph.current = g;
    const now = Date.now();
    for (const it of held.current.values()) if (FLIGHT.has(it.status) && shows(it, now, f.current.win * 1000, f.current.prompts)) g.park(it);
    setVersion((v) => v + 1);
    return () => {
      g.destroy();
      graph.current = null;
    };
  }, [reduce]);

  const agents: AgentLite[] = hub.state?.agents ?? [];
  const agentKey = (a: AgentLite) => (a.remote && a.binding ? `binding:${a.binding}` : a.block);
  const byBlock = useMemo(() => {
    const m = new Map<string, AgentLite>();
    for (const a of agents) {
      if (a.block) m.set(a.block, a);
      if (a.binding) m.set(`binding:${a.binding}`, a);
    }
    return m;
  }, [agents]);
  const titles = useMemo(() => new Map((hub.state?.dockets ?? []).map((d) => [d.id, d.title])), [hub.state?.dockets]);
  const now = Date.now();

  const view = useMemo(() => {
    const all = [...held.current.values()];
    const vis = all.filter((it) => shows(it, now, win * 1000, prompts));
    const addrs = addressesOf(all);
    const apps = appsOf(all);
    const docketOf = new Map<string, string>();
    for (const it of all) {
      // An agent's docket, as its messages carry it: the sender's own first.
      // You and Wheelhouse talk on every docket, so have none of your own.
      if (!it.docket) continue;
      if (it.from !== YOU && it.from !== HUB) docketOf.set(it.from, it.docket);
      if (it.to !== YOU && it.to !== HUB && !docketOf.has(it.to)) docketOf.set(it.to, it.docket);
    }
    const keys = new Set<string>([YOU]);
    for (const it of vis) keys.add(it.from).add(it.to);
    if (quiet) for (const a of agents) keys.add(agentKey(a));
    const nodes: GraphNode[] = [...keys].map((key) => {
      const a = byBlock.get(key);
      const docket = a?.docket ?? docketOf.get(key) ?? null;
      const state = key === YOU || key === HUB ? "" : (a?.state ?? null);
      return {
        key,
        name: nameOf(key, addrs.get(key), a),
        sub: [docket, a ? a.state : key === YOU || key === HUB ? "" : "pane closed", a?.remote && a.worker ? `on ${a.worker}` : ""].filter(Boolean).join(" · "),
        app: a?.app ?? apps.get(key) ?? null,
        state,
        note: a?.msg ?? undefined,
      };
    });
    return { vis, nodes, edges: edgesOf(vis), waiting: waitingBy(vis), names: new Map(nodes.map((n) => [n.key, n.name])), apps };
    // `now` moves with the clock (every 30 s) so the window slides.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [version, win, prompts, quiet, byBlock, agents, Math.floor(now / 30_000)]);

  const openItem = open ? held.current.get(open) : undefined;
  const focus = useMemo(() => {
    if (pick) {
      const s = new Set([pick]);
      for (const e of view.edges) if (e.a === pick || e.b === pick) s.add(e.a).add(e.b);
      return s;
    }
    if (openItem) return new Set([openItem.from, openItem.to]);
    return null;
  }, [pick, openItem, view.edges]);

  useEffect(() => {
    graph.current?.update(view.nodes, view.edges, view.waiting, focus);
  }, [view, focus]);

  // ---- the feed
  const rows = useMemo(
    () =>
      view.vis
        .filter((it) => !pick || it.from === pick || it.to === pick)
        .sort((a, b) => b.created - a.created || b.id - a.id)
        .slice(0, ROWS),
    [view.vis, pick],
  );
  const nameFor = (k: string) => view.names.get(k) ?? nameOf(k, undefined, byBlock.get(k));

  const toggle = (it: Item) => {
    if (open === it.uid) return setOpen(null);
    setOpen(it.uid);
    if (!reduce) graph.current?.send({ ...it, uid: `${it.uid}~` }, 200);
    // Read once; a read that failed is tried again the next time it's opened.
    if (bodies[it.uid] === undefined) {
      setBodyErr(({ [it.uid]: _, ...rest }) => rest);
      getText(`/api/traffic/${it.kind === "message" ? "messages" : "prompts"}/${it.id}`)
        .then((t) => setBodies((b) => ({ ...b, [it.uid]: String((JSON.parse(t) as { body?: string }).body ?? "") })))
        .catch((e: Error) => setBodyErr((b) => ({ ...b, [it.uid]: `Couldn't read it: ${e.message}. Close it and open it again to retry.` })));
    }
  };

  // ---- replay: the window again, squeezed
  const replayRef = useRef<number[]>([]);
  const stopReplay = () => {
    replayRef.current.forEach((t) => window.clearTimeout(t));
    replayRef.current = [];
    setReplay(null);
  };
  useEffect(() => () => replayRef.current.forEach((t) => window.clearTimeout(t)), []);
  const startReplay = () => {
    const list = view.vis.filter((it) => !FLIGHT.has(it.status)).sort((a, b) => a.created - b.created);
    if (!list.length || !graph.current) return;
    stopReplay();
    const gaps = replayGaps(list);
    let at = 0;
    list.forEach((it, i) => {
      at += gaps[i];
      replayRef.current.push(
        window.setTimeout(() => {
          // Each lands (or fails) after its own wait, squeezed: nothing replayed circles for good.
          const wait = Math.min(2500, Math.max(300, (it.updated - it.created) / 30));
          graph.current?.send({ ...it, uid: `${it.uid}@${i}` }, wait, 0, phaseOf(it.status) === "failed" ? "fail" : "land");
          setReplay({ at: it.created, i: i + 1, n: list.length });
        }, at),
      );
    });
    replayRef.current.push(window.setTimeout(() => setReplay(null), at + 2500));
  };

  const working = agents.filter((a) => a.state === "working" || a.state === "starting").length;
  const msgs = view.vis.filter((i) => i.kind === "message");
  const median = medianDelivery(msgs);
  const flight = view.vis.filter((i) => FLIGHT.has(i.status)).length;

  // The window, what to show, and Replay: in the header, and under the large title on a phone.
  const controls = (
    <>
      <span className="seg seg-text tr-windows" role="tablist" aria-label="Window">
        {WINDOWS.map((w) => (
          <button key={w.secs} role="tab" aria-selected={win === w.secs} className={win === w.secs ? "on" : ""} onClick={() => setWin(w.secs)}>
            {w.label}
          </button>
        ))}
      </span>
      <button className={`btn btn-ghost tr-toggle${prompts ? " on" : ""}`} aria-pressed={prompts} onClick={() => setPrompts((v) => !v)}>
        Your prompts
      </button>
      <button className={`btn btn-ghost tr-toggle${quiet ? " on" : ""}`} aria-pressed={quiet} onClick={() => setQuiet((v) => !v)} title="Show live agents that sent nothing in this window">
        Quiet agents
      </button>
      <span className="spacer" />
      {replay ? (
        <button className="btn btn-ghost" onClick={stopReplay}>
          Stop replay
        </button>
      ) : (
        <button className="btn btn-ghost" onClick={startReplay} disabled={!msgs.length} title="Play this window again, squeezed into a minute or two">
          Replay
        </button>
      )}
    </>
  );

  return (
    <div className="view tr-view">
      <header className="view-head">
        <span className="view-title">
          <IconTraffic size={15} /> Traffic
        </span>
        {controls}
      </header>
      <LargeTitle title="Traffic">
        <div className="tr-phone-controls">{controls}</div>
      </LargeTitle>
      <div className="tr-stats">
        <span>
          <b>{msgs.length}</b> messages
        </span>
        <span className={flight ? "tr-warn" : ""}>
          <b>{flight}</b> in flight
        </span>
        <span>
          <b>{median === null ? "–" : span(median)}</b> median to delivery
        </span>
        <span>
          <b>
            {working} of {agents.length}
          </b>{" "}
          agents working
        </span>
        {error && <span className="tr-error">Couldn't read traffic: {error}</span>}
      </div>
      <div className="tr-body">
        <div className="tr-graph">
          <div className="tr-canvas" ref={host}>
            {replay && <div className="tr-banner">Replaying {clockOf(replay.at)} · {replay.i} of {replay.n}</div>}
          </div>
          <div className="tr-key">
            <span>
              <i className="tr-dot agent" /> an agent's
            </span>
            <span>
              <i className="tr-dot you" /> yours
            </span>
            <span>
              <i className="tr-dot hub" /> Wheelhouse's
            </span>
            <span>Circling, with a count: waiting for a gap between turns</span>
            <span>Spinning ring: working</span>
            <span>Click an agent to follow it</span>
          </div>
        </div>
        <section className="tr-feed" aria-label="Messages">
          <div className="tr-feed-head">
            {pick ? (
              <>
                <span>With {nameFor(pick)}</span>
                <button className="btn btn-ghost" onClick={() => setPick(null)}>
                  Show all
                </button>
              </>
            ) : (
              <span>Every message</span>
            )}
          </div>
          <ol className="tr-rows">
            {!rows.length && <li className="tr-empty">{!loaded ? (error ? "" : "Reading the hub…") : "Nothing in this window. Messages show here, and cross the graph, as agents send them."}</li>}
            {rows.map((it) => (
              <Row key={it.uid} it={it} now={now} open={open === it.uid} body={bodies[it.uid]} bodyErr={bodyErr[it.uid]} from={nameFor(it.from)} to={nameFor(it.to)} app={view.apps.get(it.from) ?? byBlock.get(it.from)?.app ?? null} title={it.docket ? titles.get(it.docket) : undefined} onToggle={() => toggle(it)} />
            ))}
          </ol>
        </section>
      </div>
    </div>
  );
}

function Row({ it, now, open, body, bodyErr, from, to, app, title, onToggle }: { it: Item; now: number; open: boolean; body?: string; bodyErr?: string; from: string; to: string; app: string | null; title?: string; onToggle: () => void }) {
  const said = [it.subject, it.choice ? `Chose: ${it.choice}` : null, it.excerpt.replace(/\s+/g, " ").trim()].filter(Boolean).join(" · ");
  return (
    <li className={`tr-row${open ? " open" : ""}`}>
      <button className="tr-row-main" aria-expanded={open} onClick={onToggle}>
        <span className="tr-row-top">
          <span className="tr-time">{clockOf(it.created)}</span>
          <span className={`tr-pill ${PILL[it.status] ?? ""}`}>{it.kind === "prompt" ? (it.remote ? `delivery ${it.status}` : `prompt ${it.status}`) : it.status}</span>
          {it.remote && it.worker && <span className="node-chip">on {it.worker}</span>}
          {it.kind === "message" && (
            <span className="tr-num">
              #{it.id}
              {it.replyTo ? ` ↩ #${it.replyTo}` : ""}
            </span>
          )}
          <span className="tr-timing">{timing(it, now)}</span>
        </span>
        <span className="tr-who">
          {it.from === YOU ? <PersonAvatar name="You" size={16} /> : it.from === HUB ? <HubAvatar size={16} /> : <AppAvatar app={app} size={16} />}
          <span className="tr-name">{from}</span>
          <span className="tr-arrow" aria-label="to">
            →
          </span>
          <span className="tr-name">{to}</span>
        </span>
        <span className="tr-said">{said}</span>
        {it.why && (phaseOf(it.status) === "failed" || it.status === "maybe") && <span className="tr-why">{it.why}</span>}
      </button>
      {it.docket && (
        <a className="tr-docket" href={`#/d/${encodeURIComponent(it.docket)}`} title={title}>
          {it.docket}
          {title ? ` ${title}` : ""}
        </a>
      )}
      {open && <div className="tr-body-text">{body !== undefined ? <Prose text={body} images={false} /> : bodyErr ? <span className="tr-error">{bodyErr}</span> : <span className="tr-loading">Reading…</span>}</div>}
    </li>
  );
}
