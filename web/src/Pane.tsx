import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import {
  agentsOn,
  appName,
  effectiveLive,
  openLabel,
  paneRuntime,
  runtimeOf,
  runtimeTitle,
  staleBadge,
  staleReason,
  type Live,
} from "./api";
import { focusBinding } from "./bindings";
import { fetchV1 } from "./book";
import { macName, penAway } from "./fleet";
import {
  AppAvatar,
  IconBack,
  IconChevronDown,
  IconExpand,
  IconExternal,
  IconTerminal,
  IconX,
  LiveIcon,
  liveWord,
} from "./icons";
import { go, useHub } from "./live";
import { AgentTerminal } from "./Terminal";
import {
  clampDrawerHeight,
  loadTermPrefs,
  saveTermPrefs,
  type TermPrefs,
} from "./terminal-data";
import { usePhone, useToast } from "./ui";

/** Whether this page is open on the Mac the hub (and Rex) runs on. */
export const onThisMac = () =>
  ["localhost", "127.0.0.1", "[::1]"].includes(window.location.hostname);

/** Whether "Open in Rex" is for a docket here: on the Mac, and not another Mac's docket. */
export const focusHere = (
  d?: { writer?: string | null; written_here?: boolean } | null,
) => onThisMac() && !penAway(d ?? {});

type PaneCtx = {
  view: (id: string, block?: string) => void;
  act: (id: string, block?: string) => void;
  close: () => void;
  isOpen: boolean;
  prefs: TermPrefs;
  setPrefs: (patch: Partial<TermPrefs>) => void;
};

const Ctx = createContext<PaneCtx>({
  view: () => {},
  act: () => {},
  close: () => {},
  isOpen: false,
  prefs: loadTermPrefs(),
  setPrefs: () => {},
});

/** Opens the Ghostty terminal drawer (bottom panel on desktop, clean full-screen on phone). */
export function PaneProvider({ children }: { children: ReactNode }) {
  const hub = useHub();
  const [prefs, setPrefsState] = useState<TermPrefs>(() => loadTermPrefs());
  const [target, setTarget] = useState<{ id: string; block?: string } | null>(null);

  const setPrefs = useCallback((patch: Partial<TermPrefs>) => {
    setPrefsState((prev) => {
      const next: TermPrefs = {
        ...prev,
        ...patch,
        drawerHeight:
          patch.drawerHeight !== undefined
            ? clampDrawerHeight(patch.drawerHeight, typeof window !== "undefined" ? window.innerHeight : undefined)
            : prev.drawerHeight,
      };
      saveTermPrefs(next);
      return next;
    });
  }, []);

  const view = useCallback((id: string, block?: string) => setTarget({ id, block }), []);

  const act = useCallback(
    (id: string, block?: string) =>
      focusHere(hub.byId.get(id)) ? hub.openInRex(id, block) : setTarget({ id, block }),
    [hub],
  );

  const close = useCallback(() => setTarget(null), []);

  const ctx = useMemo<PaneCtx>(
    () => ({ view, act, close, isOpen: !!target, prefs, setPrefs }),
    [view, act, close, target, prefs, setPrefs],
  );

  return (
    <Ctx.Provider value={ctx}>
      {children}
      {target && (
        <TerminalDrawer
          id={target.id}
          block={target.block}
          onSwitch={view}
          onClose={close}
          prefs={prefs}
          onPrefs={setPrefs}
        />
      )}
    </Ctx.Provider>
  );
}

export const usePane = () => useContext(Ctx);

/** Quiet stale badge on a pane whose runtime is lost. */
export function StaleChip({ live }: { live?: Live | null }) {
  const hub = useHub();
  const badge = staleBadge(live);
  if (!badge) return null;
  return (
    <span className="stale-chip" title={staleReason(hub.state, live) ?? undefined}>
      {badge}
    </span>
  );
}

/** Which Mac an item is on, when it's another Mac's: a quiet neutral chip. */
export function NodeChip({ node }: { node?: string | null }) {
  if (!node) return null;
  return (
    <span className="node-chip" title={`On ${macName(node)}`}>
      {macName(node)}
    </span>
  );
}

