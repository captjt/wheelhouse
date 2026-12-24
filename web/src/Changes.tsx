// A docket's code changes: the files it touched, and their diff, drawn by
// Pierre's diffs (@pierre/diffs: Shiki-highlighted in a worker, virtualized,
// split or unified). From its base, or any point on its record, to its HEAD,
// a later point, or what isn't committed yet. The hub reads it with git
// (src/diffs.rs); this view only draws it. Its own chunk, loaded on first
// open, so the rest of the app never carries a highlighter.

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { CodeView, WorkerPoolContextProvider, type CodeViewHandle, type CodeViewItem } from "@pierre/diffs/react";
import { parsePatchFiles, type FileDiffMetadata } from "@pierre/diffs";
import DiffsWorker from "@pierre/diffs/worker/worker.js?worker";
import { appName, get, liveAgents, post } from "./api";
import {
  commentPlace,
  countsLabel,
  diffPath,
  entryKeys,
  excerptOf,
  fileStatus,
  pickedLines,
  placeComments,
  sortFiles,
  sourceLabel,
  splitPath,
  statKey,
  statusesOf,
  type DiffComment,
  type DiffFile,
  type DiffPoint,
  type DiffView,
} from "./diffview";
import { IconBack, IconChevronDown, IconRefresh } from "./icons";
import { ago, go, store, useHub, useTheme } from "./live";
import { Catch, Kbd, Prose, useKeys, useMenu, usePhone, useToast } from "./ui";

/** How often a live checkout's counts are read again while the view is open. */
const POLL_MS = 8000;

type Layout = "unified" | "split";

/** What an annotation under a line holds: the comments on it, or the one you're writing. */
type Note = { kind: "comments" | "draft"; list: DiffComment[] };
/** Where you're writing a comment: a file's line or lines, on one side, in one of the diff's entries (`key`). */
type Draft = { key: string; path: string; side: "additions" | "deletions"; line: number; end: number };
/** A changed file, with its entry's own key: a path can be in a diff twice (deleted from git's index, and new on disk). */
type Entry = DiffFile & { key: string };

const POOL = {
  poolOptions: { workerFactory: () => new DiffsWorker(), poolSize: Math.min(3, Math.max(1, (navigator.hardwareConcurrency || 2) - 1)) },
  highlighterOptions: {},
};

export default function ChangesScreen({ id, embedded }: { id: string; embedded?: boolean }) {
  return (
    <WorkerPoolContextProvider poolOptions={POOL.poolOptions} highlighterOptions={POOL.highlighterOptions}>
      <Changes id={id} embedded={embedded} />
    </WorkerPoolContextProvider>
  );
}

