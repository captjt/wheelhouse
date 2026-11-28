// Where an agent starts: the host (this Mac, a Herdr machine, a Rex host)
// and a folder on it, typed or browsed. New docket's Agent mode and Start
// an agent both use it. The hub lists hosts and folders (src/hosts.rs).

import { useEffect, useRef, useState } from "react";
import { get } from "./api";
import { browsePath, crumbs, filterDirs, folderOk, hostKind, hostLabel, remember, type HostInfo, type Listing } from "./hosts";
import { IconBranch, IconChevron, IconFolder, IconMonitor } from "./icons";
import { store } from "./live";

const LOCAL: HostInfo = { id: "local", kind: "local", name: "This Mac", title: "This Mac", state: "connected", ready: true };

/** A host the hub hasn't said is there yet: shown, and not picked again. */
function pending(id: string): HostInfo {
  const [kind, name] = id.split(/:(.*)/s);
  return { id, kind: kind === "rex" ? "rex" : "herdr", name: name || id, title: name || id, state: "checking", ready: false, note: "checking" };
}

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

export function WherePicker(p: {
  host: string;
  setHost: (h: string) => void;
  cwd: string;
  setCwd: (c: string) => void;
  /** Folders the hub suggests on this Mac (where agents have worked). */
  suggested?: string[];
  onKeyDown?: (e: React.KeyboardEvent) => void;
}) {
  // Until the hub answers, the host already picked shows as being checked,
  // never as This Mac: what's shown is where it starts.
  const [hosts, setHosts] = useState<HostInfo[]>(() => (p.host === "local" ? [LOCAL] : [LOCAL, pending(p.host)]));
  const [browsing, setBrowsing] = useState(false);
  useEffect(() => {
    let live = true;
    // The host picked may have gone, or not be ready: This Mac, and none of that host's folder.
    const fallBack = () => {
      if (p.host === "local") return;
      p.setHost("local");
      p.setCwd("");
    };
    get<HostInfo[]>("/api/hosts").then(
      (hs) => {
        if (!live) return;
        setHosts(hs.length ? hs : [LOCAL]);
        if (!hs.some((h) => h.id === p.host && h.ready)) fallBack();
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
    // Once, when it opens: the hosts don't change while you pick.
  }, []);
  const host = hosts.find((h) => h.id === p.host) ?? LOCAL;
  const recent = recentStore()[0][host.id] ?? [];
  const offered = Array.from(new Set([...recent, ...(host.kind === "local" ? (p.suggested ?? []) : [])])).slice(0, 6);
  const pickHost = (h: HostInfo) => {
    if (!h.ready || h.id === p.host) return;
    p.setHost(h.id);
    p.setCwd(recentStore()[0][h.id]?.[0] ?? "");
    // Another machine's folders aren't in anyone's head: show them.
    setBrowsing(h.kind !== "local");
  };
  return (
    <div className="where">
      {hosts.length > 1 && (
        <div className="nd-row where-row">
          <label className="nd-label">Host</label>
          <div className="where-hosts" role="radiogroup" aria-label="Host">
            {hosts.map((h) => (
              <button
                key={h.id}
                role="radio"
                aria-checked={h.id === host.id}
                className={`where-host${h.id === host.id ? " on" : ""}`}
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
        </div>
      )}
      <div className="nd-row where-row">
        <label className="nd-label" htmlFor="where-folder">
          Folder
        </label>
        <div className="where-field">
          <input
            id="where-folder"
            className="nd-input"
            placeholder={host.kind === "local" ? "~/git/project" : `a folder on ${host.name}`}
            value={p.cwd}
            onChange={(e) => p.setCwd(e.target.value)}
            onKeyDown={p.onKeyDown}
            autoCapitalize="off"
            autoCorrect="off"
            spellCheck={false}
          />
          <button className={`btn btn-small where-browse${browsing ? " on" : ""}`} onClick={() => setBrowsing(!browsing)} aria-expanded={browsing} title={`Browse ${hostLabel(host)}'s folders`}>
            <IconFolder size={13} /> Browse
          </button>
        </div>
      </div>
      {browsing ? (
        <Browser
          key={host.id}
          host={host}
          start={folderOk(p.cwd) ? p.cwd : "~"}
          onUse={(f) => {
            p.setCwd(f);
            setBrowsing(false);
          }}
        />
      ) : (
        offered.length > 0 && (
          <div className="where-recent" aria-label="Recent folders">
            {offered.map((f) => (
              <button key={f} className={`where-chip${f === p.cwd ? " on" : ""}`} onClick={() => p.setCwd(f)} title={f}>
                {f}
              </button>
            ))}
          </div>
        )
      )}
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
        // A folder that isn't there: its host's home instead, once.
        if (at !== "~" && !list) setAt("~");
      },
    );
    // Read again for each folder you go to, not when the listing changes.
  }, [host.id, at]);
  const dirs = list ? filterDirs(list.dirs, filter) : [];
  const here = list?.path ?? at;
  return (
    <div className={`where-browser${loading ? " loading" : ""}`}>
      <nav className="where-crumbs" aria-label="Path">
        {crumbs(here).map((c, i, all) => (
          <span key={c.path} className="where-crumb">
            {i > 0 && <IconChevron size={10} />}
            <button onClick={() => setAt(c.path)} disabled={i === all.length - 1} aria-current={i === all.length - 1 ? "location" : undefined}>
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
          <button key={d.path} role="listitem" className="where-dir" onClick={() => setAt(d.path)}>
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
        <button className="btn btn-small btn-primary" disabled={!list || loading || !!error} onClick={() => onUse(here)}>
          Use this folder
        </button>
      </div>
    </div>
  );
}
