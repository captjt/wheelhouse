import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { IconBoard, IconDisplay, IconDown, IconList, IconUp, IconX, SessionIcon } from "./icons";
import { SIDEBAR_VIEWS } from "./keymap";
import { useHub } from "./live";
import { Modal, usePhone, useToast } from "./ui";
import {
  ALL_ROW_FIELDS,
  LANDING_OPTIONS,
  useUiPrefs,
  type Density,
  type FontSize,
  type GroupBy,
  type LandingView,
  type ListLayout,
  type OrderBy,
  type RowField,
} from "./uiPrefs";

export type DisplayViewOverride = {
  layout?: ListLayout;
  groupBy?: GroupBy;
  orderBy?: OrderBy;
  onChange?: (patch: Partial<{ layout: ListLayout; group_by: GroupBy; order_by: OrderBy }>) => void;
};

export type DisplayMenuProps = {
  showLayout?: boolean;
  showGrouping?: boolean;
  showOrdering?: boolean;
  showFields?: boolean;
  viewOverride?: DisplayViewOverride;
};

const GROUP_OPTIONS: readonly { id: GroupBy; label: string }[] = [
  { id: "attention", label: "Attention" },
  { id: "status", label: "Status" },
  { id: "session", label: "Session" },
  { id: "repo", label: "Repo" },
  { id: "none", label: "None" },
];

const ORDER_OPTIONS: readonly { id: OrderBy; label: string }[] = [
  { id: "updated", label: "Updated" },
  { id: "created", label: "Created" },
  { id: "priority", label: "Priority" },
  { id: "title", label: "Title" },
];

const DENSITY_OPTIONS: readonly { id: Density; label: string }[] = [
  { id: "compact", label: "Compact" },
  { id: "default", label: "Default" },
  { id: "comfortable", label: "Comfortable" },
];

const FONT_OPTIONS: readonly { id: FontSize; label: string }[] = [
  { id: "small", label: "Small" },
  { id: "default", label: "Default" },
  { id: "large", label: "Large" },
];

const MAIN_SIDEBAR_VIEWS = SIDEBAR_VIEWS.filter((v) => v.inMainNav);
const MAIN_SIDEBAR_BY_ID = new Map(MAIN_SIDEBAR_VIEWS.map((v) => [v.id as string, v]));

/** Resolve ordered main sidebar IDs: persisted order first, then any newly added views. */
export function resolveSidebarOrder(order: readonly string[]): string[] {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const id of order) {
    if (MAIN_SIDEBAR_BY_ID.has(id) && !seen.has(id)) {
      seen.add(id);
      out.push(id);
    }
  }
  for (const v of MAIN_SIDEBAR_VIEWS) {
    if (!seen.has(v.id)) {
      seen.add(v.id);
      out.push(v.id);
    }
  }
  return out;
}

/**
 * Linear-style Display popover button rendered on list headers.
 * Edits the active hub-synced UI profile (`desktop` on desktop, `phone` on phone).
 */
