import { useEffect, useMemo, useRef, useState, type ReactNode, type RefObject } from "react";
import {
  IconActive,
  IconAgents,
  IconBuild,
  IconChart,
  IconTraffic,
  IconCheck,
  IconDisplay,
  IconDone,
  IconDown,
  IconInbox,
  IconLayers,
  IconMemory,
  IconMore,
  IconPR,
  IconSearch,
  IconSettings,
  IconTeam,
  IconUp,
} from "./icons";
import { SIDEBAR_VIEWS, hasUrgent, needsYouCount } from "./keymap";
import { go, lastList, useHub } from "./live";
import { runBook } from "./book";
import { effectNeedsAttention } from "./effects";
import { Sheet, useToast } from "./ui";
import {
  ALL_PHONE_TABS,
  ALL_ROW_FIELDS,
  BUILTIN_VIEWS,
  DEFAULT_PHONE_PREFS,
  LANDING_OPTIONS,
  landingToPath,
  loadUiPrefs,
  useUiPrefs,
  useUiPrefsDom,
  type Density,
  type FontSize,
  type LandingView,
  type PhoneTabId,
  type RowField,
  type SavedView,
} from "./uiPrefs";

/**
 * The phone, native: a tab bar, large titles, a stack the docket slides
 * onto (swipe right to go back), rows that swipe to act and long-press for
 * their menu, sheets, and pull to refresh.
 */

const vibrate = (ms = 8) => (navigator as Navigator & { vibrate?: (n: number) => boolean }).vibrate?.(ms);

// ---- going back ----

/** Back from the docket to its list. The app swaps in an animated one on a phone. */
export const nav: { back: () => void } = { back: () => go(lastList.path) };

// ---- the tab bar ----

export type Tab = { path: string; label: string; icon: ReactNode; count?: number; alert?: boolean };

const VALID_PHONE_TABS = new Set<string>(ALL_PHONE_TABS.map((t) => t.id));

/** Normalize configured phone tabs to 2 to 4 unique allowed IDs. */
export function resolvePhoneTabs(raw?: readonly string[]): PhoneTabId[] {
  const seen = new Set<PhoneTabId>();
  const out: PhoneTabId[] = [];
  for (const id of raw ?? []) {
    if (VALID_PHONE_TABS.has(id) && !seen.has(id as PhoneTabId)) {
      seen.add(id as PhoneTabId);
      out.push(id as PhoneTabId);
      if (out.length === 4) break;
    }
  }
  return out.length >= 2 ? out : [...DEFAULT_PHONE_PREFS.tabs];
}

function phoneTabIcon(id: PhoneTabId, size: number): ReactNode {
  switch (id) {
    case "inbox":
      return <IconInbox size={size} />;
    case "active":
      return <IconActive size={size} />;
    case "reviews":
      return <IconPR size={size} />;
    case "builds":
      return <IconBuild size={size} />;
    case "agents":
      return <IconAgents size={size} />;
    case "traffic":
      return <IconTraffic size={size} />;
    case "effects":
      return <IconPR size={size} />;
    case "memory":
      return <IconMemory size={size} />;
    case "recap":
      return <IconChart size={size} />;
  }
}

export function tabs(c: {
  inbox: number;
  urgent: boolean;
  reviews: number;
  reviewAlerts: boolean;
  builds: number;
  buildAlerts: boolean;
  active: number;
}): Tab[] {
  return [
    { path: "/inbox", label: "Inbox", icon: <IconInbox size={22} />, count: c.inbox, alert: c.urgent },
    { path: "/view/active", label: "Active", icon: <IconActive size={22} />, count: c.active },
    { path: "/reviews", label: "Reviews", icon: <IconPR size={22} />, count: c.reviews, alert: c.reviewAlerts },
    { path: "/builds", label: "Builds", icon: <IconBuild size={22} />, count: c.builds, alert: c.buildAlerts },
  ];
}

/** The views a tab is for: More holds the rest. */
const onTab = (here: string, path: string, landingPath = "/inbox") =>
  here === path.slice(1) ||
  (here === "" && path === landingPath) ||
  (path === "/view/active" && here === "view") ||
  (path === "/memory" && here.startsWith("memory/")) ||
  (path === "/effects" && here.startsWith("effects/"));

