import {
  forwardRef,
  useCallback,
  useEffect,
  useImperativeHandle,
  useRef,
  useState,
} from "react";
import { FitAddon, Ghostty, Terminal } from "ghostty-web";
import wasmUrl from "ghostty-web/ghostty-vt.wasm?url";
import { get, post } from "./api";
import { IconDown } from "./icons";
import {
  GHOSTTY_DARK_THEME,
  GHOSTTY_LIGHT_THEME,
  decodeBase64Bytes,
  enqueueTerminalChunk,
  mergeRexTheme,
  type GhosttyTheme,
  type RexThemePayload,
} from "./terminal-data";
import { useToast } from "./ui";

// Load Ghostty's WASM module once from a `'self'` asset URL so `connect-src 'self'`
// stays strict and re-opening drawers or switching agents is instant (<5ms).
let ghosttyPromise: Promise<Ghostty> | null = null;
function loadGhostty(): Promise<Ghostty> {
  if (!ghosttyPromise) {
    ghosttyPromise = Ghostty.load(wasmUrl).catch((err) => {
      ghosttyPromise = null;
      throw err;
    });
  }
  return ghosttyPromise;
}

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

export type GhosttyCanvasHandle = {
  sendInput: (seq: string) => void;
  focus: () => void;
  blur: () => void;
  scrollToBottom: () => void;
  reconnect: () => void;
};

type StreamStatus = "loading" | "live" | "poll" | "reconnecting" | "exited" | "error";

const FONT_FAMILY = 'ui-monospace, "SF Mono", SFMono-Regular, Menlo, Monaco, Consolas, monospace';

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
    onStatusChange?: (status: StreamStatus) => void;
  }