export function DisplayMenu({
  showLayout = false,
  showGrouping = false,
  showOrdering = false,
  showFields = false,
  viewOverride,
}: DisplayMenuProps) {
  const { prefs, saveDesktop, savePhone, resetProfile } = useUiPrefs();
  const phone = usePhone();
  const toast = useToast();
  const [open, setOpen] = useState(false);
  const btnRef = useRef<HTMLButtonElement>(null);
  const popRef = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState<{ top: number; left: number }>({ top: 52, left: 8 });

  const layout: ListLayout = viewOverride?.layout ?? prefs.desktop.list_layout;
  const groupBy: GroupBy = viewOverride?.groupBy ?? (phone ? prefs.phone.group_by : prefs.desktop.group_by);
  const orderBy: OrderBy = viewOverride?.orderBy ?? (phone ? prefs.phone.order_by : prefs.desktop.order_by);
  const density: Density = phone ? prefs.phone.density : prefs.desktop.density;
  const fontSize: FontSize = phone ? prefs.phone.font_size : prefs.desktop.font_size;
  const rowFields: RowField[] = phone ? prefs.phone.row_fields : prefs.desktop.row_fields;

  const updatePos = () => {
    const btn = btnRef.current;
    const pop = popRef.current;
    if (!btn || !pop) return;
    const b = btn.getBoundingClientRect();
    const r = pop.getBoundingClientRect();
    const w = r.width || 312;
    const h = r.height || 260;
    const left = Math.max(8, Math.min(b.right - w, window.innerWidth - w - 8));
    const below = b.bottom + 6;
    const top = below + h > window.innerHeight - 8 ? Math.max(8, b.top - h - 6) : below;
    setPos({ top, left });
  };

  useLayoutEffect(() => {
    if (open) updatePos();
  }, [open, showLayout, showGrouping, showOrdering, showFields, phone]);

  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        setOpen(false);
      }
    };
    const onDown = (e: MouseEvent) => {
      const target = e.target as Node | null;
      if (target && (popRef.current?.contains(target) || btnRef.current?.contains(target))) return;
      setOpen(false);
    };
    window.addEventListener("keydown", onKey, true);
    window.addEventListener("mousedown", onDown);
    window.addEventListener("resize", updatePos);
    return () => {
      window.removeEventListener("keydown", onKey, true);
      window.removeEventListener("mousedown", onDown);
      window.removeEventListener("resize", updatePos);
    };
  }, [open]);

  const runSave = (p: Promise<unknown>) => {
    void p.catch((e: Error) => toast(e.message || "Couldn't save display preference", "error"));
  };

  const setLayout = (next: ListLayout) => {
    if (next === layout) return;
    if (viewOverride?.onChange) viewOverride.onChange({ layout: next });
    else runSave(saveDesktop({ list_layout: next }));
  };

  const setGroupBy = (next: GroupBy) => {
    if (next === groupBy) return;
    if (viewOverride?.onChange) viewOverride.onChange({ group_by: next });
    else runSave(phone ? savePhone({ group_by: next }) : saveDesktop({ group_by: next }));
  };

  const setOrderBy = (next: OrderBy) => {
    if (next === orderBy) return;
    if (viewOverride?.onChange) viewOverride.onChange({ order_by: next });
    else runSave(phone ? savePhone({ order_by: next }) : saveDesktop({ order_by: next }));
  };

  const setDensity = (next: Density) => {
    if (next === density) return;
    runSave(phone ? savePhone({ density: next }) : saveDesktop({ density: next }));
  };

  const setFontSize = (next: FontSize) => {
    if (next === fontSize) return;
    runSave(phone ? savePhone({ font_size: next }) : saveDesktop({ font_size: next }));
  };

  const toggleField = (field: RowField) => {
    const active = new Set(rowFields);
    if (active.has(field)) active.delete(field);
    else active.add(field);
    const ordered = ALL_ROW_FIELDS.map((f) => f.id).filter((id) => active.has(id));
    runSave(phone ? savePhone({ row_fields: ordered }) : saveDesktop({ row_fields: ordered }));
  };

  const handleReset = () => {
    const profile = phone ? "phone" : "desktop";
    runSave(
      resetProfile(profile).then(() => {
        toast("Display reset to defaults");
      }),
    );
  };

  return (
    <>
      <button
        ref={btnRef}
        type="button"
        className={`btn btn-ghost display-btn${open ? " on" : ""}`}
        aria-haspopup="dialog"
        aria-expanded={open}
        aria-label="Display"
        onClick={() => setOpen((o) => !o)}
      >
        <IconDisplay size={14} />
        <span className="m-hide">Display</span>
      </button>
      {open && (
        <div
          ref={popRef}
          className="display-pop"
          style={pos}
          role="dialog"
          aria-label="Display options"
        >
          {showLayout && !phone && (
            <div className="dp-section">
              <div className="dp-seg dp-seg-full" role="radiogroup" aria-label="Layout">
                <button
                  type="button"
                  role="radio"
                  aria-checked={layout === "list"}
                  className={layout === "list" ? "on" : ""}
                  onClick={() => setLayout("list")}
                >
                  <IconList size={13} />
                  <span>List</span>
                </button>
                <button
                  type="button"
                  role="radio"
                  aria-checked={layout === "board"}
                  className={layout === "board" ? "on" : ""}
                  onClick={() => setLayout("board")}
                >
                  <IconBoard size={13} />
                  <span>Board</span>
                </button>
              </div>
            </div>
          )}

          {(showGrouping || showOrdering) && (
            <div className="dp-section">
              {showGrouping && (
                <label className="dp-row">
                  <span className="dp-label">Grouping</span>
                  <select
                    className="dp-select"
                    aria-label="Grouping"
                    value={groupBy}
                    onChange={(e) => setGroupBy(e.target.value as GroupBy)}
                  >
                    {GROUP_OPTIONS.map((o) => (
                      <option key={o.id} value={o.id}>
                        {o.label}
                      </option>
                    ))}
                  </select>
                </label>
              )}
              {showOrdering && (
                <label className="dp-row">
                  <span className="dp-label">Ordering</span>
                  <select
                    className="dp-select"
                    aria-label="Ordering"
                    value={orderBy}
                    onChange={(e) => setOrderBy(e.target.value as OrderBy)}
                  >
                    {ORDER_OPTIONS.map((o) => (
                      <option key={o.id} value={o.id}>
                        {o.label}
                      </option>
                    ))}
                  </select>
                </label>
              )}
            </div>
          )}

          <div className="dp-section">
            <div className="dp-row">
              <span className="dp-label">Density</span>
              <div className="dp-seg" role="radiogroup" aria-label="Density">
                {DENSITY_OPTIONS.map((o) => (
                  <button
                    key={o.id}
                    type="button"
                    role="radio"
                    aria-checked={density === o.id}
                    className={density === o.id ? "on" : ""}
                    onClick={() => setDensity(o.id)}
                  >
                    {o.label}
                  </button>
                ))}
              </div>
            </div>
            <div className="dp-row">
              <span className="dp-label">Font size</span>
              <div className="dp-seg" role="radiogroup" aria-label="Font size">
                {FONT_OPTIONS.map((o) => (
                  <button
                    key={o.id}
                    type="button"
                    role="radio"
                    aria-checked={fontSize === o.id}
                    className={fontSize === o.id ? "on" : ""}
                    onClick={() => setFontSize(o.id)}
                  >
                    {o.label}
                  </button>
                ))}
              </div>
            </div>
          </div>

          {showFields && (
            <div className="dp-section">
              <span className="dp-label">Display properties</span>
              <div className="dp-pills" role="group" aria-label="Display properties">
                {ALL_ROW_FIELDS.map((f) => {
                  const on = rowFields.includes(f.id);
                  return (
                    <button
                      key={f.id}
                      type="button"
                      className={`dp-pill${on ? " on" : ""}`}
                      aria-pressed={on}
                      onClick={() => toggleField(f.id)}
                    >
                      {f.label}
                    </button>
                  );
                })}
              </div>
            </div>
          )}

          <div className="dp-foot">
            <button type="button" className="dp-reset" onClick={handleReset}>
              Reset to defaults
            </button>
          </div>
        </div>
      )}
    </>
  );
}

