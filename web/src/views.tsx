import { memo, useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { appName, effectiveLive, followedRuntimes, groupAgents, liveAgents, quick, paneRuntime, runtimeOf, runtimeTitle, staleReason, type Docket, type HubAgent, type HubState } from "./api";
import {
  AppAvatar,
  IconAgents,
  IconBranch,
  IconCheck,
  IconChevronDown,
  IconCopy,
  IconEye,
  IconLayers,
  IconPause,
  IconPin,
  IconPlay,
  IconTerminal,
  IconX,
  LiveIcon,
  SessionChip,
  SessionIcon,
  StatusIcon,
  TitleText,
  liveWord,
  shortPath,
} from "./icons";
import { ago, go, lastList, useClock, useHub } from "./live";
import { useKeys, useMenu, usePhone, useToast, type MenuItem } from "./ui";
import { LargeTitle, SwipeRow, type SwipeAction } from "./mobile";
import { AwayMacs } from "./Away";
import { StaleChip, focusHere, usePane } from "./Pane";
import { DisplayMenu, type DisplayViewOverride } from "./Display";
import {
  DEFAULT_DESKTOP_PREFS,
  attentionGroupKey,
  docketRepo,
  docketWorkers,
  matchesSavedView,
  slugifyViewId,
  sortDocketsByOrder,
  useUiPrefs,
  type GroupBy,
  type ListLayout,
  type OrderBy,
  type RowField,
  type SavedView,
  type SavedViewFilters,
} from "./uiPrefs";
import { runBook } from "./book";

export type { GroupBy };

export const STATUSES: { key: Docket["status"]; label: string }[] = [
  { key: "todo", label: "To do" },
  { key: "in_progress", label: "In progress" },
  { key: "done", label: "Done" },
  { key: "dropped", label: "Dropped" },
];

export function statusItems(d: Docket, set: (s: Docket["status"]) => void): MenuItem[] {
  return STATUSES.map((s, i) => ({
    key: s.key,
    label: s.label,
    icon: <StatusIcon status={s.key} />,
    hint: String(i + 1),
    checked: d.status === s.key,
    onPick: () => d.status !== s.key && set(s.key),
  }));
}

export function rowMenu(d: Docket, hub: ReturnType<typeof useHub>, pane: ReturnType<typeof usePane>): MenuItem[] {
  const items: MenuItem[] = [
    { key: "open", label: "Open", hint: "↩", onPick: () => go(`/d/${d.id}`) },
  ];
  const live = effectiveLive(d);
  if (live) {
    const reason = staleReason(hub.state, live);
    if (!live.remote && focusHere(d)) items.push({ key: "rex", label: `Open in ${paneRuntime(d)}`, icon: <IconTerminal size={14} />, hint: "O", disabled: !!reason, title: reason ?? undefined, onPick: () => hub.openInRex(d.id) });
    items.push({ key: "peek", label: !live.remote && focusHere(d) ? "Peek at pane" : "View pane", icon: <IconEye size={14} />, hint: !live.remote && focusHere(d) ? undefined : "O", disabled: !!reason, title: reason ?? undefined, onPick: () => pane.view(d.id, live.remote ? (live.binding ?? undefined) : undefined) });
    if (quick(live)) {
      items.push({ key: "approve", label: <>Approve <span className="menu-sub">{live.msg}</span></>, disabled: !!reason, title: reason ?? undefined, onPick: () => hub.answer(d, true, live) });
      items.push({ key: "deny", label: "Deny", disabled: !!reason, title: reason ?? undefined, onPick: () => hub.answer(d, false, live) });
    }
  }
  items.push(
    ...statusItems(d, (s) => hub.setStatus(d.id, s)).map((i) => ({ ...i, key: `s-${i.key}`, hint: undefined })),
    d.hold
      ? { key: "resume", label: <>Resume <span className="menu-sub">on hold: {d.hold}</span></>, icon: <IconPlay size={14} />, onPick: () => void hub.resume(d.id).catch(() => {}) }
      : { key: "hold", label: "Hold…", icon: <IconPause size={14} />, onPick: () => hub.setDialog({ kind: "hold", id: d.id }) },
    { key: "copy", label: "Copy ID", icon: <IconCopy size={14} />, onPick: () => navigator.clipboard?.writeText(d.id) },
  );
  if (canStartAgent(d)) items.splice(1, 0, { key: "start-agent", label: startLabel(d), icon: <IconAgents size={14} />, onPick: () => hub.setDialog({ kind: "agent", id: d.id }) });
  return items;
}

/** Whether a docket can take an agent now: open, and not a Review's. One with agents on it takes another beside them. */
export const canStartAgent = (d: Docket) => (d.status === "todo" || d.status === "in_progress") && d.protocol !== "review" && d.protocol !== "call" && !d.review;

/** "Start an agent…", or with agents on it already, "Add an agent…". */
export const startLabel = (d: Docket) => (liveAgents(d).length ? "Add an agent…" : "Start an agent…");

// ---- grouping ----

type Group = { key: string; label: string; icon: ReactNode; items: Docket[] };

const ATTENTION: { key: ReturnType<typeof attentionGroupKey>; label: string; icon: ReactNode }[] = [
  { key: "blocked", label: "Needs you", icon: <LiveIcon state="blocked" /> },
  { key: "error", label: "Failed", icon: <LiveIcon state="error" /> },
  { key: "working", label: "Working", icon: <LiveIcon state="working" /> },
  { key: "done", label: "Finished, your move", icon: <LiveIcon state="done" /> },
  { key: "idle", label: "Idle", icon: <LiveIcon state="idle" /> },
  { key: "todo", label: "To do", icon: <StatusIcon status="todo" /> },
  { key: "closed", label: "Done", icon: <StatusIcon status="done" /> },
  { key: "dropped", label: "Dropped", icon: <StatusIcon status="dropped" /> },
];

export function groupDockets(list: Docket[], by: GroupBy, state?: HubState | null): Group[] {
  if (by === "none") {
    return list.length > 0 ? [{ key: "all", label: "All dockets", icon: <IconLayers size={14} />, items: list }] : [];
  }
  if (by === "status") {
    return ["in_progress", "todo", "done", "dropped"]
      .map((s) => ({
        key: s,
        label: STATUSES.find((x) => x.key === s)!.label,
        icon: <StatusIcon status={s} />,
        items: list.filter((d) => d.status === s),
      }))
      .filter((g) => g.items.length > 0);
  }
  if (by === "session") {
    const m = new Map<string, Docket[]>();
    for (const d of list) {
      const k = d.agent?.rex_session || "By hand";
      m.set(k, [...(m.get(k) ?? []), d]);
    }
    return [...m.entries()]
      .sort((a, b) => a[0].localeCompare(b[0]))
      .map(([k, items]) => ({ key: k, label: k, icon: <SessionIcon name={k} size={14} />, items }));
  }
  if (by === "repo") {
    const m = new Map<string, Docket[]>();
    for (const d of list) {
      const k = docketRepo(d, state) || "No repo";
      m.set(k, [...(m.get(k) ?? []), d]);
    }
    return [...m.entries()]
      .sort((a, b) => {
        if (a[0] === "No repo") return 1;
        if (b[0] === "No repo") return -1;
        return a[0].localeCompare(b[0]);
      })
      .map(([k, items]) => ({ key: k, label: k, icon: <IconBranch size={14} />, items }));
  }
  const groups: Group[] = ATTENTION.map((a) => ({ key: a.key, label: a.label, icon: a.icon, items: [] as Docket[] }));
  const byKey = new Map(groups.map((g) => [g.key, g]));
  for (const d of list) {
    byKey.get(attentionGroupKey(d, state))?.items.push(d);
  }
  return groups.filter((g) => g.items.length > 0);
}

// ---- shared docket collection body (list + board + keyboard nav) ----

function DocketCollection({
  path,
  title,
  icon,
  dockets,
  layout,
  groupBy,
  orderBy,
  rowFields,
  viewOverride,
  subbar,
  empty,
}: {
  path: string;
  title: string;
  icon: ReactNode;
  dockets: Docket[];
  layout: ListLayout;
  groupBy: GroupBy;
  orderBy: OrderBy;
  rowFields: readonly RowField[];
  viewOverride?: DisplayViewOverride;
  subbar?: ReactNode;
  empty: ReactNode;
}) {
  const hub = useHub();
  const pane = usePane();
  const menu = useMenu();
  const phone = usePhone();
  const [collapsed, setCollapsed] = useState<Set<string>>(new Set());
  const [sel, setSel] = useState<string | null>(null);
  // A phone shows the list; the board needs the width.
  const shown: ListLayout = phone ? "list" : layout;

  // What rows' menus act through, read when they're used: a row that
  // didn't change doesn't render again, so its handlers mustn't hold on to
  // what was current when it last did.
  const latest = useRef({ hub, pane, menu });
  latest.current = { hub, pane, menu };

  const sorted = useMemo(() => sortDocketsByOrder(dockets, orderBy), [dockets, orderBy]);
  const groups = useMemo(() => groupDockets(sorted, groupBy, hub.state), [sorted, groupBy, hub.state]);
  const visible = useMemo(() => groups.flatMap((g) => (groupBy !== "none" && collapsed.has(g.key) ? [] : g.items)), [groups, collapsed, groupBy]);
  const idch = Math.max(3, ...sorted.map((d) => d.id.length));

  useEffect(() => {
    lastList.path = path;
    lastList.title = title;
    lastList.ids = visible.map((d) => d.id);
  }, [visible, path, title]);

  const move = (delta: number) => {
    if (visible.length === 0) return;
    const i = sel ? visible.findIndex((d) => d.id === sel) : -1;
    const next = visible[Math.max(0, Math.min(visible.length - 1, i < 0 ? 0 : i + delta))];
    setSel(next.id);
    document.querySelector(`[data-id="${next.id}"]`)?.scrollIntoView({ block: "nearest" });
  };
  const current = sel ? hub.byId.get(sel) : undefined;
  useKeys({
    j: () => move(1),
    ArrowDown: () => move(1),
    k: () => move(-1),
    ArrowUp: () => move(-1),
    Enter: () => current && go(`/d/${current.id}`),
    o: () => {
      const live = effectiveLive(current);
      if (current && live && !live.stale && !live.unreachable) {
        if (live.remote) pane.view(current.id, live.binding ?? undefined);
        else pane.act(current.id);
      }
    },
    s: () => {
      if (!current) return;
      const el = document.querySelector<HTMLElement>(`[data-id="${current.id}"] .row-status`);
      if (el) menu.open(el, statusItems(current, (s) => hub.setStatus(current.id, s)), "Change status");
    },
  });

  return (
    <div className="view">
      <header className="view-head">
        <span className="view-title">
          {icon}
          {title}
          <span className="view-count">{sorted.length}</span>
        </span>
        <span className="spacer" />
        <DisplayMenu showLayout showGrouping showOrdering showFields viewOverride={viewOverride} />
      </header>
      <LargeTitle title={title} count={sorted.length} />
      <AwayMacs />
      {subbar}

      {!hub.state ? (
        <div className="view-empty">{hub.error ? `Can't reach the hub: ${hub.error}` : ""}</div>
      ) : sorted.length === 0 ? (
        <div className="view-empty">{empty}</div>
      ) : shown === "board" ? (
        <div className="board">
          {groups.map((g) => (
            <div className="board-col" key={g.key}>
              <div className="board-col-head">
                {g.icon}
                <span>{g.label}</span>
                <span className="view-count">{g.items.length}</span>
              </div>
              <div className="board-cards">
                {g.items.map((d) => (
                  <Card
                    key={d.id}
                    d={d}
                    repo={docketRepo(d, hub.state)}
                    fields={rowFields}
                    onMenu={(e) => (e.preventDefault(), latest.current.menu.open({ x: e.clientX, y: e.clientY }, rowMenu(d, latest.current.hub, latest.current.pane)))}
                  />
                ))}
              </div>
            </div>
          ))}
        </div>
      ) : (
        <div className="list" style={{ ["--idch" as string]: idch }}>
          {groups.map((g) => (
            <div key={g.key}>
              {groupBy !== "none" && (
                <button
                  className="group-head"
                  onClick={() =>
                    setCollapsed((c) => {
                      const n = new Set(c);
                      if (n.has(g.key)) n.delete(g.key);
                      else n.add(g.key);
                      return n;
                    })
                  }
                >
                  <span className={`caret${collapsed.has(g.key) ? " closed" : ""}`}>
                    <IconChevronDown size={12} />
                  </span>
                  {g.icon}
                  <span className="group-label">{g.label}</span>
                  <span className="view-count">{g.items.length}</span>
                </button>
              )}
              {(groupBy === "none" || !collapsed.has(g.key)) &&
                g.items.map((d) => {
                  const row = (
                    <Row
                      key={d.id}
                      d={d}
                      selected={!phone && sel === d.id}
                      fields={rowFields}
                      repo={docketRepo(d, hub.state)}
                      onHover={() => setSel(d.id)}
                      onStatus={(el) => latest.current.menu.open(el, statusItems(d, (s) => latest.current.hub.setStatus(d.id, s, d.status)), "Change status")}
                      onMenu={(e) => {
                        e.preventDefault();
                        setSel(d.id);
                        latest.current.menu.open({ x: e.clientX, y: e.clientY }, rowMenu(d, latest.current.hub, latest.current.pane));
                      }}
                    />
                  );
                  return phone ? (
                    <SwipeRow
                      key={d.id}
                      leading={[{ key: "status", label: "Status", icon: <StatusIcon status="in_progress" />, tone: "status", run: () => menu.open(new DOMRect(), statusItems(d, (s) => hub.setStatus(d.id, s, d.status)), `${d.id} · Change status`) }]}
                      trailing={swipeEnd(d, hub)}
                      fullTrailing
                      onLongPress={() => menu.open(new DOMRect(), rowMenu(d, hub, pane), d.id)}
                    >
                      {row}
                    </SwipeRow>
                  ) : (
                    row
                  );
                })}
            </div>
          ))}
        </div>
      )}
      {menu.node}
    </div>
  );
}

// ---- a list view ----

export function DocketListView({
  path,
  title,
  icon,
  filter,
  empty,
}: {
  path: string;
  title: string;
  icon: ReactNode;
  filter: (d: Docket) => boolean;
  defaultGroup?: GroupBy;
  empty: ReactNode;
}) {
  const hub = useHub();
  const phone = usePhone();
  const { prefs } = useUiPrefs();
  const prof = phone ? prefs.phone : prefs.desktop;
  const list = useMemo(() => (hub.state?.dockets ?? []).filter(filter), [hub.state, filter]);

  return (
    <DocketCollection
      path={path}
      title={title}
      icon={icon}
      dockets={list}
      layout={phone ? "list" : prefs.desktop.list_layout}
      groupBy={prof.group_by}
      orderBy={prof.order_by}
      rowFields={prof.row_fields}
      empty={empty}
    />
  );
}

// ---- saved views (#/saved/:id) ----

const PROTOCOL_OPTIONS: readonly { id: string; label: string }[] = [
  { id: "", label: "All protocols" },
  { id: "agent", label: "Agent" },
  { id: "build", label: "Build" },
  { id: "review", label: "Review" },
  { id: "call", label: "Call" },
  { id: "none", label: "None" },
];

const RUNTIME_OPTIONS: readonly { id: string; label: string }[] = [
  { id: "", label: "All runtimes" },
  { id: "rex", label: "Rex" },
  { id: "herdr", label: "Herdr" },
];

function filtersEqual(a: SavedViewFilters, b: SavedViewFilters): boolean {
  const sa = [...(a.status ?? [])].sort().join(",");
  const sb = [...(b.status ?? [])].sort().join(",");
  return (
    (a.repo ?? "") === (b.repo ?? "") &&
    (a.session ?? "") === (b.session ?? "") &&
    (a.worker ?? "") === (b.worker ?? "") &&
    (a.runtime ?? "") === (b.runtime ?? "") &&
    (a.protocol ?? "") === (b.protocol ?? "") &&
    sa === sb &&
    !!a.needs_me === !!b.needs_me &&
    !!a.stalled === !!b.stalled
  );
}

export function SavedViewScreen({ id }: { id: string }) {
  const hub = useHub();
  const phone = usePhone();
  const toast = useToast();
  const { prefs, saveDesktop, saveView, deleteView } = useUiPrefs();
  const saved = useMemo(() => prefs.views.find((v) => v.id === id) ?? null, [prefs.views, id]);

  const [filters, setFilters] = useState<SavedViewFilters>(() =>
    saved ? { ...saved.filters, status: saved.filters.status ? [...saved.filters.status] : null } : { needs_me: false, stalled: false },
  );
  const [groupBy, setGroupBy] = useState<GroupBy>(() => saved?.group_by ?? "attention");
  const [orderBy, setOrderBy] = useState<OrderBy>(() => saved?.order_by ?? "updated");
  const [layout, setLayout] = useState<ListLayout>(() => saved?.layout ?? "list");
  const [savingNew, setSavingNew] = useState(false);
  const [newName, setNewName] = useState("");
  const [busy, setBusy] = useState(false);

  const savedSig = useMemo(() => (saved ? JSON.stringify(saved) : ""), [saved]);
  useEffect(() => {
    if (!saved) return;
    setFilters({
      repo: saved.filters.repo ?? null,
      session: saved.filters.session ?? null,
      worker: saved.filters.worker ?? null,
      runtime: saved.filters.runtime ?? null,
      protocol: saved.filters.protocol ?? null,
      status: saved.filters.status ? [...saved.filters.status] : null,
      needs_me: !!saved.filters.needs_me,
      stalled: !!saved.filters.stalled,
    });
    setGroupBy(saved.group_by);
    setOrderBy(saved.order_by);
    setLayout(saved.layout);
    setSavingNew(false);
    setNewName("");
  }, [savedSig]);

  const facets = useMemo(() => {
    const repoSet = new Set<string>();
    const sessionSet = new Set<string>();
    const workerSet = new Set<string>();
    for (const d of hub.state?.dockets ?? []) {
      const r = docketRepo(d, hub.state);
      if (r) repoSet.add(r);
      if (d.agent?.rex_session) sessionSet.add(d.agent.rex_session);
      for (const w of docketWorkers(d)) workerSet.add(w);
    }
    for (const w of runBook.workers() ?? []) {
      if (w.kind !== "embedded" && w.label) workerSet.add(w.label);
    }
    if (filters.repo) repoSet.add(filters.repo);
    if (filters.session) sessionSet.add(filters.session);
    if (filters.worker) workerSet.add(filters.worker);
    return {
      repos: [...repoSet].sort((a, b) => a.localeCompare(b)),
      sessions: [...sessionSet].sort((a, b) => a.localeCompare(b)),
      workers: [...workerSet].sort((a, b) => a.localeCompare(b)),
    };
  }, [hub.state, filters.repo, filters.session, filters.worker]);

  const effectiveView: SavedView = useMemo(
    () => ({
      id: saved?.id ?? id,
      name: saved?.name ?? id,
      builtin: saved?.builtin ?? false,
      filters,
      group_by: groupBy,
      order_by: orderBy,
      layout,
    }),
    [saved, id, filters, groupBy, orderBy, layout],
  );

  const matching = useMemo(
    () => (hub.state?.dockets ?? []).filter((d) => matchesSavedView(d, effectiveView, hub.state)),
    [hub.state, effectiveView],
  );

  const handleOverride = useCallback((patch: Partial<{ layout: ListLayout; group_by: GroupBy; order_by: OrderBy }>) => {
    if (patch.layout) setLayout(patch.layout);
    if (patch.group_by) setGroupBy(patch.group_by);
    if (patch.order_by) setOrderBy(patch.order_by);
  }, []);

  if (!saved) {
    return (
      <div className="view">
        <header className="view-head">
          <span className="view-title">
            <IconLayers size={15} />
            Saved view
          </span>
          <span className="spacer" />
          <DisplayMenu />
        </header>
        <div className="view-empty">
          <div>
            <p>Saved view “{id}” was not found.</p>
            <a className="btn btn-small" href="#/inbox">
              Back to Inbox
            </a>
          </div>
        </div>
      </div>
    );
  }

  const isPinned = prefs.desktop.pinned_views.includes(saved.id);
  const dirty =
    !filtersEqual(filters, saved.filters) ||
    groupBy !== saved.group_by ||
    orderBy !== saved.order_by ||
    layout !== saved.layout;

  const toggleStatus = (status: Docket["status"]) => {
    setFilters((prev) => {
      const current = prev.status ? [...prev.status] : [];
      const next = current.includes(status) ? current.filter((s) => s !== status) : [...current, status];
      return { ...prev, status: next.length > 0 ? next : null };
    });
  };

  const handleTogglePin = () => {
    const nextPinned = isPinned
      ? prefs.desktop.pinned_views.filter((v) => v !== saved.id)
      : [...prefs.desktop.pinned_views, saved.id];
    void saveDesktop({ pinned_views: nextPinned })
      .then(() => toast(isPinned ? `Unpinned “${saved.name}”` : `Pinned “${saved.name}” to sidebar`))
      .catch((e: Error) => toast(e.message || "Couldn't update pinned views", "error"));
  };

  const handleUpdateCustom = () => {
    if (busy || saved.builtin) return;
    setBusy(true);
    void saveView(effectiveView, isPinned)
      .then(() => toast(`Updated view “${saved.name}”`))
      .catch((e: Error) => toast(e.message || "Couldn't update view", "error"))
      .finally(() => setBusy(false));
  };

  const handleSaveNew = (e: React.FormEvent) => {
    e.preventDefault();
    const trimmed = newName.trim();
    if (!trimmed || busy) return;
    const existing = new Set(prefs.views.map((v) => v.id));
    const newId = slugifyViewId(trimmed, existing);
    setBusy(true);
    void saveView(
      {
        id: newId,
        name: trimmed,
        builtin: false,
        filters,
        group_by: groupBy,
        order_by: orderBy,
        layout,
      },
      true,
    )
      .then(() => {
        toast(`Saved view “${trimmed}”`);
        setSavingNew(false);
        setNewName("");
        go(`/saved/${encodeURIComponent(newId)}`);
      })
      .catch((err: Error) => toast(err.message || "Couldn't save view", "error"))
      .finally(() => setBusy(false));
  };

  const handleDelete = () => {
    if (busy || saved.builtin) return;
    setBusy(true);
    void deleteView(saved.id)
      .then(() => {
        toast(`Deleted view “${saved.name}”`);
        go("/inbox");
      })
      .catch((err: Error) => toast(err.message || "Couldn't delete view", "error"))
      .finally(() => setBusy(false));
  };

  const rowFields = phone ? prefs.phone.row_fields : prefs.desktop.row_fields;

  const subbar = (
    <div className="saved-bar" role="toolbar" aria-label="Saved view filters">
      <select
        className={`saved-select${filters.repo ? " on" : ""}`}
        aria-label="Filter by repo"
        value={filters.repo ?? ""}
        onChange={(e) => setFilters((f) => ({ ...f, repo: e.target.value || null }))}
      >
        <option value="">All repos</option>
        {facets.repos.map((r) => (
          <option key={r} value={r}>
            {r}
          </option>
        ))}
      </select>

      <select
        className={`saved-select${filters.session ? " on" : ""}`}
        aria-label="Filter by session"
        value={filters.session ?? ""}
        onChange={(e) => setFilters((f) => ({ ...f, session: e.target.value || null }))}
      >
        <option value="">All sessions</option>
        {facets.sessions.map((s) => (
          <option key={s} value={s}>
            {s}
          </option>
        ))}
      </select>

      {facets.workers.length > 0 && (
        <select
          className={`saved-select${filters.worker ? " on" : ""}`}
          aria-label="Filter by worker"
          value={filters.worker ?? ""}
          onChange={(e) => setFilters((f) => ({ ...f, worker: e.target.value || null }))}
        >
          <option value="">All workers</option>
          {facets.workers.map((w) => (
            <option key={w} value={w}>
              on {w}
            </option>
          ))}
        </select>
      )}

      <select
        className={`saved-select${filters.runtime ? " on" : ""}`}
        aria-label="Filter by runtime"
        value={filters.runtime ?? ""}
        onChange={(e) => setFilters((f) => ({ ...f, runtime: e.target.value || null }))}
      >
        {RUNTIME_OPTIONS.map((o) => (
          <option key={o.id || "all"} value={o.id}>
            {o.label}
          </option>
        ))}
      </select>

      <select
        className={`saved-select${filters.protocol ? " on" : ""}`}
        aria-label="Filter by protocol"
        value={filters.protocol ?? ""}
        onChange={(e) => setFilters((f) => ({ ...f, protocol: e.target.value || null }))}
      >
        {PROTOCOL_OPTIONS.map((o) => (
          <option key={o.id || "all"} value={o.id}>
            {o.label}
          </option>
        ))}
      </select>

      <span className="saved-divider" aria-hidden="true" />

      {STATUSES.map((s) => {
        const on = !!filters.status?.includes(s.key);
        return (
          <button
            key={s.key}
            type="button"
            className={`saved-chip${on ? " on" : ""}`}
            aria-pressed={on}
            onClick={() => toggleStatus(s.key)}
          >
            <StatusIcon status={s.key} size={12} />
            <span>{s.label}</span>
          </button>
        );
      })}

      <span className="saved-divider" aria-hidden="true" />

      <button
        type="button"
        className={`saved-chip${filters.needs_me ? " on" : ""}`}
        aria-pressed={filters.needs_me}
        onClick={() => setFilters((f) => ({ ...f, needs_me: !f.needs_me }))}
      >
        Needs me
      </button>
      <button
        type="button"
        className={`saved-chip${filters.stalled ? " on" : ""}`}
        aria-pressed={filters.stalled}
        onClick={() => setFilters((f) => ({ ...f, stalled: !f.stalled }))}
      >
        Stalled
      </button>

      <div className="saved-actions">
        {!saved.builtin && dirty && (
          <button type="button" className="btn btn-primary btn-small" disabled={busy} onClick={handleUpdateCustom}>
            Update view
          </button>
        )}
        {savingNew ? (
          <form className="saved-save-form" onSubmit={handleSaveNew}>
            <input
              type="text"
              className="saved-name-input"
              placeholder="View name…"
              aria-label="New saved view name"
              value={newName}
              maxLength={60}
              autoFocus
              onChange={(e) => setNewName(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Escape") {
                  e.preventDefault();
                  setSavingNew(false);
                }
              }}
            />
            <button type="submit" className="btn btn-primary btn-small" disabled={busy || !newName.trim()}>
              Save
            </button>
            <button type="button" className="btn btn-ghost btn-small" onClick={() => setSavingNew(false)}>
              Cancel
            </button>
          </form>
        ) : (
          <button type="button" className="btn btn-small" onClick={() => setSavingNew(true)}>
            Save view…
          </button>
        )}
        <button type="button" className={`btn btn-small${isPinned ? "" : " btn-ghost"}`} onClick={handleTogglePin}>
          <IconPin size={12} />
          <span>{isPinned ? "Unpin" : "Pin"}</span>
        </button>
        {!saved.builtin && (
          <button type="button" className="btn btn-ghost btn-small btn-danger-ghost" disabled={busy} onClick={handleDelete}>
            Delete
          </button>
        )}
      </div>
    </div>
  );

  return (
    <DocketCollection
      path={`/saved/${encodeURIComponent(saved.id)}`}
      title={saved.name}
      icon={<IconLayers size={15} />}
      dockets={matching}
      layout={layout}
      groupBy={groupBy}
      orderBy={orderBy}
      rowFields={rowFields}
      viewOverride={{ layout, groupBy, orderBy, onChange: handleOverride }}
      subbar={subbar}
      empty="No dockets match these filters."
    />
  );
}