export function TabBar({ here, items, onMore }: { here: string; items: Tab[]; onMore: () => void }) {
  const prefs = useUiPrefsDom(true);
  const hub = useHub();

  const primaryTabs = useMemo(() => {
    const byPath = new Map(items.map((t) => [t.path, t]));
    const dockets = hub.state?.dockets ?? [];
    const openCount = dockets.filter((d) => d.status === "todo" || d.status === "in_progress").length;
    const prs = hub.state?.review?.prs ?? [];
    const reviewAlerts = prs.filter((p) => p.attention).length;
    const reviewCount = prs.filter((p) => p.state === "queued" || p.state === "reviewing").length;
    const tasks = hub.state?.build?.tasks ?? [];
    const buildAlerts = tasks.filter((t) => t.attention).length;
    const buildCount = tasks.filter((t) => t.state === "queued" || t.state === "active").length;

    const inboxItem = byPath.get("/inbox");
    const activeItem = byPath.get("/view/active");
    const reviewsItem = byPath.get("/reviews");
    const buildsItem = byPath.get("/builds");
    const agentsItem = byPath.get("/agents");
    const effectsList = runBook.effects() ?? [];
    const effectsCount =
      effectsList.filter((e) => effectNeedsAttention(e, effectsList)).length ||
      (hub.state?.attention ?? []).filter((a) => a.kind === "effect").length;

    const inboxCount = inboxItem?.count ?? needsYouCount(hub.state);
    const inboxAlert = inboxItem?.alert ?? hasUrgent(hub.state);
    const activeCount = activeItem?.count ?? openCount;
    const reviewsCount = reviewsItem?.count ?? (reviewAlerts || reviewCount);
    const reviewsAlert = reviewsItem?.alert ?? reviewAlerts > 0;
    const buildsCount = buildsItem?.count ?? (buildAlerts || buildCount);
    const buildsAlert = buildsItem?.alert ?? buildAlerts > 0;
    const agentsCount = agentsItem?.count ?? (hub.state?.agents.length ?? 0);

    const tabFor = (id: PhoneTabId): Tab => {
      switch (id) {
        case "inbox":
          return { path: "/inbox", label: "Inbox", icon: <IconInbox size={22} />, count: inboxCount, alert: inboxAlert };
        case "active":
          return { path: "/view/active", label: "Active", icon: <IconActive size={22} />, count: activeCount };
        case "reviews":
          return { path: "/reviews", label: "Reviews", icon: <IconPR size={22} />, count: reviewsCount, alert: reviewsAlert };
        case "builds":
          return { path: "/builds", label: "Builds", icon: <IconBuild size={22} />, count: buildsCount, alert: buildsAlert };
        case "agents":
          return { path: "/agents", label: "Agents", icon: <IconAgents size={22} />, count: agentsCount };
        case "traffic":
          return { path: "/traffic", label: "Traffic", icon: <IconTraffic size={22} /> };
        case "effects":
          return { path: "/effects", label: "Effects", icon: <IconPR size={22} />, count: effectsCount, alert: effectsCount > 0 };
        case "memory":
          return { path: "/memory", label: "Memory", icon: <IconMemory size={22} /> };
        case "recap":
          return { path: "/recap", label: "Recap", icon: <IconChart size={22} /> };
      }
    };

    return resolvePhoneTabs(prefs.phone.tabs).map(tabFor);
  }, [items, hub.state, prefs.phone.tabs]);

  const landingPath = landingToPath(prefs.phone.landing);
  const more = !primaryTabs.some((t) => onTab(here, t.path, landingPath));
  return (
    <nav className="tabbar" aria-label="Views" style={{ gridTemplateColumns: `repeat(${primaryTabs.length + 1}, 1fr)` }}>
      {primaryTabs.map((t) => {
        const on = onTab(here, t.path, landingPath);
        return (
          <a
            key={t.path}
            className={`tab${on ? " on" : ""}`}
            href={`#${t.path}`}
            onClick={(e) => {
              // The tab you're on: back to the top, as on iOS.
              if (on) {
                e.preventDefault();
                document.querySelector(".m-base .view")?.scrollTo({ top: 0, behavior: "smooth" });
              }
            }}
          >
            <span className="tab-icon">
              {t.icon}
              {!!t.count && <span className={`tab-badge${t.alert ? " alert" : ""}`}>{t.count > 99 ? "99+" : t.count}</span>}
            </span>
            <span className="tab-label">{t.label}</span>
          </a>
        );
      })}
      <button type="button" className={`tab${more ? " on" : ""}`} onClick={onMore}>
        <span className="tab-icon">
          <IconMore size={22} />
        </span>
        <span className="tab-label">More</span>
      </button>
    </nav>
  );
}

export type MoreLink = { path: string; label: string; icon: ReactNode; count?: number };

const DENSITY_OPTIONS: readonly { id: Density; label: string }[] = [
  { id: "compact", label: "Compact" },
  { id: "default", label: "Default" },
  { id: "comfortable", label: "Comfortable" },
];

const FONT_SIZE_OPTIONS: readonly { id: FontSize; label: string }[] = [
  { id: "small", label: "Small" },
  { id: "default", label: "Default" },
  { id: "large", label: "Large" },
];