function Changes({ id, embedded }: { id: string; embedded?: boolean }) {
  const hub = useHub();
  const toast = useToast();
  const phone = usePhone();
  const [theme] = useTheme();
  const menu = useMenu();
  const [from, setFrom] = useState<string | null>(null);
  const [to, setTo] = useState<string | null>(null);
  const [view, setView] = useState<DiffView | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [layout, setLayoutState] = useState<Layout>(() => store<Layout>("diffLayout", "split")[0]);
  const [active, setActive] = useState<string | null>(null);
  // Over the hub's cap: one file at a time, fetched on its own.
  const [single, setSingle] = useState<{ file: Entry; patch: string } | null>(null);
  const singleRef = useRef(single);
  singleRef.current = single;
  // The newest read wins: an older answer that comes back late is dropped.
  const ticket = useRef(0);
  const range = `${from ?? ""}|${to ?? ""}`;
  const rangeRef = useRef(range);
  rangeRef.current = range;
  const [filter, setFilter] = useState("");
  const codeRef = useRef<CodeViewHandle<Note, undefined>>(null);
  const [draft, setDraft] = useState<Draft | null>(null);
  const seen = useRef("");
  const fromRef = useRef<HTMLButtonElement>(null);
  const toRef = useRef<HTMLButtonElement>(null);
  const docket = hub.byId.get(id);
  const effective: Layout = phone ? "unified" : layout;
  // Embedded, the Mac app sets the mode (main.tsx); otherwise it's yours.
  const mode = document.documentElement.dataset.mode;
  const themeType = embedded ? (mode === "light" || mode === "dark" ? mode : "system") : theme;

  const setLayout = (l: Layout) => {
    setLayoutState(l);
    store<Layout>("diffLayout", "split")[1](l);
  };

  /** One file's own patch, for a diff too big to show whole. */
  const fetchOne = useCallback(
    async (f: Entry) => {
      const asked = rangeRef.current;
      try {
        const one = await get<DiffView>(diffPath(id, { from, to, path: f.path, old_path: f.old_path }));
        if (rangeRef.current !== asked) return;
        if (one.patch != null) setSingle({ file: f, patch: one.patch });
        else setError(`${f.path}'s diff is over the hub's limit on its own`);
      } catch (e) {
        if (rangeRef.current === asked) setError((e as Error).message);
      }
    },
    [id, from, to],
  );

  const load = useCallback(
    async (quiet = false) => {
      const n = ++ticket.current;
      if (!quiet) setLoading(true);
      try {
        const v = await get<DiffView>(diffPath(id, { from, to }));
        if (n !== ticket.current) return;
        seen.current = statKey(v);
        setView(v);
        setError(null);
        // A quiet read again keeps the file you had open, read again too.
        const open = singleRef.current;
        if (open && quiet && v.too_big) void fetchOne(open.file);
        else setSingle(null);
      } catch (e) {
        if (n === ticket.current) setError((e as Error).message);
      } finally {
        if (n === ticket.current) setLoading(false);
      }
    },
    [id, from, to, fetchOne],
  );

  useEffect(() => void load(), [load]);

  // The record moved (a commit, a round): read it again.
  const stamp = docket?.updated_at;
  const first = useRef(true);
  useEffect(() => {
    if (first.current) return void (first.current = false);
    void load(true);
  }, [stamp]);

  // The working tree changes without an entry: while it's what's shown,
  // read its counts now and then, and the patch only when they changed.
  const live = !!view && view.to.ref === "work";
  useEffect(() => {
    if (!live) return;
    const t = window.setInterval(async () => {
      if (document.hidden) return;
      try {
        const s = await get<DiffView>(diffPath(id, { from, to, stat: true }));
        if (statKey(s) !== seen.current) void load(true);
      } catch {
        /* the next tick tries again */
      }
    }, POLL_MS);
    return () => window.clearInterval(t);
  }, [live, id, from, to, load]);

  const files = useMemo(() => {
    const all = view?.files ?? [];
    const keys = entryKeys(all.map((f) => f.path));
    return sortFiles(all.map((f, i): Entry => ({ ...f, key: keys[i] })));
  }, [view]);
  const statuses = useMemo(() => statusesOf(view?.patch), [view]);
  const shown = useMemo(() => {
    const q = filter.trim().toLowerCase();
    return q ? files.filter((f) => f.path.toLowerCase().includes(q)) : files;
  }, [files, filter]);

  // Comments on what's shown go under their lines; the rest are listed above.
  const patch = single?.patch ?? view?.patch ?? null;
  const placed = useMemo(() => (view ? placeComments(view.comments, view, patch) : { here: new Map<string, DiffComment[]>(), elsewhere: [] as DiffComment[] }), [view, patch]);
  // What's drawn: a new read of the diff draws every file again, not only those whose comments changed.
  const drawn = useMemo(() => hash(`${range}|${patch ?? ""}`), [range, patch]);
  // Comments can be written on a commit (both sides known) or the working tree (on its HEAD).
  const canComment = !!view && !!view.from.sha && view.source !== "record";

  // Each entry's key is its file's: the patch and the file list name a path's entries in the same order.
  const items = useMemo<CodeViewItem<Note>[]>(() => {
    if (!patch) return [];
    let parsed: FileDiffMetadata[];
    try {
      parsed = parsePatchFiles(patch).flatMap((p) => p.files);
    } catch {
      return [];
    }
    const keys = entryKeys(parsed.map((fd) => fd.name));
    const order = new Map(files.map((f, i) => [f.key, i]));
    return parsed
      .map((fd, i) => {
        const key = keys[i];
        // One annotation per line and side, under the comment's last line.
        const at = new Map<string, DiffComment[]>();
        for (const c of placed.here.get(fd.name) ?? []) {
          const k = `${c.diff.side}:${c.diff.end_line ?? c.diff.line}`;
          at.set(k, [...(at.get(k) ?? []), c]);
        }
        const annotations = [...at.entries()].map(([k, list]) => {
          const [side, line] = k.split(":");
          return { side: side as "additions" | "deletions", lineNumber: Number(line), metadata: { kind: "comments", list } as Note };
        });
        // The draft first: annotations are drawn by their place in the list, so it keeps its own (and its text) when comments come and go.
        if (draft?.key === key && canComment) annotations.unshift({ side: draft.side, lineNumber: draft.end, metadata: { kind: "draft", list: [] } });
        // What it shows changed (the diff, or its comments): drawn again.
        const version = hash(`${drawn}|${annotations.map((a) => `${a.side}${a.lineNumber}${a.metadata.kind === "comments" ? a.metadata.list.map((c) => c.seq).join(".") : "d"}`).join("|")}`);
        return { id: key, type: "diff" as const, fileDiff: fd, annotations, version };
      })
      .sort((a, b) => (order.get(a.id) ?? 1e9) - (order.get(b.id) ?? 1e9));
  }, [patch, files, placed, draft, drawn, canComment]);

  // A draft ends, sent or not: its lines are no longer picked.
  const endDraft = () => {
    setDraft(null);
    codeRef.current?.clearSelectedLines();
  };

  const startDraft = (key: string, picked: { start: number; end: number; side?: "additions" | "deletions"; endSide?: "additions" | "deletions" }) => {
    if (!canComment) return;
    const p = pickedLines(picked);
    if (p.end - p.line > 500) {
      codeRef.current?.clearSelectedLines();
      return toast("A comment spans at most 500 lines", "error");
    }
    const item = items.find((it) => it.id === key);
    if (item?.type !== "diff") return;
    setDraft({ key, path: item.fileDiff.name, ...p });
  };

  // Another range, or a source you can't comment on: a draft for the old one ends.
  useEffect(() => endDraft(), [range]);

  const open = async (f: Entry) => {
    setActive(f.key);
    if (view?.patch) {
      codeRef.current?.scrollTo({ type: "item", id: f.key, align: "start" });
      return;
    }
    await fetchOne(f);
  };

  const step = (d: number) => {
    if (!shown.length) return;
    const i = Math.max(0, shown.findIndex((f) => f.key === active));
    const next = shown[Math.min(shown.length - 1, Math.max(0, active ? i + d : 0))];
    if (next) void open(next);
  };

  useKeys({
    j: () => step(1),
    k: () => step(-1),
    s: () => !phone && setLayout(layout === "split" ? "unified" : "split"),
    r: () => void load(),
    Escape: () => !embedded && go(`/d/${id}`),
  });

  const pick = (which: "from" | "to", anchor: HTMLElement | null) => {
    if (!view || !anchor) return;
    const pts = view.points.filter((p) => (which === "from" ? p.ref !== "work" : true));
    const current = which === "from" ? view.from.ref : view.to.ref;
    menu.open(
      anchor,
      pts.map((p) => ({
        key: p.ref,
        label: pointLabel(p),
        hint: p.sha ? p.sha.slice(0, 7) : undefined,
        checked: p.ref === current,
        onPick: () => (which === "from" ? setFrom(p.ref) : setTo(p.ref)),
      })),
      which === "from" ? "Compare from" : "Compare to",
    );
  };

  const title = docket?.title ?? id;
  return (
    <div className={`view changes${embedded ? " embedded" : ""}`}>
      <header className="view-head ch-head">
        {!embedded && (
          <button className="btn btn-ghost btn-small" onClick={() => go(`/d/${id}`)} title={`Back to ${id} (Esc)`}>
            <IconBack size={13} /> {id}
          </button>
        )}
        <span className="view-title ch-title" title={title}>
          Changes
          {view?.remote && view.worker && (
            <span className="node-chip" title={`Live diff from worker ${view.worker}`}>
              on {view.worker}
            </span>
          )}
          {view && (
            <span className="ch-counts">
              <span className="ch-add">+{view.added}</span> <span className="ch-del">−{view.removed}</span>
            </span>
          )}
        </span>
        {view && (
          <span className="ch-range">
            <button ref={fromRef} className="btn btn-small ch-point" onClick={() => pick("from", fromRef.current)} title="What to compare from">
              <span className="ch-point-label">{view.from.label}</span> <IconChevronDown size={11} />
            </button>
            <span className="ch-arrow">→</span>
            <button ref={toRef} className="btn btn-small ch-point" onClick={() => pick("to", toRef.current)} title="What to compare to">
              <span className="ch-point-label">{view.to.label}</span> <IconChevronDown size={11} />
            </button>
          </span>
        )}
        <span className="spacer" />
        {!phone && (
          <span className="seg seg-text" role="tablist" title="Layout (S)">
            <button className={effective === "split" ? "on" : ""} onClick={() => setLayout("split")} role="tab" aria-selected={effective === "split"}>
              Split
            </button>
            <button className={effective === "unified" ? "on" : ""} onClick={() => setLayout("unified")} role="tab" aria-selected={effective === "unified"}>
              Unified
            </button>
          </span>
        )}
        <button className={`btn btn-ghost btn-small${loading ? " spinning" : ""}`} onClick={() => void load()} title="Read it again (R)" aria-label="Refresh">
          <IconRefresh size={13} />
        </button>
      </header>
      {view && <div className="ch-source">{sourceLabel(view)}</div>}
      {error && !view ? (
        <div className="view-empty">{error}</div>
      ) : !view ? (
        <div className="view-empty">Reading the changes…</div>
      ) : !files.length ? (
        <div className="view-empty">
          No changes from {view.from.label.toLowerCase() === "base" ? "the base" : view.from.label} to {view.to.label === "Uncommitted" ? "the working tree" : view.to.label}.
        </div>
      ) : (
        <div className={`ch-body${phone ? " ch-phone" : ""}`}>
          <FileList files={shown} all={files.length} view={view} statuses={statuses} active={active} filter={filter} setFilter={setFilter} onOpen={(f) => void open(f)} phone={phone} comments={placed.here} />
          <div className="ch-diff">
            {error && <div className="ch-error">{error}</div>}
            {view.too_big && !single ? (
              <div className="view-empty">This diff is too big to show at once. Pick a file to see its changes.</div>
            ) : (
              <Catch what="This diff" reset={drawn}>
                <CodeView
                  ref={codeRef}
                  className="ch-code"
                  items={items}
                  renderCodeViewHeader={() => (placed.elsewhere.length ? <Elsewhere list={placed.elsewhere} onShow={(c) => (setFrom(c.diff.from), setTo(c.diff.to ?? "work"))} /> : null)}
                  renderAnnotation={(...args) => {
                    const note = args[0].metadata;
                    if (!note) return null;
                    if (note.kind === "comments") return <Thread list={note.list} />;
                    if (!draft || !view) return null;
                    return (
                      <CommentBox
                        id={id}
                        view={view}
                        draft={draft}
                        oldPath={files.find((f) => f.path === draft.path)?.old_path ?? null}
                        excerpt={excerptOf(patch, draft.path, draft.side, draft.line, draft.end)}
                        onCancel={endDraft}
                        onDone={() => (endDraft(), void load(true))}
                      />
                    );
                  }}
                  options={{
                    enableGutterUtility: canComment,
                    onGutterUtilityClick: ((range: { start: number; end: number; side?: "additions" | "deletions"; endSide?: "additions" | "deletions" }, ctx?: { item?: { id: string } }) => {
                      if (ctx?.item?.id) startDraft(ctx.item.id, range);
                    }) as never,
                    diffStyle: effective,
                    themeType,
                    theme: { dark: "pierre-dark", light: "pierre-light" },
                    lineDiffType: "word-alt",
                    diffIndicators: "bars",
                    hunkSeparators: "line-info",
                    overflow: phone ? "wrap" : "scroll",
                    stickyHeaders: true,
                  }}
                />
              </Catch>
            )}
          </div>
        </div>
      )}
      {menu.node}
    </div>
  );
}

