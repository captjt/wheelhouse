// Memory: what agents should know about each repo (src/memory.rs), as the
// app shows it (src/memory_view.rs). A place with each repo's memories as a
// list or a map by meaning, a memory's story beside it, and a preview of
// what an agent would be handed for a question. Docket pages show what
// their agents were given (`MemoryGiven`).

import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { post } from "./api";
import { IconList, IconMap, IconMemory, IconSearch, IconX } from "./icons";
import { ago, agoLong, go, stamp, store, useData, useHub } from "./live";
import { memoryDeps, type Change } from "./follow";
import { LargeTitle } from "./mobile";
import { Prose, useKeys, useMenu, useToast } from "./ui";

// ---- the hub's answers ----

export type Tier = "accepted" | "agent" | "proposed" | "quarantined";

type Brief = { id: string; repo: string; subject: string; summary: string; type: string; tier: Tier; live: boolean; node?: string; signer?: string };

type Mem = {
  id: string;
  docket: string;
  seq: number;
  repo: string;
  subject: string;
  summary: string;
  /** In a memory's own page; a list leaves it out. */
  body?: string;
  type: string;
  cites: string[];
  source?: string | null;
  actor: string;
  tier: Tier;
  recorded_at: string;
  expired_at?: string | null;
  replaced_by?: string | null;
  proposes?: string | null;
  aka?: string;
  /** The Mac whose memory it is, and the role of the key that signed it. */
  node?: string;
  signer?: string;
  /** While it's one of two live versions of a memory: the one both replace. */
  conflict?: string | null;
  handed: number;
  last_handed?: string | null;
  new: boolean;
};

type RepoRow = { repo: string; live: number; person: number; agent: number; waiting: number; new: number; latest?: string | null; handed_week: number };

type Handout = { at: string; event: string; docket?: string | null; how?: string | null; session?: string | null; title?: string | null };

type One = {
  memory: Mem;
  versions: { id: string; recorded_at: string; actor: string; tier: Tier; body: string }[];
  newer?: Brief | null;
  retired: boolean;
  handed: Handout[];
  links: (Brief & { name: string })[];
  backlinks: Brief[];
  near: (Brief & { cos: number })[];
  proposes?: Brief | null;
  rivals?: Brief[];
};

type Ranked = Brief & { rank: number | null; keywords: number | null; meaning: number | null; cos: number | null; handed: number | null; cut?: boolean };
type Preview = { repo: string; query: string; how: string; floor: number; by_meaning: boolean; shortlist: Ranked[]; handed: string[]; off?: string | null };

type MapData = { repo: string; points: { id: string; x: number; y: number }[]; links: [string, string][]; unplaced: number; too_many?: boolean };

type Given = {
  docket: string;
  handouts: { at: string; event: string; how?: string | null; chars: number; repo?: string | null; ids: string[] }[];
  memories: (Brief & { times: number; last: string })[];
};

// ---- words ----

export const short = (id: string) => id.replace(/^sha256:/, "").slice(0, 12);

/** Whose a memory is, for people. Three kinds, each with its colour on the map. */
type Whose = "person" | "agent" | "waiting";
const whoseOf = (t: Tier): Whose => (t === "accepted" ? "person" : t === "agent" ? "agent" : "waiting");
const WHOSE: Record<Whose, { label: string; long: string }> = {
  person: { label: "Yours", long: "Yours: written, imported or accepted by you" },
  agent: { label: "Agents'", long: "An agent's note: handed out at once, labelled as an agent's" },
  waiting: { label: "Waiting", long: "Waiting for you: shaped by untrusted input, or an agent's change to one of yours" },
};
const tierWords = (t: Tier) =>
  t === "accepted" ? "Yours" : t === "agent" ? "An agent's note" : t === "proposed" ? "Proposed change: waits for you" : "Quarantined: written after untrusted input";

/** How the hub found what it handed out (`memory_log.how`). */
export function howWords(how?: string | null): string {
  if (!how) return "";
  const failed = how.includes("(pick failed)");
  const base = how.replace(" (pick failed)", "");
  const w =
    base === "shortlist" ? "keywords and meaning" : base === "keywords" ? "keywords" : base === "pick:api" ? "picked by Haiku" : base === "pick:claude" ? "picked by Haiku (claude -p)" : base === "id" ? "by id" : base;
  return failed ? `${w}, the pick failed` : w;
}

const eventWords = (e: string) => (e === "UserPromptSubmit" || e === "PreInvocation" ? "With a prompt" : e === "recall" ? "wh recall" : e === "SessionStart" ? "At session start" : e);

const typeLabel = (t: string) => t.charAt(0).toUpperCase() + t.slice(1);

// ---- the place ----

type Mode = "list" | "map";
type Filter = "all" | Whose | "new";
const FILTERS: { key: Filter; label: string }[] = [
  { key: "all", label: "All" },
  { key: "person", label: "Yours" },
  { key: "agent", label: "Agents'" },
  { key: "waiting", label: "Waiting" },
  { key: "new", label: "New this week" },
];

/** `#/memory/owner/name[/@id]`: the repo, and the memory open beside it. */
function parse(route: string[]): { repo: string | null; open: string | null } {
  const rest = route.slice(1);
  const open = rest.length && rest[rest.length - 1].startsWith("@") ? rest.pop()!.slice(1) : null;
  return { repo: rest.length ? rest.join("/") : null, open };
}
export const memoryPath = (repo: string, id?: string | null) => `/memory/${repo}${id ? `/@${short(id)}` : ""}`;