/** A row's swipe to the left: Done (or Reopen), then Drop. */
export function swipeEnd(d: Docket, hub: ReturnType<typeof useHub>): SwipeAction[] {
  const open = d.status === "todo" || d.status === "in_progress";
  if (!open) return [{ key: "reopen", label: "Reopen", icon: <StatusIcon status="in_progress" />, tone: "status", run: () => void hub.setStatus(d.id, "in_progress", d.status) }];
  return [
    { key: "done", label: "Done", icon: <IconCheck size={18} />, tone: "done", run: () => void hub.setStatus(d.id, "done", d.status) },
    { key: "drop", label: "Drop", icon: <IconX size={18} />, tone: "drop", run: () => void hub.setStatus(d.id, "dropped", d.status) },
  ];
}

/** Props equal but for their handlers: rows' handlers are made anew each
 * render, and read what they act through when they run (`latest`). */
function sameData<P extends object>(a: P, b: P): boolean {
  for (const k of Object.keys(b) as (keyof P)[]) if (typeof b[k] !== "function" && a[k] !== b[k]) return false;
  return Object.keys(a).length === Object.keys(b).length;
}

/** A docket's row: it renders again when its docket changed (the hub's
 * state keeps an unchanged one the same object), or with the clock. */
export const Row = memo(RowLine, sameData);