/** Dedicated sheet for customizing phone tabs, landing view, density, font size, and row fields. */
export function CustomizePhoneSheet({ onClose }: { onClose: () => void }) {
  const { prefs, loaded, savePhone, resetProfile } = useUiPrefs();
  const toast = useToast();

  useEffect(() => {
    if (!loaded) void loadUiPrefs();
  }, [loaded]);

  const selectedTabs = resolvePhoneTabs(prefs.phone.tabs);
  const selectedSet = new Set<PhoneTabId>(selectedTabs);
  const unselectedTabs = ALL_PHONE_TABS.filter((t) => !selectedSet.has(t.id));
  const labelById = new Map(ALL_PHONE_TABS.map((t) => [t.id, t.label]));

  const persist = (work: Promise<unknown>, okMsg?: string) => {
    void work.then(
      () => {
        if (okMsg) toast(okMsg);
      },
      (err) => toast(err instanceof Error ? err.message : String(err), "error"),
    );
  };

  const removeTab = (id: PhoneTabId) => {
    if (selectedTabs.length <= 2) return;
    persist(savePhone({ tabs: selectedTabs.filter((t) => t !== id) }));
  };

  const addTab = (id: PhoneTabId) => {
    if (selectedTabs.length >= 4 || selectedSet.has(id)) return;
    persist(savePhone({ tabs: [...selectedTabs, id] }));
  };

  const moveTab = (idx: number, delta: -1 | 1) => {
    const nextIdx = idx + delta;
    if (nextIdx < 0 || nextIdx >= selectedTabs.length) return;
    const next = [...selectedTabs];
    const [picked] = next.splice(idx, 1);
    next.splice(nextIdx, 0, picked);
    persist(savePhone({ tabs: next }));
  };

  const setLanding = (landing: LandingView) => {
    if (prefs.phone.landing === landing) return;
    persist(savePhone({ landing }));
  };

  const setDensity = (density: Density) => {
    if (prefs.phone.density === density) return;
    persist(savePhone({ density }));
  };

  const setFontSize = (font_size: FontSize) => {
    if (prefs.phone.font_size === font_size) return;
    persist(savePhone({ font_size }));
  };

  const toggleRowField = (field: RowField) => {
    const current = new Set<RowField>(prefs.phone.row_fields);
    if (current.has(field)) current.delete(field);
    else current.add(field);
    const next = ALL_ROW_FIELDS.map((f) => f.id).filter((id) => current.has(id));
    persist(savePhone({ row_fields: next }));
  };

  const handleReset = () => {
    persist(resetProfile("phone"), "Phone defaults restored.");
  };

  return (
    <Sheet onClose={onClose} title="Customize phone" className="phone-custom-sheet" tall>
      <div className="phone-custom-body">
        <section className="phone-custom-sec">
          <div className="phone-custom-head">
            <span className="phone-custom-title">Primary tabs</span>
            <span className="phone-custom-count">{selectedTabs.length}/4</span>
          </div>
          <p className="phone-custom-hint">Pick 2 to 4 tabs; More stays last.</p>
          <div className="phone-custom-tabs">
            {selectedTabs.map((id, idx) => {
              const label = labelById.get(id) ?? id;
              const cannotRemove = selectedTabs.length <= 2;
              return (
                <div key={id} className="phone-custom-row on">
                  <button
                    type="button"
                    className="phone-custom-tab-toggle on"
                    aria-pressed="true"
                    disabled={cannotRemove}
                    onClick={() => removeTab(id)}
                  >
                    <span className="phone-custom-tab-icon">{phoneTabIcon(id, 18)}</span>
                    <span className="phone-custom-tab-label">{label}</span>
                    <span className="phone-custom-tab-check" aria-hidden="true">
                      <IconCheck size={15} />
                    </span>
                  </button>
                  <div className="phone-custom-moves">
                    <button
                      type="button"
                      className="phone-custom-move"
                      aria-label={`Move ${label} up`}
                      disabled={idx === 0}
                      onClick={() => moveTab(idx, -1)}
                    >
                      <IconUp size={16} />
                    </button>
                    <button
                      type="button"
                      className="phone-custom-move"
                      aria-label={`Move ${label} down`}
                      disabled={idx === selectedTabs.length - 1}
                      onClick={() => moveTab(idx, 1)}
                    >
                      <IconDown size={16} />
                    </button>
                  </div>
                </div>
              );
            })}
            {unselectedTabs.map((tab) => {
              const cannotAdd = selectedTabs.length >= 4;
              return (
                <div key={tab.id} className="phone-custom-row">
                  <button
                    type="button"
                    className="phone-custom-tab-toggle"
                    aria-pressed="false"
                    disabled={cannotAdd}
                    onClick={() => addTab(tab.id)}
                  >
                    <span className="phone-custom-tab-icon">{phoneTabIcon(tab.id, 18)}</span>
                    <span className="phone-custom-tab-label">{tab.label}</span>
                    <span className="phone-custom-tab-add">{cannotAdd ? "Max 4" : "Add"}</span>
                  </button>
                </div>
              );
            })}
          </div>
        </section>

        <section className="phone-custom-sec">
          <div className="phone-custom-head">
            <span className="phone-custom-title">Landing view</span>
          </div>
          <div className="phone-custom-fields" role="radiogroup" aria-label="Landing view">
            {LANDING_OPTIONS.map((opt) => {
              const on = prefs.phone.landing === opt.id;
              return (
                <button
                  key={opt.id}
                  type="button"
                  role="radio"
                  aria-checked={on}
                  className={`phone-custom-pill${on ? " on" : ""}`}
                  onClick={() => setLanding(opt.id)}
                >
                  {opt.label}
                </button>
              );
            })}
          </div>
        </section>

        <section className="phone-custom-sec">
          <div className="phone-custom-head">
            <span className="phone-custom-title">Density</span>
          </div>
          <div className="phone-custom-seg" role="radiogroup" aria-label="Phone density">
            {DENSITY_OPTIONS.map((opt) => {
              const on = prefs.phone.density === opt.id;
              return (
                <button
                  key={opt.id}
                  type="button"
                  role="radio"
                  aria-checked={on}
                  className={on ? "on" : ""}
                  onClick={() => setDensity(opt.id)}
                >
                  {opt.label}
                </button>
              );
            })}
          </div>
        </section>

        <section className="phone-custom-sec">
          <div className="phone-custom-head">
            <span className="phone-custom-title">Font size</span>
          </div>
          <div className="phone-custom-seg" role="radiogroup" aria-label="Phone font size">
            {FONT_SIZE_OPTIONS.map((opt) => {
              const on = prefs.phone.font_size === opt.id;
              return (
                <button
                  key={opt.id}
                  type="button"
                  role="radio"
                  aria-checked={on}
                  className={on ? "on" : ""}
                  onClick={() => setFontSize(opt.id)}
                >
                  {opt.label}
                </button>
              );
            })}
          </div>
        </section>

        <section className="phone-custom-sec">
          <div className="phone-custom-head">
            <span className="phone-custom-title">Row fields</span>
          </div>
          <div className="phone-custom-fields">
            {ALL_ROW_FIELDS.map((field) => {
              const on = prefs.phone.row_fields.includes(field.id);
              return (
                <button
                  key={field.id}
                  type="button"
                  aria-pressed={on}
                  className={`phone-custom-pill${on ? " on" : ""}`}
                  onClick={() => toggleRowField(field.id)}
                >
                  {field.label}
                </button>
              );
            })}
          </div>
        </section>

        <div className="phone-custom-foot">
          <button type="button" className="btn phone-custom-reset" onClick={handleReset}>
            Reset phone defaults
          </button>
        </div>
      </div>
    </Sheet>
  );
}

