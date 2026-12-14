// Where a new run starts (docs/fleet-v2.md §18.5, §24.1, §24.2):
// folder (this Mac only) or Git repo (`repo` and `head`), placement targets
// (Auto, This Mac, each worker with reachable and used/total, each pool),
// `requires`, priority, and the debounced 300 ms placement preview. On a
// phone the target list opens in a bottom sheet with 44 px rows.

import { useEffect, useMemo, useRef, useState } from "react";
import { get } from "./api";
import { fetchV1 } from "./book";
import { browsePath, crumbs, filterDirs, folderOk, hostKind, hostLabel, remember, type HostInfo, type Listing } from "./hosts";
import { IconBranch, IconChevron, IconFolder, IconMonitor } from "./icons";
import { store } from "./live";
import {
  applyTargetsDefault,
  buildRawRunSpec,
  choiceFromDefault,
  choiceFromTarget,
  fetchPreview,
  fetchTargets,
  previewTone,
  PRIORITIES,
  targetKey,
  targetNote,
  targetSelected,
  targetsForWorkspace,
  targetSummary,
  type Explanation,
  type PlacementDefault,
  type PlacementTarget,
  type WhereValue,
} from "./placement";
import { Modal } from "./ui";

const LOCAL: HostInfo = { id: "local", kind: "local", name: "This Mac", title: "This Mac", state: "connected", ready: true };
const FALLBACK_TARGET: PlacementTarget = { kind: "worker", label: "This Mac", reachable: true, slots: null, note: "this Mac" };

/** A host the hub hasn't answered about yet: shown while checking, never silently swapped to This Mac. */
function pendingHost(id: string): HostInfo {
  const [kind, name] = id.split(/:(.*)/s);
  return { id, kind: kind === "rex" ? "rex" : "herdr", name: name || id, title: name || id, state: "checking", ready: false, note: "checking" };
}

/** Preview debounce delay (§24.1). */
export const PREVIEW_DEBOUNCE_MS = 300;

/** The folders used last on each host, kept in this browser. */
const recentStore = () => store<Record<string, string[]>>("startFolders", {});

/** Note that an agent started in `folder` on `host`, so it's offered first next time. */
export function rememberFolder(host: string, folder: string) {
  const [r, set] = recentStore();
  set(remember(r, host, folder));
  store<string>("startHost", "local")[1](host);
}

/** The host an agent last started on, when it's still there. */
export const lastHost = () => store<string>("startHost", "local")[0];

/** Whether the viewport is at phone width (`<= 760px`), reactive to resize. */
function usePhone(): boolean {
  const [phone, setPhone] = useState(() => (typeof window !== "undefined" ? window.matchMedia("(max-width: 760px)").matches : false));
  useEffect(() => {
    if (typeof window === "undefined") return;
    const mq = window.matchMedia("(max-width: 760px)");
    const on = () => setPhone(mq.matches);
    mq.addEventListener("change", on);
    return () => mq.removeEventListener("change", on);
  }, []);
  return phone;
}