function RowLine({
  d,
  selected,
  fields,
  repo,
  onHover,
  onStatus,
  onMenu,
}: {
  d: Docket;
  selected?: boolean;
  fields?: readonly RowField[];
  repo?: string | null;
  onHover?: () => void;
  onStatus?: (el: HTMLElement) => void;
  onMenu?: (e: React.MouseEvent) => void;
}) {
  useClock();
  const activeFields = fields ?? DEFAULT_DESKTOP_PREFS.row_fields;
  const show = (f: RowField) => activeFields.includes(f);
  const live = effectiveLive(d);
  const where = d.agent?.rex_session;
  const rawPath = d.live?.cwd || d.agent?.cwd || "";
  const pathShort = rawPath ? shortPath(rawPath) : "";
  const appId = d.agent?.app || d.remote_live?.app;
  const statusRef = useRef<HTMLButtonElement>(null);
  return (
    <a className={`row${selected ? " sel" : ""}`} href={`#/d/${d.id}`} data-id={d.id} onMouseMove={onHover} onContextMenu={onMenu}>
      <span className="row-live" title={live?.worker ? `${liveWord(live.state)} on ${live.worker}` : liveWord(live?.state)}>
        <LiveIcon state={live?.state} />
      </span>
      {show("id") && <span className="row-id">{d.id}</span>}
      {show("status") && (
        <button
          ref={statusRef}
          className="row-status"
          title="Change status (S)"
          onClick={(e) => {
            e.preventDefault();
            e.stopPropagation();
            if (statusRef.current) onStatus?.(statusRef.current);
          }}
        >
          <StatusIcon status={d.status} />
        </button>
      )}
      <span className="row-title">
        <TitleText d={d} />
      </span>
      {show("note") && live?.state === "blocked" && live.msg && <span className="row-note">{live.msg}</span>}
      <span className="spacer" />
      <span className="row-end">
        <StaleChip live={live} />
        {live?.remote && live.worker && (
          <span className="node-chip" title={`Running on ${live.worker}`}>
            on {live.worker}
          </span>
        )}
        {show("repo") && repo && (
          <span className="chip row-repo" title={`Repo ${repo}`}>
            <IconBranch size={11} />
            {repo}
          </span>
        )}
        {show("path") && pathShort && (
          <span className="row-path-chip" title={rawPath}>
            {pathShort}
          </span>
        )}
        {show("turns") && d.turns > 0 && (
          <span className="chip-mini" title={`${d.prompts} prompts, ${d.turns} turns`}>
            {d.turns} turn{d.turns === 1 ? "" : "s"}
          </span>
        )}
        {show("session") && where && <SessionChip name={where} />}
        {show("agent") && (appId ? <AppAvatar app={appId} /> : <span className="avatar avatar-none" />)}
        {show("age") && (
          <span className="row-age" title={d.updated_at}>
            {ago(d.updated_at)}
          </span>
        )}
      </span>
    </a>
  );
}