/** The pane button: Terminal drawer (and Open in Rex icon on this Mac, or Focus for remote workers). */
export function PaneButton({
  id,
  block,
  small,
  label,
  live,
}: {
  id: string;
  block?: string;
  small?: boolean;
  label?: string;
  live?: Live | null;
}) {
  const hub = useHub();
  const pane = usePane();
  const toast = useToast();
  const cls = small ? "btn btn-small" : "btn";
  const d = hub.byId.get(id);
  const l =
    live ??
    (block ? agentsOn(d).find((a) => a.block === block)?.live : effectiveLive(d)) ??
    null;
  const isRemote = !!(l && "remote" in l && l.remote);
  const remoteBinding = isRemote ? l.binding || block || l.block : null;
  const workerName = isRemote ? l.worker || "worker" : null;
  const reason = staleReason(hub.state, l);
  const rt = isRemote ? "Rex" : block ? runtimeTitle(runtimeOf(block)) : paneRuntime(d);
  if (isRemote && remoteBinding) {
    return (
      <span className="btn-pair">
        <button
          className={cls}
          disabled={!!reason}
          onClick={() => !reason && pane.view(id, remoteBinding)}
          title={reason ?? `Open ${workerName}'s terminal`}
        >
          <IconTerminal size={small ? 13 : 14} /> {label || "Terminal"}
        </button>
        <button
          className={`${cls} btn-icon`}
          disabled={!!reason}
          onClick={() => {
            if (reason) return;
            void focusBinding(fetchV1, remoteBinding).then((r) => {
              if (r.ok) toast(`Focused pane on ${workerName}`);
              else toast(r.error, "error");
            });
          }}
          title={reason ?? `Focus pane in Rex on ${workerName}`}
        >
          <IconExternal size={small ? 13 : 14} />
        </button>
      </span>
    );
  }
  if (!focusHere(d))
    return (
      <button
        className={cls}
        disabled={!!reason}
        onClick={() => !reason && pane.view(id, block)}
        title={reason ?? "Open the live agent terminal"}
      >
        <IconTerminal size={small ? 13 : 14} />{" "}
        {label ? label.replace(/in Rex$/, "").trim() || "Terminal" : "Terminal"}
      </button>
    );
  return (
    <span className="btn-pair">
      <button
        className={cls}
        disabled={!!reason}
        onClick={() => !reason && pane.view(id, block)}
        title={reason ?? "Open the Ghostty terminal drawer"}
      >
        <IconTerminal size={small ? 13 : 14} /> {label || "Terminal"}
      </button>
      <button
        className={`${cls} btn-icon`}
        disabled={!!reason}
        onClick={() => !reason && hub.openInRex(id, block)}
        title={reason ?? `Bring the pane to the front in ${rt} (O)`}
        aria-label={openLabel(d, block)}
      >
        <IconExternal size={small ? 13 : 14} />
      </button>
    </span>
  );
}

/** Approve and Deny for a permission prompt Wheelhouse can answer. */
export function AnswerButtons({
  d,
  live,
  small,
}: {
  d: import("./api").Docket;
  live?: Live | null;
  small?: boolean;
}) {
  const hub = useHub();
  const [busy, setBusy] = useState<"approve" | "deny" | null>(null);
  const l = live ?? d.live;
  if (!l?.answerable) return null;
  const reason = staleReason(hub.state, l);
  const goAct = (approve: boolean) => (e: React.MouseEvent) => {
    e.preventDefault();
    e.stopPropagation();
    if (busy || reason) return;
    setBusy(approve ? "approve" : "deny");
    hub.answer(d, approve, l).finally(() => setBusy(null));
  };
  const cls = small ? "btn btn-small" : "btn";
  return (
    <span className="btn-pair answer">
      <button
        className={`${cls} btn-approve`}
        disabled={!!busy || !!reason}
        onClick={goAct(true)}
        title={reason ?? `Approve: ${l.msg ?? ""}`}
      >
        {busy === "approve" ? "Approving…" : "Approve"}
      </button>
      <button
        className={cls}
        disabled={!!busy || !!reason}
        onClick={goAct(false)}
        title={reason ?? "Deny (Esc in the pane)"}
      >
        {busy === "deny" ? "Denying…" : "Deny"}
      </button>
    </span>
  );
}

// ---- Desktop Bottom Drawer / Mobile Full-Screen Terminal -------------------