const pointLabel = (p: DiffPoint) => (p.at ? `${p.label} · ${ago(p.at)}` : p.label);

/** A small number that changes when the string does: an item's version, so CodeView draws it again. */
function hash(s: string): number {
  let h = 0;
  for (let i = 0; i < s.length; i++) h = (Math.imul(h, 31) + s.charCodeAt(i)) | 0;
  return h >>> 0;
}

const who = (by: string) => (by === "you" ? "You" : appName(by));

/** The comments under a line. */
function Thread({ list }: { list: DiffComment[] }) {
  return (
    <div className="ch-thread">
      {list.map((c) => (
        <div key={c.seq} className="ch-comment">
          <div className="ch-comment-head">
            <b>{who(c.by)}</b> <span className="muted">· {ago(c.at)}</span>
          </div>
          <Prose text={c.body} />
        </div>
      ))}
    </div>
  );
}

/** Writing a comment under a line: it goes on the record, and the agents on the docket are told unless you say not. */
function CommentBox(p: { id: string; view: DiffView; draft: Draft; oldPath: string | null; excerpt: string; onCancel: () => void; onDone: () => void }) {
  const hub = useHub();
  const toast = useToast();
  const agents = liveAgents(hub.byId.get(p.id));
  const [text, setText] = useState("");
  const [tell, setTell] = useState(agents.length > 0);
  const [busy, setBusy] = useState(false);
  const { draft, view } = p;
  const send = () => {
    const body = text.trim();
    if (!body || busy) return;
    setBusy(true);
    post<{ seq: number; told: string[] }>(`/api/dockets/${encodeURIComponent(p.id)}/comments`, {
      path: draft.path,
      old_path: p.oldPath,
      side: draft.side,
      line: draft.line,
      end_line: draft.end !== draft.line ? draft.end : null,
      from: view.from.sha,
      to: view.to.ref === "work" ? null : view.to.sha,
      head: view.head,
      excerpt: p.excerpt || null,
      body,
      tell,
    }).then(
      (r) => {
        toast(r.told.length ? `Commented, and told ${r.told.length === 1 ? r.told[0] : `${r.told.length} agents`}` : "Commented");
        p.onDone();
      },
      (e: Error) => (setBusy(false), toast(e.message, "error")),
    );
  };
  return (
    <div className="ch-thread ch-draft">
      <div className="ch-comment-head muted small">Comment on {commentPlace({ path: draft.path, line: draft.line, end_line: draft.end, side: draft.side })}</div>
      <textarea
        autoFocus
        className="ch-draft-text"
        placeholder="What should change here? (Markdown)"
        value={text}
        rows={3}
        onChange={(e) => setText(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) return (e.preventDefault(), send());
          if (e.key === "Escape") return (e.preventDefault(), e.stopPropagation(), p.onCancel());
        }}
      />
      <div className="ch-draft-bar">
        {agents.length > 0 ? (
          <label className="small ch-tell">
            <input type="checkbox" checked={tell} onChange={(e) => setTell(e.target.checked)} /> Tell {agents.length === 1 ? appName(agents[0].app) : `the ${agents.length} agents`}
          </label>
        ) : (
          <span className="muted small">No agent is on it now: it stays on the record</span>
        )}
        <span className="spacer" />
        <button className="btn btn-ghost btn-small" onClick={p.onCancel}>
          Cancel
        </button>
        <button className="btn btn-primary btn-small" disabled={!text.trim() || busy} onClick={send}>
          Comment <Kbd>⌘↩</Kbd>
        </button>
      </div>
    </div>
  );
}