/** Once a minute: what was handed out (counts, the map's use) changes with agents' prompts, on any docket. */
const MEMORY_EVERY = 60_000;

/** What Memory's pages follow: events on the repos' memory dockets (a
 * memory kept, changed or retired), on a docket the app doesn't know yet (a
 * repo's first memory opens its memory docket), and whatever can't be
 * placed. Not every docket's notes and turns. */
function useMemoryDeps(): (c: Change) => boolean {
  const dockets = useHub().state?.dockets;
  return useMemo(() => memoryDeps(dockets ?? []), [dockets]);
}

export function MemoryView({ route }: { route: string[] }) {
  const toast = useToast();
  const menu = useMenu();
  const follows = useMemoryDeps();
  const repos = useData<{ repos: RepoRow[] }>("/api/memory/repos", follows, { every: MEMORY_EVERY });
  const asked = parse(route);
  const [lastRepo] = store<string | null>("memory:repo", null);
  const all = repos.data?.repos ?? [];
  const repo = asked.repo ?? (lastRepo && all.some((r) => r.repo === lastRepo) ? lastRepo : all[0]?.repo) ?? null;
  useEffect(() => {
    if (asked.repo) store<string | null>("memory:repo", null)[1](asked.repo);
  }, [asked.repo]);
  const [savedMode, keepMode] = store<Mode>("memory:mode", "list");
  const [mode, setMode] = useState<Mode>(savedMode);
  const [filter, setFilter] = useState<Filter>("all");
  const list = useData<{ repo: string; memories: Mem[] }>(repo ? `/api/memory/list?repo=${encodeURIComponent(repo)}` : null, follows, { every: MEMORY_EVERY });
  const mems = useMemo(() => (list.data && list.data.repo === repo ? list.data.memories : []), [list.data, repo]);
  const byShort = useMemo(() => new Map(mems.map((m) => [short(m.id), m])), [mems]);
  const openId = asked.open ? (byShort.get(asked.open)?.id ?? `sha256:${asked.open}`) : null;
  const [preview, setPreview] = useState<Preview | null>(null);
  const [asking, setAsking] = useState(false);
  const [q, setQ] = useState("");
  const qRef = useRef<HTMLInputElement>(null);
  // A preview is of one repo: another repo, another preview.
  useEffect(() => setPreview(null), [repo]);

  const open = (id: string | null) => repo && go(memoryPath(repo, id));
  useKeys({
    Escape: () => (openId ? open(null) : preview ? setPreview(null) : undefined),
    f: () => qRef.current?.focus(),
  });

  const ask = async () => {
    const query = q.trim();
    if (!query || !repo) return;
    setAsking(true);
    try {
      setPreview(await post<Preview>("/api/memory/preview", { repo, query }));
    } catch (e) {
      toast(`Couldn't preview: ${(e as Error).message}`, "error");
    } finally {
      setAsking(false);
    }
  };

  const shown = mems.filter((m) => (filter === "all" ? true : filter === "new" ? m.new : whoseOf(m.tier) === filter));
  const counts: Record<Filter, number> = {
    all: mems.length,
    person: mems.filter((m) => m.tier === "accepted").length,
    agent: mems.filter((m) => m.tier === "agent").length,
    waiting: mems.filter((m) => whoseOf(m.tier) === "waiting").length,
    new: mems.filter((m) => m.new).length,
  };
  const pickRepo = (el: HTMLElement) =>
    menu.open(
      el,
      all.map((r) => ({ key: r.repo, label: r.repo, hint: String(r.live), checked: r.repo === repo, onPick: () => go(memoryPath(r.repo)) })),
      "Repo",
    );

  if (repos.error && !repos.data) return <div className="view-empty">{repos.error}</div>;
  const listError = list.error && !list.data ? list.error : null;
  if (repos.data && !all.length) {
    return (
      <div className="view">
        <header className="view-head">
          <span className="view-title">
            <IconMemory size={15} /> Memory
          </span>
        </header>
        <LargeTitle title="Memory" />
        <div className="view-empty mem-none">
          <div>
            <p>No memories yet.</p>
            <p className="muted">
              Agents keep what later work on a repo should know with <code>wh remember</code>; a Claude Code memory folder comes in with <code>wh memory import</code>.
            </p>
          </div>
        </div>
      </div>
    );
  }
  return (
    <div className="view mem">
      <header className="view-head">
        <span className="view-title">
          <IconMemory size={15} /> Memory
        </span>
        <button className="btn btn-ghost mem-repo m-hide" onClick={(e) => pickRepo(e.currentTarget)} title="Show another repo's memory">
          {repo ?? "…"}
          <span className="view-count">{mems.length || ""}</span>
        </button>
        <div className="seg seg-text mem-filters" role="tablist" aria-label="Show">
          {FILTERS.map((f) => (
            <button key={f.key} className={filter === f.key ? "on" : ""} onClick={() => setFilter(f.key)} role="tab" aria-selected={filter === f.key} title={f.key === "all" || f.key === "new" ? undefined : WHOSE[f.key].long}>
              {f.label}
              {f.key !== "all" && counts[f.key] > 0 && <span className="mem-count">{counts[f.key]}</span>}
            </button>
          ))}
        </div>
        <span className="spacer" />
        <div className="seg" role="radiogroup" aria-label="View">
          {(["list", "map"] as Mode[]).map((m) => (
            <button
              key={m}
              className={mode === m ? "on" : ""}
              role="radio"
              aria-checked={mode === m}
              title={m === "list" ? "As a list" : "As a map: close together means close in meaning"}
              onClick={() => (setMode(m), keepMode(m))}
            >
              {m === "list" ? <IconList size={14} /> : <IconMap size={14} />}
            </button>
          ))}
        </div>
      </header>
      <LargeTitle title="Memory" count={mems.length}>
        <div className="mem-m-bar">
          <button className="mem-m-repo" onClick={(e) => pickRepo(e.currentTarget)} aria-label="Show another repo's memory">
            {repo ?? "…"} <span aria-hidden>▾</span>
          </button>
          {/* What to show: one button and a sheet, not a row of chips. */}
          <button
            className={`mem-m-filter${filter === "all" ? "" : " on"}`}
            onClick={(e) =>
              menu.open(
                e.currentTarget,
                FILTERS.map((f) => ({
                  key: f.key,
                  label: f.label,
                  icon: f.key === "all" || f.key === "new" ? undefined : <span className={`mem-dot whose-${f.key}`} />,
                  hint: String(counts[f.key]),
                  checked: filter === f.key,
                  onPick: () => setFilter(f.key),
                })),
                "Show",
              )
            }
            aria-label="Show"
          >
            {FILTERS.find((f) => f.key === filter)!.label} <span aria-hidden>▾</span>
          </button>
          <div className="seg seg-text mem-m-mode" role="radiogroup" aria-label="View">
            {(["list", "map"] as Mode[]).map((m) => (
              <button key={m} className={mode === m ? "on" : ""} role="radio" aria-checked={mode === m} onClick={() => (setMode(m), keepMode(m))}>
                {m === "list" ? "List" : "Map"}
              </button>
            ))}
          </div>
        </div>
      </LargeTitle>
      <form
        className="mem-ask"
        onSubmit={(e) => {
          e.preventDefault();
          void ask();
        }}
      >
        <IconSearch size={14} />
        <input
          ref={qRef}
          type="search"
          enterKeyHint="search"
          value={q}
          onChange={(e) => setQ(e.target.value)}
          placeholder="What would an agent get for…" maxLength={2000} aria-label="A question to preview" />
        {preview && (
          <button type="button" className="btn btn-ghost btn-small" onClick={() => setPreview(null)}>
            Clear
          </button>
        )}
        <button type="submit" className="btn btn-small" disabled={!q.trim() || asking}>
          {asking ? "Finding…" : "Preview"}
        </button>
      </form>
      <div className={`mem-body${openId ? " with-side" : ""}`}>
        <div className="mem-main">
          {preview && <PreviewPanel p={preview} open={open} openId={openId} />}
          {mode === "map" ? (
            <MemoryMap repo={repo} mems={mems} shown={shown} openId={openId} preview={preview} open={open} />
          ) : preview ? null : listError ? (
            <div className="view-empty">Couldn't read {repo}'s memory: {listError}</div>
          ) : (
            <MemoryList mems={shown} openId={openId} open={open} empty={list.data ? `Nothing ${filter === "new" ? "new this week" : `here under ${FILTERS.find((f) => f.key === filter)!.label}`}.` : ""} />
          )}
        </div>
        {openId && <MemorySide id={openId} close={() => open(null)} open={open} reload={list.reload} />}
      </div>
      {menu.node}
    </div>
  );
}