const Card = memo(function Card({
  d,
  repo,
  fields,
  onMenu,
}: {
  d: Docket;
  repo?: string | null;
  fields?: readonly RowField[];
  onMenu: (e: React.MouseEvent) => void;
}) {
  const activeFields = fields ?? DEFAULT_DESKTOP_PREFS.row_fields;
  const show = (f: RowField) => activeFields.includes(f);
  const live = effectiveLive(d);
  const appId = d.agent?.app || d.remote_live?.app;
  return (
    <a className="card" href={`#/d/${d.id}`} onContextMenu={onMenu}>
      <div className="card-top">
        {show("id") && <span className="row-id">{d.id}</span>}
        <span className="spacer" />
        {show("agent") && appId && <AppAvatar app={appId} size={16} />}
      </div>
      <div className="card-title">
        <TitleText d={d} />
      </div>
      <div className="card-foot">
        {show("status") && <StatusIcon status={d.status} size={13} />}
        {live && (
          <span className="card-live">
            <LiveIcon state={live.state} size={12} />
            {liveWord(live.state)}
          </span>
        )}
        {live?.remote && live.worker && (
          <span className="node-chip" title={`Running on ${live.worker}`}>
            on {live.worker}
          </span>
        )}
        <StaleChip live={live} />
        <span className="spacer" />
        {show("repo") && repo && (
          <span className="chip row-repo" title={`Repo ${repo}`}>
            <IconBranch size={11} />
            {repo}
          </span>
        )}
        {show("session") && d.agent?.rex_session && <SessionChip name={d.agent.rex_session} />}
      </div>
    </a>
  );
}, sameData);