function TerminalDrawer({
  id,
  block,
  onSwitch,
  onClose,
  prefs,
  onPrefs,
}: {
  id: string;
  block?: string;
  onSwitch: (id: string, block?: string) => void;
  onClose: () => void;
  prefs: TermPrefs;
  onPrefs: (patch: Partial<TermPrefs>) => void;
}) {
  const hub = useHub();
  const phone = usePhone();
  const [maximized, setMaximized] = useState(false);
  const [switcherOpen, setSwitcherOpen] = useState(false);
  const [switcherPos, setSwitcherPos] = useState<{ top?: number; bottom?: number; left: number } | null>(null);
  const switcherRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const dragging = useRef(false);

  // Escape closes the drawer ONLY when focus isn't inside the Ghostty terminal
  // (so pressing Esc while focused in Claude Code sends Esc directly to the agent).
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      if (switcherOpen) {
        e.preventDefault();
        setSwitcherOpen(false);
        return;
      }
      const active = document.activeElement as HTMLElement | null;
      if (active?.closest(".gt-host") || active?.closest(".gt-compose")) return;
      e.preventDefault();
      onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose, switcherOpen]);

  useEffect(() => {
    if (!switcherOpen) return;
    const onDown = (e: MouseEvent) => {
      if (switcherRef.current && !switcherRef.current.contains(e.target as Node)) setSwitcherOpen(false);
    };
    window.addEventListener("mousedown", onDown);
    return () => window.removeEventListener("mousedown", onDown);
  }, [switcherOpen]);

  const startResize = (e: React.MouseEvent) => {
    e.preventDefault();
    dragging.current = true;
    setMaximized(false);
    document.body.style.userSelect = "none";
    document.body.style.cursor = "ns-resize";
    const onMove = (ev: MouseEvent) => {
      if (!dragging.current) return;
      const nextH = window.innerHeight - ev.clientY - 8;
      onPrefs({ drawerHeight: clampDrawerHeight(nextH, window.innerHeight) });
    };
    const onUp = () => {
      dragging.current = false;
      document.body.style.userSelect = "";
      document.body.style.cursor = "";
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
    };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
  };

  const allAgents = useMemo(() => {
    const rank = (s?: string | null) => ({ blocked: 0, error: 1, working: 2, starting: 3 })[s ?? ""] ?? 4;
    return [...(hub.state?.agents ?? [])]
      .filter((a) => !!a.docket)
      .sort((a, b) => rank(a.state) - rank(b.state));
  }, [hub.state?.agents]);

  const switcherNode = allAgents.length > 1 && (
    <span className="gt-switch-wrap" ref={switcherRef}>
      <button
        ref={triggerRef}
        type="button"
        className="gt-switch-btn"
        onClick={() => {
          setSwitcherOpen((o) => {
            const next = !o;
            if (next && triggerRef.current) {
              const r = triggerRef.current.getBoundingClientRect();
              const w = Math.min(320, window.innerWidth - 24);
              const left = Math.max(12, Math.min(r.left, window.innerWidth - w - 12));
              // Open upward from bottom drawer on desktop, downward from top bar on phone or maximized.
              if (!phone && !maximized && r.top > 260) {
                setSwitcherPos({ bottom: window.innerHeight - r.top + 6, left });
              } else {
                setSwitcherPos({ top: r.bottom + 6, left });
              }
            }
            return next;
          });
        }}
      >
        <span>Switch</span>
        <IconChevronDown size={11} />
      </button>
      {switcherOpen && switcherPos && (
        <div className="gt-switcher" style={switcherPos} role="menu" aria-label="Switch terminal">
          {allAgents.map((a) => {
            const targetBlock = a.remote && a.binding ? a.binding : a.block;
            const current = a.docket === id && (!block || block === targetBlock);
            const d = hub.byId.get(a.docket!);
            return (
              <button
                key={a.binding || a.block}
                type="button"
                role="menuitem"
                className={`gt-switcher-row${current ? " on" : ""}`}
                onClick={() => {
                  onSwitch(a.docket!, targetBlock);
                  setSwitcherOpen(false);
                }}
              >
                <LiveIcon state={a.state} size={10} />
                <AppAvatar app={a.app} size={14} />
                <span className="row-id">{a.docket}</span>
                <span className="gt-switcher-name">{d?.title ?? a.title ?? appName(a.app)}</span>
                <span className={`gt-switcher-state state-${a.state}`}>{liveWord(a.state)}</span>
              </button>
            );
          })}
        </div>
      )}
    </span>
  );

  return (
    <aside
      className={`gt-drawer${phone ? " is-phone" : maximized ? " is-max" : ""}`}
      style={phone || maximized ? undefined : { height: `${prefs.drawerHeight}px` }}
      role="dialog"
      aria-label="Agent terminal"
    >
      {!phone && (
        <div
          className="gt-resize"
          onMouseDown={startResize}
          onDoubleClick={() => setMaximized((m) => !m)}
          title="Drag to resize · Double-click to maximize"
          aria-hidden="true"
        />
      )}
      <AgentTerminal
        key={`${id}::${block ?? ""}`}
        id={id}
        block={block}
        autoFocus={!phone}
        agentSwitcher={switcherNode}
        onOpenDocket={() => {
          go(`/d/${id}`);
          if (phone) onClose();
        }}
        leadingExtra={
          phone ? (
            <button
              type="button"
              className="icon-btn gt-phone-back"
              onClick={onClose}
              aria-label="Close terminal"
            >
              <IconBack size={18} />
            </button>
          ) : undefined
        }
        headerExtra={
          !phone ? (
            <>
              <button
                type="button"
                className={`icon-btn${maximized ? " on" : ""}`}
                onClick={() => setMaximized((m) => !m)}
                title={maximized ? "Restore drawer height" : "Maximize terminal"}
                aria-label={maximized ? "Restore drawer height" : "Maximize terminal"}
              >
                <IconExpand size={13} />
              </button>
              <button type="button" className="icon-btn" onClick={onClose} title="Close terminal" aria-label="Close">
                <IconX size={14} />
              </button>
            </>
          ) : undefined
        }
      />
    </aside>
  );
}