/** More: the other views, saved views, sessions, search, a new docket, phone customization, and the hub's state. */
export function MoreSheet({
  here,
  links,
  sessions,
  actions,
  footer,
  onClose,
}: {
  here: string;
  links: MoreLink[];
  sessions: MoreLink[];
  actions: { key: string; label: string; icon: ReactNode; run: () => void }[];
  footer: ReactNode;
  onClose: () => void;
}) {
  const [customizing, setCustomizing] = useState(false);
  const { prefs, loaded } = useUiPrefs();
  const hub = useHub();

  useEffect(() => {
    if (!loaded) void loadUiPrefs();
  }, [loaded]);

  const remainingLinks = useMemo(() => {
    const primaryIds = new Set<string>(resolvePhoneTabs(prefs.phone.tabs));
    const passedByPath = new Map(links.map((l) => [l.path, l]));
    const dockets = hub.state?.dockets ?? [];
    const openCount = dockets.filter((d) => d.status === "todo" || d.status === "in_progress").length;
    const prs = hub.state?.review?.prs ?? [];
    const reviewAlerts = prs.filter((p) => p.attention).length;
    const reviewCount = prs.filter((p) => p.state === "queued" || p.state === "reviewing").length;
    const tasks = hub.state?.build?.tasks ?? [];
    const buildAlerts = tasks.filter((t) => t.attention).length;
    const buildCount = tasks.filter((t) => t.state === "queued" || t.state === "active").length;
    const workspace = hub.state?.team?.workspace;

    const out: MoreLink[] = [];
    for (const v of SIDEBAR_VIEWS) {
      if (primaryIds.has(v.id)) continue;
      if (v.id === "team" && !workspace) continue;
      switch (v.id) {
        case "inbox":
          out.push({ path: v.path, label: v.label, icon: <IconInbox size={18} />, count: needsYouCount(hub.state) });
          break;
        case "reviews":
          out.push({ path: v.path, label: v.label, icon: <IconPR size={18} />, count: reviewAlerts || reviewCount });
          break;
        case "builds":
          out.push({ path: v.path, label: v.label, icon: <IconBuild size={18} />, count: buildAlerts || buildCount });
          break;
        case "active":
          out.push({ path: v.path, label: v.label, icon: <IconActive size={18} />, count: openCount });
          break;
        case "all":
          out.push({ path: v.path, label: v.label, icon: <IconLayers size={18} /> });
          break;
        case "done":
          out.push({ path: v.path, label: v.label, icon: <IconDone size={18} /> });
          break;
        case "agents":
          out.push({
            path: v.path,
            label: v.label,
            icon: <IconAgents size={18} />,
            count: hub.state?.agents.length ?? passedByPath.get("/agents")?.count,
          });
          break;
        case "team":
          out.push({
            path: v.path,
            label: workspace!.name,
            icon: <IconTeam size={18} />,
            count: hub.state?.team?.dockets?.length,
          });
          break;
        case "traffic":
          out.push({ path: v.path, label: v.label, icon: <IconTraffic size={18} /> });
          break;
        case "effects": {
          const effectsList = runBook.effects() ?? [];
          const count =
            effectsList.filter((e) => effectNeedsAttention(e, effectsList)).length ||
            (hub.state?.attention ?? []).filter((a) => a.kind === "effect").length;
          out.push({ path: v.path, label: v.label, icon: <IconPR size={18} />, count });
          break;
        }
        case "memory":
          out.push({ path: v.path, label: v.label, icon: <IconMemory size={18} /> });
          break;
        case "recap":
          out.push({ path: v.path, label: v.label, icon: <IconChart size={18} /> });
          break;
        case "settings":
          out.push({ path: v.path, label: v.label, icon: <IconSettings size={18} /> });
          break;
      }
    }
    return out;
  }, [links, hub.state, prefs.phone.tabs]);

  const savedViews = useMemo(() => {
    const allViews = prefs.views.length > 0 ? prefs.views : [...BUILTIN_VIEWS];
    const byId = new Map<string, SavedView>(allViews.map((v) => [v.id, v]));
    const pinned = prefs.desktop.pinned_views
      .map((id) => byId.get(id))
      .filter((v): v is SavedView => Boolean(v));
    if (pinned.length > 0) return pinned;
    const builtins = allViews.filter((v) => v.builtin);
    return builtins.length > 0 ? builtins : [...BUILTIN_VIEWS];
  }, [prefs.views, prefs.desktop.pinned_views]);

  if (customizing) {
    return <CustomizePhoneSheet onClose={onClose} />;
  }

  return (
    <Sheet onClose={onClose} className="more-sheet">
      {(close) => (
        <>
          <div className="more-actions">
            {actions.map((a) => (
              <button key={a.key} type="button" className="more-action" onClick={() => (close(), window.setTimeout(a.run, 230))}>
                {a.icon}
                <span>{a.label}</span>
              </button>
            ))}
          </div>
          <div className="more-custom-wrap">
            <button type="button" className="sheet-item more-customize-btn" onClick={() => setCustomizing(true)}>
              <span className="sheet-item-icon">
                <IconDisplay size={18} />
              </span>
              <span className="sheet-item-label">Customize phone</span>
            </button>
          </div>
          <div className="sheet-group">
            {remainingLinks.map((l) => {
              const active =
                here === l.path.slice(1) ||
                (l.path === "/settings" && here.startsWith("settings/")) ||
                (l.path === "/memory" && here.startsWith("memory/")) ||
                (l.path === "/effects" && here.startsWith("effects/"));
              return (
                <a key={l.path} className={`sheet-item${active ? " on" : ""}`} href={`#${l.path}`} onClick={close}>
                  <span className="sheet-item-icon">{l.icon}</span>
                  <span className="sheet-item-label">{l.label}</span>
                  {!!l.count && <span className="sheet-item-count">{l.count}</span>}
                </a>
              );
            })}
          </div>
          {savedViews.length > 0 && (
            <>
              <div className="sheet-section">Saved Views</div>
              <div className="sheet-group">
                {savedViews.map((v) => {
                  const path = `/saved/${encodeURIComponent(v.id)}`;
                  const active = here === `saved/${v.id}`;
                  return (
                    <a key={v.id} className={`sheet-item${active ? " on" : ""}`} href={`#${path}`} onClick={close}>
                      <span className="sheet-item-icon">
                        <IconLayers size={18} />
                      </span>
                      <span className="sheet-item-label">{v.name}</span>
                    </a>
                  );
                })}
              </div>
            </>
          )}
          {sessions.length > 0 && (
            <>
              <div className="sheet-section">Sessions</div>
              <div className="sheet-group">
                {sessions.map((l) => (
                  <a key={l.path} className={`sheet-item${here === l.path.slice(1) ? " on" : ""}`} href={`#${l.path}`} onClick={close}>
                    <span className="sheet-item-icon">{l.icon}</span>
                    <span className="sheet-item-label">{l.label}</span>
                    {!!l.count && <span className="sheet-item-count">{l.count}</span>}
                  </a>
                ))}
              </div>
            </>
          )}
          <div className="more-foot">{footer}</div>
        </>
      )}
    </Sheet>
  );
}