// ---- the list ----

function MemoryList({ mems, openId, open, empty }: { mems: Mem[]; openId: string | null; open: (id: string) => void; empty: string }) {
  const [closed, setClosed] = useState<Set<string>>(new Set());
  if (!mems.length) return <div className="view-empty">{empty}</div>;
  // By type, the biggest group first; newest first in each.
  const groups = new Map<string, Mem[]>();
  for (const m of mems) groups.set(m.type, [...(groups.get(m.type) ?? []), m]);
  const order = [...groups.entries()].sort((a, b) => b[1].length - a[1].length || a[0].localeCompare(b[0]));
  // Newest first; kept at once (an import), by name.
  for (const [, ms] of order) ms.sort((a, b) => b.recorded_at.slice(0, 16).localeCompare(a.recorded_at.slice(0, 16)) || a.subject.localeCompare(b.subject));
  return (
    <div className="list mem-list">
      {order.map(([type, ms]) => (
        <div key={type}>
          <button
            className="group-head"
            onClick={() => setClosed((c) => new Set(c.has(type) ? [...c].filter((x) => x !== type) : [...c, type]))}
            aria-expanded={!closed.has(type)}
          >
            <span className="group-label">{typeLabel(type)}</span>
            <span className="view-count">{ms.length}</span>
          </button>
          {!closed.has(type) && ms.map((m) => <MemRow key={m.id} m={m} sel={m.id === openId} open={open} />)}
        </div>
      ))}
    </div>
  );
}

function WhoseDot({ tier }: { tier: Tier }) {
  const w = whoseOf(tier);
  return <span className={`mem-dot whose-${w}`} title={tierWords(tier)} aria-label={tierWords(tier)} />;
}

