import {
  forwardRef,
  useCallback,
  useEffect,
  useImperativeHandle,
  useRef,
  useState,
} from "react";
import { get, post } from "./api";
import { GhosttySurface, loadGhosttyModule, type SearchState } from "./ghostty-surface";
import { IconDown, IconSearch, IconUp, IconX } from "./icons";
import {
  DEFAULT_DESKTOP_FONT_SIZE,
  DEFAULT_MOBILE_FONT_SIZE,
  GHOSTTY_DARK_THEME,
  GHOSTTY_LIGHT_THEME,
  decodeBase64Bytes,
  decodeBinaryFrame,
  enqueueTerminalChunk,
  mergeRexTheme,
  terminalWsUrl,
  type RexThemePayload,
  type TerminalSizeMode,
} from "./terminal-data";
import { useToast } from "./ui";

function readColorMode(): "dark" | "light" {
  if (typeof document === "undefined") return "dark";
  const explicit = document.documentElement.dataset.mode;
  if (explicit === "dark" || explicit === "light") return explicit;
  return window.matchMedia?.("(prefers-color-scheme: dark)").matches ? "dark" : "light";
}

function useColorMode(): "dark" | "light" {
  const [mode, setMode] = useState<"dark" | "light">(readColorMode);
  useEffect(() => {
    const sync = () => setMode(readColorMode());
    const mq = window.matchMedia?.("(prefers-color-scheme: dark)");
    mq?.addEventListener("change", sync);
    const mo = new MutationObserver(sync);
    mo.observe(document.documentElement, { attributes: true, attributeFilter: ["data-mode"] });
    return () => {
      mq?.removeEventListener("change", sync);
      mo.disconnect();
    };
  }, []);
  return mode;
}

export type StreamStatus = "loading" | "live" | "poll" | "reconnecting" | "exited" | "error";

export type StreamMeta = {
  status: StreamStatus;
  transport: "ws" | "sse" | "poll";
  canResize: boolean;
  cols: number;
  rows: number;
};

export type GhosttyCanvasHandle = {
  sendInput: (seq: string) => void;
  sendKey: (seq: string) => void;
  paste: (text: string, opts?: { submit?: boolean }) => void;
  focus: () => void;
  blur: () => void;
  scrollToBottom: () => void;
  reconnect: () => void;
  openSearch: () => void;
};

type ServerWsMsg =
  | { type: "hello"; mode?: string; can_resize?: boolean; cols?: number; rows?: number }
  | { type: "resize"; cols?: number; rows?: number }
  | { type: "theme"; fg?: string; bg?: string; cursor?: string; palette?: string[]; scheme?: string }
  | { type: "exit"; code?: number }
  | { type: "end"; reason?: string }
  | { type: "error"; message?: string };

export const GhosttyCanvas = forwardRef<
  GhosttyCanvasHandle,
  {
    docketId: string;
    block?: string;
    screenUrl?: string;
    remote?: boolean;
    readOnly?: boolean;
    phone?: boolean;
    autoFocus?: boolean;
    sizeMode?: TerminalSizeMode;
    fontSize?: number;
    stickyCtrl?: boolean;
    stickyAlt?: boolean;
    onStickyCtrlConsumed?: () => void;
    onStickyAltConsumed?: () => void;
    onFocusChange?: (focused: boolean) => void;
    onZoomStep?: (delta: number | "reset") => void;
    onStatusChange?: (status: StreamStatus) => void;
    onMetaChange?: (meta: StreamMeta) => void;
  }