// ---- large titles ----

/** A list's large title, at the top of what scrolls; it moves into the bar as you scroll. */
export function LargeTitle({ title, count, children }: { title: ReactNode; count?: number; children?: ReactNode }) {
  return (
    <div className="m-large">
      <div className="m-large-row">
        <h1>
          {title}
          {count !== undefined && count > 0 && <span className="m-large-count">{count}</span>}
        </h1>
        <button
          type="button"
          className="icon-btn m-search-btn"
          aria-label="Search"
          title="Search"
          onClick={() => window.dispatchEvent(new CustomEvent("wh:open-palette"))}
        >
          <IconSearch size={20} />
        </button>
      </div>
      {children}
    </div>
  );
}

/** Mark each scrolled view, so its bar shows the title and a hairline. */
export function useScrolledViews(on: boolean) {
  useEffect(() => {
    if (!on) return;
    const handle = (e: Event) => {
      const v = e.target as HTMLElement;
      if (v instanceof HTMLElement && v.classList.contains("view")) v.classList.toggle("m-scrolled", v.scrollTop > 34);
    };
    document.addEventListener("scroll", handle, true);
    return () => document.removeEventListener("scroll", handle, true);
  }, [on]);
}

// ---- gestures ----

/** Whether a touch on `el` belongs to something that scrolls or edits sideways. */
function sideways(el: HTMLElement | null, stop: HTMLElement): boolean {
  for (let n = el; n && n !== stop; n = n.parentElement) {
    if (n.matches("textarea, input, select, [contenteditable], .md-tools, .no-swipe")) return true;
    const o = getComputedStyle(n).overflowX;
    if ((o === "auto" || o === "scroll") && n.scrollWidth > n.clientWidth + 1) return true;
  }
  return false;
}

export type SwipeAction = { key: string; label: string; icon?: ReactNode; tone: string; run: () => void };