function MemRow({ m, sel, open, end }: { m: Mem | Brief; sel: boolean; open: (id: string) => void; end?: ReactNode }) {
  const full = "handed" in m ? m : null;
  return (
    <a
      className={`row mem-row${sel ? " sel" : ""}`}
      href={`#${memoryPath(m.repo, m.id)}`}
      onClick={(e) => {
        if (e.metaKey || e.ctrlKey) return;
        e.preventDefault();
        open(m.id);
      }}
    >
      <span className="row-live">
        <WhoseDot tier={m.tier} />
      </span>
      <span className="row-title">{m.subject}</span>
      <span className="row-note">{m.summary}</span>
      {/* A phone's second line: how often it was handed out, then the summary. */}
      <span className="mem-row-sub">
        {full && full.handed > 0 && <b>{full.handed}× · </b>}
        {m.summary}
      </span>
      <span className="spacer" />
      <span className="row-end">
        {end}
        {m.tier !== "accepted" && m.tier !== "agent" && <span className="chip mem-waiting">{m.tier === "proposed" ? "Proposed" : "Quarantined"}</span>}
        {full && (
          <span className="mem-handed" title={full.handed ? `Handed to agents ${full.handed} time${full.handed === 1 ? "" : "s"}, last ${agoLong(full.last_handed)}` : "Not handed to an agent yet"}>
            {full.handed ? `${full.handed}×` : ""}
          </span>
        )}
        {full && (
          <span className="row-age" title={full.recorded_at}>
            {ago(full.recorded_at)}
          </span>
        )}
      </span>
    </a>
  );
}

// ---- the preview ----

function PreviewPanel({ p, open, openId }: { p: Preview; open: (id: string) => void; openId: string | null }) {
  const handed = p.shortlist.filter((r) => r.handed).sort((a, b) => a.handed! - b.handed!);
  const rest = p.shortlist.filter((r) => !r.handed);
  return (
    <section className="mem-preview" aria-label="What an agent would get">
      <div className="mem-preview-head">
        <span className="mem-preview-title">{handed.length ? `An agent would get ${handed.length}` : "An agent would get nothing"}</span>
        <span className="muted">
          {p.off
            ? p.off
            : !handed.length && p.shortlist.some((r) => r.cut)
              ? "what it found doesn't fit the hook's budget (WH_MEMORY_AUTO_BUDGET)"
              : handed.length
            ? p.how === "shortlist"
              ? `the first on the shortlist close enough in meaning (${p.floor.toFixed(2)} or more), found by keywords and meaning`
              : `found by ${howWords(p.how)}`
            : p.by_meaning
              ? `nothing on the shortlist is close enough in meaning (${p.floor.toFixed(2)})`
              : "no keywords matched"}
        </span>
      </div>
      <div className="mem-rank-head" aria-hidden>
        <span />
        <span>Memory</span>
        <span title="Rank among keyword matches">Words</span>
        <span title="Rank by closeness in meaning">Meaning</span>
        <span title={`Closeness in meaning; to be handed over unpicked it must reach ${p.floor.toFixed(2)}`}>Closeness</span>
      </div>
      {[...handed, ...rest].map((r) => (
        <button key={r.id} className={`mem-rank${r.handed ? " handed" : ""}${r.id === openId ? " sel" : ""}`} onClick={() => open(r.id)}>
          <span className="mem-rank-n">{r.handed ?? ""}</span>
          <span className="mem-rank-subject">
            <WhoseDot tier={r.tier} />
            <span className="row-title">{r.subject}</span>
            {r.cut && (
              <span className="chip" title="Found, but the hook's text had no room left for it">
                Over budget
              </span>
            )}
            <span className="row-note">{r.summary}</span>
          </span>
          <span className="mem-rank-num">{r.keywords ? `#${r.keywords}` : "–"}</span>
          <span className="mem-rank-num">{r.meaning ? `#${r.meaning}` : "–"}</span>
          <Closeness cos={r.cos} floor={p.floor} />
        </button>
      ))}
      {!p.shortlist.length && <div className="mem-preview-empty muted">No memory on {p.repo} matches it by words or meaning.</div>}
    </section>
  );
}

/** A memory's closeness to a question: a bar, with the floor marked. */
function Closeness({ cos, floor }: { cos: number | null; floor: number }) {
  if (cos == null) return <span className="mem-close muted">–</span>;
  // 0.4 to 0.9 covers what bge-small gives anything related.
  const at = (v: number) => `${Math.max(0, Math.min(1, (v - 0.4) / 0.5)) * 100}%`;
  return (
    <span className="mem-close" title={`${cos.toFixed(3)}, ${cos >= floor ? "above" : "below"} the floor of ${floor.toFixed(3)}`}>
      <span className="mem-close-bar">
        <span className={`mem-close-fill${cos >= floor ? " over" : ""}`} style={{ width: at(cos) }} />
        <span className="mem-close-floor" style={{ left: at(floor) }} />
      </span>
      <span className="mem-close-n">{cos.toFixed(2)}</span>
    </span>
  );
}

// ---- the map ----