// ---- agents ----

const AGENTS_BY = "wh.agents.by";

type AgentLine = HubAgent;

/** An agent on a phone: what it's on and how it's doing on the first line,
 * where it runs on the second, and what it's asking you, whole, when it
 * needs you. The desktop's columns don't fit a phone's width. */
function AgentPhoneRow({ a, d, by, runtimes, reason, onPane }: { a: AgentLine; d?: Docket; by: "session" | "docket"; runtimes: number; reason: string | null; onPane: () => void }) {
  const runtime = a.remote ? "Rex" : runtimeTitle(a.runtime ?? runtimeOf(a.block));
  const app = appName(a.app);
  const title = by === "docket" ? a.role || app : d ? <TitleText d={d} /> : a.title || `${app}, on no docket`;
  // The group's head names the session or docket, and the runtime when
  // there's one; a pane named for its docket says nothing more.
  const where = [
    by === "docket" ? null : a.role,
    by === "docket" ? (a.remote ? null : a.rex_session) : null,
    !a.remote && runtimes > 1 ? runtime : null,
    a.remote ? a.alias : a.pane && a.pane !== a.docket ? `pane ${a.pane}` : null,
    shortPath(a.cwd) || null,
  ].filter(Boolean);
  const asks = a.state === "blocked" && a.msg;
  const canFocus = !a.remote && focusHere(d);
  return (
    <a className={`agent-prow state-${a.state}`} href={a.docket ? `#/d/${a.docket}` : undefined}>
      <span className="ap-live">
        <LiveIcon state={a.state} />
      </span>
      <span className="ap-title">{title}</span>
      <span className={`ap-state state-${a.state}`}>
        {liveWord(a.state) || a.state}
        {a.since ? <span className="ap-since"> · {ago(a.since)}</span> : null}
      </span>
      <span className="ap-meta">
        {by === "session" ? <span className="row-id">{a.docket || "—"}</span> : null}
        <AppAvatar app={a.app} size={14} />
        {by === "session" ? <span>{app}</span> : null}
        {a.remote && a.worker && (
          <span className="node-chip" title={`Running on ${a.worker}`}>
            on {a.worker}
          </span>
        )}
        <StaleChip live={a} />
        {where.map((w, i) => (
          <span key={i} className="ap-where">
            {w}
          </span>
        ))}
      </span>
      {a.docket ? (
        <button
          className="icon-btn ap-pane"
          disabled={!!reason}
          title={reason ?? (canFocus ? `Open in ${runtime}` : "View pane")}
          aria-label={canFocus ? `Open in ${runtime}` : "View pane"}
          onClick={(e) => {
            e.preventDefault();
            if (!reason) onPane();
          }}
        >
          {canFocus ? <IconTerminal size={16} /> : <IconEye size={16} />}
        </button>
      ) : null}
      {asks ? <span className="ap-asks">{a.msg}</span> : null}
    </a>
  );
}

