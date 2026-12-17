import "@fontsource-variable/inter";
import { PenDialog } from "./Pen";
import { StrictMode, Suspense, lazy, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { createRoot } from "react-dom/client";
import { connLine, lostRuntimes, orderRuntimes, type Docket, type Flavor } from "./api";
import { DocketScreen } from "./Docket";
import { InboxView } from "./Inbox";
import { DEFAULT_ROUTE, GO_MAP, SNOOZE_STORAGE_KEY, hasUrgent, isNavActive, needsYouCount } from "./keymap";
import { keepOnScreen } from "./viewport";
import { IconActive, IconAgents, IconBuild, IconDisplay, IconDone, IconHook, IconInbox, IconIssue, IconLayers, IconMemory, IconMenu, IconMonitor, IconMoon, IconChart, IconTraffic, IconPlus, IconPR, IconSearch, IconSettings, IconSun, IconTeam, Logo, SessionIcon } from "./icons";
import { TeamView } from "./Team";
import { ReviewsView } from "./Reviews";
import { RecapView } from "./Recap";
import { MemoryView } from "./Memory";
import { TrafficView } from "./Traffic";
import { BuildsView } from "./Builds";
import { EffectsView } from "./EffectViews";
import { useBook } from "./book";
import { runBook } from "./book";
import { effectNeedsAttention } from "./effects";
import { HubProvider, LiveProvider, go, useChanges, useClock, useHub, useRoute, useTheme, type Theme } from "./live";
import { NewDocket, Palette, StartAgent } from "./Palette";
import { PaneProvider } from "./Pane";
import { PushHint, registerWorker } from "./Push";
import { Catch, ToastProvider, typing, usePhone, useToast } from "./ui";
import { MoreSheet, TabBar, nav, popBack, tabs, usePullToRefresh, useScrolledViews, useSwipeBack } from "./mobile";
import { lastList } from "./live";
import { post } from "./api";
import { AgentsView, DocketListView, SavedViewScreen } from "./views";
import { SidebarCustomizeModal, resolveSidebarOrder } from "./Display";
import { landingToPath, loadUiPrefs, matchesSavedView, uiChangedInEvent, useUiPrefsDom } from "./uiPrefs";
import { SettingsView } from "./Settings";
import { HoldDialog, RefusedDialog } from "./Verify";
import { ShareView } from "./Share";
import "./styles/index.css";

// A docket's code changes: its own chunk, with the highlighter, loaded on first open.
const ChangesScreen = lazy(() => import("./Changes"));
const changes = (id: string, embedded = false) => (
  <Catch key={id} what="The changes" reset={id}>
    <Suspense fallback={<div className="view" />}>
      <ChangesScreen id={id} embedded={embedded} />
    </Suspense>
  </Catch>
);

const isOpen = (d: Docket) => d.status === "todo" || d.status === "in_progress";
const FILTERS = {
  active: isOpen,
  all: () => true,
  done: (d: Docket) => d.status === "done" || d.status === "dropped",
};

/** Hooks off: dockets are named after panes. One line, and a click copies the fix. */
function HooksHint() {
  const toast = useToast();
  return (
    <button
      className="hint"
      title="Claude Code's hooks are off, so dockets are named after their panes and turns carry no message. Click to copy the command that turns them on."
      onClick={() => {
        navigator.clipboard?.writeText("wh hooks install");
        toast("Copied “wh hooks install”. Run it in a terminal, then restart your agents.");
      }}
    >
      <IconHook size={14} />
      <span className="hint-title">Hooks off</span>
      <span className="spacer" />
      <span className="hint-action">Turn on</span>
    </button>
  );
}

/** Linear isn't connected: one line, and a click copies the setup command. */
function LinearHint() {
  const toast = useToast();
  return (
    <button
      className="hint"
      title="Connect Linear to start dockets from issues and link issues to dockets. Click to copy the command."
      onClick={() => {
        navigator.clipboard?.writeText("wh setup-linear");
        toast("Copied “wh setup-linear”. Run it in a terminal, paste a Linear API key, then restart the hub.");
      }}
    >
      <IconIssue size={14} />
      <span className="hint-title">Linear off</span>
      <span className="spacer" />
      <span className="hint-action">Connect</span>
    </button>
  );
}

function ThemeSwitch() {
  const [theme, setTheme] = useTheme();
  const opts: { t: Theme; label: string; icon: React.ReactNode }[] = [
    { t: "system", label: "System", icon: <IconMonitor size={14} /> },
    { t: "light", label: "Light", icon: <IconSun size={14} /> },
    { t: "dark", label: "Dark", icon: <IconMoon size={14} /> },
  ];
  return (
    <div className="theme-seg" role="radiogroup" aria-label="Theme">
      {opts.map((o) => (
        <button key={o.t} className={theme === o.t ? "on" : ""} title={o.t === "system" ? "System: follow macOS" : o.label} role="radio" aria-checked={theme === o.t} onClick={() => setTheme(o.t)}>
          {o.icon}
        </button>
      ))}
    </div>
  );
}

/** The list (or other) view a route shows; a docket's is in `DocketScreen`. */
function RouteView({ route }: { route: string[] }) {
  const page = route[0] || "inbox";
  if (page === "inbox") return <InboxView />;
  if (page === "agents") return <AgentsView />;
  if (page === "reviews") return <ReviewsView />;
  if (page === "recap") return <RecapView />;
  if (page === "memory") return <MemoryView route={route} />;
  if (page === "traffic") return <TrafficView />;
  if (page === "builds") return <BuildsView />;
  if (page === "effects") return <EffectsView initialId={route[1]} />;
  if (page === "team") return <TeamView />;
  if (page === "settings") return <SettingsView section={route[1]} target={route[2]} />;
  if (page === "share") return <ShareView staged={route[1]} />;
  if (page === "saved" && route[1]) return <SavedViewScreen id={route[1]} />;
  if (page === "session" && route[1]) {
    const s = route[1];
    return (
      <DocketListView
        key={`s-${s}`}
        path={`/session/${s}`}
        title={s}
        icon={<SessionIcon name={s} />}
        filter={(d) => isOpen(d) && d.agent?.rex_session === s}
        defaultGroup="attention"
        empty="No open dockets in this session."
      />
    );
  }
  const v = (route[1] as keyof typeof FILTERS) || "active";
  const meta = {
    active: { title: "Active", icon: <IconActive size={15} />, group: "attention" as const, empty: "No open dockets. Start an agent in Rex or Herdr, or press C." },
    all: { title: "All dockets", icon: <IconLayers size={15} />, group: "status" as const, empty: "No dockets yet." },
    done: { title: "Done", icon: <IconDone size={15} />, group: "status" as const, empty: "Nothing done yet." },
  }[v] ?? { title: "Active", icon: <IconActive size={15} />, group: "attention" as const, empty: "" };
  return <DocketListView key={v} path={`/view/${v}`} title={meta.title} icon={meta.icon} filter={FILTERS[v] ?? FILTERS.active} defaultGroup={meta.group} empty={meta.empty} />;
}

const routeOf = (path: string) =>
  decodeURIComponent(path.replace(/^#?\/?/, ""))
    .split("/")
    .filter(Boolean);

/** The tab's icon: the wheel, in the flavor's color. */
const favicon = (color: string) =>
  `data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 32 32'><circle cx='16' cy='16' r='11' fill='none' stroke='${color}' stroke-width='3'/><circle cx='16' cy='16' r='3' fill='${color}'/></svg>`;

/** DEV, as a nightly build marks itself, with the build it is. */
function FlavorBadge({ flavor }: { flavor: Flavor }) {
  return (
    <span className="flavor-badge" title={`Wheelhouse ${flavor.name === "dev" ? "Dev" : flavor.name}: ${flavor.branch} at ${flavor.commit.slice(0, 7)}. A copy of your dockets, with nothing live.`}>
      {flavor.name.toUpperCase()}
    </span>
  );
}

function EffectsNavItem({ active, fallbackCount }: { active: boolean; fallbackCount: number }) {
  useBook();
  const effectsList = runBook.effects() ?? [];
  const count = effectsList.filter((e) => effectNeedsAttention(e, effectsList)).length || fallbackCount;
  return (
    <a className={`nav-item${active ? " on" : ""}`} href="#/effects">
      <IconPR size={15} />
      <span className="nav-label">Effects</span>
      {count > 0 && <span className="nav-count alert">{count}</span>}
    </a>
  );
}

function App() {
  const hub = useHub();
  // Ages ("4m") move on: the app renders again on the clock (what skips renders reads it itself).
  const clock = useClock();
  const route = useRoute();
  const [palette, setPalette] = useState(false);
  const [creating, setCreating] = useState<false | "blank" | "linear" | "agent" | "call">(false);
  const [drawer, setDrawer] = useState(false);
  const [more, setMore] = useState(false);
  const [customizeOpen, setCustomizeOpen] = useState(false);
  const [snoozeTick, setSnoozeTick] = useState(0);
  const phone = usePhone();
  const prefs = useUiPrefsDom(phone);
  useChanges((c) => {
    if (c.all || c.refresh || (c.types.has("settings") && uiChangedInEvent(c.settingsChanged))) {
      void loadUiPrefs();
    }
  });
  const landingPath = landingToPath(phone ? prefs.phone.landing : prefs.desktop.landing);
  const effectiveRoute = route.length > 0 ? route : routeOf(landingPath);
  const page = effectiveRoute[0] || "inbox";

  const needsCount = useMemo(() => needsYouCount(hub.state), [hub.state, snoozeTick, clock]);
  const urgentAlert = useMemo(() => hasUrgent(hub.state), [hub.state, snoozeTick, clock]);
  const reviewAlerts = (hub.state?.review?.prs ?? []).filter((p) => p.attention).length;
  const buildAlerts = (hub.state?.build?.tasks ?? []).filter((t) => t.attention).length;
  const buildCount = (hub.state?.build?.tasks ?? []).filter((t) => t.state === "queued" || t.state === "active").length;
  const reviewCount = (hub.state?.review?.prs ?? []).filter((p) => p.state === "queued" || p.state === "reviewing").length;
  const effectFallbackAlerts = (hub.state?.attention ?? []).filter((a) => a.kind === "effect").length;
  const flavor = hub.state?.flavor ?? null;
  const name = flavor ? `Wheelhouse ${flavor.name === "dev" ? "Dev" : flavor.name}` : "Wheelhouse";
  const hasTeamRef = useRef(false);
  hasTeamRef.current = !!hub.state?.team?.workspace;
  // A second hub's web app wears its flavor: the brand in blue, a DEV badge, its name.
  useEffect(() => {
    const root = document.documentElement;
    if (flavor) root.dataset.flavor = flavor.name;
    else delete root.dataset.flavor;
    const icon = document.querySelector<HTMLLinkElement>("link[rel=icon]");
    if (icon) icon.href = favicon(flavor ? "%232f7dff" : "%23f6821f");
  }, [flavor?.name]);
  useEffect(() => {
    document.title = needsCount > 0 ? `(${needsCount}) ${name}` : name;
    // The installed app's Dock or Home Screen badge: exact same "needs you" count.
    const nav = navigator as Navigator & { setAppBadge?: (n?: number) => Promise<void>; clearAppBadge?: () => Promise<void> };
    if (needsCount > 0) nav.setAppBadge?.(needsCount).catch(() => {});
    else nav.clearAppBadge?.().catch(() => {});
  }, [needsCount, name]);
  useEffect(() => {
    const onOpen = () => setPalette(true);
    const onSnooze = () => setSnoozeTick((n) => n + 1);
    const onStorage = (e: StorageEvent) => {
      if (e.key === SNOOZE_STORAGE_KEY || e.key === null) onSnooze();
    };
    window.addEventListener("wh:open-palette", onOpen);
    window.addEventListener("wh:snooze-changed", onSnooze);
    window.addEventListener("storage", onStorage);
    return () => {
      window.removeEventListener("wh:open-palette", onOpen);
      window.removeEventListener("wh:snooze-changed", onSnooze);
      window.removeEventListener("storage", onStorage);
    };
  }, []);
  useEffect(() => (setDrawer(false), setMore(false)), [route.join("/")]);
  // Where a docket goes back to: the view it was opened from, whichever.
  useEffect(() => {
    if (page === "d") return;
    const path = effectiveRoute.length ? `/${effectiveRoute.map(encodeURIComponent).join("/")}` : landingPath;
    const titles: Record<string, string> = { share: "Share", inbox: "Inbox", reviews: "Reviews", builds: "Builds", effects: "Effects", recap: "Recap", memory: "Memory", agents: "Agents", traffic: "Traffic", team: "Team", settings: "Settings" };
    const views: Record<string, string> = { active: "Active", all: "All dockets", done: "Done" };
    const title =
      page === "session"
        ? effectiveRoute[1]
        : page === "saved"
          ? (prefs.views.find((v) => v.id === effectiveRoute[1])?.name ?? effectiveRoute[1])
          : page === "view"
            ? views[effectiveRoute[1] || "active"]
            : titles[page];
    if (!title) return;
    if (lastList.path !== path) lastList.ids = [];
    lastList.path = path === "/" ? landingPath : path;
    lastList.title = title;
  }, [effectiveRoute.join("/"), landingPath, prefs.views]);

  // Global keys: ⌘K or / for the palette, ⌘, for Settings, C to create, G then a letter to go.
  const pending = useRef<number | null>(null);
  useEffect(() => {
    const on = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        setPalette((p) => !p);
        return;
      }
      if ((e.metaKey || e.ctrlKey) && !e.shiftKey && !e.altKey && e.key === ",") {
        e.preventDefault();
        setPalette(false);
        go("/settings");
        return;
      }
      if (typing(e) || e.metaKey || e.ctrlKey || e.altKey || document.querySelector(".modal-backdrop, .menu")) return;
      if (pending.current) {
        window.clearTimeout(pending.current);
        pending.current = null;
        const dest = GO_MAP[e.key];
        if (dest && (dest !== "/team" || hasTeamRef.current)) {
          e.preventDefault();
          go(dest);
        }
        return;
      }
      if (e.key === "g") pending.current = window.setTimeout(() => (pending.current = null), 900);
      else if (e.key === "/") (e.preventDefault(), setPalette(true));
      else if (e.key === "c") (e.preventDefault(), setCreating("blank"));
    };
    window.addEventListener("keydown", on);
    return () => window.removeEventListener("keydown", on);
  }, []);

  const context = page === "d" && effectiveRoute[1] ? hub.byId.get(effectiveRoute[1]) : undefined;
  const closePalette = useCallback(() => setPalette(false), []);
  const openNew = useCallback(() => setCreating("blank"), []);
  const openNewLinear = useCallback(() => setCreating("linear"), []);
  const openNewAgent = useCallback(() => setCreating("agent"), []);
  const openNewCall = useCallback(() => setCreating("call"), []);

  const sessions = useMemo(() => {
    const m = new Map<string, number>();
    for (const d of hub.state?.dockets ?? []) if (isOpen(d) && d.agent?.rex_session) m.set(d.agent.rex_session, (m.get(d.agent.rex_session) ?? 0) + 1);
    return [...m.entries()].sort((a, b) => a[0].localeCompare(b[0]));
  }, [hub.state]);
  const desktopSessions = useMemo(() => {
    const hidden = new Set(prefs.desktop.hidden_sessions);
    const pinIdx = new Map(prefs.desktop.pinned_sessions.map((s, i) => [s, i]));
    return sessions
      .filter(([s]) => !hidden.has(s))
      .sort((a, b) => {
        const pa = pinIdx.has(a[0]) ? pinIdx.get(a[0])! : Number.POSITIVE_INFINITY;
        const pb = pinIdx.has(b[0]) ? pinIdx.get(b[0])! : Number.POSITIVE_INFINITY;
        if (pa !== pb) return pa - pb;
        return a[0].localeCompare(b[0]);
      });
  }, [sessions, prefs.desktop.pinned_sessions, prefs.desktop.hidden_sessions]);
  const pinnedViews = useMemo(() => {
    const byId = new Map(prefs.views.map((v) => [v.id, v]));
    return prefs.desktop.pinned_views
      .map((id) => byId.get(id))
      .filter((v): v is NonNullable<typeof v> => !!v);
  }, [prefs.views, prefs.desktop.pinned_views]);
  const orderedNavIds = useMemo(() => resolveSidebarOrder(prefs.desktop.sidebar_order), [prefs.desktop.sidebar_order]);
  const hiddenNavSet = useMemo(() => new Set(prefs.desktop.sidebar_hidden), [prefs.desktop.sidebar_hidden]);
  const counts = useMemo(() => {
    const ds = hub.state?.dockets ?? [];
    return { active: ds.filter(isOpen).length, agents: hub.state?.agents.length ?? 0 };
  }, [hub.state]);

  const here = effectiveRoute.join("/");
  const item = (path: string, label: string, icon: React.ReactNode, count?: number, alert?: boolean) => (
    <a key={path} className={`nav-item${isNavActive(path, here) ? " on" : ""}`} href={`#${path}`}>
      {icon}
      <span className="nav-label">{label}</span>
      {!!count && <span className={`nav-count${alert ? " alert" : ""}`}>{count}</span>}
    </a>
  );

  const docket = page === "d" && effectiveRoute[1] ? effectiveRoute[1] : null;
  const onDocket = docket ? (effectiveRoute[2] === "changes" ? changes(docket) : <DocketScreen key={docket} id={docket} />) : null;
  const main = onDocket ?? <RouteView route={effectiveRoute} />;
  // A flavored hub (Wheelhouse Dev) has the runtimes, Linear, hooks and push
  // off on purpose: no hints to turn them on, and a calm line instead of an error.
  const conn = hub.state ? connLine(hub.state) : null;
  const lost = hub.state && !flavor ? lostRuntimes(hub.state) : [];
  const connectedTitles = hub.state?.runtimes ? orderRuntimes(hub.state.runtimes).filter((r) => r.connected).map((r) => r.title) : [];
  const baseConn =
    lost.length > 0 && connectedTitles.length > 0
      ? { ok: true, warn: false, text: connectedTitles.length > 1 ? connectedTitles.join(" · ") : `Following ${connectedTitles[0]}`, title: `Following ${connectedTitles.join(" and ")}` }
      : conn;
  const foot = (
    <>
      {hub.state && !hub.state.hooks && !flavor && <HooksHint />}
      {hub.state && !hub.state.linear && !flavor && <LinearHint />}
      {!flavor && <PushHint />}
      {lost.map((r) => (
        <button key={r.name} className="conn-warn-row" title={`${r.detail} (open Settings › Runtime)`} onClick={() => go("/settings/runtimes")}>
          <span className="conn-dot warn" />
          <span className="conn-text">{r.text}</span>
        </button>
      ))}
      <div className="conn">
        {flavor ? (
          <>
            <span className="conn-dot flavor" />
            <span className="conn-text" title={`${name}: a copy of your dockets, built from ${flavor.branch} at ${flavor.commit.slice(0, 7)}. Rex, GitHub, Linear and notifications are off.`}>
              Nothing live
            </span>
            <span className="spacer" />
          </>
        ) : lost.length > 0 && connectedTitles.length === 0 ? (
          <span className="spacer" />
        ) : (
          <button
            className={`conn-link${baseConn?.warn ? " warn" : ""}`}
            title={baseConn?.title ?? "Open Settings › Runtime"}
            onClick={() => go("/settings/runtimes")}
          >
            <span className={`conn-dot ${baseConn ? (baseConn.ok ? "on" : baseConn.warn ? "warn" : "off") : ""}`} />
            <span className="conn-text">{baseConn ? baseConn.text : hub.error ? "Hub unreachable" : "Connecting…"}</span>
          </button>
        )}
        <ThemeSwitch />
      </div>
    </>
  );
  const closeDialog = useCallback(() => hub.setDialog(null), [hub.setDialog]);
  const overlays = (
    <>
      {palette && <Palette onClose={closePalette} onNew={openNew} onNewLinear={openNewLinear} onNewAgent={openNewAgent} onNewCall={openNewCall} context={context} />}
      {creating && <NewDocket linear={creating === "linear"} agent={creating === "agent"} call={creating === "call"} docket={context?.id} onClose={() => setCreating(false)} />}
      {hub.dialog?.kind === "refused" && <RefusedDialog key={hub.dialog.id} id={hub.dialog.id} onClose={closeDialog} />}
      {hub.dialog?.kind === "pen" && <PenDialog key={hub.dialog.id} id={hub.dialog.id} to={hub.dialog.to} agents={hub.dialog.agents} onClose={closeDialog} />}
      {hub.dialog?.kind === "hold" && <HoldDialog key={hub.dialog.id} id={hub.dialog.id} onClose={closeDialog} />}
      {hub.dialog?.kind === "agent" && <StartAgent key={`${hub.dialog.id}:${hub.dialog.prompt ?? ""}`} id={hub.dialog.id} prompt={hub.dialog.prompt} onClose={closeDialog} />}
      {customizeOpen && <SidebarCustomizeModal onClose={() => setCustomizeOpen(false)} />}
    </>
  );

  if (phone)
    return (
      <PhoneApp
        route={effectiveRoute}
        docket={docket}
        here={here}
        tabItems={tabs({ inbox: needsCount, urgent: urgentAlert, reviews: reviewAlerts || reviewCount, reviewAlerts: reviewAlerts > 0, builds: buildAlerts || buildCount, buildAlerts: buildAlerts > 0, active: counts.active })}
        more={more}
        setMore={setMore}
        sessions={sessions}
        agents={counts.agents}
        foot={foot}
        onSearch={() => setPalette(true)}
        onNew={() => setCreating("blank")}
        overlays={overlays}
      />
    );

  const renderPrimaryNav = (id: string) => {
    switch (id) {
      case "inbox":
        return item("/inbox", "Inbox", <IconInbox size={15} />, needsCount, urgentAlert);
      case "reviews":
        return item("/reviews", "Reviews", <IconPR size={15} />, reviewAlerts || reviewCount, reviewAlerts > 0);
      case "builds":
        return item("/builds", "Builds", <IconBuild size={15} />, buildAlerts || buildCount, buildAlerts > 0);
      case "active":
        return item("/view/active", "Active", <IconActive size={15} />, counts.active);
      case "all":
        return item("/view/all", "All dockets", <IconLayers size={15} />);
      case "done":
        return item("/view/done", "Done", <IconDone size={15} />);
      case "agents":
        return item("/agents", "Agents", <IconAgents size={15} />, counts.agents);
      case "traffic":
        return item("/traffic", "Traffic", <IconTraffic size={15} />);
      case "team":
        return hub.state?.team?.workspace
          ? item("/team", hub.state.team.workspace.name, <IconTeam size={15} />, hub.state.team.dockets?.length, !hub.state.team.online || (hub.state.team.outbox ?? []).some((o) => o.status !== "queued"))
          : null;
      case "memory":
        return item("/memory", "Memory", <IconMemory size={15} />);
      case "recap":
        return item("/recap", "Recap", <IconChart size={15} />);
      default:
        return null;
    }
  };
  const pinnedSessionSet = new Set(prefs.desktop.pinned_sessions);

  return (
    <div className={`app${drawer ? " nav-open" : ""}`}>
      <aside className="sidebar">
        <div className="side-top">
          <a className="workspace" href={`#${landingPath || DEFAULT_ROUTE}`}>
            <span className="ws-logo">
              <Logo size={14} />
            </span>
            <span className="ws-name">Wheelhouse</span>
            {flavor && <FlavorBadge flavor={flavor} />}
          </a>
          <span className="spacer" />
          <button className="icon-btn" title="Search (⌘K)" onClick={() => setPalette(true)}>
            <IconSearch size={15} />
          </button>
          <button className="icon-btn new-btn" title="New docket (C)" onClick={() => setCreating("blank")}>
            <IconPlus size={15} />
          </button>
        </div>
        <nav className="nav">
          {orderedNavIds.filter((id) => !hiddenNavSet.has(id)).map((id) => renderPrimaryNav(id))}
          <EffectsNavItem active={here === "effects" || here.startsWith("effects/")} fallbackCount={effectFallbackAlerts} />
        </nav>
        {pinnedViews.length > 0 && (
          <>
            <div className="nav-section">Views</div>
            <nav className="nav">
              {pinnedViews.map((v) => {
                const count = (hub.state?.dockets ?? []).filter((d) => matchesSavedView(d, v, hub.state)).length;
                return (
                  <a key={v.id} className={`nav-item${here === `saved/${v.id}` ? " on" : ""}`} href={`#/saved/${encodeURIComponent(v.id)}`}>
                    <IconLayers size={14} />
                    <span className="nav-label">{v.name}</span>
                    {count > 0 && <span className="nav-count">{count}</span>}
                  </a>
                );
              })}
            </nav>
          </>
        )}
        {desktopSessions.length > 0 && (
          <>
            <div className="nav-section">Sessions</div>
            <nav className="nav">
              {desktopSessions.map(([s, n]) => (
                <a key={s} className={`nav-item${here === `session/${s}` ? " on" : ""}`} href={`#/session/${encodeURIComponent(s)}`}>
                  <SessionIcon name={s} />
                  <span className="nav-label">{s}</span>
                  {pinnedSessionSet.has(s) && <span className="nav-pin-dot" title="Pinned session" />}
                  <span className="nav-count">{n}</span>
                </a>
              ))}
            </nav>
          </>
        )}
        <span className="spacer-v" />
        <nav className="nav nav-foot">
          <button type="button" className="nav-item" onClick={() => setCustomizeOpen(true)}>
            <IconDisplay size={15} />
            <span className="nav-label">Customize</span>
          </button>
          {item("/settings", "Settings", <IconSettings size={15} />)}
        </nav>
        <div className="side-foot">{foot}</div>
      </aside>
      <div className="scrim" onClick={() => setDrawer(false)} />
      <main className="main">
        <button className="icon-btn nav-toggle" onClick={() => setDrawer(true)} aria-label="Menu">
          <IconMenu size={16} />
        </button>
        {main}
      </main>
      {overlays}
    </div>
  );
}

/**
 * The phone: a tab bar, and a stack. The list stays mounted under a docket
 * (so going back is instant and keeps your place); the docket slides on,
 * and a swipe right takes it off.
 */
function PhoneApp({
  route,
  docket,
  here,
  tabItems,
  more,
  setMore,
  sessions,
  agents,
  foot,
  onSearch,
  onNew,
  overlays,
}: {
  route: string[];
  docket: string | null;
  here: string;
  tabItems: ReturnType<typeof tabs>;
  more: boolean;
  setMore: (b: boolean) => void;
  sessions: [string, number][];
  agents: number;
  foot: React.ReactNode;
  onSearch: () => void;
  onNew: () => void;
  overlays: React.ReactNode;
}) {
  const base = useRef<HTMLDivElement>(null);
  const top = useRef<HTMLDivElement>(null);
  const shade = useRef<HTMLDivElement>(null);
  const ptr = useRef<HTMLDivElement>(null);
  const back = useCallback(() => go(lastList.path), []);
  useEffect(() => {
    nav.back = () => popBack(top.current, base.current, shade.current, back);
    return () => {
      nav.back = back;
    };
  }, [back]);
  useSwipeBack(top, base, shade, docket ?? false, back);
  useScrolledViews(true);
  // The app stays on what's visible of the screen (viewport.ts).
  useEffect(() => keepOnScreen(), []);
  const page = route[0] || "inbox";
  const workspace = useHub().state?.team?.workspace;
  usePullToRefresh(base, ptr, !docket, () => {
    window.dispatchEvent(new Event("wh:refresh"));
    return page === "reviews"
      ? post("/api/review/check", {}).catch(() => {})
      : page === "effects"
        ? runBook.readEffects().catch(() => {})
        : Promise.resolve();
  });
  // Under a docket, the list it came from.
  const under = docket ? routeOf(lastList.path) : route;
  return (
    <div className={`app phone${docket ? " pushed" : ""}`}>
      <main className="main m-main">
        <div ref={base} className={`m-base${docket ? " covered" : ""}`} aria-hidden={docket ? true : undefined}>
          <RouteView route={under} />
        </div>
        <div ref={ptr} className="ptr" aria-hidden="true">
          <span className="ptr-spin" />
        </div>
        {docket && (
          <>
            <div ref={shade} className="m-shade" />
            <div ref={top} className="m-top" key={docket}>
              {route[2] === "changes" ? changes(docket) : <DocketScreen key={docket} id={docket} />}
            </div>
          </>
        )}
      </main>
      {!docket && <TabBar here={here} items={tabItems} onMore={() => setMore(true)} />}
      {more && (
        <MoreSheet
          here={here}
          onClose={() => setMore(false)}
          actions={[
            { key: "search", label: "Search", icon: <IconSearch size={18} />, run: onSearch },
            { key: "new", label: "New docket", icon: <IconPlus size={18} />, run: onNew },
          ]}
          links={[
            { path: "/view/all", label: "All dockets", icon: <IconLayers size={18} /> },
            { path: "/view/done", label: "Done", icon: <IconDone size={18} /> },
            { path: "/agents", label: "Agents", icon: <IconAgents size={18} />, count: agents },
            { path: "/traffic", label: "Traffic", icon: <IconTraffic size={18} /> },
            ...(workspace ? [{ path: "/team", label: workspace.name, icon: <IconTeam size={18} /> }] : []),
            { path: "/memory", label: "Memory", icon: <IconMemory size={18} /> },
            { path: "/recap", label: "Recap", icon: <IconChart size={18} /> },
            { path: "/settings", label: "Settings", icon: <IconSettings size={18} /> },
          ]}
          sessions={sessions.map(([s, n]) => ({ path: `/session/${encodeURIComponent(s)}`, label: s, icon: <SessionIcon name={s} size={18} />, count: n }))}
          footer={foot}
        />
      )}
      {overlays}
    </div>
  );
}

/** The Mac app's web view: one docket's changes, with no app around them
 * (`/?theme=dark#/embed/changes/D-12`). Its theme is the app's, not this
 * browser's choice, and isn't kept. */
function Embedded({ route }: { route: string[] }) {
  return route[1] === "changes" && route[2] ? <div className="embed">{changes(route[2], true)}</div> : <div className="view-empty">Nothing to show here.</div>;
}
const embedRoute = routeOf(window.location.hash);
const embedded = embedRoute[0] === "embed";
if (embedded) {
  const t = new URLSearchParams(window.location.search).get("theme");
  if (t === "light" || t === "dark") document.documentElement.dataset.mode = t;
  else delete document.documentElement.dataset.mode;
  document.documentElement.classList.add("embedded");
} else registerWorker();

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <ToastProvider>
      <LiveProvider>
        <HubProvider>
          <PaneProvider>
            {embedded ? <Embedded route={embedRoute} /> : <App />}
          </PaneProvider>
        </HubProvider>
      </LiveProvider>
    </ToastProvider>
  </StrictMode>,
);