/** Comments written on other versions than the one shown, with a way to show theirs. */
function Elsewhere({ list, onShow }: { list: DiffComment[]; onShow: (c: DiffComment) => void }) {
  const [open, setOpen] = useState(false);
  return (
    <div className="ch-elsewhere">
      <button className="ch-elsewhere-head" onClick={() => setOpen(!open)} aria-expanded={open}>
        {list.length} comment{list.length === 1 ? "" : "s"} on other versions <IconChevronDown size={11} />
      </button>
      {open && (
        <ul>
          {list.map((c) => (
            <li key={c.seq}>
              <span className="mono-s">{commentPlace(c.diff)}</span>
              <span className="muted"> · {c.diff.to ? c.diff.to.slice(0, 7) : "uncommitted"} · {who(c.by)}, {ago(c.at)}: </span>
              <span className="ch-elsewhere-body">{c.body.split("\n")[0].replace(/[*_`]/g, "")}</span>
              {c.diff.to || c.diff.side === "deletions" ? (
                <button className="btn btn-ghost btn-small" onClick={() => onShow(c)} title="Compare what it was written on">
                  Show
                </button>
              ) : (
                <span className="muted small" title="Written on uncommitted changes that have changed since">
                  changed since
                </span>
              )}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

function FileList(p: {
  files: Entry[];
  all: number;
  view: DiffView;
  statuses: Map<string, "A" | "D">;
  active: string | null;
  filter: string;
  setFilter: (s: string) => void;
  onOpen: (f: Entry) => void;
  phone: boolean;
  comments: Map<string, DiffComment[]>;
}) {
  const [shut, setShut] = useState(p.phone);
  return (
    <nav className={`ch-files${shut ? " shut" : ""}`} aria-label="Changed files">
      <button className="ch-files-head" onClick={() => setShut(!shut)} aria-expanded={!shut}>
        {p.all} file{p.all === 1 ? "" : "s"} <span className="muted">{countsLabel(p.view.added, p.view.removed)}</span>
        {p.phone && <IconChevronDown size={12} />}
      </button>
      {!shut && (
        <>
          {p.all > 8 && <input className="ch-filter" placeholder="Filter files" value={p.filter} onChange={(e) => p.setFilter(e.target.value)} spellCheck={false} />}
          <ul>
            {p.files.map((f) => {
              const { dir, name } = splitPath(f.path);
              const st = fileStatus(f, p.statuses);
              return (
                <li key={f.key}>
                  <button className={`ch-file${p.active === f.key ? " on" : ""}`} onClick={() => p.onOpen(f)} title={f.old_path ? `${f.old_path} → ${f.path}` : f.path}>
                    <span className={`ch-st st-${st}`}>{st}</span>
                    <span className="ch-name">
                      {name}
                      {dir && <span className="ch-dir">{dir}</span>}
                    </span>
                    <span className={`ch-n${f.binary ? " muted" : ""}`}>
                      {(p.comments.get(f.path)?.length ?? 0) > 0 && (
                        <span className="ch-n-comments" title="Comments on this version">
                          {p.comments.get(f.path)!.length}
                        </span>
                      )}
                      {f.binary ? (
                        "bin"
                      ) : (
                        <>
                          {f.added > 0 && <span className="ch-add">+{f.added}</span>}
                          {f.removed > 0 && <span className="ch-del">−{f.removed}</span>}
                        </>
                      )}
                    </span>
                  </button>
                </li>
              );
            })}
          </ul>
          {p.view.untracked_more > 0 && <div className="ch-more">and {p.view.untracked_more} more new files not shown</div>}
        </>
      )}
    </nav>
  );
}