>(function GhosttyCanvas(
  {
    docketId,
    block,
    screenUrl,
    remote = false,
    readOnly = false,
    phone = false,
    autoFocus = false,
    sizeMode = "mirror",
    fontSize,
    stickyCtrl = false,
    stickyAlt = false,
    onStickyCtrlConsumed,
    onStickyAltConsumed,
    onFocusChange,
    onZoomStep,
    onStatusChange,
    onMetaChange,
  },
  ref,
) {
  const toast = useToast();
  const colorMode = useColorMode();
  const baseTheme = colorMode === "dark" ? GHOSTTY_DARK_THEME : GHOSTTY_LIGHT_THEME;
  const effectiveFontSize = fontSize ?? (phone ? DEFAULT_MOBILE_FONT_SIZE : DEFAULT_DESKTOP_FONT_SIZE);

  const hostRef = useRef<HTMLDivElement>(null);
  const surfaceRef = useRef<GhosttySurface | null>(null);
  const wsRef = useRef<WebSocket | null>(null);
  const rexThemeRef = useRef<RexThemePayload | null>(null);

  // Refs for props synced live onto the mounted surface/socket without tearing down the stream.
  const readOnlyRef = useRef(readOnly);
  readOnlyRef.current = readOnly;
  const sizeModeRef = useRef<TerminalSizeMode>(sizeMode);
  sizeModeRef.current = sizeMode;
  const screenUrlRef = useRef(screenUrl);
  screenUrlRef.current = screenUrl;
  const remoteRef = useRef(remote);
  remoteRef.current = remote;
  const phoneRef = useRef(phone);
  phoneRef.current = phone;
  const autoFocusRef = useRef(autoFocus);
  autoFocusRef.current = autoFocus;
  const fontSizeRef = useRef(effectiveFontSize);
  fontSizeRef.current = effectiveFontSize;
  const baseThemeRef = useRef(baseTheme);
  baseThemeRef.current = baseTheme;
  const toastRef = useRef(toast);
  toastRef.current = toast;
  const onStatusRef = useRef(onStatusChange);
  onStatusRef.current = onStatusChange;
  const onMetaRef = useRef(onMetaChange);
  onMetaRef.current = onMetaChange;
  const onStickyConsumedRef = useRef(onStickyCtrlConsumed);
  onStickyConsumedRef.current = onStickyCtrlConsumed;
  const onStickyAltConsumedRef = useRef(onStickyAltConsumed);
  onStickyAltConsumedRef.current = onStickyAltConsumed;
  const onFocusChangeRef = useRef(onFocusChange);
  onFocusChangeRef.current = onFocusChange;
  const onZoomStepRef = useRef(onZoomStep);
  onZoomStepRef.current = onZoomStep;

  // HTTP fallback input queue (used ONLY if WebSocket upgrade was blocked by an intermediate proxy).
  const httpQueueRef = useRef<string[]>([]);
  const httpDrainingRef = useRef(false);
  const pollPulseRef = useRef<() => void>(() => {});
  const canResizeRef = useRef(false);

  const [status, setStatus] = useState<StreamStatus>("loading");
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [scrollState, setScrollState] = useState({ scrolledUp: false, hasNewOutput: false });
  const [bgColor, setBgColor] = useState<string>(baseTheme.background);
  const [epoch, setEpoch] = useState(0);
  const [hoverUrl, setHoverUrl] = useState<string | null>(null);
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchState, setSearchState] = useState<SearchState>({ query: "", total: 0, current: 0 });
  const searchInputRef = useRef<HTMLInputElement>(null);

  const openSearch = useCallback(() => {
    setSearchOpen(true);
    window.requestAnimationFrame(() => {
      searchInputRef.current?.focus();
      searchInputRef.current?.select();
    });
  }, []);

  const closeSearch = useCallback(() => {
    setSearchOpen(false);
    setSearchState({ query: "", total: 0, current: 0 });
    surfaceRef.current?.clearSearch();
    surfaceRef.current?.focus();
  }, []);

  const handleSearchChange = useCallback((query: string) => {
    const surface = surfaceRef.current;
    if (!surface) {
      setSearchState({ query, total: 0, current: 0 });
      return;
    }
    setSearchState(surface.search(query));
  }, []);

  const handleSearchNext = useCallback(() => {
    const surface = surfaceRef.current;
    if (!surface) return;
    setSearchState(surface.nextSearchMatch());
  }, []);

  const handleSearchPrev = useCallback(() => {
    const surface = surfaceRef.current;
    if (!surface) return;
    setSearchState(surface.prevSearchMatch());
  }, []);

  const metaRef = useRef<StreamMeta>({
    status: "loading",
    transport: "ws",
    canResize: false,
    cols: 80,
    rows: 24,
  });

  const updateMeta = useCallback((patch: Partial<StreamMeta>) => {
    const next = { ...metaRef.current, ...patch };
    metaRef.current = next;
    if (patch.status !== undefined) {
      setStatus(patch.status);
      onStatusRef.current?.(patch.status);
    }
    onMetaRef.current?.(next);
  }, []);

  const drainHttpQueue = useCallback(() => {
    if (httpDrainingRef.current) return;
    const next = httpQueueRef.current.shift();
    if (!next) return;
    httpDrainingRef.current = true;
    post<{ ok: boolean }>(`/api/dockets/${encodeURIComponent(docketId)}/terminal/input`, {
      data: next,
      block,
    }).then(
      () => {
        httpDrainingRef.current = false;
        pollPulseRef.current();
        if (httpQueueRef.current.length > 0) drainHttpQueue();
      },
      (err: Error) => {
        httpDrainingRef.current = false;
        httpQueueRef.current = [];
        toastRef.current(err.message || "Couldn't write to terminal", "error");
      },
    );
  }, [docketId, block]);

  const sendInput = useCallback(
    (seq: string) => {
      if (!seq || readOnlyRef.current) return;
      const ws = wsRef.current;
      if (ws && ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify({ type: "input", data: seq }));
        return;
      }
      enqueueTerminalChunk(httpQueueRef.current, seq);
      drainHttpQueue();
    },
    [drainHttpQueue],
  );

  const sendResizeCmd = useCallback((cols: number, rows: number) => {
    if (!canResizeRef.current) return;
    const ws = wsRef.current;
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify({ type: "resize", cols, rows }));
    }
  }, []);

  const sendDisownCmd = useCallback(() => {
    if (!canResizeRef.current) return;
    const ws = wsRef.current;
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify({ type: "disown" }));
    }
  }, []);

  useImperativeHandle(
    ref,
    () => ({
      sendInput,
      sendKey: (seq: string) => {
        if (surfaceRef.current) surfaceRef.current.sendKey(seq);
        else sendInput(seq);
      },
      paste: (text: string, opts?: { submit?: boolean }) => surfaceRef.current?.pasteText(text, opts),
      focus: () => surfaceRef.current?.focus(),
      blur: () => surfaceRef.current?.blur(),
      scrollToBottom: () => surfaceRef.current?.scrollToBottom(),
      reconnect: () => setEpoch((e) => e + 1),
      openSearch,
    }),
    [sendInput, openSearch],
  );

  // Primary mount: load WASM + mount GhosttySurface + connect bidirectional binary WebSocket.
  // Only tears down when switching dockets/blocks or on explicit Reconnect!
  useEffect(() => {
    const container = hostRef.current;
    if (!container) return;

    let disposed = false;
    let surface: GhosttySurface | null = null;
    let ws: WebSocket | null = null;
    let es: EventSource | null = null;
    let reconnectTimer = 0;
    let wsTimeout = 0;
    let sseFallbackTimer = 0;
    let pollTimer = 0;
    let pulseTimers: number[] = [];
    let reconnectAttempt = 0;
    let wsEverConnected = false;
    let wsHelloReceived = false;
    let usingFallback = false;
    let hasReceivedData = false;
    let lastSnapshot = "";

    canResizeRef.current = false;
    rexThemeRef.current = null;
    httpQueueRef.current = [];
    httpDrainingRef.current = false;
    pollPulseRef.current = () => {};
    setErrorMsg(null);
    setHoverUrl(null);
    setSearchOpen(false);
    setSearchState({ query: "", total: 0, current: 0 });
    setScrollState({ scrolledUp: false, hasNewOutput: false });
    updateMeta({ status: "loading", transport: "ws", canResize: false });

    const qs = block ? `?block=${encodeURIComponent(block)}` : "";
    const sseUrl = `/api/dockets/${encodeURIComponent(docketId)}/terminal/stream${qs}`;
    const getFallbackScreenUrl = () =>
      screenUrlRef.current ??
      `/api/dockets/${encodeURIComponent(docketId)}/screen?${block ? `block=${encodeURIComponent(block)}&` : ""}lines=400&format=vt`;

    const applyTheme = () => {
      if (!surface) return;
      const merged = mergeRexTheme(baseThemeRef.current, rexThemeRef.current);
      surface.setTheme(merged);
      setBgColor(merged.background);
    };

    const startHttpPollFallback = () => {
      if (disposed || usingFallback) return;
      usingFallback = true;
      es?.close();
      es = null;
      ws?.close();
      ws = null;
      wsRef.current = null;
      canResizeRef.current = false;
      updateMeta({ transport: "poll", canResize: false });

      const pollOnce = () => {
        if (disposed) return;
        get<{ text?: string; cols?: number; rows?: number }>(getFallbackScreenUrl())
          .then((res) => {
            if (disposed || !surface) return;
            if (res?.cols && res?.rows) {
              surface.setPtySize(res.cols, res.rows);
            }
            const raw = res?.text ?? "";
            if (!hasReceivedData || raw !== lastSnapshot) {
              const isFirst = !hasReceivedData;
              hasReceivedData = true;
              lastSnapshot = raw;
              const normalized = raw.replace(/\r\n/g, "\n").replace(/\n/g, "\r\n");
              surface.replaceScreen(normalized, { force: isFirst });
            }
            setErrorMsg(null);
            updateMeta({
              status: "poll",
              transport: "poll",
              cols: res?.cols ?? surface.cols,
              rows: res?.rows ?? surface.rows,
            });
          })
          .catch((err: Error) => {
            if (disposed) return;
            if (!hasReceivedData) {
              setErrorMsg(err.message || "Couldn't load terminal screen.");
              updateMeta({ status: "error" });
            }
          })
          .finally(() => {
            if (!disposed) {
              pollTimer = window.setTimeout(pollOnce, document.hidden ? 3500 : 700);
            }
          });
      };

      pollPulseRef.current = () => {
        pulseTimers.forEach((t) => window.clearTimeout(t));
        pulseTimers = [
          window.setTimeout(() => {
            window.clearTimeout(pollTimer);
            pollOnce();
          }, 80),
          window.setTimeout(() => {
            window.clearTimeout(pollTimer);
            pollOnce();
          }, 320),
        ];
      };
      pollOnce();
    };

    const startSseFallback = () => {
      if (disposed || usingFallback) return;
      ws?.close();
      ws = null;
      wsRef.current = null;
      canResizeRef.current = false;
      let sseConnected = false;

      es = new EventSource(sseUrl);
      sseFallbackTimer = window.setTimeout(() => {
        if (!sseConnected && !disposed) startHttpPollFallback();
      }, remoteRef.current ? 2500 : 1200);

      es.addEventListener("hello", (ev: MessageEvent) => {
        if (disposed || usingFallback) return;
        sseConnected = true;
        window.clearTimeout(sseFallbackTimer);
        try {
          const info = JSON.parse(ev.data) as { mode?: string; cols?: number; rows?: number };
          if (info.cols && info.rows && surface) {
            surface.setPtySize(info.cols, info.rows);
          }
          setErrorMsg(null);
          updateMeta({
            status: info.mode === "live" ? "live" : "poll",
            transport: "sse",
            canResize: false,
            cols: info.cols ?? surface?.cols ?? 80,
            rows: info.rows ?? surface?.rows ?? 24,
          });
        } catch {
          updateMeta({ status: "live", transport: "sse", canResize: false });
        }
      });

      es.addEventListener("resize", (ev: MessageEvent) => {
        if (disposed || !surface || usingFallback) return;
        try {
          const info = JSON.parse(ev.data) as { cols?: number; rows?: number };
          if (info.cols && info.rows) {
            surface.setPtySize(info.cols, info.rows);
            updateMeta({ cols: info.cols, rows: info.rows });
          }
        } catch {
          /* ignore */
        }
      });

      es.addEventListener("data", (ev: MessageEvent) => {
        if (disposed || !surface || usingFallback) return;
        try {
          const payload = JSON.parse(ev.data) as { b64?: string; replace?: boolean };
          if (!payload.b64) return;
          hasReceivedData = true;
          const bytes = decodeBase64Bytes(payload.b64);
          if (payload.replace) surface.replaceScreen(bytes, { force: metaRef.current.status === "live" });
          else surface.write(bytes);
        } catch {
          /* ignore */
        }
      });

      es.addEventListener("theme", (ev: MessageEvent) => {
        if (disposed || !surface) return;
        try {
          rexThemeRef.current = JSON.parse(ev.data) as RexThemePayload;
          applyTheme();
        } catch {
          /* ignore */
        }
      });

      es.addEventListener("exit", () => {
        if (!disposed) updateMeta({ status: "exited" });
      });

      es.addEventListener("end", () => {
        if (disposed) return;
        es?.close();
        updateMeta({ status: "exited" });
      });

      es.onerror = () => {
        if (disposed || usingFallback) return;
        if (!sseConnected) {
          window.clearTimeout(sseFallbackTimer);
          startHttpPollFallback();
        } else {
          updateMeta({ status: "reconnecting" });
        }
      };
    };

    const connectWs = (initialFitDims?: { cols: number; rows: number } | null) => {
      if (disposed || usingFallback) return;
      window.clearTimeout(reconnectTimer);
      window.clearTimeout(wsTimeout);
      ws?.close();
      wsHelloReceived = false;

      const fitOnUpgrade =
        initialFitDims !== undefined
          ? initialFitDims
          : sizeModeRef.current === "fit"
            ? surface?.proposeFitDimensions() ?? null
            : null;
      const wsUrl = terminalWsUrl(docketId, block, undefined, fitOnUpgrade);

      let sock: WebSocket;
      try {
        sock = new WebSocket(wsUrl);
      } catch {
        startSseFallback();
        return;
      }
      sock.binaryType = "arraybuffer";
      ws = sock;
      wsRef.current = sock;

      // If WebSocket upgrade is blocked by an intermediate proxy on initial connect,
      // fall back smoothly to SSE / HTTP polling.
      if (!wsEverConnected) {
        wsTimeout = window.setTimeout(() => {
          if (!disposed && !wsHelloReceived && !usingFallback) {
            startSseFallback();
          }
        }, remoteRef.current ? 4500 : 2000);
      }

      sock.onmessage = (ev: MessageEvent) => {
        if (disposed || !surface || ws !== sock) return;
        if (ev.data instanceof ArrayBuffer) {
          const frame = decodeBinaryFrame(ev.data);
          if (!frame) return;
          const isFirst = !hasReceivedData;
          hasReceivedData = true;
          if (frame.kind === "replace") {
            surface.replaceScreen(frame.bytes, { force: isFirst || metaRef.current.status === "live" });
          } else {
            surface.write(frame.bytes);
          }
          return;
        }
        if (typeof ev.data !== "string") return;
        try {
          const msg = JSON.parse(ev.data) as ServerWsMsg;
          switch (msg.type) {
            case "hello": {
              wsEverConnected = true;
              wsHelloReceived = true;
              reconnectAttempt = 0;
              window.clearTimeout(wsTimeout);
              const canResize = !!msg.can_resize;
              canResizeRef.current = canResize;
              if (msg.cols && msg.rows) {
                surface.setPtySize(msg.cols, msg.rows);
              }
              setErrorMsg(null);
              updateMeta({
                status: msg.mode === "live" ? "live" : "poll",
                transport: "ws",
                canResize,
                cols: msg.cols ?? surface.cols,
                rows: msg.rows ?? surface.rows,
              });
              // Only request an extra resize if Rex's PTY didn't already match the fitted grid
              // (the initial `?cols=&rows=` WS handshake already fits in one shot with zero flash).
              if (canResize && sizeModeRef.current === "fit") {
                const dims = surface.proposeFitDimensions();
                if (dims && (dims.cols !== msg.cols || dims.rows !== msg.rows)) {
                  sendResizeCmd(dims.cols, dims.rows);
                }
              }
              break;
            }
            case "resize": {
              if (msg.cols && msg.rows) {
                surface.setPtySize(msg.cols, msg.rows);
                updateMeta({ cols: msg.cols, rows: msg.rows });
              }
              break;
            }
            case "theme": {
              rexThemeRef.current = msg;
              applyTheme();
              break;
            }
            case "exit": {
              updateMeta({ status: "exited" });
              break;
            }
            case "end": {
              updateMeta({ status: "exited" });
              sock.close();
              break;
            }
            case "error": {
              if (msg.message) toastRef.current(msg.message, "error");
              break;
            }
          }
        } catch {
          /* ignore malformed control frame */
        }
      };

      sock.onerror = () => {
        if (disposed || ws !== sock) return;
        if (!wsEverConnected) {
          window.clearTimeout(wsTimeout);
          startSseFallback();
        }
      };

      sock.onclose = () => {
        if (disposed || ws !== sock || usingFallback) return;
        wsRef.current = null;
        if (!wsEverConnected) {
          window.clearTimeout(wsTimeout);
          startSseFallback();
          return;
        }
        if (metaRef.current.status === "exited") return;
        updateMeta({ status: "reconnecting" });
        const delay = Math.min(8000, 400 * Math.pow(2, reconnectAttempt));
        reconnectAttempt = Math.min(reconnectAttempt + 1, 5);
        reconnectTimer = window.setTimeout(connectWs, delay);
      };
    };

    const onWake = () => {
      if (disposed || usingFallback || document.hidden) return;
      if (metaRef.current.status === "reconnecting" || (!ws && wsEverConnected && metaRef.current.status !== "exited")) {
        reconnectAttempt = 0;
        connectWs();
      }
    };
    document.addEventListener("visibilitychange", onWake);
    window.addEventListener("online", onWake);

    void loadGhosttyModule()
      .then((wasmModule) => {
        if (disposed) return;

        const initialFit = sizeModeRef.current === "fit";
        const initCols = initialFit ? Math.max(40, Math.floor((container.clientWidth - 28) / 8)) : 120;
        const initRows = initialFit ? Math.max(12, Math.floor((container.clientHeight - 14) / 16)) : 40;

        surface = new GhosttySurface({
          container,
          wasmModule,
          cols: initCols,
          rows: initRows,
          fontSize: fontSizeRef.current,
          theme: baseThemeRef.current,
          phone: phoneRef.current,
          sizeMode: sizeModeRef.current,
          readOnly: readOnlyRef.current,
          scrollback: 10_000_000,
          callbacks: {
            onInput: (data) => sendInput(data),
            onFitRequest: (cols, rows) => sendResizeCmd(cols, rows),
            onScrollState: (st) => setScrollState(st),
            onCopy: () => toastRef.current("Copied selection"),
            onZoomStep: (delta) => onZoomStepRef.current?.(delta),
            onStickyCtrlConsumed: () => onStickyConsumedRef.current?.(),
            onStickyAltConsumed: () => onStickyAltConsumedRef.current?.(),
            onFocusChange: (focused) => onFocusChangeRef.current?.(focused),
            onHoverUrl: (url) => setHoverUrl(url),
            onOpenSearch: () => openSearch(),
          },
        });
        surfaceRef.current = surface;
        setBgColor(baseThemeRef.current.background);

        let fitDims: { cols: number; rows: number } | null = null;
        if (sizeModeRef.current === "fit") {
          fitDims = surface.proposeFitDimensions();
          if (fitDims) {
            surface.setPtySize(fitDims.cols, fitDims.rows);
          }
        }

        if (autoFocusRef.current && !phoneRef.current && !readOnlyRef.current) {
          surface.focus();
        }

        connectWs(fitDims);
      })
      .catch((err: Error) => {
        if (disposed) return;
        setErrorMsg(err?.message || "Couldn't initialize Ghostty terminal.");
        updateMeta({ status: "error" });
      });

    return () => {
      disposed = true;
      document.removeEventListener("visibilitychange", onWake);
      window.removeEventListener("online", onWake);
      window.clearTimeout(reconnectTimer);
      window.clearTimeout(wsTimeout);
      window.clearTimeout(sseFallbackTimer);
      window.clearTimeout(pollTimer);
      pulseTimers.forEach((t) => window.clearTimeout(t));
      pulseTimers = [];
      pollPulseRef.current = () => {};
      if (ws) {
        ws.onopen = ws.onmessage = ws.onerror = ws.onclose = null;
        ws.close();
        ws = null;
      }
      wsRef.current = null;
      es?.close();
      es = null;
      surface?.dispose();
      surface = null;
      surfaceRef.current = null;
    };
  }, [docketId, block, epoch, sendInput, sendResizeCmd, updateMeta, openSearch]);

  // Sync theme live onto open WASM terminal with zero reconnect.
  useEffect(() => {
    const surface = surfaceRef.current;
    const merged = mergeRexTheme(baseTheme, rexThemeRef.current);
    setBgColor(merged.background);
    surface?.setTheme(merged);
  }, [baseTheme]);

  // Sync readOnly live.
  useEffect(() => {
    surfaceRef.current?.setReadOnly(readOnly);
  }, [readOnly]);

  // Sync sticky mobile Ctrl & Alt modifier states live.
  useEffect(() => {
    surfaceRef.current?.setStickyCtrl(stickyCtrl);
  }, [stickyCtrl]);

  useEffect(() => {
    surfaceRef.current?.setStickyAlt(stickyAlt);
  }, [stickyAlt]);

  // Sync font size live.
  useEffect(() => {
    surfaceRef.current?.setFontSize(effectiveFontSize);
  }, [effectiveFontSize]);

  // Sync Fit vs Mirror mode live (claiming/resizing or disowning Rex cleanly).
  useEffect(() => {
    const surface = surfaceRef.current;
    if (!surface) return;
    surface.setSizeMode(sizeMode);
    if (sizeMode === "mirror") {
      sendDisownCmd();
    }
  }, [sizeMode, sendDisownCmd]);

  return (
    <div className="gt-stage no-swipe" style={{ backgroundColor: bgColor }}>
      <div ref={hostRef} className="gt-host" />

      {searchOpen && (
        <div className="gt-search" role="search" aria-label="Find in terminal">
          <IconSearch size={13} />
          <input
            ref={searchInputRef}
            type="text"
            className="gt-search-input"
            value={searchState.query}
            placeholder="Find in scrollback…"
            aria-label="Search terminal scrollback"
            onChange={(e) => handleSearchChange(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape") {
                e.preventDefault();
                e.stopPropagation();
                closeSearch();
              } else if (e.key === "Enter") {
                e.preventDefault();
                if (e.shiftKey) handleSearchPrev();
                else handleSearchNext();
              }
            }}
          />
          {searchState.query && (
            <span className={`gt-search-count${searchState.total === 0 ? " is-empty" : ""}`}>
              {searchState.total > 0 ? `${searchState.current}/${searchState.total}` : "0/0"}
            </span>
          )}
          <button
            type="button"
            className="gt-search-btn"
            disabled={searchState.total === 0}
            onClick={handleSearchPrev}
            title="Previous match (⇧↵)"
            aria-label="Previous match"
          >
            <IconUp size={13} />
          </button>
          <button
            type="button"
            className="gt-search-btn"
            disabled={searchState.total === 0}
            onClick={handleSearchNext}
            title="Next match (↵)"
            aria-label="Next match"
          >
            <IconDown size={13} />
          </button>
          <button
            type="button"
            className="gt-search-btn"
            onClick={closeSearch}
            title="Close search (Esc)"
            aria-label="Close search"
          >
            <IconX size={13} />
          </button>
        </div>
      )}

      {hoverUrl && (
        <div className="gt-url-tip" aria-hidden="true">
          <span className="gt-url-text">{hoverUrl}</span>
          <span className="gt-url-hint">⌘ Click</span>
        </div>
      )}

      {status === "loading" && (
        <div className="gt-overlay" aria-live="polite">
          <span>Connecting terminal…</span>
        </div>
      )}

      {status === "error" && (
        <div className="gt-overlay is-err" role="alert">
          <span>{errorMsg ?? "Terminal stream disconnected."}</span>
          <button type="button" className="btn btn-small" onClick={() => setEpoch((e) => e + 1)}>
            Reconnect
          </button>
        </div>
      )}

      {scrollState.scrolledUp && (
        <button
          type="button"
          className={`gt-jump${scrollState.hasNewOutput ? " has-new" : ""}`}
          onClick={() => surfaceRef.current?.scrollToBottom()}
          aria-label="Scroll to bottom"
        >
          {scrollState.hasNewOutput && <span>New output</span>}
          <IconDown size={13} />
        </button>
      )}
    </div>
  );
});

export default GhosttyCanvas;