let openRow: { close: () => void; el: HTMLElement } | null = null;
const ACTION_W = 78;
// A touch anywhere but the open row closes it.
if (typeof document !== "undefined")
  document.addEventListener(
    "touchstart",
    (e) => {
      if (openRow && !openRow.el.contains(e.target as Node)) openRow.close();
    },
    { passive: true, capture: true },
  );

/**
 * A row that swipes, as in Mail: swipe right for `leading`, left for
 * `trailing`. Swipe far enough with `full`, and the first action on that
 * side runs; otherwise the buttons stay open to tap. Long-press runs
 * `onLongPress` (its menu). Touch only; the mouse is as before.
 */
export function SwipeRow({
  leading = [],
  trailing = [],
  fullLeading,
  fullTrailing,
  onLongPress,
  children,
}: {
  leading?: SwipeAction[];
  trailing?: SwipeAction[];
  fullLeading?: boolean;
  fullTrailing?: boolean;
  onLongPress?: () => void;
  children: ReactNode;
}) {
  const root = useRef<HTMLDivElement>(null);
  const front = useRef<HTMLDivElement>(null);
  const suppress = useRef(false);
  const offset = useRef(0);
  const acts = useRef({ leading, trailing, fullLeading, fullTrailing, onLongPress });
  acts.current = { leading, trailing, fullLeading, fullTrailing, onLongPress };

  useEffect(() => {
    const el = root.current;
    const f = front.current;
    if (!el || !f) return;
    let x0 = 0;
    let y0 = 0;
    let t0 = 0;
    let dx = 0;
    let axis: "x" | "y" | null = null;
    let press: number | undefined;
    let pressed = false;
    const set = (x: number, animate: boolean) => {
      f.style.transition = animate ? "transform 0.26s cubic-bezier(0.2, 0.8, 0.2, 1)" : "none";
      f.style.transform = x ? `translateX(${x}px)` : "";
      el.classList.toggle("lead-open", x > 0);
      el.classList.toggle("trail-open", x < 0);
      const w = el.offsetWidth;
      const a = acts.current;
      el.classList.toggle("armed-lead", !!a.fullLeading && x > w * 0.55);
      el.classList.toggle("armed-trail", !!a.fullTrailing && -x > w * 0.55);
      el.style.setProperty("--sw", `${Math.abs(x)}px`);
    };
    const close = () => {
      offset.current = 0;
      set(0, true);
      if (openRow?.el === el) openRow = null;
    };
    const start = (e: TouchEvent) => {
      if (e.touches.length !== 1) return;
      if (openRow && openRow.el !== el) openRow.close();
      x0 = e.touches[0].clientX;
      y0 = e.touches[0].clientY;
      t0 = Date.now();
      dx = 0;
      axis = null;
      pressed = false;
      window.clearTimeout(press);
      if (acts.current.onLongPress && !offset.current)
        press = window.setTimeout(() => {
          press = undefined;
          if (axis) return;
          pressed = true;
          suppress.current = true;
          vibrate(10);
          el.classList.add("pressed");
          window.setTimeout(() => el.classList.remove("pressed"), 220);
          acts.current.onLongPress?.();
        }, 480);
    };
    const move = (e: TouchEvent) => {
      if (e.touches.length !== 1) return;
      const x = e.touches[0].clientX - x0;
      const y = e.touches[0].clientY - y0;
      if (!axis) {
        if (Math.abs(x) < 8 && Math.abs(y) < 8) return;
        window.clearTimeout(press);
        const a = acts.current;
        const can = x > 0 ? a.leading.length > 0 || offset.current < 0 : a.trailing.length > 0 || offset.current > 0;
        axis = Math.abs(x) > Math.abs(y) * 1.2 && can && !sideways(e.target as HTMLElement, el) ? "x" : "y";
        if (axis === "x" && openRow?.el !== el) openRow?.close();
      }
      if (axis !== "x") return;
      e.preventDefault();
      const a = acts.current;
      const w = el.offsetWidth;
      let next = offset.current + x;
      const lead = a.leading.length * ACTION_W;
      const trail = a.trailing.length * ACTION_W;
      // Past the buttons it resists, unless a full swipe can run the action.
      if (next > 0) next = !a.leading.length ? 0 : next > lead && !a.fullLeading ? lead + (next - lead) * 0.25 : Math.min(next, w);
      else next = !a.trailing.length ? 0 : -next > trail && !a.fullTrailing ? -(trail + (-next - trail) * 0.25) : Math.max(next, -w);
      dx = next;
      set(next, false);
    };
    const end = (e: TouchEvent) => {
      window.clearTimeout(press);
      // The finger lifting after a long press isn't a tap on what opened under it.
      if (pressed && e.cancelable) e.preventDefault();
      if (axis !== "x") return;
      suppress.current = true;
      const a = acts.current;
      const w = el.offsetWidth;
      const v = (dx - offset.current) / Math.max(1, Date.now() - t0);
      const fullL = a.fullLeading && a.leading[0] && (dx > w * 0.55 || (v > 1.1 && dx > ACTION_W));
      const fullT = a.fullTrailing && a.trailing[0] && (-dx > w * 0.55 || (v < -1.1 && -dx > ACTION_W));
      if (fullL || fullT) {
        const act = fullL ? a.leading[0] : a.trailing[0];
        set(fullL ? w : -w, true);
        vibrate(12);
        window.setTimeout(() => {
          act.run();
          offset.current = 0;
          set(0, false);
          if (openRow?.el === el) openRow = null;
        }, 240);
        return;
      }
      const lead = a.leading.length * ACTION_W;
      const trail = a.trailing.length * ACTION_W;
      if (dx > lead / 2 && lead) {
        offset.current = lead;
        set(lead, true);
        openRow = { close, el };
      } else if (-dx > trail / 2 && trail) {
        offset.current = -trail;
        set(-trail, true);
        openRow = { close, el };
      } else close();
    };
    el.addEventListener("touchstart", start, { passive: true });
    el.addEventListener("touchmove", move, { passive: false });
    el.addEventListener("touchend", end);
    el.addEventListener("touchcancel", end);
    return () => {
      window.clearTimeout(press);
      el.removeEventListener("touchstart", start);
      el.removeEventListener("touchmove", move);
      el.removeEventListener("touchend", end);
      el.removeEventListener("touchcancel", end);
      if (openRow?.el === el) openRow = null;
    };
  }, []);

  const runAction = (a: SwipeAction) => {
    a.run();
    offset.current = 0;
    if (front.current) {
      front.current.style.transition = "transform 0.26s cubic-bezier(0.2, 0.8, 0.2, 1)";
      front.current.style.transform = "";
    }
    root.current?.classList.remove("lead-open", "trail-open");
    openRow = null;
  };

  return (
    <div
      ref={root}
      className="sw"
      onClickCapture={(e) => {
        // The tap that ends a swipe or a long press, or closes an open row, isn't a click.
        if (suppress.current || offset.current) {
          e.preventDefault();
          e.stopPropagation();
          suppress.current = false;
          if (offset.current && !(e.target as HTMLElement).closest(".sw-act")) openRow?.close();
        }
      }}
      onContextMenu={(e) => {
        // iOS's own long-press menu for links: ours instead.
        if (onLongPress && window.matchMedia("(pointer: coarse)").matches) e.preventDefault();
      }}
    >
      {leading.length > 0 && (
        <div className="sw-side sw-lead">
          {leading.map((a) => (
            <button key={a.key} className={`sw-act tone-${a.tone}`} onClick={() => runAction(a)}>
              {a.icon}
              <span>{a.label}</span>
            </button>
          ))}
        </div>
      )}
      {trailing.length > 0 && (
        <div className="sw-side sw-trail">
          {trailing.map((a) => (
            <button key={a.key} className={`sw-act tone-${a.tone}`} onClick={() => runAction(a)}>
              {a.icon}
              <span>{a.label}</span>
            </button>
          ))}
        </div>
      )}
      <div ref={front} className="sw-front">
        {children}
      </div>
    </div>
  );
}