function MemoryMap({ repo, mems, shown, openId, preview, open }: { repo: string | null; mems: Mem[]; shown: Mem[]; openId: string | null; preview: Preview | null; open: (id: string) => void }) {
  const map = useData<MapData>(repo ? `/api/memory/map?repo=${encodeURIComponent(repo)}` : null, useMemoryDeps(), { every: MEMORY_EVERY });
  const box = useRef<HTMLDivElement>(null);
  const [size, setSize] = useState({ w: 800, h: 600 });
  const [view, setView] = useState({ k: 1, x: 0, y: 0 });
  const [hover, setHover] = useState<{ m: Mem; x: number; y: number } | null>(null);
  const drag = useRef<{ x: number; y: number; vx: number; vy: number } | null>(null);
  // Fingers down on the map: two of them pinch.
  const touches = useRef(new Map<number, { x: number; y: number }>());
  const pinch = useRef<{ d: number; k: number; vx: number; vy: number; mx: number; my: number } | null>(null);
  useEffect(() => {
    const el = box.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setSize({ w: el.clientWidth, h: el.clientHeight }));
    ro.observe(el);
    return () => ro.disconnect();
  }, []);
  useEffect(() => setView({ k: 1, x: 0, y: 0 }), [repo]);
  const byId = useMemo(() => new Map(mems.map((m) => [m.id, m])), [mems]);
  const on = useMemo(() => new Set(shown.map((m) => m.id)), [shown]);
  const data = map.data && map.data.repo === repo ? map.data : null;
  const pts = useMemo(() => new Map((data?.points ?? []).map((p) => [p.id, p])), [data]);
  const pad = 36;
  const side = Math.max(10, Math.min(size.w, size.h) - 2 * pad);
  const ox = (size.w - side) / 2;
  const oy = (size.h - side) / 2;
  const px = (id: string) => ox + (pts.get(id)?.x ?? 0.5) * side;
  const py = (id: string) => oy + (pts.get(id)?.y ?? 0.5) * side;
  // Smaller dots on a small map (a phone), so neighbours stay apart.
  const fit = Math.max(0.55, Math.min(1, side / 640));
  const r = (m: Mem) => (4 + Math.min(7, 1.6 * Math.sqrt(m.handed))) * fit;
  const listed = preview ? new Set(preview.shortlist.map((s) => s.id)) : null;
  const handed = preview?.handed ?? [];
  // Links: the memory under the pointer's, else the open one's. All at once is a tangle.
  const focus = hover?.m.id ?? openId;
  const linked = new Set<string>();
  const lines = (data?.links ?? []).filter(([a, b]) => focus && (a === focus || b === focus));
  for (const [a, b] of lines) {
    linked.add(a);
    linked.add(b);
  }
  // Where a question lands: among the closest it found by meaning, weighted.
  const star = (() => {
    if (!preview) return null;
    const top = preview.shortlist.filter((s) => s.cos != null && pts.has(s.id)).sort((a, b) => b.cos! - a.cos!).slice(0, 5);
    if (!top.length) return null;
    const w = top.map((t) => Math.exp(t.cos! * 25));
    const sw = w.reduce((a, b) => a + b, 0);
    return { x: top.reduce((a, t, i) => a + px(t.id) * w[i], 0) / sw, y: top.reduce((a, t, i) => a + py(t.id) * w[i], 0) / sw };
  })();
  const counts = { person: 0, agent: 0, waiting: 0 };
  for (const m of mems) if (pts.has(m.id)) counts[whoseOf(m.tier)]++;
  if (map.error && !data) return <div className="view-empty">Couldn't lay out the map: {map.error}</div>;
  if (data?.too_many) return <div className="view-empty">Too many memories to map here; the list has them all.</div>;
  return (
    <div
      ref={box}
      className="mem-map"
      onPointerDown={(e) => {
        touches.current.set(e.pointerId, { x: e.clientX, y: e.clientY });
        if (touches.current.size === 2) {
          const [a, b] = [...touches.current.values()];
          const rect = e.currentTarget.getBoundingClientRect();
          pinch.current = { d: Math.hypot(a.x - b.x, a.y - b.y) || 1, k: view.k, vx: view.x, vy: view.y, mx: (a.x + b.x) / 2 - rect.left, my: (a.y + b.y) / 2 - rect.top };
          drag.current = null;
          return;
        }
        if ((e.target as Element).closest(".mem-pt")) return;
        drag.current = { x: e.clientX, y: e.clientY, vx: view.x, vy: view.y };
        e.currentTarget.setPointerCapture(e.pointerId);
      }}
      onPointerMove={(e) => {
        if (touches.current.has(e.pointerId)) touches.current.set(e.pointerId, { x: e.clientX, y: e.clientY });
        const p = pinch.current;
        if (p && touches.current.size === 2) {
          const [a, b] = [...touches.current.values()];
          const k = Math.min(8, Math.max(0.5, (p.k * Math.hypot(a.x - b.x, a.y - b.y)) / p.d));
          const g = k / p.k;
          setView({ k, x: p.mx - (p.mx - p.vx) * g, y: p.my - (p.my - p.vy) * g });
          return;
        }
        const d = drag.current;
        if (d) setView((v) => ({ ...v, x: d.vx + e.clientX - d.x, y: d.vy + e.clientY - d.y }));
      }}
      onPointerUp={(e) => {
        touches.current.delete(e.pointerId);
        if (touches.current.size < 2) pinch.current = null;
        drag.current = null;
      }}
      onPointerCancel={(e) => {
        touches.current.delete(e.pointerId);
        pinch.current = null;
        drag.current = null;
      }}
      onWheel={(e) => {
        const rect = e.currentTarget.getBoundingClientRect();
        const mx = e.clientX - rect.left;
        const my = e.clientY - rect.top;
        setView((v) => {
          const k = Math.min(8, Math.max(0.5, v.k * Math.exp(-e.deltaY * 0.0015)));
          const g = k / v.k;
          return { k, x: mx - (mx - v.x) * g, y: my - (my - v.y) * g };
        });
      }}
    >
      <svg width={size.w} height={size.h} role="img" aria-label={`${repo}'s memories placed by meaning: close together means similar. The list view has them all as text.`}>
        <g transform={`translate(${view.x},${view.y}) scale(${view.k})`}>
          {lines.map(([a, b]) =>
            pts.has(a) && pts.has(b) && on.has(a) && on.has(b) ? <line key={`${a}${b}`} className="mem-link hot" x1={px(a)} y1={py(a)} x2={px(b)} y2={py(b)} /> : null,
          )}
          {star &&
            handed.map((id) =>
              pts.has(id) ? <line key={`q${id}`} className="mem-qline" x1={star.x} y1={star.y} x2={px(id)} y2={py(id)} strokeWidth={1.5 / view.k} /> : null,
            )}
          {[...pts.keys()].map((id) => {
            const m = byId.get(id);
            if (!m || !on.has(id)) return null;
            const dim = listed ? !listed.has(id) : openId && !hover ? id !== openId && !linked.has(id) : false;
            return (
              <circle
                key={id}
                className={`mem-pt whose-${whoseOf(m.tier)}${id === openId ? " sel" : ""}${listed?.has(id) ? " short" : ""}${dim ? " dim" : ""}`}
                cx={px(id)}
                cy={py(id)}
                r={r(m) / Math.sqrt(view.k)}
                tabIndex={0}
                aria-label={m.subject}
                onPointerEnter={(e) => setHover({ m, x: e.clientX, y: e.clientY })}
                onPointerMove={(e) => setHover({ m, x: e.clientX, y: e.clientY })}
                onPointerLeave={() => setHover(null)}
                onClick={() => open(id)}
                onKeyDown={(e) => e.key === "Enter" && open(id)}
              />
            );
          })}
          {handed.map((id, i) =>
            pts.has(id) && byId.has(id) ? (
              <text key={`n${id}`} className="mem-n" x={px(id) + (r(byId.get(id)!) + 3) / Math.sqrt(view.k)} y={py(id) - r(byId.get(id)!) / Math.sqrt(view.k)} fontSize={11 / Math.sqrt(view.k)}>
                {i + 1}
              </text>
            ) : null,
          )}
          {star && <path className="mem-star" d={starPath(star.x, star.y, 9 / Math.sqrt(view.k), 4 / Math.sqrt(view.k))} />}
        </g>
      </svg>
      <div className="mem-legend">
        {(["person", "agent", "waiting"] as Whose[]).map((w) => (
          <span key={w} title={WHOSE[w].long}>
            <span className={`mem-dot whose-${w}`} /> {WHOSE[w].label} <span className="view-count">{counts[w]}</span>
          </span>
        ))}
        <span className="muted">
          Close together: close in meaning. Bigger: handed out more. <span className="m-hide">Point at one for its [[links]].</span>
          <span className="mem-touch">Tap one to open it.</span>
        </span>
        {(data?.unplaced ?? 0) > 0 && <span className="muted">{data!.unplaced} not placed yet: they have no meaning vector.</span>}
        {star && <span className="muted">★ where the question lands</span>}
      </div>
      {hover && (
        <div className="mem-tip" style={{ left: Math.min(hover.x + 14, window.innerWidth - 340), top: hover.y + 14 }}>
          <b>{hover.m.subject}</b>
          <span className="muted">
            {tierWords(hover.m.tier)} · {hover.m.type}
            {hover.m.handed ? ` · handed out ${hover.m.handed}×` : ""}
          </span>
          <span>{hover.m.summary}</span>
        </div>
      )}
      {!data && <div className="mem-map-wait muted">Laying out the map…</div>}
    </div>
  );
}