/**
 * Modal for customizing the desktop sidebar: landing view, primary view order & visibility,
 * pinned saved views, pinned/hidden sessions, and reset to defaults.
 */
export function SidebarCustomizeModal({ onClose }: { onClose: () => void }) {
  const { prefs, saveDesktop, resetProfile } = useUiPrefs();
  const hub = useHub();
  const toast = useToast();

  const orderedIds = useMemo(() => resolveSidebarOrder(prefs.desktop.sidebar_order), [prefs.desktop.sidebar_order]);
  const hiddenSet = useMemo(() => new Set(prefs.desktop.sidebar_hidden), [prefs.desktop.sidebar_hidden]);
  const pinnedViewSet = useMemo(() => new Set(prefs.desktop.pinned_views), [prefs.desktop.pinned_views]);
  const pinnedSessionSet = useMemo(() => new Set(prefs.desktop.pinned_sessions), [prefs.desktop.pinned_sessions]);
  const hiddenSessionSet = useMemo(() => new Set(prefs.desktop.hidden_sessions), [prefs.desktop.hidden_sessions]);

  const allSessions = useMemo(() => {
    const names = new Set<string>();
    for (const d of hub.state?.dockets ?? []) {
      if ((d.status === "todo" || d.status === "in_progress") && d.agent?.rex_session) {
        names.add(d.agent.rex_session);
      }
    }
    for (const s of prefs.desktop.pinned_sessions) names.add(s);
    for (const s of prefs.desktop.hidden_sessions) names.add(s);
    return [...names].sort((a, b) => a.localeCompare(b));
  }, [hub.state, prefs.desktop.pinned_sessions, prefs.desktop.hidden_sessions]);

  const visibleCount = orderedIds.filter((id) => !hiddenSet.has(id)).length;

  const runSave = (p: Promise<unknown>) => {
    void p.catch((e: Error) => toast(e.message || "Couldn't save sidebar preference", "error"));
  };

  const moveItem = (index: number, delta: -1 | 1) => {
    const target = index + delta;
    if (target < 0 || target >= orderedIds.length) return;
    const next = [...orderedIds];
    const [item] = next.splice(index, 1);
    next.splice(target, 0, item);
    runSave(saveDesktop({ sidebar_order: next }));
  };

  const toggleHideView = (id: string) => {
    const next = new Set(hiddenSet);
    if (next.has(id)) {
      next.delete(id);
    } else {
      if (visibleCount <= 1) return;
      next.add(id);
    }
    runSave(saveDesktop({ sidebar_hidden: [...next] }));
  };

  const togglePinSavedView = (id: string) => {
    const next = pinnedViewSet.has(id)
      ? prefs.desktop.pinned_views.filter((v) => v !== id)
      : [...prefs.desktop.pinned_views, id];
    runSave(saveDesktop({ pinned_views: next }));
  };

  const togglePinSession = (name: string) => {
    const isPinned = pinnedSessionSet.has(name);
    const nextPinned = isPinned
      ? prefs.desktop.pinned_sessions.filter((s) => s !== name)
      : [...prefs.desktop.pinned_sessions, name];
    const nextHidden = !isPinned ? prefs.desktop.hidden_sessions.filter((s) => s !== name) : prefs.desktop.hidden_sessions;
    runSave(saveDesktop({ pinned_sessions: nextPinned, hidden_sessions: nextHidden }));
  };

  const toggleHideSession = (name: string) => {
    const isHidden = hiddenSessionSet.has(name);
    const nextHidden = isHidden
      ? prefs.desktop.hidden_sessions.filter((s) => s !== name)
      : [...prefs.desktop.hidden_sessions, name];
    const nextPinned = !isHidden ? prefs.desktop.pinned_sessions.filter((s) => s !== name) : prefs.desktop.pinned_sessions;
    runSave(saveDesktop({ hidden_sessions: nextHidden, pinned_sessions: nextPinned }));
  };

  const handleReset = () => {
    runSave(
      resetProfile("desktop").then(() => {
        toast("Sidebar & display reset to defaults");
      }),
    );
  };

  return (
    <Modal onClose={onClose} className="sidebar-custom-modal">
      <div className="scm-head">
        <IconDisplay size={15} />
        <span>Customize sidebar</span>
        <span className="spacer" />
        <button type="button" className="icon-btn" aria-label="Close" onClick={onClose}>
          <IconX size={15} />
        </button>
      </div>
      <div className="scm-body">
        <div className="scm-section">
          <div className="scm-section-title">Landing view</div>
          <label className="dp-row">
            <span className="dp-label">Default view on launch</span>
            <select
              className="dp-select"
              aria-label="Desktop landing view"
              value={prefs.desktop.landing}
              onChange={(e) => runSave(saveDesktop({ landing: e.target.value as LandingView }))}
            >
              {LANDING_OPTIONS.map((o) => (
                <option key={o.id} value={o.id}>
                  {o.label}
                </option>
              ))}
            </select>
          </label>
        </div>

        <div className="scm-section">
          <div className="scm-section-title">Navigation</div>
          <div className="scm-list">
            {orderedIds.map((id, i) => {
              const meta = MAIN_SIDEBAR_BY_ID.get(id);
              if (!meta) return null;
              const hidden = hiddenSet.has(id);
              const label = id === "team" && hub.state?.team?.workspace ? hub.state.team.workspace.name : meta.label;
              return (
                <div key={id} className={`scm-row${hidden ? " is-hidden" : ""}`}>
                  <span className="scm-name">{label}</span>
                  {meta.teamOnly && <span className="scm-badge">Team</span>}
                  <span className="scm-controls">
                    <button
                      type="button"
                      className="icon-btn"
                      title="Move up"
                      aria-label={`Move ${label} up`}
                      disabled={i === 0}
                      onClick={() => moveItem(i, -1)}
                    >
                      <IconUp size={13} />
                    </button>
                    <button
                      type="button"
                      className="icon-btn"
                      title="Move down"
                      aria-label={`Move ${label} down`}
                      disabled={i === orderedIds.length - 1}
                      onClick={() => moveItem(i, 1)}
                    >
                      <IconDown size={13} />
                    </button>
                    <button
                      type="button"
                      className={`scm-toggle${hidden ? "" : " on"}`}
                      disabled={!hidden && visibleCount <= 1}
                      onClick={() => toggleHideView(id)}
                    >
                      {hidden ? "Hidden" : "Shown"}
                    </button>
                  </span>
                </div>
              );
            })}
          </div>
        </div>

        <div className="scm-section">
          <div className="scm-section-title">Saved views</div>
          <div className="scm-list">
            {prefs.views.map((v) => {
              const pinned = pinnedViewSet.has(v.id);
              return (
                <div key={v.id} className="scm-row">
                  <span className="scm-name">{v.name}</span>
                  {v.builtin && <span className="scm-badge">Built-in</span>}
                  <span className="scm-controls">
                    <button
                      type="button"
                      className={`scm-toggle${pinned ? " on" : ""}`}
                      onClick={() => togglePinSavedView(v.id)}
                    >
                      {pinned ? "Pinned" : "Pin"}
                    </button>
                  </span>
                </div>
              );
            })}
          </div>
        </div>

        {allSessions.length > 0 && (
          <div className="scm-section">
            <div className="scm-section-title">Sessions</div>
            <div className="scm-list">
              {allSessions.map((s) => {
                const pinned = pinnedSessionSet.has(s);
                const hidden = hiddenSessionSet.has(s);
                return (
                  <div key={s} className={`scm-row${hidden ? " is-hidden" : ""}`}>
                    <SessionIcon name={s} size={14} />
                    <span className="scm-name">{s}</span>
                    <span className="scm-controls">
                      <button
                        type="button"
                        className={`scm-toggle${pinned ? " on" : ""}`}
                        onClick={() => togglePinSession(s)}
                      >
                        {pinned ? "Pinned" : "Pin"}
                      </button>
                      <button
                        type="button"
                        className={`scm-toggle${hidden ? " on" : ""}`}
                        onClick={() => toggleHideSession(s)}
                      >
                        {hidden ? "Hidden" : "Hide"}
                      </button>
                    </span>
                  </div>
                );
              })}
            </div>
          </div>
        )}
      </div>
      <div className="scm-foot">
        <button type="button" className="btn btn-ghost btn-small" onClick={handleReset}>
          Reset sidebar & display
        </button>
        <span className="spacer" />
        <button type="button" className="btn btn-primary btn-small" onClick={onClose}>
          Done
        </button>
      </div>
    </Modal>
  );
}