export function WherePicker(p: {
  value: WhereValue;
  onChange: (next: WhereValue) => void;
  docket?: string | null;
  app: string;
  prompt?: string;
  title?: string;
  /** Folders the hub suggests on this Mac (where agents have worked). */
  suggested?: string[];
  /** Known Git repo slugs (`owner/name`) for quick selection. */
  repos?: string[];
  onKeyDown?: (e: React.KeyboardEvent) => void;
}) {
  const phone = usePhone();
  const [hosts, setHosts] = useState<HostInfo[]>(() => (p.value.host === "local" ? [LOCAL] : [LOCAL, pendingHost(p.value.host)]));
  const [targets, setTargets] = useState<PlacementTarget[]>([FALLBACK_TARGET]);
  const [def, setDef] = useState<PlacementDefault>({ kind: "auto" });
  const [browsing, setBrowsing] = useState(false);
  const [sheetOpen, setSheetOpen] = useState(false);
  const [preview, setPreview] = useState<{ state: "idle" | "loading" | "ok" | "error"; explanation?: Explanation; message?: string }>({ state: "idle" });
  const previewTicket = useRef(0);
  const loadedDefault = useRef(false);
  const userPickedTarget = useRef(false);
  // Keep latest value and onChange in refs so late async responses never overwrite user edits.
  const valueRef = useRef(p.value);
  valueRef.current = p.value;
  const onChangeRef = useRef(p.onChange);
  onChangeRef.current = p.onChange;

  // Load folder hosts (This Mac, Rex hosts, Herdr machines) from GET /api/hosts.
  useEffect(() => {
    let live = true;
    const fallBack = () => {
      const cur = valueRef.current;
      if (cur.host === "local") return;
      onChangeRef.current({ ...cur, host: "local", cwd: "" });
    };
    get<HostInfo[]>("/api/hosts").then(
      (hs) => {
        if (!live) return;
        const list = hs.length ? hs : [LOCAL];
        setHosts(list);
        const cur = valueRef.current;
        if (!list.some((h) => h.id === cur.host && h.ready)) fallBack();
      },
      () => {
        if (!live) return;
        setHosts([LOCAL]);
        fallBack();
      },
    );
    return () => {
      live = false;
    };
  }, []);

  // Load placement targets from GET /api/v1/placement/targets (§24.1).
  useEffect(() => {
    let live = true;
    loadedDefault.current = false;
    void fetchTargets(fetchV1, p.docket).then((res) => {
      if (!live || !res) return;
      const list = res.targets.length > 0 ? res.targets : [FALLBACK_TARGET];
      setTargets(list);
      setDef(res.default);
      if (!loadedDefault.current && !userPickedTarget.current) {
        loadedDefault.current = true;
        onChangeRef.current(applyTargetsDefault(valueRef.current, res, FALLBACK_TARGET));
      }
    });
    return () => {
      live = false;
    };
  }, [p.docket]);

  // Build the preview spec and debounce POST /api/v1/placement/preview by 300 ms (§24.1).
  const spec = useMemo(
    () => buildRawRunSpec({ docket: p.docket, app: p.app, prompt: p.prompt, title: p.title, where: p.value }),
    [p.docket, p.app, p.prompt, p.title, p.value],
  );
  const specJson = useMemo(() => (spec ? JSON.stringify(spec) : null), [spec]);

  useEffect(() => {
    const ticket = ++previewTicket.current;
    if (!spec || !specJson) {
      setPreview({ state: "idle" });
      return;
    }
    setPreview({ state: "loading" });
    const timer = window.setTimeout(() => {
      void fetchPreview(fetchV1, spec).then((res) => {
        if (ticket !== previewTicket.current) return;
        if (res.ok) setPreview({ state: "ok", explanation: res.explanation });
        else setPreview({ state: "error", message: res.message });
      });
    }, PREVIEW_DEBOUNCE_MS);
    return () => window.clearTimeout(timer);
  }, [specJson]);

  const set = (patch: Partial<WhereValue>) => p.onChange({ ...p.value, ...patch });

  const switchWorkspace = (ws: "folder" | "git") => {
    if (ws === p.value.workspace) return;
    setBrowsing(false);
    setSheetOpen(false);
    userPickedTarget.current = false;
    set({
      workspace: ws,
      target: choiceFromDefault(def, targets, ws),
    });
  };

  const selectedHost = hosts.find((h) => h.id === p.value.host) ?? LOCAL;
  const pickHost = (h: HostInfo) => {
    if (!h.ready || h.id === p.value.host) return;
    set({ host: h.id, cwd: recentStore()[0][h.id]?.[0] ?? "" });
    setBrowsing(h.kind !== "local");
  };

  const rows = targetsForWorkspace(targets, p.value.workspace);
  const recent = recentStore()[0][selectedHost.id] ?? [];
  const offered = Array.from(new Set([...recent, ...(selectedHost.kind === "local" ? (p.suggested ?? []) : [])])).slice(0, 6);
  const summary = targetSummary(p.value.target, rows);

  const pickTarget = (t: PlacementTarget) => {
    userPickedTarget.current = true;
    set({ target: choiceFromTarget(t) });
    setSheetOpen(false);
  };

  const showRequires = p.value.workspace === "git" || p.value.host === "local";
  const showPriority = p.value.workspace === "git" || !p.value.host.startsWith("herdr:");

  return (
    <div className="where">
      <div className="nd-row where-row">
        <label className="nd-label">Workspace</label>
        <div className="seg where-ws-seg" role="radiogroup" aria-label="Workspace type">
          <button type="button" role="radio" aria-checked={p.value.workspace === "folder"} className={p.value.workspace === "folder" ? "on" : ""} onClick={() => switchWorkspace("folder")}>
            Folder
          </button>
          <button type="button" role="radio" aria-checked={p.value.workspace === "git"} className={p.value.workspace === "git" ? "on" : ""} onClick={() => switchWorkspace("git")}>
            Git repo
          </button>
        </div>
      </div>

      {p.value.workspace === "folder" ? (
        <>
          <div className="nd-row where-row">
            <label className="nd-label" htmlFor="where-folder">
              Folder
            </label>
            <div className="where-field">
              <input
                id="where-folder"
                className="nd-input"
                placeholder={selectedHost.kind === "local" ? "~/git/project" : `a folder on ${selectedHost.name}`}
                value={p.value.cwd}
                onChange={(e) => set({ cwd: e.target.value })}
                onKeyDown={p.onKeyDown}
                autoCapitalize="off"
                autoCorrect="off"
                spellCheck={false}
              />
              <button
                type="button"
                className={`btn btn-small where-browse${browsing ? " on" : ""}`}
                onClick={() => setBrowsing(!browsing)}
                aria-expanded={browsing}
                title={`Browse ${hostLabel(selectedHost)}'s folders`}
              >
                <IconFolder size={13} /> Browse
              </button>
            </div>
          </div>
          {browsing ? (
            <Browser
              key={selectedHost.id}
              host={selectedHost}
              start={folderOk(p.value.cwd) ? p.value.cwd : "~"}
              onUse={(f) => {
                set({ cwd: f });
                setBrowsing(false);
              }}
            />
          ) : (
            offered.length > 0 && (
              <div className="where-recent" aria-label="Recent folders">
                {offered.map((f) => (
                  <button type="button" key={f} className={`where-chip${f === p.value.cwd ? " on" : ""}`} onClick={() => set({ cwd: f })} title={f}>
                    {f}
                  </button>
                ))}
              </div>
            )
          )}
        </>
      ) : (
        <>
          <div className="nd-row where-row">
            <label className="nd-label" htmlFor="where-repo">
              Repo
            </label>
            <input
              id="where-repo"
              className="nd-input"
              placeholder="owner/name"
              value={p.value.repo}
              onChange={(e) => set({ repo: e.target.value })}
              onKeyDown={p.onKeyDown}
              autoCapitalize="off"
              autoCorrect="off"
              spellCheck={false}
            />
          </div>
          {p.repos && p.repos.length > 0 && (
            <div className="where-recent" aria-label="Known repositories">
              {p.repos.slice(0, 6).map((r) => (
                <button type="button" key={r} className={`where-chip${r === p.value.repo ? " on" : ""}`} onClick={() => set({ repo: r })} title={r}>
                  {r}
                </button>
              ))}
            </div>
          )}
          <div className="nd-row where-row">
            <label className="nd-label" htmlFor="where-head">
              Head
            </label>
            <input
              id="where-head"
              className="nd-input mono-s"
              placeholder="40-character commit SHA"
              value={p.value.head}
              onChange={(e) => set({ head: e.target.value })}
              onKeyDown={p.onKeyDown}
              autoCapitalize="off"
              autoCorrect="off"
              spellCheck={false}
            />
          </div>
        </>
      )}

      <div className="nd-row where-row where-targets-row">
        <label className="nd-label">{p.value.workspace === "folder" && hosts.length > 1 ? "Host" : "Where"}</label>
        {p.value.workspace === "folder" ? (
          hosts.length > 1 ? (
            <div className="where-hosts" role="radiogroup" aria-label="Host">
              {hosts.map((h) => (
                <button
                  type="button"
                  key={h.id}
                  role="radio"
                  aria-checked={h.id === selectedHost.id}
                  className={`where-host${h.id === selectedHost.id ? " on" : ""}`}
                  disabled={!h.ready}
                  title={h.note ? `${h.title}: ${h.note}` : `${h.title}, a ${hostKind(h)}`}
                  onClick={() => pickHost(h)}
                >
                  {h.kind === "local" ? <IconMonitor size={13} /> : <span className={`where-dot k-${h.kind}`} aria-hidden />}
                  <span className="where-host-name">{hostLabel(h)}</span>
                  {!h.ready && <span className="where-host-note">{h.note ?? "away"}</span>}
                </button>
              ))}
            </div>
          ) : (
            <div className="where-folder-only">
              <span className="where-target-pill on">
                <IconMonitor size={13} />
                <span>This Mac</span>
                {rows[0] && targetNote(rows[0]) && <span className="where-target-note">{targetNote(rows[0])}</span>}
              </span>
              <span className="muted small">A folder runs on this Mac only.</span>
            </div>
          )
        ) : phone ? (
          <button
            type="button"
            className="where-sheet-trigger"
            onClick={() => setSheetOpen(true)}
            aria-haspopup="dialog"
            aria-expanded={sheetOpen}
          >
            <span className="where-sheet-trigger-main">
              <span className="where-target-name">{summary.label}</span>
              {summary.note && <span className="where-target-note">{summary.note}</span>}
            </span>
            <IconChevron size={13} />
          </button>
        ) : (
          <TargetRows rows={rows} choice={p.value.target} onPick={pickTarget} />
        )}
      </div>

      {showRequires && (
        <div className="nd-row where-row">
          <label className="nd-label" htmlFor="where-requires">
            Requires
          </label>
          <input
            id="where-requires"
            className="nd-input"
            placeholder="rust, label:gpu, os:macos (optional)"
            value={p.value.requires}
            onChange={(e) => set({ requires: e.target.value })}
            onKeyDown={p.onKeyDown}
            autoCapitalize="off"
            autoCorrect="off"
            spellCheck={false}
          />
        </div>
      )}

      {showPriority && (
        <div className="nd-row where-row">
          <label className="nd-label">Priority</label>
          <div className="seg where-priority-seg" role="radiogroup" aria-label="Priority">
            {PRIORITIES.map((pr) => (
              <button
                type="button"
                key={pr.value}
                role="radio"
                aria-checked={p.value.priority === pr.value}
                className={p.value.priority === pr.value ? "on" : ""}
                onClick={() => set({ priority: pr.value })}
              >
                {pr.label}
              </button>
            ))}
          </div>
        </div>
      )}

      {preview.state !== "idle" && (
        <div
          className={`where-preview${
            preview.state === "ok" && preview.explanation
              ? ` where-preview-${previewTone(preview.explanation)}`
              : preview.state === "error"
                ? " where-preview-error"
                : ""
          }`}
          role="status"
          aria-live="polite"
        >
          {preview.state === "loading" && <span className="muted small">Checking where it would start…</span>}
          {preview.state === "ok" && preview.explanation && (
            <>
              <span className={`where-preview-dot run-${previewTone(preview.explanation)}`} aria-hidden />
              <span className="where-preview-text">{preview.explanation.text}</span>
            </>
          )}
          {preview.state === "error" && <span className="where-preview-text">{preview.message}</span>}
        </div>
      )}

      {sheetOpen && (
        <Modal onClose={() => setSheetOpen(false)} className="where-sheet-modal">
          <div className="nd-head">
            <span className="nd-name">Where to run</span>
            <span className="spacer" />
            <button type="button" className="btn btn-small btn-ghost" onClick={() => setSheetOpen(false)}>
              Close
            </button>
          </div>
          <div className="ask-pad">
            <TargetRows rows={rows} choice={p.value.target} onPick={pickTarget} />
          </div>
        </Modal>
      )}
    </div>
  );
}