const starPath = (x: number, y: number, R: number, r: number) =>
  Array.from({ length: 10 }, (_, i) => {
    const a = (Math.PI / 5) * i - Math.PI / 2;
    const d = i % 2 ? r : R;
    return `${i ? "L" : "M"}${x + d * Math.cos(a)},${y + d * Math.sin(a)}`;
  }).join("") + "Z";

// ---- one memory, beside the list ----

function MemorySide({ id, close, open, reload }: { id: string; close: () => void; open: (id: string) => void; reload: () => void }) {
  const toast = useToast();
  const one = useData<One>(`/api/memory/one?id=${encodeURIComponent(short(id))}`, useMemoryDeps(), { every: MEMORY_EVERY });
  const [retiring, setRetiring] = useState(false);
  const [why, setWhy] = useState("");
  const [busy, setBusy] = useState(false);
  useEffect(() => {
    setRetiring(false);
    setWhy("");
  }, [id]);
  if (one.error && !one.data) {
    return (
      <aside className="mem-side">
        <div className="mem-side-bar">
          <span className="spacer" />
          <button className="icon-btn" onClick={close} aria-label="Close">
            <IconX size={14} />
          </button>
        </div>
        <div className="view-empty">{one.error}</div>
      </aside>
    );
  }
  const o = one.data;
  if (!o || short(o.memory.id) !== short(id)) return <aside className="mem-side" />;
  const m = o.memory;
  const live = !m.expired_at;
  const act = async (what: "accept" | "forget" | "keep") => {
    setBusy(true);
    try {
      if (what === "keep") {
        await post("/api/memory/keep", { id: m.id });
        toast("Kept: the other versions are set aside, on this Mac's memory docket");
        reload();
      } else if (what === "accept") {
        const r = await post<{ id: string }>("/api/memory/accept", { id: m.id });
        toast(m.tier === "proposed" ? "Accepted: it replaces the memory it proposed to change" : "Accepted: it's yours now");
        reload();
        open(r.id);
      } else {
        await post("/api/memory/forget", { id: m.id, why: why.trim() || null });
        toast("Retired: it stays on the record, and isn't handed out again");
        reload();
        close();
      }
    } catch (e) {
      toast((e as Error).message, "error");
    } finally {
      setBusy(false);
    }
  };
  const list = (title: string, items: Brief[], extra?: (b: Brief) => ReactNode) =>
    items.length > 0 && (
      <>
        <h3 className="mem-h">{title}</h3>
        <div className="mem-links">
          {items.map((b) => (
            <button key={b.id} className="mem-link-row" onClick={() => open(b.id)}>
              <WhoseDot tier={b.tier} />
              <span className="mem-link-subject">{b.subject}</span>
              {extra?.(b)}
            </button>
          ))}
        </div>
      </>
    );
  return (
    <aside className="mem-side" aria-label={m.subject}>
      <div className="mem-side-bar">
        <button className="mem-back" onClick={close} aria-label="Back to the list">
          ‹ Memory
        </button>
        <span className="chip">{typeLabel(m.type)}</span>
        <span className={`chip whose-chip whose-${whoseOf(m.tier)}`}>
          <WhoseDot tier={m.tier} /> {tierWords(m.tier)}
        </span>
        {m.new && <span className="chip mem-new">New</span>}
        <span className="spacer" />
        <button className="icon-btn m-hide" onClick={close} aria-label="Close (Esc)" title="Close (Esc)">
          <IconX size={14} />
        </button>
      </div>
      <div className="mem-side-body">
        <h2 className="mem-title">{m.subject}</h2>
        {m.summary && <p className="mem-summary">{m.summary}</p>}
        <p className="mem-meta">
          {tierWords(m.tier)} · {m.actor} · <span title={m.recorded_at}>{agoLong(m.recorded_at)}</span>
          {m.handed > 0 ? ` · handed to agents ${m.handed}×, last ${agoLong(m.last_handed)}` : " · not handed out yet"}
        </p>
        {!live && (
          <div className="mem-note">
            {o.retired ? "Retired: it isn't handed out any more." : "Replaced: "}
            {o.newer && (
              <button className="link" onClick={() => open(o.newer!.id)}>
                {o.newer.subject}
              </button>
            )}
          </div>
        )}
        {m.tier === "proposed" && o.proposes && (
          <div className="mem-note">
            An agent proposes this in place of{" "}
            <button className="link" onClick={() => open(o.proposes!.id)}>
              {o.proposes.subject}
            </button>
            . Until you accept it, yours stands.
          </div>
        )}
        {m.tier === "quarantined" && <div className="mem-note">Written after reading untrusted input. It isn't handed out until you accept it.</div>}
        {live && m.conflict && (
          <div className="mem-note mem-conflict">
            {(o.rivals ?? []).length === 0 ? (
              "It corrects a memory that was also forgotten. It's handed out, marked, until you keep it or write the one that stands."
            ) : (
              <>
                {(o.rivals ?? []).length === 1 ? "Another version of the same memory is live too: " : "Other versions of the same memory are live too: "}
                {(o.rivals ?? []).map((b, i) => (
                  <span key={b.id}>
                    {i > 0 ? ", " : ""}
                    <button className="link" onClick={() => open(b.id)}>
                      {b.subject}
                    </button>
                    {b.node ? ` (${b.node}, ${b.signer})` : ""}
                  </span>
                ))}
                . All are handed out, labelled, until you keep one or write the one that stands.
              </>
            )}{" "}
            <button className="btn btn-small" disabled={busy} onClick={() => void act("keep")} title="Keep this version: the others are retired, on this Mac's memory docket">
              Keep this one
            </button>
          </div>
        )}
        {live && (
          <div className="mem-actions">
            {m.tier !== "accepted" && (
              <button className="btn btn-small" disabled={busy} onClick={() => void act("accept")} title={m.tier === "agent" ? "Make it yours: agents can no longer retire it, only propose changes" : "Accept it: it's handed out, as yours"}>
                {m.tier === "agent" ? "Make it mine" : m.tier === "proposed" ? "Accept the change" : "Accept"}
              </button>
            )}
            {!retiring ? (
              <button className="btn btn-small" disabled={busy} onClick={() => setRetiring(true)} title="Stop handing it out. It stays on the record.">
                Retire…
              </button>
            ) : (
              <form
                className="mem-retire"
                onSubmit={(e) => {
                  e.preventDefault();
                  void act("forget");
                }}
              >
                <input autoFocus value={why} onChange={(e) => setWhy(e.target.value)} placeholder="Why (optional): it's signed, keep secrets out" maxLength={300} />
                <button className="btn btn-small" type="submit" disabled={busy}>
                  Retire
                </button>
                <button className="btn btn-small btn-ghost" type="button" onClick={() => setRetiring(false)}>
                  Cancel
                </button>
              </form>
            )}
          </div>
        )}
        <div className="mem-prose">
          <Prose text={linkNames(m.body ?? "", m.repo, o.links)} images={false} />
        </div>
        {m.aka && (
          <>
            <h3 className="mem-h">Other words</h3>
            <p className="muted mem-aka">{m.aka}</p>
          </>
        )}
        <h3 className="mem-h">Where it came from</h3>
        <dl className="mem-kv">
          <dt>Kept by</dt>
          <dd>
            {m.actor}
            {m.node ? ` · ${m.node}, ${m.signer}` : ""}
          </dd>
          <dt>Recorded</dt>
          <dd title={m.recorded_at}>{stamp(m.recorded_at)}</dd>
          {m.source && (
            <>
              <dt>File</dt>
              <dd className="mono-s">{m.source}</dd>
            </>
          )}
          {m.cites.length > 0 && (
            <>
              <dt>Cites</dt>
              <dd>{m.cites.join(", ")}</dd>
            </>
          )}
          <dt>On the record</dt>
          <dd>
            <a className="link" href={`#/d/${m.docket}`}>
              {m.docket} #{m.seq}
            </a>
          </dd>
          <dt>Id</dt>
          <dd className="mono-s">{short(m.id)}</dd>
        </dl>
        {o.versions.length > 0 && (
          <>
            <h3 className="mem-h">Earlier versions</h3>
            <div className="mem-versions">
              {o.versions.map((v) => (
                <details key={v.id}>
                  <summary>
                    {stamp(v.recorded_at)} · {v.actor} · {tierWords(v.tier)}
                  </summary>
                  <p>{v.body}</p>
                </details>
              ))}
            </div>
          </>
        )}
        <h3 className="mem-h">Handed to agents {m.handed > 0 && <span className="view-count">{m.handed}</span>}</h3>
        {o.handed.length ? (
          <div className="mem-handouts">
            {o.handed.map((h, i) => (
              <div key={i} className="mem-handout">
                <span className="mem-handout-when" title={h.at}>
                  {ago(h.at)}
                </span>
                <span className="mem-handout-what">
                  {eventWords(h.event)}
                  {h.how ? `, ${howWords(h.how)}` : ""}
                </span>
                {h.docket && (
                  <a className="link mem-handout-docket" href={`#/d/${h.docket}`} title={h.title ?? h.docket}>
                    {h.docket}
                    {h.title ? ` ${h.title}` : ""}
                  </a>
                )}
              </div>
            ))}
          </div>
        ) : (
          <p className="muted">Not yet.</p>
        )}
        {list("Links to", o.links)}
        {list("Linked from", o.backlinks)}
        {list("Closest in meaning", o.near, (b) => <span className="mem-cos">{(b as Brief & { cos: number | null }).cos?.toFixed(2) ?? "–"}</span>)}
      </div>
    </aside>
  );
}

/** `[[name]]` in a memory's text, as a link to the memory it names (when the hub resolved it). */
function linkNames(body: string, repo: string, links: (Brief & { name: string })[]): string {
  const by = new Map(links.map((b) => [b.name, b.id]));
  return body.replace(/\[\[([^\]\n]{1,200})\]\]/g, (all, name: string) => {
    const id = by.get(name.trim());
    return id ? `[${name.replace(/[[\]]/g, "")}](#${memoryPath(repo, id)})` : all;
  });
}