>(function GhosttyCanvas(
  { docketId, block, screenUrl, remote = false, readOnly = false, phone = false, autoFocus = false, onStatusChange },
  ref,
) {
  const toast = useToast();
  const colorMode = useColorMode();
  const baseTheme = colorMode === "dark" ? GHOSTTY_DARK_THEME : GHOSTTY_LIGHT_THEME;

  const hostRef = useRef<HTMLDivElement>(null);
  const termRef = useRef<Terminal | null>(null);
  const fitRef = useRef<FitAddon | null>(null);
  const esRef = useRef<EventSource | null>(null);
  const pendingReplaceRef = useRef<Uint8Array | string | null>(null);
  const inputQueueRef = useRef<string[]>([]);
  const drainingRef = useRef(false);
  const pollPulseRef = useRef<() => void>(() => {});
  const readOnlyRef = useRef(readOnly);
  readOnlyRef.current = readOnly;

  const [status, setStatus] = useState<StreamStatus>("loading");
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [scrolledUp, setScrolledUp] = useState(false);
  const [bgColor, setBgColor] = useState<string>(baseTheme.background);
  const [epoch, setEpoch] = useState(0);

  useEffect(() => {
    setBgColor(baseTheme.background);
  }, [baseTheme.background]);

  useEffect(() => {
    onStatusChange?.(status);
  }, [status, onStatusChange]);

  const drainQueue = useCallback(() => {
    if (drainingRef.current) return;
    const next = inputQueueRef.current.shift();
    if (!next) return;
    drainingRef.current = true;
    post<{ ok: boolean }>(`/api/dockets/${encodeURIComponent(docketId)}/terminal/input`, {
      data: next,
      block,
    })
      .then(
        () => {
          drainingRef.current = false;
          pollPulseRef.current();
          if (inputQueueRef.current.length > 0) drainQueue();
        },
        (err: Error) => {
          drainingRef.current = false;
          inputQueueRef.current = [];
          toast(err.message || "Couldn't write to terminal", "error");
        },
      );
  }, [docketId, block, toast]);

  const sendInput = useCallback(
    (seq: string) => {
      if (!seq || readOnlyRef.current) return;
      enqueueTerminalChunk(inputQueueRef.current, seq);
      drainQueue();
    },
    [drainQueue],
  );

  useImperativeHandle(
    ref,
    () => ({
      sendInput,
      focus: () => termRef.current?.focus(),
      blur: () => termRef.current?.blur(),
      scrollToBottom: () => {
        const term = termRef.current;
        if (!term) return;
        term.scrollToBottom();
        setScrolledUp(false);
        if (pendingReplaceRef.current) {
          const buf = pendingReplaceRef.current;
          pendingReplaceRef.current = null;
          term.write("\x1b[3J");
          term.write(buf);
        }
      },
      reconnect: () => setEpoch((e) => e + 1),
    }),
    [sendInput],
  );

  // Mount Ghostty terminal + connect live VT SSE stream (with graceful HTTP snapshot
  // fallback if SSE is unavailable or buffered by an intermediate proxy like `wh share`).
  useEffect(() => {
    const container = hostRef.current;
    if (!container) return;

    let disposed = false;
    let term: Terminal | null = null;
    let fit: FitAddon | null = null;
    let es: EventSource | null = null;
    let rafId = 0;
    let settleTimer = 0;
    let sseFallbackTimer = 0;
    let pollTimer = 0;
    let pulseTimers: number[] = [];
    let hasReceivedData = false;
    let sseConnected = false;
    let pollingActive = false;
    let lastSnapshot = "";
    let currentTheme: GhosttyTheme = baseTheme;

    setStatus("loading");
    setErrorMsg(null);
    setScrolledUp(false);
    pendingReplaceRef.current = null;
    inputQueueRef.current = [];
    drainingRef.current = false;
    pollPulseRef.current = () => {};

    const qs = block ? `?block=${encodeURIComponent(block)}` : "";
    const streamUrl = `/api/dockets/${encodeURIComponent(docketId)}/terminal/stream${qs}`;
    const fallbackUrl =
      screenUrl ??
      `/api/dockets/${encodeURIComponent(docketId)}/screen?${block ? `block=${encodeURIComponent(block)}&` : ""}lines=400&format=vt`;

    const paintReplace = (payload: Uint8Array | string) => {
      if (!term) return;
      if (term.getViewportY() > 0.5) {
        pendingReplaceRef.current = payload;
        return;
      }
      // Clear scrollback + screen before painting the snapshot so old frames don't duplicate.
      term.write("\x1b[3J");
      term.write(payload);
    };

    const startHttpFallback = () => {
      if (disposed || pollingActive || sseConnected) return;
      pollingActive = true;
      es?.close();
      es = null;
      esRef.current = null;

      const pollOnce = () => {
        if (disposed) return;
        get<{ text?: string }>(fallbackUrl)
          .then((res) => {
            if (disposed || !term) return;
            const raw = res?.text ?? "";
            if (!hasReceivedData || raw !== lastSnapshot) {
              hasReceivedData = true;
              lastSnapshot = raw;
              const normalized = raw.replace(/\r\n/g, "\n").replace(/\n/g, "\r\n");
              paintReplace(`\x1b[2J\x1b[H${normalized}`);
            }
            setStatus("poll");
            setErrorMsg(null);
          })
          .catch((err: Error) => {
            if (disposed) return;
            if (!hasReceivedData) {
              setStatus("error");
              setErrorMsg(err.message || "Couldn't load terminal screen.");
            }
          })
          .finally(() => {
            if (!disposed) {
              pollTimer = window.setTimeout(pollOnce, document.hidden ? 3500 : 850);
            }
          });
      };

      pollPulseRef.current = () => {
        pulseTimers.forEach((t) => window.clearTimeout(t));
        pulseTimers = [
          window.setTimeout(() => {
            window.clearTimeout(pollTimer);
            pollOnce();
          }, 90),
          window.setTimeout(() => {
            window.clearTimeout(pollTimer);
            pollOnce();
          }, 360),
        ];
      };

      pollOnce();
    };

    void loadGhostty()
      .then((ghostty) => {
        if (disposed) return;

        container.innerHTML = "";
        term = new Terminal({
          ghostty,
          fontSize: phone ? 11 : 13,
          fontFamily: FONT_FAMILY,
          cursorBlink: true,
          cursorStyle: "bar",
          scrollback: 5000,
          disableStdin: readOnlyRef.current,
          theme: currentTheme,
        });
        fit = new FitAddon();
        term.loadAddon(fit);
        term.open(container);

        // Prevent iOS Safari zoom when Ghostty focuses its hidden textarea.
        if (term.textarea) {
          term.textarea.style.fontSize = "16px";
          term.textarea.setAttribute("inputmode", readOnlyRef.current ? "none" : "text");
        }
        if (!autoFocus || phone || readOnlyRef.current) {
          term.blur();
        }

        // Custom keyboard fixes:
        // 1. Shift+Tab emits backtab (\x1b[Z) for Claude Code mode switching
        //    (ghostty-web@0.4.0 maps Shift+Tab to plain \t).
        // 2. Cmd+C copies selection on macOS instead of sending anything to PTY.
        // 3. Cmd+K / Cmd+, pass cleanly to Wheelhouse global shortcuts.
        term.attachCustomKeyEventHandler((ev: KeyboardEvent) => {
          if (ev.key === "Tab" && ev.shiftKey && !ev.ctrlKey && !ev.altKey && !ev.metaKey) {
            sendInput("\x1b[Z");
            return true;
          }
          if (ev.metaKey && !ev.ctrlKey && !ev.altKey) {
            const k = ev.key.toLowerCase();
            if (k === "c") {
              const sel = term?.getSelection();
              if (sel) {
                void navigator.clipboard?.writeText(sel).then(
                  () => toast("Copied selection"),
                  () => {},
                );
              }
              return true;
            }
            if (k === "k" || k === ",") {
              return true;
            }
          }
          return false;
        });

        term.onData((data) => {
          sendInput(data);
        });

        term.onResize(() => {
          if (pollingActive && lastSnapshot && term) {
            const normalized = lastSnapshot.replace(/\r\n/g, "\n").replace(/\n/g, "\r\n");
            paintReplace(`\x1b[2J\x1b[H${normalized}`);
          }
        });

        term.onScroll((viewportY) => {
          const up = viewportY > 0.5;
          setScrolledUp(up);
          if (!up && pendingReplaceRef.current && term) {
            const buf = pendingReplaceRef.current;
            pendingReplaceRef.current = null;
            term.write("\x1b[3J");
            term.write(buf);
          }
        });

        fit.fit();
        fit.observeResize();
        rafId = window.requestAnimationFrame(() => {
          if (!disposed) fit?.fit();
        });
        settleTimer = window.setTimeout(() => {
          if (!disposed) fit?.fit();
        }, 120);

        termRef.current = term;
        fitRef.current = fit;

        // Open live SSE VT byte stream; if a buffering proxy prevents `hello` from arriving,
        // switch seamlessly to fast HTTP snapshot polling into Ghostty.
        // Remote streams may spend a brief hop negotiating worker WS upgrade after HTTP headers
        // open, so once `onopen` proves the proxy isn't buffering, give `hello` extra headroom.
        es = new EventSource(streamUrl);
        esRef.current = es;
        sseFallbackTimer = window.setTimeout(() => {
          if (!sseConnected && !disposed) startHttpFallback();
        }, remote ? 1200 : 650);

        es.onopen = () => {
          if (disposed || sseConnected || pollingActive) return;
          window.clearTimeout(sseFallbackTimer);
          sseFallbackTimer = window.setTimeout(() => {
            if (!sseConnected && !disposed) startHttpFallback();
          }, remote ? 3500 : 1400);
        };

        es.addEventListener("hello", (ev: MessageEvent) => {
          if (disposed || pollingActive) return;
          sseConnected = true;
          window.clearTimeout(sseFallbackTimer);
          try {
            const info = JSON.parse(ev.data) as { mode?: string };
            setStatus(info.mode === "live" ? "live" : "poll");
          } catch {
            setStatus("live");
          }
          setErrorMsg(null);
        });

        es.addEventListener("data", (ev: MessageEvent) => {
          if (disposed || !term || pollingActive) return;
          try {
            const payload = JSON.parse(ev.data) as { b64?: string; replace?: boolean };
            if (!payload.b64) return;
            hasReceivedData = true;
            const bytes = decodeBase64Bytes(payload.b64);
            if (payload.replace) {
              paintReplace(bytes);
            } else {
              term.write(bytes);
            }
          } catch {
            /* ignore malformed frame */
          }
        });

        es.addEventListener("theme", (ev: MessageEvent) => {
          if (disposed || !term) return;
          try {
            const payload = JSON.parse(ev.data) as RexThemePayload;
            currentTheme = mergeRexTheme(baseTheme, payload);
            term.renderer?.setTheme(currentTheme);
            setBgColor(currentTheme.background);
            if (term.wasmTerm) {
              term.renderer?.render(term.wasmTerm, true, term.viewportY, term as never);
            }
          } catch {
            /* ignore invalid theme */
          }
        });

        es.addEventListener("exit", () => {
          if (!disposed) setStatus("exited");
        });

        es.addEventListener("end", () => {
          if (disposed) return;
          es?.close();
          setStatus("exited");
        });

        es.onerror = () => {
          if (disposed || pollingActive) return;
          if (!sseConnected) {
            window.clearTimeout(sseFallbackTimer);
            startHttpFallback();
          } else {
            setStatus("reconnecting");
          }
        };
      })
      .catch((err: Error) => {
        if (disposed) return;
        setStatus("error");
        setErrorMsg(err?.message || "Couldn't initialize Ghostty terminal.");
      });

    return () => {
      disposed = true;
      window.cancelAnimationFrame(rafId);
      window.clearTimeout(settleTimer);
      window.clearTimeout(sseFallbackTimer);
      window.clearTimeout(pollTimer);
      pulseTimers.forEach((t) => window.clearTimeout(t));
      pulseTimers = [];
      pollPulseRef.current = () => {};
      es?.close();
      esRef.current = null;
      fit?.dispose();
      fitRef.current = null;
      term?.dispose();
      termRef.current = null;
      if (container) container.innerHTML = "";
    };
  }, [docketId, block, screenUrl, remote, baseTheme, phone, autoFocus, epoch, sendInput, toast]);

  // Keep readOnly synced onto the open Terminal instance without tearing down the stream.
  useEffect(() => {
    const term = termRef.current;
    if (!term) return;
    term.options.disableStdin = readOnly;
    if (term.textarea) {
      term.textarea.setAttribute("inputmode", readOnly ? "none" : "text");
    }
  }, [readOnly]);

  // Mobile natural touch scrolling (capture phase):
  // - Vertical finger drag scrolls Ghostty scrollback cleanly without popping up iOS keyboard.
  // - Clean tap focuses the terminal keyboard (unless readOnly).
  useEffect(() => {
    const host = hostRef.current;
    if (!host) return;
    let startY = 0;
    let lastY = 0;
    let accumPx = 0;
    let moved = false;

    const onTouchStart = (e: TouchEvent) => {
      if (e.touches.length !== 1) return;
      startY = e.touches[0].clientY;
      lastY = startY;
      accumPx = 0;
      moved = false;
    };

    const onTouchMove = (e: TouchEvent) => {
      if (e.touches.length !== 1) return;
      const y = e.touches[0].clientY;
      const dy = y - lastY;
      lastY = y;
      if (!moved && Math.abs(y - startY) > 8) moved = true;
      if (!moved) return;
      const term = termRef.current;
      if (!term) return;
      e.preventDefault();
      accumPx += dy;
      const lineH = term.renderer?.charHeight || 16;
      const lines = Math.trunc(accumPx / lineH);
      if (lines !== 0) {
        accumPx -= lines * lineH;
        // Dragging finger DOWN (dy > 0) reveals older scrollback (scrollLines negative).
        term.scrollLines(-lines);
      }
    };

    const onTouchEnd = (e: TouchEvent) => {
      if (moved || readOnlyRef.current) {
        e.stopPropagation();
        if (moved) e.preventDefault();
      }
    };

    host.addEventListener("touchstart", onTouchStart, { capture: true, passive: true });
    host.addEventListener("touchmove", onTouchMove, { capture: true, passive: false });
    host.addEventListener("touchend", onTouchEnd, { capture: true, passive: false });
    return () => {
      host.removeEventListener("touchstart", onTouchStart, { capture: true });
      host.removeEventListener("touchmove", onTouchMove, { capture: true });
      host.removeEventListener("touchend", onTouchEnd, { capture: true });
    };
  }, []);

  return (
    <div className="gt-stage" style={{ backgroundColor: bgColor }}>
      <div ref={hostRef} className="gt-host" />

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

      {scrolledUp && (
        <button
          type="button"
          className="gt-jump"
          onClick={() => {
            const term = termRef.current;
            if (!term) return;
            term.scrollToBottom();
            setScrolledUp(false);
            if (pendingReplaceRef.current) {
              const buf = pendingReplaceRef.current;
              pendingReplaceRef.current = null;
              term.write("\x1b[3J");
              term.write(buf);
            }
          }}
          aria-label="Scroll to bottom"
        >
          <IconDown size={14} />
        </button>
      )}
    </div>
  );
});

export default GhosttyCanvas;