export function AgentsView() {
  const hub = useHub();
  const pane = usePane();
  const menu = useMenu();
  // By the runtime session each pane is in, or by the docket each is on.
  const [by, setBy] = useState<"session" | "docket">(() => {
    try {
      return localStorage.getItem(AGENTS_BY) === "docket" ? "docket" : "session";
    } catch {
      return "session";
    }
  });
  const pick = (b: "session" | "docket") => {
    setBy(b);
    try {
      localStorage.setItem(AGENTS_BY, b);
    } catch {
      /* a private window: it's only for this visit */
    }
  };
  const phone = usePhone();
  useClock();
  const groups = useMemo(() => groupAgents(hub.state?.agents ?? [], by), [hub.state, by]);
  const total = hub.state?.agents.length ?? 0;
  return (
    <div className="view">
      <header className="view-head">
        <span className="view-title">
          <IconTerminal size={15} /> Agents <span className="view-count">{total}</span>
        </span>
        <span className="spacer" />
        <span className="muted small m-hide">Every Claude Code, Codex, Antigravity and Pi pane in {followedRuntimes(hub.state)}, live</span>
        <span className="seg seg-text" role="tablist" aria-label="Group by">
          <button className={by === "session" ? "on" : ""} onClick={() => pick("session")} role="tab" aria-selected={by === "session"}>
            Session
          </button>
          <button className={by === "docket" ? "on" : ""} onClick={() => pick("docket")} role="tab" aria-selected={by === "docket"}>
            Docket
          </button>
        </span>
        <DisplayMenu />
      </header>
      <LargeTitle title="Agents" count={total} />
      {total === 0 ? (
        <div className="view-empty">No agents running in {followedRuntimes(hub.state)}.</div>
      ) : (
        <div className="list" style={{ ["--idch" as string]: Math.max(3, ...(hub.state?.agents ?? []).map((a) => (a.docket || "").length)) }}>
          {groups.map(([session, list]) => {
            const runtimeNames = [...new Set(list.map((a) => runtimeTitle(a.runtime ?? runtimeOf(a.block))))].sort();
            const runtimes = runtimeNames.length;
            return (
              <div key={session}>
                <div className="group-head static">
                  {by === "docket" ? (
                    <>
                      <span className="row-id">{session}</span>
                      <span className="group-label">{hub.byId.get(session)?.title ?? (session === "—" ? "On no docket" : "")}</span>
                    </>
                  ) : (
                    <>
                      <SessionIcon name={session} size={14} />
                      <span className="group-label">{session}</span>
                    </>
                  )}
                  <span className="view-count">{list.length}</span>
                  {runtimeNames.map((r) => (
                    <span key={r} className="runtime-tag" title={`In ${r}`}>
                      {r}
                    </span>
                  ))}
                </div>
                {list.map((a) => {
                  const d = a.docket ? hub.byId.get(a.docket) : undefined;
                  const reason = staleReason(hub.state, a);
                  const rowKey = a.binding || a.block;
                  const openPane = () => {
                    if (!a.docket) return;
                    if (a.remote && a.binding) pane.view(a.docket, a.binding);
                    else pane.act(a.docket, a.block);
                  };
                  const canFocus = !a.remote && focusHere(d);
                  if (phone) return <AgentPhoneRow key={rowKey} a={a} d={d} by={by} runtimes={runtimes} reason={reason} onPane={openPane} />;
                  return (
                    <a
                      key={rowKey}
                      className="row agent-row"
                      href={a.docket ? `#/d/${a.docket}` : undefined}
                      onContextMenu={(e) => {
                        if (!d) return;
                        e.preventDefault();
                        menu.open({ x: e.clientX, y: e.clientY }, rowMenu(d, hub, pane));
                      }}
                    >
                      <span className="row-live">
                        <LiveIcon state={a.state} />
                      </span>
                      <span className="row-id">{by === "docket" ? "" : a.docket || "—"}</span>
                      <AppAvatar app={a.app} />
                      <span className="row-title">
                        {by === "docket" ? (
                          <>
                            {a.role || appName(a.app)}
                            <span className="muted">
                              {" "}
                              · {a.remote && a.worker ? `on ${a.worker}` : `${a.rex_session || "—"} · ${runtimeTitle(a.runtime ?? runtimeOf(a.block))}`}
                            </span>
                          </>
                        ) : d ? (
                          <TitleText d={d} />
                        ) : (
                          a.title || appName(a.app)
                        )}
                        {by === "session" && a.role ? <span className="muted"> · {a.role}</span> : null}
                        {a.remote && a.worker && (
                          <span className="node-chip" title={`Running on ${a.worker}`}>
                            on {a.worker}
                          </span>
                        )}
                        <StaleChip live={a} />
                      </span>
                      <span className={`agent-state state-${a.state}`} title={a.msg || ""}>
                        {a.state === "blocked" && a.msg ? a.msg : liveWord(a.state)}
                      </span>
                      <span className="agent-pane" title={a.remote ? `Run ${a.alias || ""}` : `Pane ${a.pane}`}>
                        {a.remote ? a.alias || "remote" : a.pane || "pane"}
                      </span>
                      <span className="row-path" title={a.cwd || ""}>
                        {shortPath(a.cwd)}
                      </span>
                      <button
                        className="icon-btn"
                        disabled={!!reason}
                        title={reason ?? (canFocus ? `Open in ${runtimeTitle(a.runtime ?? runtimeOf(a.block))}` : "View pane")}
                        onClick={(e) => {
                          e.preventDefault();
                          if (!reason) openPane();
                        }}
                      >
                        {canFocus ? <IconTerminal size={14} /> : <IconEye size={14} />}
                      </button>
                    </a>
                  );
                })}
              </div>
            );
          })}
        </div>
      )}
      {menu.node}
    </div>
  );
}