// ---- on a docket: what its agents were given ----

export function MemoryGiven({ docket }: { docket: string }) {
  const g = useData<Given>(`/api/memory/given?docket=${encodeURIComponent(docket)}`, { docket }, { gap: 10_000 });
  const [all, setAll] = useState(false);
  const d = g.data;
  if (!d || d.docket !== docket || !d.memories.length) return null;
  const last = d.handouts[0];
  const shown = all ? d.memories : d.memories.slice(0, 5);
  return (
    <>
      <div className="props-section">Memory</div>
      <div className="mem-given">
        <div className="mem-given-line muted" title={last ? `${eventWords(last.event)}, ${howWords(last.how)}` : undefined}>
          {d.memories.length} given over {d.handouts.length} hand-out{d.handouts.length === 1 ? "" : "s"}
          {last ? `, last ${agoLong(last.at)}` : ""}
        </div>
        {shown.map((m) => (
          <a key={m.id} className="mem-link-row" href={`#${memoryPath(m.repo, m.id)}`} title={`${m.summary}\n${tierWords(m.tier)}${m.live ? "" : " · since replaced or retired"}`}>
            <WhoseDot tier={m.tier} />
            <span className={`mem-link-subject${m.live ? "" : " gone"}`}>{m.subject}</span>
            {m.times > 1 && <span className="mem-cos">{m.times}×</span>}
          </a>
        ))}
        {d.memories.length > 5 && (
          <button className="link mem-given-more" onClick={() => setAll(!all)}>
            {all ? "Fewer" : `All ${d.memories.length}`}
          </button>
        )}
      </div>
    </>
  );
}