// ---- the stack: swipe right to go back ----

const EASE = "cubic-bezier(0.2, 0.8, 0.2, 1)";

/** Animate the docket off to the right, then go back to its list. */
export function popBack(top: HTMLElement | null, base: HTMLElement | null, shade: HTMLElement | null, done: () => void) {
  if (!top) return done();
  const t = `transform 0.26s ${EASE}`;
  top.style.transition = t;
  top.style.transform = "translateX(100%)";
  if (base) {
    base.style.transition = t;
    base.style.transform = "translateX(0)";
  }
  if (shade) {
    shade.style.transition = "opacity 0.26s linear";
    shade.style.opacity = "0";
  }
  window.setTimeout(done, 250);
}

/**
 * Swipe right on the docket to go back, as on iOS: it follows your finger,
 * with its list underneath. From the screen's left edge anywhere; elsewhere
 * on the page too, unless the touch is on something that scrolls or edits
 * sideways.
 */
export function useSwipeBack(top: RefObject<HTMLElement | null>, base: RefObject<HTMLElement | null>, shade: RefObject<HTMLElement | null>, active: string | false, onBack: () => void) {
  const back = useRef(onBack);
  back.current = onBack;
  useEffect(() => {
    const el = top.current;
    const b = base.current;
    const s = shade.current;
    // A new docket on the stack: the list goes back under it.
    if (b) {
      b.style.transition = "";
      b.style.transform = "";
    }
    if (!active || !el) return;
    let x0 = 0;
    let y0 = 0;
    let t0 = 0;
    let dx = 0;
    let axis: "x" | "y" | null = null;
    let edge = false;
    let blocked = false;
    const w = () => el.offsetWidth || window.innerWidth;
    const paint = (x: number) => {
      const p = Math.min(1, Math.max(0, x / w()));
      el.style.transform = `translateX(${x}px)`;
      if (b) b.style.transform = `translateX(${-22 * (1 - p)}%)`;
      if (s) s.style.opacity = String(1 - p);
    };
    const start = (e: TouchEvent) => {
      if (e.touches.length !== 1 || document.querySelector(".sheet-backdrop, .modal-backdrop")) {
        blocked = true;
        return;
      }
      x0 = e.touches[0].clientX;
      y0 = e.touches[0].clientY;
      t0 = Date.now();
      dx = 0;
      axis = null;
      edge = x0 < 28;
      blocked = !edge && sideways(e.target as HTMLElement, el);
    };
    const move = (e: TouchEvent) => {
      if (blocked || e.touches.length !== 1) return;
      const x = e.touches[0].clientX - x0;
      const y = e.touches[0].clientY - y0;
      if (!axis) {
        if (Math.abs(x) < 10 && Math.abs(y) < 10) return;
        axis = x > 0 && Math.abs(x) > Math.abs(y) * (edge ? 1 : 1.6) ? "x" : "y";
        if (axis === "x") {
          el.style.transition = "none";
          if (b) b.style.transition = "none";
          if (s) s.style.transition = "none";
        }
      }
      if (axis !== "x") return;
      e.preventDefault();
      dx = Math.max(0, x);
      paint(dx);
    };
    const end = () => {
      if (blocked || axis !== "x") return;
      const v = dx / Math.max(1, Date.now() - t0);
      if (dx > w() * 0.33 || (v > 0.35 && dx > 40)) popBack(el, b, s, () => back.current());
      else {
        const t = `transform 0.24s ${EASE}`;
        el.style.transition = t;
        el.style.transform = "";
        if (b) {
          b.style.transition = t;
          b.style.transform = "";
        }
        if (s) {
          s.style.transition = "opacity 0.24s linear";
          s.style.opacity = "";
        }
      }
    };
    el.addEventListener("touchstart", start, { passive: true });
    el.addEventListener("touchmove", move, { passive: false });
    el.addEventListener("touchend", end);
    el.addEventListener("touchcancel", end);
    return () => {
      el.removeEventListener("touchstart", start);
      el.removeEventListener("touchmove", move);
      el.removeEventListener("touchend", end);
      el.removeEventListener("touchcancel", end);
    };
  }, [top, base, shade, active]);
}

