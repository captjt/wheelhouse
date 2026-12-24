import { memo, useCallback, useDeferredValue, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { flushSync } from "react-dom";
import { type Docket, type EntryView } from "./api";
import { clockOf, DAY_H, dayLabel, FEED_VIEWS, feedAgents, feedBlocks, feedDays, feedEntries, feedPlan, lastAt, NO_FILTER, ROW_H, rowKind, type FeedAgent, type FeedFilter, type FeedPlan } from "./feed";
import { AppAvatar, IconCheck, IconChevron, IconChevronDown, IconDown, IconSearch, IconToEnd, IconToTop, IconUp, IconX, LiveIcon, liveWord } from "./icons";
import { ago, StillClock } from "./live";
import { Sheet } from "./ui";

/**
 * A docket's activity on a phone. The whole record as short rows, newest
 * first, by day (only those near the screen are on the page: feedPlan says
 * where each is): narrowed to an agent, a kind or some words, scrubbed
 * through from the right edge, and each opened to read, with the older and
 * newer ones a tap away. The sections and filters stay at the top, out of
 * the way while you read down and back as soon as you scroll up.
 */

export type FeedLook = "row" | "full";

// ---- the scroller: what's stuck at its top, and jumping in it ----

/** Where `el` is in the scroller's content. */
const topIn = (body: HTMLElement, el: Element) => el.getBoundingClientRect().top - body.getBoundingClientRect().top + body.scrollTop;

/** Where the sections' tabs come to rest at the top. (The tabs stick, so a mark before them says it.) */
const dockAt = (body: HTMLElement) => {
  const mark = body.querySelector(".m-dock-mark");
  return mark ? Math.round(topIn(body, mark)) : 0;
};

/** How tall the tabs and the filters are together (`--dock` in feed.css): the list starts this far past where the tabs rest. */
const BARS = 97;

/** Go to `y` at once. `tuck`: with the tabs out of the way, or in view. */
function jump(body: HTMLElement, y: number, tuck: boolean) {
  body.dataset.hold = "";
  body.scrollTop = y;
  body.closest(".view")?.classList.toggle("m-tucked", tuck);
  // Its own scroll events come after: they aren't you scrolling.
  window.setTimeout(() => delete body.dataset.hold, 80);
}

/** The tabs tuck away as you read down, and come back as you scroll up; the bar shows the title once it has scrolled off. */
export function useTuck(body: HTMLElement | null, on: boolean) {
  useEffect(() => {
    const view = body?.closest(".view");
    if (!on || !body || !view) return;
    let last = body.scrollTop;
    let run = 0;
    const scroll = () => {
      // iOS bounces past both ends: that isn't scrolling up.
      const y = Math.min(Math.max(0, body.scrollTop), Math.max(0, body.scrollHeight - body.clientHeight));
      const by = y - last;
      last = y;
      view.classList.toggle("m-deep", y > 64);
      if ("hold" in body.dataset || !by) return;
      run = Math.sign(by) === Math.sign(run) ? run + by : by;
      if (y <= dockAt(body) + 8 || run < -24) view.classList.remove("m-tucked");
      else if (run > 24) view.classList.add("m-tucked");
    };
    body.addEventListener("scroll", scroll, { passive: true });
    return () => {
      body.removeEventListener("scroll", scroll);
      view.classList.remove("m-tucked", "m-deep");
    };
  }, [body, on]);
}

/** Each section keeps its place; one opened from further down starts at its top. */
export function useSectionPlaces(body: HTMLElement | null, on: boolean, section: string) {
  const places = useRef(new Map<string, number>());
  const was = useRef(section);
  // Before the section changes: where this one is.
  const leave = useCallback(() => {
    if (body) places.current.set(was.current, body.scrollTop);
  }, [body]);
  const forget = useCallback((s: string) => void places.current.delete(s), []);
  useLayoutEffect(() => {
    if (was.current === section) return;
    was.current = section;
    if (!on || !body) return;
    body.querySelector(".docket-tab.on")?.scrollIntoView({ block: "nearest", inline: "nearest" });
    const top = dockAt(body);
    const to = places.current.get(section) ?? 0;
    if (body.scrollTop > top || to > top) jump(body, Math.max(top, to), false);
  }, [body, on, section]);
  return { leave, forget };
}

// ---- the agents ----

const agentWords = (a: FeedAgent) => (a.agent.on ? (a.agent.live ? liveWord(a.agent.live.state) : "On it") : `Left · ${ago(a.agent.left_at ?? a.lastAt)}`);

/** Every agent the docket has had, to pick one: a field to find it once they're many. */
export function AgentRows({ agents, picked, total, onPick }: { agents: FeedAgent[]; picked?: string | null; total?: number; onPick: (block: string | null) => void }) {
  const [q, setQ] = useState("");
  const found = agents.filter((a) => a.name.toLowerCase().includes(q.trim().toLowerCase()));
  const group = (label: string, list: FeedAgent[]) =>
    list.length > 0 && (
      <>
        <div className="fd-agents-label">{label}</div>
        {list.map((a) => (
          <button key={a.block} type="button" className={`fd-agent${picked === a.block ? " on" : ""}`} aria-pressed={picked === a.block} onClick={() => onPick(a.block)}>
            <AppAvatar app={a.agent.app} size={24} />
            <span className="fd-agent-main">
              <span className="fd-agent-name">{a.name}</span>
              <span className={`fd-agent-sub${a.agent.on && a.agent.live ? ` live-${a.agent.live.state}` : ""}`}>
                {a.agent.on && a.agent.live && <LiveIcon state={a.agent.live.state} size={12} />}
                {agentWords(a)}
              </span>
            </span>
            <span className="fd-agent-count">{a.count}</span>
            {picked === a.block ? <IconCheck size={16} /> : <IconChevron size={12} />}
          </button>
        ))}
      </>
    );
  return (
    <div className="fd-agents">
      {agents.length > 8 && (
        <label className="fd-find">
          <IconSearch size={16} />
          <input value={q} onChange={(e) => setQ(e.target.value)} placeholder={`Find one of ${agents.length} agents`} aria-label="Find an agent" autoCapitalize="none" autoCorrect="off" spellCheck={false} />
        </label>
      )}
      {total !== undefined && !q && (
        <button type="button" className={`fd-agent${picked ? "" : " on"}`} aria-pressed={!picked} onClick={() => onPick(null)}>
          <span className="fd-agent-all">{agents.length}</span>
          <span className="fd-agent-main">
            <span className="fd-agent-name">All agents</span>
          </span>
          <span className="fd-agent-count">{total}</span>
          {!picked && <IconCheck size={16} />}
        </button>
      )}
      {group("On it now", found.filter((a) => a.agent.on))}
      {group("Left", found.filter((a) => !a.agent.on))}
      {found.length === 0 && <div className="fd-none">No agent is called that.</div>}
    </div>
  );
}

/** The Agents section: who has worked on it, each opening its own activity. */
export function PhoneAgents({ d, entries, onPick }: { d: Docket; entries: EntryView[]; onPick: (block: string | null) => void }) {
  const agents = useMemo(() => feedAgents(d, entries, feedBlocks(entries)), [d, entries]);
  return agents.length > 0 ? <AgentRows agents={agents} onPick={onPick} /> : null;
}

// ---- scrubbing ----

/** On a long record, a handle at the right edge while you scroll: drag it to run through the days. */
function Scrubber({ body, plan }: { body: HTMLElement; plan: FeedPlan }) {
  const rail = useRef<HTMLDivElement>(null);
  const thumb = useRef<HTMLDivElement>(null);
  const said = useRef<HTMLSpanElement>(null);
  const now = useRef(plan);
  now.current = plan;
  useEffect(() => {
    const r = rail.current;
    const t = thumb.current;
    if (!r || !t) return;
    let hide: number | undefined;
    // Measured as a drag starts: nothing it moves changes them.
    let drag: { y: number; at: number; from: number; size: number; room: number } | null = null;
    const measure = () => {
      const from = dockAt(body);
      const size = Math.max(1, body.scrollHeight - body.clientHeight - from);
      // Above the composer and the buttons that jump.
      const room = Math.max(1, body.clientHeight - (body.querySelector<HTMLElement>(".fd-foot")?.offsetHeight ?? 0) - 270);
      return { from, size, room, at: Math.min(1, Math.max(0, (body.scrollTop - from) / size)) };
    };
    const put = (at: number, room: number) => void (t.style.transform = `translateY(${Math.round(at * room)}px)`);
    const say = (scrolled: number) => {
      const { days } = now.current;
      const day = days[lastAt(days.map((d) => d.top), scrolled)];
      if (day && said.current) said.current.textContent = `${dayLabel(day.at)} · ${clockOf(day.entries[lastAt(day.tops, scrolled - day.top + DAY_H)].at)}`;
    };
    const rest = () => {
      window.clearTimeout(hide);
      hide = window.setTimeout(() => !drag && r.classList.remove("on"), 1400);
    };
    const scroll = () => {
      // Sent there, not scrolling: no handle.
      if (drag || "hold" in body.dataset) return;
      const m = measure();
      if (m.size < body.clientHeight * 4 || body.scrollTop < m.from) return r.classList.remove("on");
      put(m.at, m.room);
      r.classList.add("on");
      rest();
    };
    const down = (e: PointerEvent) => {
      e.preventDefault();
      t.setPointerCapture(e.pointerId);
      drag = { y: e.clientY, ...measure() };
      body.dataset.hold = "";
      body.closest(".view")?.classList.add("m-tucked");
      r.classList.add("drag");
      say(body.scrollTop - drag.from - BARS);
    };
    const move = (e: PointerEvent) => {
      if (!drag) return;
      const at = Math.min(1, Math.max(0, drag.at + (e.clientY - drag.y) / drag.room));
      body.scrollTop = drag.from + at * drag.size;
      put(at, drag.room);
      say(at * drag.size - BARS);
    };
    const up = () => {
      if (!drag) return;
      drag = null;
      r.classList.remove("drag");
      window.setTimeout(() => delete body.dataset.hold, 80);
      rest();
    };
    body.addEventListener("scroll", scroll, { passive: true });
    t.addEventListener("pointerdown", down);
    t.addEventListener("pointermove", move);
    t.addEventListener("pointerup", up);
    t.addEventListener("pointercancel", up);
    return () => {
      window.clearTimeout(hide);
      delete body.dataset.hold;
      body.removeEventListener("scroll", scroll);
      t.removeEventListener("pointerdown", down);
      t.removeEventListener("pointermove", move);
      t.removeEventListener("pointerup", up);
      t.removeEventListener("pointercancel", up);
    };
  }, [body]);
  return (
    <div ref={rail} className="fd-scrub no-swipe" aria-hidden="true">
      <div ref={thumb} className="fd-thumb">
        <span ref={said} className="fd-said" />
        <span className="fd-grip" />
      </div>
    </div>
  );
}

// ---- the rows ----

/** Rows are drawn this far past the screen, and in steps, so a flick doesn't outrun them and a small scroll draws nothing. */
const STEP = 420;
const PAST = 1000;

/** The days, each as tall as its rows, with only the rows near the screen on the page. */
const Rows = memo(function Rows({
  body,
  plan,
  lastRead,
  said,
  onDays,
  onDay,
  row,
}: {
  body: HTMLElement | null;
  plan: FeedPlan;
  lastRead: number | null;
  /** What the feed is narrowed to, in words. */
  said: string;
  onDays: () => void;
  /** Go to the day before or after the `i`th. */
  onDay: (i: number, by: -1 | 1) => void;
  row: (e: EntryView) => ReactNode;
}) {
  const list = useRef<HTMLDivElement>(null);
  const [step, setStep] = useState(0);
  useLayoutEffect(() => {
    if (!body) return;
    const see = () => Math.floor((body.scrollTop - (list.current ? topIn(body, list.current) : 0)) / STEP);
    // With the scroll, not a frame after it: a jump lands on rows, not on nothing.
    const scroll = () => {
      const s = see();
      flushSync(() => setStep(s));
    };
    setStep(see());
    body.addEventListener("scroll", scroll, { passive: true });
    return () => body.removeEventListener("scroll", scroll);
  }, [body]);
  const from = step * STEP - PAST;
  const to = (step + 1) * STEP + (body?.clientHeight ?? 900) + PAST;
  return (
    <div className="fd-list" ref={list}>
      {plan.days.map((day, i) => {
        const near = day.top < to && day.top + day.height > from;
        const a = near ? lastAt(day.tops, from - day.top) : 0;
        const b = near ? lastAt(day.tops, to - day.top) + 1 : 0;
        return (
          <section key={day.key} className="fd-day" style={{ height: day.height }}>
            <div className="fd-day-head">
              <button type="button" className="fd-day-name" aria-haspopup="dialog" onClick={onDays}>
                <strong>{dayLabel(day.at)}</strong>
                <span className="fd-day-count">{day.entries.length}</span>
                <IconChevronDown size={12} />
                <span className="fd-day-in">{said}</span>
              </button>
              <button type="button" className="fd-day-step" aria-label="Newer day" disabled={i === 0} onClick={() => onDay(i, -1)}>
                <IconUp size={16} />
              </button>
              <button type="button" className="fd-day-step" aria-label="Older day" disabled={i === plan.days.length - 1} onClick={() => onDay(i, 1)}>
                <IconDown size={16} />
              </button>
            </div>
            {day.entries.slice(a, b).map((e, n) => (
              <div key={e.seq} data-seq={e.seq} className={`fd-item fd-${rowKind(e)}${lastRead === e.seq ? " last" : ""}`} style={{ top: day.tops[a + n], height: ROW_H[rowKind(e)] }}>
                {row(e)}
              </div>
            ))}
          </section>
        );
      })}
    </div>
  );
});

// ---- the feed ----

export function PhoneFeed({
  d,
  entries,
  body,
  filter,
  setFilter,
  reader,
  line,
  children,
}: {
  d: Docket;
  entries: EntryView[];
  /** What scrolls. */
  body: HTMLElement | null;
  filter: FeedFilter;
  setFilter: (f: FeedFilter) => void;
  /** Who's reading, as rows name them: it can come after the docket does. */
  reader: string;
  /** An entry, as a row or whole. */
  line: (e: EntryView, look: FeedLook, onRead: (e: EntryView) => void, find: string) => ReactNode;
  /** The composer, kept at the bottom. */
  children: ReactNode;
}) {
  const [sheet, setSheet] = useState<"agents" | "view" | "days" | null>(null);
  const [searching, setSearching] = useState(!!filter.find);
  const [reading, setReading] = useState<EntryView | null>(null);
  const [lastRead, setLastRead] = useState<number | null>(null);
  const [fresh, setFresh] = useState(0);
  const [far, setFar] = useState(false);

  const blocks = useMemo(() => feedBlocks(entries), [entries]);
  const agents = useMemo(() => feedAgents(d, entries, blocks), [d, entries, blocks]);
  const names = useMemo(() => new Map(agents.map((a) => [a.block, a.name])), [agents]);
  // Typing stays quick: the rows follow when there's time.
  const find = useDeferredValue(filter.find);
  const { block, view } = filter;
  const shown = useMemo(() => feedEntries(entries, { block, view, find }, blocks, names), [entries, block, view, find, blocks, names]);
  const plan = useMemo(() => feedPlan(feedDays(shown)), [shown]);
  const { days } = plan;
  const total = useMemo(() => feedEntries(entries, NO_FILTER, blocks, names).length, [entries, blocks, names]);
  const who = agents.find((a) => a.block === block);
  const viewLabel = FEED_VIEWS.find((v) => v.id === view)?.label;
  const narrowed = !!block || view !== "all" || !!find;

  /** `y` in the list, at the top of what shows, under its day. */
  const toY = (y: number) => body && jump(body, dockAt(body) + BARS + y, true);
  const toRow = (seq: number) => {
    const y = plan.at.get(seq);
    if (body && y !== undefined) toY(Math.max(0, y - body.clientHeight / 3));
  };

  // A new filter starts at its newest, unless it was changed to show one entry among the rest.
  const focus = useRef<number | null>(null);
  const key = `${block ?? ""}|${view}|${find}`;
  const wasKey = useRef(key);
  const newest = shown[shown.length - 1]?.seq;
  const wasNewest = useRef(newest);
  useLayoutEffect(() => {
    if (!body) return;
    const before = wasNewest.current;
    wasNewest.current = newest;
    if (wasKey.current !== key) {
      wasKey.current = key;
      setFresh(0);
      if (focus.current !== null) {
        toRow(focus.current);
        focus.current = null;
      } else if (body.scrollTop > dockAt(body)) jump(body, dockAt(body), false);
      return;
    }
    if (newest === before || before === undefined) return;
    // New entries go in at the top: what you're reading stays put. (The newest was just under its day.)
    const added = (plan.at.get(before) ?? DAY_H) - DAY_H;
    if (added <= 0 || body.scrollTop <= dockAt(body) + 40) return;
    jump(body, body.scrollTop + added, !!body.closest(".m-tucked"));
    setFresh((n) => n + shown.filter((e) => e.seq > before).length);
  });

  useEffect(() => {
    if (!body) return;
    const scroll = () => {
      const past = body.scrollTop - dockAt(body);
      setFar(past > 200);
      if (past < 40) setFresh(0);
    };
    scroll();
    body.addEventListener("scroll", scroll, { passive: true });
    return () => body.removeEventListener("scroll", scroll);
  }, [body]);

  // The rows that open, in the order they show.
  const readable = useMemo(() => days.flatMap((day) => day.entries.filter((e) => rowKind(e) === "say").map((e) => e.seq)), [days]);
  const read = useCallback((e: EntryView) => {
    setReading(e);
    setLastRead(e.seq);
  }, []);
  const step = (seq: number) => {
    const e = entries.find((x) => x.seq === seq);
    if (!e) return;
    read(e);
    toRow(seq);
  };
  const inWhole = (seq: number) => {
    focus.current = seq;
    setSearching(false);
    setFilter(NO_FILTER);
  };
  const said = narrowed ? [who?.name, view !== "all" && viewLabel, find && `“${find.trim()}”`].filter(Boolean).join(" · ") : "";
  // What the rows are given stays the same from render to render, so they're drawn again only for what they show.
  const latest = useRef({ line, days, toY });
  latest.current = { line, days, toY };
  const row = useCallback((e: EntryView) => latest.current.line(e, "row", read, find), [read, find, d, entries, reader]); // eslint-disable-line react-hooks/exhaustive-deps
  const openDays = useCallback(() => setSheet("days"), []);
  const stepDay = useCallback(
    (i: number, by: -1 | 1) => {
      const { days, toY } = latest.current;
      if (!body) return;
      // Newer, from the middle of a day: its own start first.
      const into = body.scrollTop - dockAt(body) - BARS - days[i].top;
      const to = days[by < 0 && into > 60 ? i : i + by];
      if (to) toY(to.top);
    },
    [body],
  );
  const stopSearch = () => {
    setSearching(false);
    setFilter({ ...filter, find: "" });
  };

  return (
    <div className="fd">
      <div className="fd-bar">
        {searching ? (
          <>
            <label className="fd-find">
              <IconSearch size={16} />
              <input
                autoFocus
                value={filter.find}
                onChange={(e) => setFilter({ ...filter, find: e.target.value })}
                onKeyDown={(e) => e.key === "Enter" && e.currentTarget.blur()}
                placeholder={who ? `Search ${who.name}` : "Search activity"}
                aria-label="Search activity"
                enterKeyHint="search"
                autoCapitalize="none"
                autoCorrect="off"
                spellCheck={false}
              />
              {find && <span className="fd-found">{shown.length}</span>}
            </label>
            <button type="button" className="fd-cancel" onClick={stopSearch}>
              Cancel
            </button>
          </>
        ) : (
          <>
            {agents.length > 1 && (
              <button type="button" className={`fd-pill fd-pill-agent${block ? " on" : ""}`} aria-haspopup="dialog" onClick={() => setSheet("agents")}>
                {who && <AppAvatar app={who.agent.app} size={16} />}
                <span>{who ? who.name : `${agents.length} agents`}</span>
                <IconChevronDown size={12} />
              </button>
            )}
            <button type="button" className={`fd-pill${view !== "all" ? " on" : ""}`} aria-haspopup="dialog" onClick={() => setSheet("view")}>
              <span>{viewLabel}</span>
              <IconChevronDown size={12} />
            </button>
            <span className="spacer" />
            {narrowed && (
              <button type="button" className="icon-btn m-icon fd-icon" aria-label="Clear filters" onClick={() => setFilter(NO_FILTER)}>
                <IconX size={18} />
              </button>
            )}
            <button type="button" className="icon-btn m-icon fd-icon" aria-label="Search activity" onClick={() => setSearching(true)}>
              <IconSearch size={18} />
            </button>
          </>
        )}
      </div>
      {body && <Scrubber body={body} plan={plan} />}
      {/* The rows say the time of day, which doesn't move on: no need to draw a thousand again each half minute. */}
      <StillClock>
        <Rows body={body} plan={plan} lastRead={lastRead} said={said} onDays={openDays} onDay={stepDay} row={row} />
      </StillClock>
      {shown.length === 0 && (
        <div className="fd-none">
          {narrowed ? "Nothing here matches." : "Nothing on the record yet."}
          {narrowed && (
            <button type="button" className="btn" onClick={() => (setSearching(false), setFilter(NO_FILTER))}>
              Show everything
            </button>
          )}
        </div>
      )}
      <div className="fd-foot">
        {fresh > 0 && (
          <button type="button" className="fd-latest" onClick={() => body && jump(body, dockAt(body), false)}>
            <IconUp size={14} /> {fresh} new
          </button>
        )}
        {far && (
          <div className="fd-jump">
            <button type="button" aria-label="To the top" onClick={() => body && jump(body, 0, false)}>
              <IconToTop size={18} />
              <span>Top</span>
            </button>
            <button type="button" aria-label="To the start of the record" onClick={() => body && jump(body, body.scrollHeight, true)}>
              <IconToEnd size={18} />
              <span>Start</span>
            </button>
          </div>
        )}
        {children}
      </div>

      {sheet === "agents" && (
        <Sheet title="Agents" onClose={() => setSheet(null)} tall={agents.length > 8} className="fd-sheet">
          {(close) => <AgentRows agents={agents} picked={block} total={total} onPick={(b) => (setFilter({ ...filter, block: b }), close())} />}
        </Sheet>
      )}
      {sheet === "view" && (
        <Sheet title="Show" onClose={() => setSheet(null)} className="fd-sheet">
          {(close) =>
            FEED_VIEWS.map((v) => (
              <button key={v.id} type="button" className={`fd-agent${view === v.id ? " on" : ""}`} aria-pressed={view === v.id} onClick={() => (setFilter({ ...filter, view: v.id }), close())}>
                <span className="fd-agent-main">
                  <span className="fd-agent-name">{v.label}</span>
                  <span className="fd-agent-sub">{v.hint}</span>
                </span>
                <span className="fd-agent-count">{feedEntries(entries, { block, find, view: v.id }, blocks, names).length}</span>
                {view === v.id && <IconCheck size={16} />}
              </button>
            ))
          }
        </Sheet>
      )}
      {sheet === "days" && (
        <Sheet title="Go to a day" onClose={() => setSheet(null)} className="fd-sheet">
          {(close) =>
            days.map((day) => {
              const by = new Set(day.entries.map((e) => blocks.get(e.seq)).filter(Boolean)).size;
              return (
                <button
                  key={day.key}
                  type="button"
                  className="fd-agent"
                  onClick={() => (toY(day.top), close())}
                >
                  <span className="fd-agent-main">
                    <span className="fd-agent-name">{dayLabel(day.at)}</span>
                    {by > 0 && <span className="fd-agent-sub">{by === 1 ? "1 agent" : `${by} agents`}</span>}
                  </span>
                  <span className="fd-agent-count">{day.entries.length}</span>
                </button>
              );
            })
          }
        </Sheet>
      )}
      {reading && (
        <Reader
          e={reading}
          order={readable}
          who={agents.length > 1 ? agents.find((a) => a.block === blocks.get(reading.seq)) : undefined}
          only={block}
          narrowed={narrowed}
          onStep={step}
          onOnly={(b) => (setSearching(false), setFilter({ ...NO_FILTER, block: b }))}
          onWhole={inWhole}
          onClose={() => setReading(null)}
        >
          {line(reading, "full", read, "")}
        </Reader>
      )}
    </div>
  );
}

/** One entry, whole, with the ones around it a tap away. */
function Reader({
  e,
  order,
  who,
  only,
  narrowed,
  onStep,
  onOnly,
  onWhole,
  onClose,
  children,
}: {
  e: EntryView;
  /** The entries that open, newest first. */
  order: number[];
  who?: FeedAgent;
  only: string | null;
  narrowed: boolean;
  onStep: (seq: number) => void;
  onOnly: (block: string) => void;
  onWhole: (seq: number) => void;
  onClose: () => void;
  children: ReactNode;
}) {
  const top = useRef<HTMLDivElement>(null);
  const at = order.indexOf(e.seq);
  useLayoutEffect(() => {
    top.current?.closest(".sheet-body")?.scrollTo(0, 0);
  }, [e.seq]);
  return (
    <Sheet title={`${dayLabel(e.at)}, ${clockOf(e.at)}`} onClose={onClose} tall className="fd-reader">
      {(close) => (
        <>
          <div ref={top} key={e.seq} className="fd-whole">
            {children}
          </div>
          <div className="fd-whole-acts">
            {who && who.block !== only && (
              <button type="button" className="btn" onClick={() => (onOnly(who.block), close())}>
                Only {who.name}
              </button>
            )}
            {narrowed && (
              <button type="button" className="btn" onClick={() => (onWhole(e.seq), close())}>
                Show among everything
              </button>
            )}
          </div>
          <div className="fd-steps">
            <button type="button" className="btn" disabled={at <= 0} onClick={() => onStep(order[at - 1])}>
              <IconUp size={14} /> Newer
            </button>
            <span className="fd-steps-at">
              {at + 1} of {order.length}
            </span>
            <button type="button" className="btn" disabled={at < 0 || at >= order.length - 1} onClick={() => onStep(order[at + 1])}>
              Older <IconChevronDown size={14} />
            </button>
          </div>
        </>
      )}
    </Sheet>
  );
}
