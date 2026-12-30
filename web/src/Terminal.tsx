import {
  Suspense,
  lazy,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import {
  agentLabel,
  agentsOn,
  appName,
  paneRuntime,
  post,
  pressNonce,
  runtimeOf,
  runtimeTitle,
  staleReason,
  wordlessAsk,
  type Docket,
} from "./api";
import {
  bindingScreenPath,
  blockWords,
  canSteerRemote,
  focusBinding,
  isUnreachable,
  remoteAgentFromState,
  remoteBlockOf,
  remotePromptAsk,
  sendRemote,
  type RemoteAgent,
} from "./bindings";
import { fetchV1 } from "./book";
import type { GhosttyCanvasHandle, StreamMeta } from "./GhosttyCanvas";
import {
  AppAvatar,
  IconKeyboard,
  IconSearch,
  IconSend,
  IconSplit,
  IconTerminal,
  LiveIcon,
  TitleText,
  liveWord,
} from "./icons";
import { useHub } from "./live";
import { AnswerButtons, StaleChip, onThisMac, usePane } from "./Pane";
import { QuestionPicker } from "./Picker";
import { DeliveryBlock, PromptCard, useRemoteAgentsWithReload, type Block } from "./Remote";
import {
  DEFAULT_DESKTOP_FONT_SIZE,
  DEFAULT_MOBILE_FONT_SIZE,
  MOBILE_KEYS,
  clampFontSize,
  defaultSizeMode,
  isTerminalInteractive,
  matchSlashCommands,
  shouldShowComposeBar,
  shouldShowMobileAccessoryBar,
  type TerminalSizeMode,
} from "./terminal-data";
import { Catch, usePhone, useToast } from "./ui";

const GhosttyCanvas = lazy(() => import("./GhosttyCanvas"));

/**
 * Clean, minimal Ghostty web terminal for any Wheelhouse agent pane.
 * - Desktop: crisp 36px bar + full-bleed Ghostty WASM canvas (click & type directly).
 * - Mobile: clean full-screen Ghostty canvas + thin 7-key accessory row + optional compose/dictate bar.
 * - Contextual Approve / Deny or QuestionPicker appears ONLY when the agent is blocked.
 */
export function AgentTerminal({
  id,
  block,
  embedded,
  maximized,
  autoFocus,
  leadingExtra,
  headerExtra,
  agentSwitcher,
  onOpenDocket,
}: {
  id: string;
  block?: string;
  embedded?: boolean;
  maximized?: boolean;
  autoFocus?: boolean;
  leadingExtra?: ReactNode;
  headerExtra?: ReactNode;
  agentSwitcher?: ReactNode;
  onOpenDocket?: () => void;
}) {
  const hub = useHub();
  const pane = usePane();
  const toast = useToast();
  const phone = usePhone();
  const d = hub.byId.get(id);
  const { remote: remotes, reload: reloadRemote } = useRemoteAgentsWithReload({ id });

  const on = agentsOn(d);
  const matchedRemote = block
    ? remotes.find((r) => r.binding === block || r.block === block) ??
      (d?.remote_agents?.find((r) => r.binding === block || r.block === block)
        ? remoteAgentFromState(d.remote_agents.find((r) => r.binding === block || r.block === block)!)
        : undefined)
    : !d?.live
      ? remotes[0] ?? (d?.remote_live ? remoteAgentFromState(d.remote_live) : undefined)
      : undefined;
  const isRemote = !!matchedRemote;

  const agent = isRemote
    ? undefined
    : block
      ? (on.find((a) => a.block === block) ?? d?.agents?.find((a) => a.block === block))
      : (on.find((a) => a.block === d?.lead) ?? d?.agent);
  const gone = !isRemote && !!block && !!d?.agents && !on.some((a) => a.block === block);
  const dLive = isRemote ? null : (block ? on.find((a) => a.block === block)?.live : d?.live) ?? null;

  const remoteUnreachable = !!matchedRemote && isUnreachable(matchedRemote);
  const [t11Block, setT11Block] = useState<Block | null>(null);
  const remoteBlock = matchedRemote ? t11Block ?? remoteBlockOf(matchedRemote) : null;
  const state = matchedRemote ? matchedRemote.liveState ?? null : dLive?.state ?? null;

  const staleWhy = matchedRemote
    ? remoteUnreachable
      ? matchedRemote.why
      : null
    : staleReason(hub.state, dLive);
  const app = matchedRemote
    ? `${appName(matchedRemote.app ?? d?.agent?.app)} (${matchedRemote.alias})`
    : on.length > 1
      ? `${appName(agent?.app)} (${agentLabel(agent)})`
      : appName(agent?.app);
  const rt = matchedRemote ? "Rex" : agent?.block ? runtimeTitle(runtimeOf(agent.block)) : paneRuntime(d);

  const whyCompose =
    staleWhy ??
    (matchedRemote
      ? remoteBlock
        ? "Resolve the message above first."
        : !matchedRemote.ready
          ? matchedRemote.why ?? `${app} isn't ready right now.`
          : state === "error"
            ? `${app} stopped with an error.`
            : null
      : gone
        ? `${app} isn't on ${id} any more.`
        : state === "error"
          ? `${app} stopped with an error.`
          : !state
            ? `The pane isn't open in ${rt}.`
            : null);

  const queues = !matchedRemote && (state === "working" || state === "starting" || state === "blocked");
  const canSteer = matchedRemote
    ? canSteerRemote(matchedRemote) && !remoteBlock
    : (state === "working" || state === "starting") && !!dLive?.steer;
  const terminalInteractive = isTerminalInteractive({
    isRemote,
    remoteTerminalInteractive: matchedRemote?.terminalInteractive,
    staleWhy,
    gone,
    state,
  });
  const readOnly = !terminalInteractive;

  const remoteAsk = matchedRemote ? remotePromptAsk(id, matchedRemote) : null;
  const remoteQuestion =
    !!matchedRemote &&
    !remoteUnreachable &&
    !remoteAsk &&
    (matchedRemote.prompt?.kind === "question" || state === "blocked");

  const canvasRef = useRef<GhosttyCanvasHandle>(null);
  const composeRef = useRef<HTMLInputElement>(null);

  const [composeOpen, setComposeOpen] = useState(false);
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const [slashIdx, setSlashIdx] = useState(0);
  const [stickyCtrl, setStickyCtrl] = useState(false);
  const [streamMeta, setStreamMeta] = useState<StreamMeta>({
    status: "loading",
    transport: "ws",
    canResize: false,
    cols: 80,
    rows: 24,
  });

  // Adaptive PTY sizing mode: Mirror Rex on desktop drawer (never shrinks Rex.app),
  // Fit/reflow on mobile, maximized drawer, and Docket Terminal tab (disowning on close).
  const autoSizeMode = defaultSizeMode({ phone, embedded: !!embedded, maximized: !!maximized });
  const [sizeModeOverride, setSizeModeOverride] = useState<TerminalSizeMode | null>(null);
  useEffect(() => {
    setSizeModeOverride(null);
  }, [id, block, maximized, embedded, phone]);
  const sizeMode: TerminalSizeMode = sizeModeOverride ?? autoSizeMode;

  const fontSize = phone
    ? (pane.prefs.mobileFontSize ?? DEFAULT_MOBILE_FONT_SIZE)
    : (pane.prefs.fontSize ?? DEFAULT_DESKTOP_FONT_SIZE);

  const handleZoomStep = useCallback(
    (delta: number | "reset") => {
      const def = phone ? DEFAULT_MOBILE_FONT_SIZE : DEFAULT_DESKTOP_FONT_SIZE;
      const next = delta === "reset" ? def : clampFontSize(fontSize + delta, def);
      pane.setPrefs(phone ? { mobileFontSize: next } : { fontSize: next });
    },
    [phone, fontSize, pane],
  );

  const handleMobilePaste = useCallback(() => {
    if (readOnly) return;
    if (!navigator.clipboard?.readText) {
      toast("Tap the terminal and paste, or use Send to paste a message", "error");
      return;
    }
    void navigator.clipboard.readText().then(
      (clip) => {
        if (!clip) {
          toast("Clipboard is empty");
          return;
        }
        canvasRef.current?.paste(clip);
        toast("Pasted into terminal");
      },
      () => {
        toast("Clipboard access blocked — tap Send to paste", "error");
      },
    );
  }, [readOnly, toast]);

  const streamState = streamMeta.status;

  // Show compose bar automatically for unreachable or older remote workers without `terminal.v1`,
  // and whenever toggled open for dictation, pasting prompts, or mid-turn steering.
  const showCompose = shouldShowComposeBar({ isRemote, terminalInteractive, composeOpen });
  const slashSuggestions = useMemo(() => (showCompose ? matchSlashCommands(text) : []), [showCompose, text]);
  useEffect(() => setSlashIdx(0), [slashSuggestions.length, text]);

  const sendMessage = useCallback(
    (steer = false) => {
      const t = text.trim();
      if (!t || busy || whyCompose || (steer && !canSteer)) return;
      setBusy(true);
      if (matchedRemote) {
        void sendRemote(fetchV1, id, matchedRemote, t, pressNonce(), steer).then((r) => {
          setBusy(false);
          if (r.kind === "delivered") {
            setText("");
            toast(
              steer
                ? `Steered ${matchedRemote.alias} on ${matchedRemote.worker}`
                : `Sent to ${matchedRemote.alias} on ${matchedRemote.worker}`,
            );
            hub.reload();
          } else if (r.kind === "refused") {
            toast(r.words, "error");
          } else {
            if (r.kind === "unclear") setText("");
            setT11Block({
              binding: r.binding,
              delivery: r.delivery,
              alias: matchedRemote.alias,
              worker: matchedRemote.worker,
              words: blockWords(r),
            });
            reloadRemote();
          }
        });
        return;
      }
      post<{ queued?: number; steered?: boolean }>(`/api/dockets/${id}/send`, {
        text: t,
        queue: true,
        steer,
        block: agent?.block,
        nonce: pressNonce(),
      }).then(
        (r) => {
          setText("");
          setBusy(false);
          if (phone) setComposeOpen(false);
          toast(
            r.steered
              ? `Steered ${app}`
              : r.queued
                ? `Queued for ${app}`
                : `Sent to ${app}`,
          );
          hub.reload();
        },
        (e: Error) => {
          setBusy(false);
          toast(e.message, "error");
        },
      );
    },
    [text, busy, whyCompose, canSteer, matchedRemote, id, agent?.block, app, phone, toast, hub, reloadRemote],
  );

  const paneSubLabel = matchedRemote
    ? `${matchedRemote.worker} / ${matchedRemote.alias}`
    : `${dLive?.rex_session || agent?.rex_session || "rex"} / ${dLive?.pane || agent?.pane || "pane"}`;

  const blockedStrip = (() => {
    if (remoteAsk) {
      return (
        <div className="gt-blocked">
          <PromptCard key={`${remoteAsk.binding}:${remoteAsk.generation}`} p={remoteAsk} />
        </div>
      );
    }
    if (d && matchedRemote && remoteQuestion) {
      return (
        <div className="gt-blocked">
          <QuestionPicker
            d={d}
            binding={matchedRemote.binding}
            fallback={matchedRemote.prompt?.words && <code className="gt-blocked-cmd">{matchedRemote.prompt.words}</code>}
          />
        </div>
      );
    }
    if (d && dLive?.pickable && state === "blocked") {
      return (
        <div className="gt-blocked">
          <QuestionPicker d={d} live={dLive} fallback={dLive.msg && <code className="gt-blocked-cmd">{dLive.msg}</code>} />
        </div>
      );
    }
    if (d && dLive?.answerable && state === "blocked") {
      const askText = dLive.msg?.trim() || wordlessAsk(dLive);
      return (
        <div className="gt-blocked gt-blocked-row">
          <LiveIcon state="blocked" size={13} />
          <span className="gt-blocked-msg" title={askText ?? undefined}>
            {askText || `${app} wants permission`}
          </span>
          <AnswerButtons d={d} live={dLive} small />
        </div>
      );
    }
    return null;
  })();

  return (
    <div className={`gt-shell${embedded ? " is-embedded" : ""}${phone ? " is-phone" : ""}`}>
      {/* ---- Minimal 36px Desktop / 44px Mobile Header ---- */}
      <header className="gt-head">
        <div className="gt-head-left">
          {leadingExtra}
          <LiveIcon state={state} size={11} />
          <AppAvatar app={matchedRemote?.app ?? agent?.app ?? d?.agent?.app} size={16} />
          {!embedded ? (
            onOpenDocket ? (
              <button type="button" className="gt-title-link" onClick={onOpenDocket}>
                <span className="row-id">{id}</span>
                {!phone && <span className="gt-title">{d ? <TitleText d={d} /> : id}</span>}
              </button>
            ) : (
              <a className="gt-title-link" href={`#/d/${id}`}>
                <span className="row-id">{id}</span>
                {!phone && <span className="gt-title">{d ? <TitleText d={d} /> : id}</span>}
              </a>
            )
          ) : (
            <span className="gt-title">{app}</span>
          )}
          <span className="gt-pane-tag">{paneSubLabel}</span>
          {!phone && state && (
            <span className={`gt-state state-${state}`}>{liveWord(state)}</span>
          )}
          {streamState === "live" && (
            <span
              className="gt-live-dot"
              title={`Live ${streamMeta.transport === "ws" ? "WebSocket" : "SSE"} stream · ${streamMeta.cols}×${streamMeta.rows}`}
              aria-label="Live stream"
            />
          )}
          {streamState === "poll" && (
            <span
              className="gt-conn-pill is-poll"
              title="Snapshot polling fallback (Rex API stream unavailable on this host/proxy)"
            >
              Poll
            </span>
          )}
          {streamState === "reconnecting" && <span className="gt-conn-pill">Reconnecting…</span>}
          {streamState === "exited" && <span className="gt-conn-pill">Exited</span>}
          <StaleChip live={dLive} />
          {agentSwitcher}
        </div>

        <div className="gt-head-right">
          {streamMeta.canResize && (
            <button
              type="button"
              className={`gt-mode-btn${sizeMode === "fit" ? " is-fit" : ""}`}
              onClick={() => setSizeModeOverride(sizeMode === "fit" ? "mirror" : "fit")}
              title={
                sizeMode === "fit"
                  ? `Fitted to this viewport (${streamMeta.cols}×${streamMeta.rows}). Click to mirror Rex's size and restore Rex.app.`
                  : `Mirroring Rex's PTY (${streamMeta.cols}×${streamMeta.rows}) without resizing Rex.app. Click to reflow to this viewport.`
              }
            >
              <span>{sizeMode === "fit" ? "Fit" : "Mirror"}</span>
              {!phone && <span className="gt-mode-dims">{streamMeta.cols}×{streamMeta.rows}</span>}
            </button>
          )}
          {!phone && (
            <button
              type="button"
              className="icon-btn"
              onClick={() => canvasRef.current?.openSearch()}
              title="Find in terminal (⌘F)"
              aria-label="Find in terminal"
            >
              <IconSearch size={13} />
            </button>
          )}
          {!phone && (
            <span className="gt-font-group" role="group" aria-label="Terminal font size">
              <button
                type="button"
                className="gt-font-btn"
                onClick={() => handleZoomStep(-1)}
                title="Smaller text (⌘−)"
                aria-label="Decrease font size"
              >
                A−
              </button>
              <button
                type="button"
                className="gt-font-btn"
                onClick={() => handleZoomStep(1)}
                title="Larger text (⌘+)"
                aria-label="Increase font size"
              >
                A+
              </button>
            </span>
          )}
          {!phone &&
            (matchedRemote ? (
              <>
                {terminalInteractive && (
                  <button
                    type="button"
                    className={`gt-head-btn${composeOpen ? " on" : ""}`}
                    onClick={() => {
                      setComposeOpen((open) => {
                        const next = !open;
                        if (next) window.setTimeout(() => composeRef.current?.focus(), 20);
                        return next;
                      });
                    }}
                    title={composeOpen ? "Hide message bar" : "Show compose / steer bar"}
                    aria-pressed={composeOpen}
                  >
                    <IconKeyboard size={13} />
                    <span>Message</span>
                  </button>
                )}
                <button
                  type="button"
                  className="gt-head-btn"
                  disabled={!!staleWhy}
                  onClick={() => {
                    if (staleWhy) return;
                    void focusBinding(fetchV1, matchedRemote.binding).then((r) => {
                      if (r.ok) toast(`Focused on ${matchedRemote.worker}`);
                      else toast(r.error, "error");
                    });
                  }}
                  title={staleWhy ?? `Focus pane in Rex on ${matchedRemote.worker}`}
                >
                  <IconTerminal size={13} />
                  <span>Focus</span>
                </button>
              </>
            ) : (
              <button
                type="button"
                className="gt-head-btn"
                disabled={!!staleWhy}
                onClick={() => !staleWhy && hub.openInRex(id, agent?.block)}
                title={
                  staleWhy ??
                  (onThisMac() ? `Open this pane in ${rt}` : `Show this pane in ${rt} on the Mac`)
                }
              >
                <IconTerminal size={13} />
                <span>{onThisMac() ? `Open in ${rt}` : "Show on Mac"}</span>
              </button>
            ))}
          {headerExtra}
        </div>
      </header>

      {/* ---- Full-Bleed Ghostty WASM Canvas ---- */}
      <div className="gt-body">
        <Catch what="The terminal" reset={`${id}:${block ?? ""}`}>
          <Suspense
            fallback={
              <div className="gt-stage">
                <div className="gt-overlay">Loading Ghostty…</div>
              </div>
            }
          >
            <GhosttyCanvas
              ref={canvasRef}
              docketId={id}
              block={matchedRemote ? matchedRemote.binding : block}
              screenUrl={
                matchedRemote
                  ? bindingScreenPath(matchedRemote.binding, 400, matchedRemote.terminalInteractive ? "vt" : undefined)
                  : undefined
              }
              remote={isRemote}
              readOnly={readOnly}
              phone={phone}
              autoFocus={autoFocus}
              sizeMode={sizeMode}
              fontSize={fontSize}
              stickyCtrl={stickyCtrl}
              onStickyCtrlConsumed={() => setStickyCtrl(false)}
              onZoomStep={handleZoomStep}
              onMetaChange={setStreamMeta}
            />
          </Suspense>
        </Catch>
      </div>

      {/* ---- Contextual Blocked / Delivery Bars (only when needed) ---- */}
      {blockedStrip}
      {staleWhy && <div className="ps-stale-bar">{staleWhy}</div>}
      {remoteBlock && (
        <DeliveryBlock
          key={`${remoteBlock.binding}:${remoteBlock.delivery ?? "unnamed"}`}
          b={remoteBlock}
          onClear={(words) => {
            toast(words);
            setT11Block(null);
            reloadRemote();
          }}
        />
      )}

      {/* ---- Optional Single-Line Compose / Dictate Bar (Mobile toggle or Remote worker) ---- */}
      {showCompose && (
        <div className="gt-compose-wrap">
          {slashSuggestions.length > 0 && !whyCompose && (
            <div className="gt-slash-pop" role="listbox" aria-label="Slash commands">
              {slashSuggestions.map((s, i) => (
                <button
                  key={s.cmd}
                  type="button"
                  role="option"
                  aria-selected={i === slashIdx}
                  className={`gt-slash-item${i === slashIdx ? " on" : ""}`}
                  onMouseDown={(e) => {
                    e.preventDefault();
                    setText(`${s.cmd} `);
                    composeRef.current?.focus();
                  }}
                >
                  <span className="mono-s gt-slash-cmd">{s.cmd}</span>
                  <span className="muted small">{s.desc}</span>
                </button>
              ))}
            </div>
          )}
          <form
            className="gt-compose"
            onSubmit={(e) => {
              e.preventDefault();
              sendMessage(false);
            }}
          >
            <input
              ref={composeRef}
              type="text"
              value={text}
              disabled={!!whyCompose}
              placeholder={
                whyCompose ||
                (matchedRemote
                  ? `Message ${matchedRemote.alias} on ${matchedRemote.worker}…`
                  : queues
                    ? `Queue follow-up for ${app}…`
                    : `Message or dictate to ${app}…`)
              }
              onChange={(e) => setText(e.target.value)}
              onKeyDown={(e) => {
                if (slashSuggestions.length > 0) {
                  if (e.key === "ArrowDown") {
                    e.preventDefault();
                    setSlashIdx((i) => (i + 1) % slashSuggestions.length);
                    return;
                  }
                  if (e.key === "ArrowUp") {
                    e.preventDefault();
                    setSlashIdx((i) => (i - 1 + slashSuggestions.length) % slashSuggestions.length);
                    return;
                  }
                  if (e.key === "Tab") {
                    e.preventDefault();
                    setText(`${slashSuggestions[slashIdx].cmd} `);
                    return;
                  }
                }
                if (e.key === "Escape" && (phone || terminalInteractive)) {
                  e.preventDefault();
                  setComposeOpen(false);
                }
              }}
            />
            {canSteer && (
              <button
                type="button"
                className="btn btn-small gt-steer-btn"
                disabled={!text.trim() || busy || !!whyCompose}
                onClick={() => sendMessage(true)}
                title="Send immediately mid-turn"
              >
                Steer
              </button>
            )}
            <button
              type="submit"
              className="btn btn-small btn-primary"
              disabled={!text.trim() || busy || !!whyCompose}
              aria-label="Send message"
            >
              <IconSend size={13} />
            </button>
          </form>
        </div>
      )}

      {/* ---- Mobile Thin Accessory Key Bar (Rex iOS style, phone only) ---- */}
      {shouldShowMobileAccessoryBar({ phone, isRemote, terminalInteractive }) && (
        <div className="gt-mobile-bar" role="toolbar" aria-label="Terminal keys">
          <div className="gt-mobile-keys">
            <button
              type="button"
              className={`gt-mkey${stickyCtrl ? " is-armed" : ""}`}
              disabled={readOnly}
              title="Sticky Ctrl: tap then type any letter on the keyboard"
              aria-pressed={stickyCtrl}
              onMouseDown={(e) => e.preventDefault()}
              onClick={() => {
                setStickyCtrl((v) => !v);
                canvasRef.current?.focus();
              }}
            >
              Ctrl
            </button>
            {MOBILE_KEYS.map((k) => (
              <button
                key={k.id}
                type="button"
                className={`gt-mkey${k.tone ? ` tone-${k.tone}` : ""}`}
                disabled={readOnly}
                title={k.hint}
                onMouseDown={(e) => e.preventDefault()}
                onClick={() => {
                  setStickyCtrl(false);
                  canvasRef.current?.sendInput(k.seq);
                }}
              >
                {k.label}
              </button>
            ))}
            <button
              type="button"
              className="gt-mkey"
              disabled={readOnly}
              title="Paste clipboard into terminal"
              onMouseDown={(e) => e.preventDefault()}
              onClick={handleMobilePaste}
            >
              Paste
            </button>
          </div>
          <button
            type="button"
            className={`gt-mkey gt-mkey-msg${composeOpen ? " on" : ""}`}
            onClick={() => {
              setComposeOpen((open) => {
                const next = !open;
                if (next) window.setTimeout(() => composeRef.current?.focus(), 20);
                return next;
              });
            }}
            title={composeOpen ? "Hide message bar" : "Type or dictate a message"}
            aria-pressed={composeOpen}
          >
            <IconKeyboard size={14} />
            <span>Send</span>
          </button>
        </div>
      )}
    </div>
  );
}

// ---- Embedded Docket Terminal Tab (Chat | Terminal | Docket) ---------------

type DocketTermTarget = {
  key: string;
  block?: string;
  label: string;
  app?: string | null;
  state?: string | null;
};

export function DocketTerminalView({
  d,
  remote,
}: {
  d: Docket;
  remote: RemoteAgent[];
}) {
  const hub = useHub();
  const phone = usePhone();
  const local = agentsOn(d);

  const targets = useMemo<DocketTermTarget[]>(() => {
    const out: DocketTermTarget[] = [];
    for (const a of local) {
      out.push({
        key: `local:${a.block}`,
        block: a.block,
        label: agentLabel(a),
        app: a.app,
        state: a.live?.state ?? null,
      });
    }
    for (const r of remote) {
      out.push({
        key: `remote:${r.binding}`,
        block: r.binding,
        label: `${r.alias} · ${r.worker}`,
        app: r.app ?? d.agent?.app,
        state: r.liveState ?? null,
      });
    }
    if (out.length === 0 && d.live) {
      out.push({
        key: `lead:${d.live.block}`,
        block: d.live.block,
        label: d.live.pane || appName(d.agent?.app),
        app: d.agent?.app,
        state: d.live.state,
      });
    }
    return out;
  }, [local, remote, d.live, d.agent]);

  const [selected, setSelected] = useState<string>(() => targets[0]?.key ?? "");
  const [split, setSplit] = useState(false);

  useEffect(() => {
    if (!targets.some((t) => t.key === selected)) {
      setSelected(targets[0]?.key ?? "");
    }
  }, [targets, selected]);

  if (targets.length === 0) {
    return (
      <div className="gt-docket-empty">
        <div className="gt-docket-empty-card">
          <IconTerminal size={22} />
          <h3>No live terminal on {d.id}</h3>
          <p className="muted">
            {d.released
              ? `The session ended (${d.released}).`
              : `No pane is currently open in ${paneRuntime(d)} for this docket.`}
          </p>
          {d.status !== "done" && d.status !== "dropped" && (
            <button
              type="button"
              className="btn btn-primary"
              onClick={() => hub.setDialog({ kind: "agent", id: d.id })}
            >
              Start an agent…
            </button>
          )}
        </div>
      </div>
    );
  }

  const primary = targets.find((t) => t.key === selected) ?? targets[0];
  const secondary = split && !phone && targets.length > 1 ? targets.find((t) => t.key !== primary.key) ?? null : null;

  return (
    <div className="gt-docket-wrap">
      {targets.length > 1 && (
        <div className="gt-agent-strip">
          <div className="gt-agent-tabs" role="tablist" aria-label="Docket agents">
            {targets.map((t) => (
              <button
                key={t.key}
                type="button"
                role="tab"
                aria-selected={primary.key === t.key}
                className={`gt-agent-tab${primary.key === t.key ? " on" : ""}`}
                onClick={() => setSelected(t.key)}
              >
                <LiveIcon state={t.state} size={10} />
                <AppAvatar app={t.app} size={14} />
                <span>{t.label}</span>
              </button>
            ))}
          </div>
          {!phone && (
            <button
              type="button"
              className={`btn btn-small btn-ghost${split ? " on" : ""}`}
              onClick={() => setSplit((s) => !s)}
              title={split ? "Single terminal" : "Watch both terminals side by side"}
            >
              <IconSplit size={13} />
              <span>{split ? "Single" : "Split"}</span>
            </button>
          )}
        </div>
      )}

      <div className={`gt-docket-panes${secondary ? " is-split" : ""}`}>
        <div className="gt-docket-pane">
          <AgentTerminal
            key={primary.key}
            id={d.id}
            block={primary.block}
            embedded
            autoFocus
          />
        </div>
        {secondary && (
          <div className="gt-docket-pane">
            <AgentTerminal key={secondary.key} id={d.id} block={secondary.block} embedded />
          </div>
        )}
      </div>
    </div>
  );
}