// ---- pull to refresh ----

/**
 * Pull a list down from its top to refresh it. `indicator` is the spinner
 * that shows how far it's pulled.
 */
export function usePullToRefresh(area: RefObject<HTMLElement | null>, indicator: RefObject<HTMLElement | null>, active: boolean, onRefresh: () => Promise<unknown>) {
  const refresh = useRef(onRefresh);
  refresh.current = onRefresh;
  useEffect(() => {
    const el = area.current;
    const ind = indicator.current;
    if (!active || !el || !ind) return;
    const ARM = 64;
    let y0 = 0;
    let x0 = 0;
    let pull = 0;
    let axis: "down" | "no" | null = null;
    let view: HTMLElement | null = null;
    let busy = false;
    const show = (d: number, animate: boolean) => {
      const t = animate ? `transform 0.28s ${EASE}` : "none";
      if (view) {
        view.style.transition = t;
        view.style.transform = d ? `translateY(${d}px)` : "";
      }
      ind.style.transition = animate ? `opacity 0.2s, transform 0.28s ${EASE}` : "none";
      ind.style.opacity = String(Math.min(1, d / ARM));
      ind.style.transform = `translateY(${Math.min(d, ARM) * 0.6}px) rotate(${d * 4}deg)`;
      ind.classList.toggle("armed", d >= ARM);
    };
    const start = (e: TouchEvent) => {
      axis = null;
      pull = 0;
      if (busy || e.touches.length !== 1 || document.querySelector(".sheet-backdrop, .modal-backdrop")) {
        axis = "no";
        return;
      }
      view = (e.target as HTMLElement).closest(".view");
      if (!view || view.scrollTop > 0 || (e.target as HTMLElement).closest("textarea, input")) {
        axis = "no";
        return;
      }
      y0 = e.touches[0].clientY;
      x0 = e.touches[0].clientX;
    };
    const move = (e: TouchEvent) => {
      if (axis === "no" || e.touches.length !== 1) return;
      const y = e.touches[0].clientY - y0;
      const x = e.touches[0].clientX - x0;
      if (!axis) {
        if (Math.abs(y) < 8 && Math.abs(x) < 8) return;
        axis = y > 0 && Math.abs(y) > Math.abs(x) && (view?.scrollTop ?? 1) <= 0 ? "down" : "no";
      }
      if (axis !== "down") return;
      e.preventDefault();
      // It resists more the further it goes.
      pull = Math.min(130, y * 0.5);
      show(pull, false);
    };
    const end = () => {
      if (axis !== "down") return;
      axis = null;
      if (pull < ARM) return show(0, true);
      busy = true;
      vibrate(10);
      ind.classList.add("spinning");
      show(ARM, true);
      const started = Date.now();
      Promise.resolve(refresh.current())
        .catch(() => {})
        .then(() => new Promise((r) => window.setTimeout(r, Math.max(0, 650 - (Date.now() - started)))))
        .then(() => {
          ind.classList.remove("spinning");
          show(0, true);
          busy = false;
        });
    };
    el.addEventListener("touchstart", start, { passive: true });
    el.addEventListener("touchmove", move, { passive: false });
    el.addEventListener("touchend", end);
    el.addEventListener("touchcancel", end);
    return () => {
      el.removeEventListener("touchstart", start);
      el.removeEventListener("touchmove", move);
      el.removeEventListener("touchend", end);
      el.removeEventListener("touchcancel", end);
    };
  }, [area, indicator, active]);
}