/** Selectable rows for Auto, This Mac, each worker (reachable, used/total), and each pool. */
function TargetRows({
  rows,
  choice,
  onPick,
}: {
  rows: PlacementTarget[];
  choice: WhereValue["target"];
  onPick: (t: PlacementTarget) => void;
}) {
  return (
    <div className="where-target-list" role="radiogroup" aria-label="Placement target">
      {rows.map((t) => {
        const selected = targetSelected(t, choice);
        const note = targetNote(t);
        return (
          <button
            type="button"
            key={targetKey(t)}
            role="radio"
            aria-checked={selected}
            className={`where-target-row${selected ? " on" : ""}${!t.reachable ? " away" : ""}`}
            onClick={() => onPick(t)}
          >
            <span className={`where-dot ${t.reachable ? "reachable" : "unreachable"}`} aria-hidden />
            <span className="where-target-name">{t.label}</span>
            {t.kind === "pool" && <span className="run-chip run-idle where-kind-chip">pool</span>}
            <span className="spacer" />
            {note && <span className="where-target-note">{note}</span>}
          </button>
        );
      })}
    </div>
  );
}

/** One host's folders: go into one, back up the path, and use one. */
function Browser({ host, start, onUse }: { host: HostInfo; start: string; onUse: (folder: string) => void }) {
  const [at, setAt] = useState(start);
  const [list, setList] = useState<Listing | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [filter, setFilter] = useState("");
  const ticket = useRef(0);
  const listRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const n = ++ticket.current;
    setLoading(true);
    get<Listing>(browsePath(host.id, at)).then(
      (l) => {
        if (n !== ticket.current) return;
        setList(l);
        setError(null);
        setFilter("");
        setLoading(false);
        listRef.current?.scrollTo(0, 0);
      },
      (e: Error) => {
        if (n !== ticket.current) return;
        setError(e.message);
        setLoading(false);
        if (at !== "~" && !list) setAt("~");
      },
    );
  }, [host.id, at]);
  const dirs = list ? filterDirs(list.dirs, filter) : [];
  const here = list?.path ?? at;
  return (
    <div className={`where-browser${loading ? " loading" : ""}`}>
      <nav className="where-crumbs" aria-label="Path">
        {crumbs(here).map((c, i, all) => (
          <span key={c.path} className="where-crumb">
            {i > 0 && <IconChevron size={10} />}
            <button type="button" onClick={() => setAt(c.path)} disabled={i === all.length - 1} aria-current={i === all.length - 1 ? "location" : undefined}>
              {c.label}
            </button>
          </span>
        ))}
      </nav>
      {list && list.dirs.length > 10 && (
        <input className="where-filter" placeholder="Filter folders" value={filter} onChange={(e) => setFilter(e.target.value)} autoCapitalize="off" autoCorrect="off" spellCheck={false} />
      )}
      <div className="where-list" ref={listRef} role="list">
        {error && <div className="where-empty where-error">{error}</div>}
        {!error && list && dirs.length === 0 && <div className="where-empty">{filter ? "No folder by that name" : "No folders in here"}</div>}
        {dirs.map((d) => (
          <button type="button" key={d.path} role="listitem" className="where-dir" onClick={() => setAt(d.path)}>
            {d.repo ? <IconBranch size={14} /> : <IconFolder size={14} />}
            <span className="where-dir-name">{d.name}</span>
            <IconChevron size={11} />
          </button>
        ))}
        {list?.more && <div className="where-empty">Not every folder is shown: filter, or type a path</div>}
      </div>
      <div className="where-use">
        <span className="where-use-path" title={here}>
          <bdi dir="ltr">{here}</bdi>
        </span>
        <button type="button" className="btn btn-small btn-primary" disabled={!list || loading || !!error} onClick={() => onUse(here)}>
          Use this folder
        </button>
      </div>
    </div>
  );
}
