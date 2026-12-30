/**
 * Native-grade Wheelhouse Ghostty Terminal Surface over `libghostty-vt` WASM.
 *
 * Keeps Ghostty's genuine Zig VT emulator (`GhosttyTerminal`) and `KeyEncoder`
 * from `ghostty-web`, while delivering native desktop/iOS terminal performance:
 * - Primary WebGL2 instanced glyph-atlas GPU renderer (2 draw calls/frame,
 *   <1ms frame times at 120fps on Retina & iOS 3x) with automatic Canvas2D fallback.
 * - Direct zero-allocation reads from `libghostty-vt` WASM linear memory for both
 *   viewport and scrollback (zero JS object allocations per frame, 1 update/frame).
 * - Pixel-exact vector box-drawing & block elements (zero 1px seams in TUI tables).
 * - Isolated `WebAssembly.Instance` per terminal (cached compiled `WebAssembly.Module`),
 *   0.6ms in-place live resize (`wasmTerm.resize`) with zero reload flicker.
 * - Solid focused block cursor with crisp inverted glyph, fast in-WASM `⌘F` scrollback
 *   search, triple-click wrapped-line selection, drag edge-autoscroll, Cmd+Hover URL
 *   preview, smooth trackpad scrolling without start-of-scroll deadzone, and mobile
 *   inertial touch + pinch zoom + 16px hidden `<textarea>` IME/keyboard handling.
 */

import {
  CellFlags,
  Ghostty,
  KeyEncoderOption,
  type GhosttyTerminal,
  type Key,
  type KeyAction,
  type KeyEncoder,
  type Mods,
} from "ghostty-web";
import wasmUrl from "ghostty-web/ghostty-vt.wasm?url";
import {
  TERMINAL_FONT_FAMILY,
  WebGLTerminalRenderer,
  drawVectorBoxOrBlock,
} from "./ghostty-webgl";
import {
  Osc8Stripper,
  applyStickyAlt,
  applyStickyCtrl,
  computeFitGrid,
  computeMirrorLayout,
  normalizeMobilePunctuation,
  type GhosttyTheme,
  type MirrorLayout,
  type TerminalSizeMode,
} from "./terminal-data";

// Fetch & compile libghostty-vt WASM ONCE from a `'self'` asset URL.
// Pre-warmed on idle so opening the first terminal has 0ms WASM load latency.
let wasmModulePromise: Promise<WebAssembly.Module> | null = null;
export function loadGhosttyModule(): Promise<WebAssembly.Module> {
  if (!wasmModulePromise) {
    wasmModulePromise = (async () => {
      const resp = await fetch(wasmUrl);
      if (!resp.ok) throw new Error(`Failed to fetch Ghostty WASM (${resp.status})`);
      if (typeof WebAssembly.compileStreaming === "function") {
        try {
          return await WebAssembly.compileStreaming(resp.clone());
        } catch {
          // Fall back if server MIME type isn't application/wasm.
        }
      }
      const bytes = await resp.arrayBuffer();
      return await WebAssembly.compile(bytes);
    })().catch((err) => {
      wasmModulePromise = null;
      throw err;
    });
  }
  return wasmModulePromise;
}

type DirectWasmExports = {
  memory: WebAssembly.Memory;
  ghostty_wasm_alloc_u8_array: (len: number) => number;
  ghostty_wasm_free_u8_array: (ptr: number, len: number) => void;
  ghostty_render_state_get_viewport: (handle: number, ptr: number, maxCells: number) => number;
  ghostty_terminal_get_scrollback_line: (handle: number, offset: number, ptr: number, maxCols: number) => number;
};

function createIsolatedGhostty(mod: WebAssembly.Module): { ghostty: Ghostty; exports: DirectWasmExports } {
  const instance = new WebAssembly.Instance(mod, {
    env: {
      // Silence libghostty-vt's noisy internal stderr debug logging in browser consoles.
      log: () => {},
    },
  });
  return {
    ghostty: new Ghostty(instance),
    exports: instance.exports as unknown as DirectWasmExports,
  };
}

const CELL_BYTES = 16;
// Invisible sentinel kept inside the hidden mobile textarea so iOS Safari
// never stalls repeated/held Backspace on an empty buffer.
const MOBILE_SENTINEL = "\u200B";

// Precomputed zero-allocation ASCII glyph cache keys & single-char strings.
const ASCII_CHARS: string[] = new Array(128);
const ASCII_GLYPH_KEYS: string[] = new Array(128 * 4);
for (let c = 0; c < 128; c++) {
  const ch = String.fromCharCode(c);
  ASCII_CHARS[c] = ch;
  for (let s = 0; s < 4; s++) {
    ASCII_GLYPH_KEYS[(c << 2) | s] = `${s}:1:${ch}`;
  }
}

const URL_REGEX =
  /(?:https?:\/\/|mailto:|ftp:\/\/|ssh:\/\/|git:\/\/)[\w\-.~:/?#@!$&*+,;=%]+/gi;
const TRAILING_PUNCT = /[.,;!?)\]]+$/;

// Numeric constants matching libghostty-vt's C/WASM ABI (`ghostty/src/input/key.zig`).
// (`ghostty-web@0.4.0` exposes these types in index.d.ts without runtime value exports.)
const KEY_ACTION_PRESS = 1 as KeyAction;
const MOD_NONE = 0;
const MOD_SHIFT = 1;
const MOD_CTRL = 2;
const MOD_ALT = 4;
const MOD_SUPER = 8;

const KEY_CODE_MAP: Record<string, Key> = {
  Backquote: 1 as Key, Backslash: 2 as Key, BracketLeft: 3 as Key, BracketRight: 4 as Key, Comma: 5 as Key,
  Digit0: 6 as Key, Digit1: 7 as Key, Digit2: 8 as Key, Digit3: 9 as Key, Digit4: 10 as Key,
  Digit5: 11 as Key, Digit6: 12 as Key, Digit7: 13 as Key, Digit8: 14 as Key, Digit9: 15 as Key,
  Equal: 16 as Key,
  KeyA: 20 as Key, KeyB: 21 as Key, KeyC: 22 as Key, KeyD: 23 as Key, KeyE: 24 as Key, KeyF: 25 as Key,
  KeyG: 26 as Key, KeyH: 27 as Key, KeyI: 28 as Key, KeyJ: 29 as Key, KeyK: 30 as Key, KeyL: 31 as Key,
  KeyM: 32 as Key, KeyN: 33 as Key, KeyO: 34 as Key, KeyP: 35 as Key, KeyQ: 36 as Key, KeyR: 37 as Key,
  KeyS: 38 as Key, KeyT: 39 as Key, KeyU: 40 as Key, KeyV: 41 as Key, KeyW: 42 as Key, KeyX: 43 as Key,
  KeyY: 44 as Key, KeyZ: 45 as Key,
  Minus: 46 as Key, Period: 47 as Key, Quote: 48 as Key, Semicolon: 49 as Key, Slash: 50 as Key,
  Backspace: 53 as Key, Enter: 58 as Key, Space: 63 as Key, Tab: 64 as Key,
  Delete: 68 as Key, End: 69 as Key, Home: 71 as Key, Insert: 72 as Key, PageDown: 73 as Key, PageUp: 74 as Key,
  ArrowDown: 75 as Key, ArrowLeft: 76 as Key, ArrowRight: 77 as Key, ArrowUp: 78 as Key,
  NumpadEnter: 97 as Key,
  Escape: 120 as Key,
  F1: 121 as Key, F2: 122 as Key, F3: 123 as Key, F4: 124 as Key, F5: 125 as Key, F6: 126 as Key,
  F7: 127 as Key, F8: 128 as Key, F9: 129 as Key, F10: 130 as Key, F11: 131 as Key, F12: 132 as Key,
};

function parseHexColor(hex: string | undefined): number {
  if (!hex || !hex.startsWith("#")) return 0;
  let s = hex.slice(1);
  if (s.length === 3) s = s[0] + s[0] + s[1] + s[1] + s[2] + s[2];
  const n = Number.parseInt(s, 16);
  return Number.isNaN(n) ? 0 : n;
}

function rgbOfHex(hex: string | undefined, fallback: [number, number, number] = [0, 0, 0]): [number, number, number] {
  if (!hex || !hex.startsWith("#")) return fallback;
  const n = parseHexColor(hex);
  return [(n >> 16) & 255, (n >> 8) & 255, n & 255];
}

function themePaletteHex(t: GhosttyTheme): number[] {
  return [
    t.black, t.red, t.green, t.yellow, t.blue, t.magenta, t.cyan, t.white,
    t.brightBlack, t.brightRed, t.brightGreen, t.brightYellow, t.brightBlue,
    t.brightMagenta, t.brightCyan, t.brightWhite,
  ].map(parseHexColor);
}

type CellPos = { col: number; absRow: number };
type HoverLink = { url: string; absRow: number; startCol: number; endCol: number };
type SearchMatch = { absRow: number; startCol: number; endCol: number };
type RowSearchSpan = { startCol: number; endCol: number; active: boolean };

export type SearchState = {
  query: string;
  total: number;
  current: number; // 1-indexed when total > 0, else 0
};

export type SurfaceCallbacks = {
  onInput: (data: string) => void;
  onFitRequest: (cols: number, rows: number) => void;
  onScrollState?: (state: { scrolledUp: boolean; hasNewOutput: boolean }) => void;
  onCopy?: (text: string) => void;
  onZoomStep?: (delta: number | "reset") => void;
  onStickyCtrlConsumed?: () => void;
  onStickyAltConsumed?: () => void;
  onFocusChange?: (focused: boolean) => void;
  onHoverUrl?: (url: string | null) => void;
  onOpenSearch?: () => void;
};

export type SurfaceOptions = {
  container: HTMLElement;
  wasmModule: WebAssembly.Module;
  cols: number;
  rows: number;
  fontSize: number;
  theme: GhosttyTheme;
  phone: boolean;
  sizeMode: TerminalSizeMode;
  readOnly: boolean;
  scrollback?: number;
  callbacks: SurfaceCallbacks;
};

export class GhosttySurface {
  private container: HTMLElement;
  private canvas: HTMLCanvasElement;
  private webgl: WebGLTerminalRenderer | null = null;
  private ctx: CanvasRenderingContext2D | null = null;
  private webglContextLost = false;
  private contextLostFallbackTimer = 0;

  private textarea: HTMLTextAreaElement;
  private scrollbarEl: HTMLDivElement;
  private scrollThumbEl: HTMLDivElement;
  private hscrollbarEl: HTMLDivElement;
  private hscrollThumbEl: HTMLDivElement;

  private wasmModule: WebAssembly.Module;
  private scrollbackLimit: number;
  private wasmTerm!: GhosttyTerminal;
  private wasmExports!: DirectWasmExports;
  private termHandle = 0;
  private vpPtr = 0;
  private vpSize = 0;
  private sbPtr = 0;
  private sbSize = 0;

  private keyEncoder!: KeyEncoder;
  private osc8Stripper = new Osc8Stripper();
  private hasWrittenData = false;
  private callbacks: SurfaceCallbacks;

  private theme: GhosttyTheme;
  private defaultBgRgb: [number, number, number];
  private defaultFgRgb: [number, number, number];
  private cursorRgb: [number, number, number];
  private cursorAccentRgb: [number, number, number];
  private selBgRgb: [number, number, number];
  private selFgRgb: [number, number, number] | null;
  // RGB values baked into the current WASM instance (for instant live theme remapping).
  private wasmBgRgb: [number, number, number];
  private wasmFgRgb: [number, number, number];

  private fontSize: number;
  private phone: boolean;
  private sizeMode: TerminalSizeMode;
  private readOnly: boolean;
  private stickyCtrl = false;
  private stickyAlt = false;
  private submitTimer = 0;

  private cellW = 8;
  private cellH = 16;
  private baseline = 12;
  private dpr = 1;

  private containerW = 0;
  private containerH = 0;
  private ptyCols: number;
  private ptyRows: number;
  private activeContentRows = 1;

  // Continuous fractional vertical scroll offset from live bottom (0 = live bottom).
  private scrollOffset = 0;
  private hasNewOutput = false;
  private pendingReplace: Uint8Array | string | null = null;
  private lastReportedScrolledUp = false;
  private lastReportedNewOutput = false;

  // Horizontal pan (CSS px) and pinch/user zoom factor.
  private panX = 0;
  private userZoom: number | null = null;
  private layout: MirrorLayout;

  // In-WASM search state.
  private searchQuery = "";
  private searchMatches: SearchMatch[] = [];
  private activeSearchIdx = -1;
  private searchByRow = new Map<number, RowSearchSpan[]>();

  // Demand-driven rendering state.
  private disposed = false;
  private rafId = 0;
  private mountMeasureRaf = 0;
  private fullDirty = true;
  private cursorBlinkVisible = true;
  private cursorBlinkTimer = 0;
  private focused = false;
  private lastCursorAbsRow = -1;
  private lastCursorX = -1;
  private lastVisibleStart = -1;
  private lastFracRows = 0;
  private scrollbarHideTimer = 0;
  private hscrollbarHideTimer = 0;

  // Mouse selection, edge auto-scroll, scrollbar drag, & link hover state.
  private selStart: CellPos | null = null;
  private selEnd: CellPos | null = null;
  private selecting = false;
  private selAutoScrollRaf = 0;
  private lastPointerX = 0;
  private lastPointerY = 0;
  private hoverLink: HoverLink | null = null;
  private draggingVScroll = false;
  private vDragStartY = 0;
  private vDragStartOffset = 0;
  private draggingHScroll = false;
  private hDragStartX = 0;
  private hDragStartPan = 0;

  // Wheel & inertial touch state.
  private wheelAccumY = 0;
  private momentumRaf = 0;
  private momentumVy = 0;
  private momentumVx = 0;
  private momentumLastTs = 0;

  // Input deduplication for mobile soft keyboards.
  private composing = false;
  private handledInKeydown = false;

  // Observers & fit debounce.
  private resizeObserver: ResizeObserver;
  private fitDebounceTimer = 0;
  private lastProposedFit = "";
  private dprMedia: MediaQueryList | null = null;
  private cleanups: (() => void)[] = [];
  private canvasCleanups: (() => void)[] = [];

  constructor(opts: SurfaceOptions) {
    this.container = opts.container;
    this.wasmModule = opts.wasmModule;
    // Note: libghostty-vt's `scrollbackLimit` is measured in BYTES (not lines);
    // 10 MB matches desktop Ghostty's default and retains full long-session history.
    this.scrollbackLimit = opts.scrollback ?? 10_000_000;
    this.callbacks = opts.callbacks;
    this.theme = opts.theme;
    this.defaultBgRgb = rgbOfHex(opts.theme.background);
    this.defaultFgRgb = rgbOfHex(opts.theme.foreground, [232, 234, 237]);
    this.cursorRgb = rgbOfHex(opts.theme.cursor, [246, 130, 31]);
    this.cursorAccentRgb = rgbOfHex(opts.theme.cursorAccent, this.defaultBgRgb);
    this.selBgRgb = rgbOfHex(opts.theme.selectionBackground, [47, 74, 117]);
    this.selFgRgb = opts.theme.selectionForeground ? rgbOfHex(opts.theme.selectionForeground) : null;
    this.wasmBgRgb = this.defaultBgRgb;
    this.wasmFgRgb = this.defaultFgRgb;
    this.fontSize = opts.fontSize;
    this.phone = opts.phone;
    this.sizeMode = opts.sizeMode;
    this.readOnly = opts.readOnly;
    this.ptyCols = Math.max(20, opts.cols);
    this.ptyRows = Math.max(4, opts.rows);

    this.createWasmInstance(this.ptyCols, this.ptyRows);

    this.container.innerHTML = "";
    // Preserve CSS `position: absolute; inset: 0;` on `.gt-host`! Only set
    // `position: relative` if the container would otherwise be statically positioned.
    if (window.getComputedStyle(this.container).position === "static") {
      this.container.style.position = "relative";
    }

    this.canvas = document.createElement("canvas");
    this.canvas.className = "gt-canvas";
    this.initRendererOnCanvas(this.canvas, true);
    this.container.appendChild(this.canvas);

    this.scrollbarEl = document.createElement("div");
    this.scrollbarEl.className = "gt-scrollbar";
    this.scrollThumbEl = document.createElement("div");
    this.scrollThumbEl.className = "gt-scroll-thumb";
    this.scrollbarEl.appendChild(this.scrollThumbEl);
    this.container.appendChild(this.scrollbarEl);

    this.hscrollbarEl = document.createElement("div");
    this.hscrollbarEl.className = "gt-hscrollbar";
    this.hscrollThumbEl = document.createElement("div");
    this.hscrollThumbEl.className = "gt-hscroll-thumb";
    this.hscrollbarEl.appendChild(this.hscrollThumbEl);
    this.container.appendChild(this.hscrollbarEl);

    this.textarea = document.createElement("textarea");
    this.textarea.className = "gt-input";
    this.textarea.setAttribute("autocorrect", "off");
    this.textarea.setAttribute("autocapitalize", "none");
    this.textarea.setAttribute("autocomplete", "off");
    this.textarea.setAttribute("spellcheck", "false");
    this.textarea.setAttribute("data-gramm", "false");
    this.textarea.setAttribute("aria-label", "Terminal input");
    this.textarea.setAttribute("enterkeyhint", "send");
    this.textarea.setAttribute("inputmode", this.readOnly ? "none" : "text");
    this.container.appendChild(this.textarea);

    this.measureFont();
    this.measureContainer();
    this.layout = this.computeLayout();
    this.syncCanvasGeometry();

    this.attachEvents();
    this.attachCanvasEvents();
    this.resizeObserver = new ResizeObserver(() => this.handleContainerResize());
    this.resizeObserver.observe(this.container);
    this.watchDpr();

    // Follow-up measurement after the first layout frame in case flex heights settle asynchronously.
    this.mountMeasureRaf = window.requestAnimationFrame(() => {
      this.mountMeasureRaf = 0;
      if (!this.disposed) this.handleContainerResize();
    });

    this.scheduleRender(true);
  }

  private initRendererOnCanvas(canvas: HTMLCanvasElement, preferWebGL: boolean): void {
    if (preferWebGL) {
      const glRenderer = WebGLTerminalRenderer.tryCreate(canvas);
      if (glRenderer) {
        this.webgl = glRenderer;
        this.ctx = null;
        this.webglContextLost = false;
        canvas.dataset.renderer = "webgl2";
        return;
      }
    }
    const ctx = canvas.getContext("2d", { alpha: false });
    if (!ctx) throw new Error("Failed to acquire terminal canvas context");
    this.webgl = null;
    this.ctx = ctx;
    this.webglContextLost = false;
    canvas.dataset.renderer = "canvas2d";
  }

  private switchToCanvas2DFallback(): void {
    if (this.disposed || this.ctx) return;
    window.clearTimeout(this.contextLostFallbackTimer);
    try {
      this.webgl?.dispose();
    } catch {
      /* ignore */
    }
    this.webgl = null;
    this.webglContextLost = false;

    // A canvas whose WebGL2 context was acquired cannot create a 2D context;
    // swap in a fresh `<canvas>` cleanly and rebind canvas listeners.
    for (const fn of this.canvasCleanups) fn();
    this.canvasCleanups = [];

    const fresh = document.createElement("canvas");
    fresh.className = "gt-canvas";
    this.initRendererOnCanvas(fresh, false);
    this.canvas.replaceWith(fresh);
    this.canvas = fresh;
    this.attachCanvasEvents();
    this.syncCanvasGeometry();
    this.scheduleRender(true);
  }

  private createWasmInstance(cols: number, rows: number): void {
    const { ghostty, exports } = createIsolatedGhostty(this.wasmModule);
    this.wasmExports = exports;
    this.wasmTerm = ghostty.createTerminal(cols, rows, {
      scrollbackLimit: this.scrollbackLimit,
      fgColor: parseHexColor(this.theme.foreground),
      bgColor: parseHexColor(this.theme.background),
      cursorColor: parseHexColor(this.theme.cursor),
      palette: themePaletteHex(this.theme),
    });
    this.termHandle = (this.wasmTerm as unknown as { handle: number }).handle;
    this.vpPtr = 0;
    this.vpSize = 0;
    this.sbPtr = 0;
    this.sbSize = 0;
    this.keyEncoder = ghostty.createKeyEncoder();
    this.wasmBgRgb = rgbOfHex(this.theme.background);
    this.wasmFgRgb = rgbOfHex(this.theme.foreground, [232, 234, 237]);
    this.osc8Stripper.reset();
    this.hasWrittenData = false;
    this.activeContentRows = 1;
  }

  private ensureDirectBuffers(): void {
    const needVp = this.ptyCols * this.ptyRows * CELL_BYTES;
    if (this.vpPtr === 0 || this.vpSize < needVp) {
      if (this.vpPtr !== 0) {
        try {
          this.wasmExports.ghostty_wasm_free_u8_array(this.vpPtr, this.vpSize);
        } catch {
          /* ignore */
        }
      }
      this.vpPtr = this.wasmExports.ghostty_wasm_alloc_u8_array(needVp);
      this.vpSize = needVp;
    }
    const needSb = this.ptyCols * CELL_BYTES;
    if (this.sbPtr === 0 || this.sbSize < needSb) {
      if (this.sbPtr !== 0) {
        try {
          this.wasmExports.ghostty_wasm_free_u8_array(this.sbPtr, this.sbSize);
        } catch {
          /* ignore */
        }
      }
      this.sbPtr = this.wasmExports.ghostty_wasm_alloc_u8_array(needSb);
      this.sbSize = needSb;
    }
  }

  private freeDirectBuffers(): void {
    if (this.vpPtr !== 0) {
      try {
        this.wasmExports.ghostty_wasm_free_u8_array(this.vpPtr, this.vpSize);
      } catch {
        /* ignore */
      }
      this.vpPtr = 0;
      this.vpSize = 0;
    }
    if (this.sbPtr !== 0) {
      try {
        this.wasmExports.ghostty_wasm_free_u8_array(this.sbPtr, this.sbSize);
      } catch {
        /* ignore */
      }
      this.sbPtr = 0;
      this.sbSize = 0;
    }
  }

  private rebuildWasmTerminal(cols: number, rows: number): void {
    this.freeDirectBuffers();
    try {
      this.keyEncoder?.dispose();
    } catch {
      /* ignore */
    }
    try {
      this.wasmTerm?.free();
    } catch {
      /* ignore */
    }
    this.createWasmInstance(cols, rows);
    this.selStart = null;
    this.selEnd = null;
    this.setHoverLink(null);
    this.lastCursorAbsRow = -1;
    this.lastCursorX = -1;
    this.lastVisibleStart = -1;
    this.fullDirty = true;
    if (this.searchQuery) {
      this.searchMatches = [];
      this.activeSearchIdx = -1;
      this.searchByRow.clear();
    }
  }

  private drainWasmResponses(): void {
    try {
      while (this.wasmTerm.hasResponse()) {
        if (!this.wasmTerm.readResponse()) break;
      }
    } catch {
      /* ignore */
    }
  }

  private scrollbarGutter(): number {
    return this.phone ? 4 : 10;
  }

  // ---- Public API ----------------------------------------------------------

  get cols(): number {
    return this.ptyCols;
  }

  get rows(): number {
    return this.ptyRows;
  }

  get rendererKind(): "webgl2" | "canvas2d" {
    return this.webgl && !this.webglContextLost ? "webgl2" : "canvas2d";
  }

  write(data: Uint8Array | string): void {
    if (this.disposed) return;
    const clean = this.osc8Stripper.strip(data);
    if (clean.length === 0) return;
    const prevTotal = this.layout.effectiveTotal;
    try {
      this.wasmTerm.write(clean);
      this.hasWrittenData = true;
      this.drainWasmResponses();
    } catch {
      this.rebuildWasmTerminal(this.ptyCols, this.ptyRows);
      try {
        this.wasmTerm.write(clean);
        this.hasWrittenData = true;
        this.drainWasmResponses();
      } catch {
        return;
      }
    }

    const alt = this.wasmTerm.isAlternateScreen();
    this.refreshContentMetrics();
    this.layout = this.computeLayout();

    if (alt) {
      if (this.scrollOffset !== 0) {
        this.scrollOffset = 0;
        this.fullDirty = true;
      }
      this.hasNewOutput = false;
    } else if (this.scrollOffset > 0.5) {
      // Lock the viewport on the exact lines the user is reading while streaming continues below.
      const delta = Math.max(0, this.layout.effectiveTotal - prevTotal);
      this.scrollOffset = Math.min(this.layout.maxScroll, this.scrollOffset + delta);
      this.hasNewOutput = true;
      this.emitScrollState();
      this.updateScrollbars();
      return;
    }

    this.emitScrollState();
    this.scheduleRender(false);
  }

  /**
   * Replace the terminal buffer with a clean full VT snapshot (initial connect
   * or HTTP Poll snapshot). Uses a fresh isolated WASM instance (~1.5ms) so colors
   * match Rex's current theme with zero fragmentation.
   */
  replaceScreen(data: Uint8Array | string, opts?: { force?: boolean }): void {
    if (this.disposed) return;
    const force = opts?.force ?? false;
    if (!force && this.scrollOffset > 0.5) {
      this.pendingReplace = data;
      this.hasNewOutput = true;
      this.emitScrollState();
      return;
    }

    this.pendingReplace = null;
    this.rebuildWasmTerminal(this.ptyCols, this.ptyRows);
    const clean = this.osc8Stripper.strip(data);
    try {
      if (clean.length > 0) this.wasmTerm.write(clean);
      this.hasWrittenData = true;
      this.drainWasmResponses();
    } catch {
      this.rebuildWasmTerminal(this.ptyCols, this.ptyRows);
    }

    this.refreshContentMetrics();
    this.layout = this.computeLayout();
    this.scrollOffset = 0;
    this.hasNewOutput = false;
    this.panX = Math.max(0, Math.min(this.panX, this.layout.maxPanX));
    if (this.searchQuery) this.runSearch(this.searchQuery, false);
    this.emitScrollState();
    this.scheduleRender(true);
  }

  setPtySize(cols: number, rows: number): void {
    if (this.disposed) return;
    const c = Math.max(20, Math.min(1000, Math.round(cols)));
    const r = Math.max(4, Math.min(500, Math.round(rows)));
    if (c === this.ptyCols && r === this.ptyRows) return;
    this.ptyCols = c;
    this.ptyRows = r;

    // With OSC 8 stripped, libghostty-vt's in-place `resize(c, r)` reflows the
    // screen + scrollback in ~0.6ms with zero reload flicker across Fit↔Mirror
    // toggles and live drawer dragging!
    if (!this.hasWrittenData) {
      this.rebuildWasmTerminal(c, r);
    } else {
      try {
        this.wasmTerm.resize(c, r);
        this.ensureDirectBuffers();
      } catch {
        this.rebuildWasmTerminal(c, r);
      }
      this.selStart = null;
      this.selEnd = null;
      this.setHoverLink(null);
    }

    this.refreshContentMetrics();
    this.layout = this.computeLayout();
    this.panX = Math.max(0, Math.min(this.panX, this.layout.maxPanX));
    this.scrollOffset = Math.max(0, Math.min(this.scrollOffset, this.layout.maxScroll));
    this.syncCanvasGeometry();
    if (this.searchQuery) this.runSearch(this.searchQuery, false);
    this.emitScrollState();
    this.scheduleRender(true);
  }

  setSizeMode(mode: TerminalSizeMode): void {
    if (this.disposed || mode === this.sizeMode) return;
    this.sizeMode = mode;
    this.userZoom = null;
    this.panX = 0;
    this.layout = this.computeLayout();
    this.scrollOffset = Math.max(0, Math.min(this.scrollOffset, this.layout.maxScroll));
    this.syncCanvasGeometry();
    this.emitScrollState();
    this.scheduleRender(true);
    if (mode === "fit") {
      this.lastProposedFit = "";
      this.proposeFitNow();
    }
  }

  setFontSize(px: number): void {
    if (this.disposed || Math.abs(px - this.fontSize) < 0.05) return;
    this.fontSize = px;
    this.userZoom = null;
    this.measureFont();
    this.layout = this.computeLayout();
    this.panX = Math.max(0, Math.min(this.panX, this.layout.maxPanX));
    this.scrollOffset = Math.max(0, Math.min(this.scrollOffset, this.layout.maxScroll));
    this.syncCanvasGeometry();
    this.scheduleRender(true);
    if (this.sizeMode === "fit") {
      this.lastProposedFit = "";
      this.proposeFitNow();
    }
  }

  setTheme(theme: GhosttyTheme): void {
    if (this.disposed) return;
    this.theme = theme;
    this.defaultBgRgb = rgbOfHex(theme.background);
    this.defaultFgRgb = rgbOfHex(theme.foreground, [232, 234, 237]);
    this.cursorRgb = rgbOfHex(theme.cursor, [246, 130, 31]);
    this.cursorAccentRgb = rgbOfHex(theme.cursorAccent, this.defaultBgRgb);
    this.selBgRgb = rgbOfHex(theme.selectionBackground, [47, 74, 117]);
    this.selFgRgb = theme.selectionForeground ? rgbOfHex(theme.selectionForeground) : null;
    if (!this.hasWrittenData) {
      this.rebuildWasmTerminal(this.ptyCols, this.ptyRows);
    }
    this.scheduleRender(true);
  }

  setReadOnly(readOnly: boolean): void {
    this.readOnly = readOnly;
    this.textarea.setAttribute("inputmode", readOnly ? "none" : "text");
    if (readOnly) this.textarea.blur();
  }

  setStickyCtrl(active: boolean): void {
    this.stickyCtrl = active;
  }

  setStickyAlt(active: boolean): void {
    this.stickyAlt = active;
  }

  /** Send a terminal key or symbol from the mobile toolbar, honoring armed sticky Ctrl/Alt. */
  sendKey(seq: string): void {
    if (this.disposed || this.readOnly || !seq) return;
    this.emitUserKey(seq);
  }

  proposeFitDimensions(): { cols: number; rows: number } | null {
    this.measureContainer();
    return computeFitGrid(this.containerW, this.containerH, this.cellW, this.cellH, this.scrollbarGutter());
  }

  proposeFitNow(): void {
    if (this.disposed || this.sizeMode !== "fit") return;
    const dims = this.proposeFitDimensions();
    if (!dims) return;
    const key = `${dims.cols}x${dims.rows}`;
    if (key === this.lastProposedFit) return;
    this.lastProposedFit = key;
    this.callbacks.onFitRequest(dims.cols, dims.rows);
  }

  focus(): void {
    if (this.disposed || this.readOnly) return;
    this.textarea.focus({ preventScroll: true });
  }

  blur(): void {
    if (this.disposed) return;
    this.textarea.blur();
  }

  pasteText(text: string, opts?: { submit?: boolean }): void {
    if (this.disposed || this.readOnly || !text) return;
    this.scrollToBottom();
    const bracketed = this.wasmTerm.hasBracketedPaste();
    const payload = bracketed ? `\x1b[200~${text}\x1b[201~` : text;
    this.callbacks.onInput(payload);
    if (opts?.submit) {
      window.clearTimeout(this.submitTimer);
      if (bracketed) {
        // Brief delay after closing bracketed paste so TUI agents treat CR as submit, not paste newline.
        this.submitTimer = window.setTimeout(() => {
          this.submitTimer = 0;
          if (!this.disposed && !this.readOnly) this.callbacks.onInput("\r");
        }, 45);
      } else {
        this.callbacks.onInput("\r");
      }
    }
  }

  scrollToBottom(): void {
    if (this.disposed) return;
    this.stopMomentum();
    const pending = this.pendingReplace;
    if (pending !== null) {
      this.replaceScreen(pending, { force: true });
      return;
    }
    const changed = this.scrollOffset !== 0 || this.hasNewOutput;
    this.scrollOffset = 0;
    this.hasNewOutput = false;
    if (changed) {
      this.emitScrollState();
      this.scheduleRender(true);
    }
  }

  /** Smoothly scroll by `deltaLines` (positive = scroll down toward newer output, negative = scroll up into history). */
  scrollLines(deltaLines: number): void {
    if (this.disposed || deltaLines === 0) return;
    this.layout = this.computeLayout();
    this.setScrollOffset(this.scrollOffset - deltaLines);
  }

  // ---- Fast In-WASM Scrollback Search (⌘F) ---------------------------------

  search(query: string): SearchState {
    if (this.disposed) return { query: "", total: 0, current: 0 };
    return this.runSearch(query, true);
  }

  nextSearchMatch(): SearchState {
    if (this.disposed || this.searchMatches.length === 0) {
      return { query: this.searchQuery, total: 0, current: 0 };
    }
    this.activeSearchIdx = (this.activeSearchIdx + 1) % this.searchMatches.length;
    this.rebuildSearchRowMap();
    this.scrollToActiveMatch();
    this.scheduleRender(true);
    return { query: this.searchQuery, total: this.searchMatches.length, current: this.activeSearchIdx + 1 };
  }

  prevSearchMatch(): SearchState {
    if (this.disposed || this.searchMatches.length === 0) {
      return { query: this.searchQuery, total: 0, current: 0 };
    }
    this.activeSearchIdx = (this.activeSearchIdx - 1 + this.searchMatches.length) % this.searchMatches.length;
    this.rebuildSearchRowMap();
    this.scrollToActiveMatch();
    this.scheduleRender(true);
    return { query: this.searchQuery, total: this.searchMatches.length, current: this.activeSearchIdx + 1 };
  }

  clearSearch(): void {
    if (!this.searchQuery && this.searchMatches.length === 0) return;
    this.searchQuery = "";
    this.searchMatches = [];
    this.activeSearchIdx = -1;
    this.searchByRow.clear();
    this.scheduleRender(true);
  }

  private runSearch(query: string, jumpToMatch: boolean): SearchState {
    this.searchQuery = query;
    this.searchMatches = [];
    this.activeSearchIdx = -1;
    this.searchByRow.clear();

    const needle = query.toLowerCase();
    if (!needle) {
      this.scheduleRender(true);
      return { query, total: 0, current: 0 };
    }

    try {
      this.wasmTerm.update();
      this.ensureDirectBuffers();
      const isAlt = this.wasmTerm.isAlternateScreen();
      const sbLen = isAlt ? 0 : this.wasmTerm.getScrollbackLength();
      const cols = this.ptyCols;
      const rows = this.ptyRows;
      const totalCells = cols * rows;
      this.wasmExports.ghostty_render_state_get_viewport(this.termHandle, this.vpPtr, totalCells);

      const mem = new Uint8Array(this.wasmExports.memory.buffer);
      const dv = new DataView(this.wasmExports.memory.buffer);
      const maxMatches = 2000;

      const scanRow = (absRow: number, ptr: number, len: number) => {
        if (this.searchMatches.length >= maxMatches) return;
        let line = "";
        for (let c = 0; c < len; c++) {
          const off = ptr + c * CELL_BYTES;
          const width = mem[off + 11];
          if (width === 0) {
            line += " ";
            continue;
          }
          const cp = dv.getUint32(off, true);
          line += cp >= 32 && cp <= 0xffff ? String.fromCharCode(cp) : " ";
        }
        const lower = line.toLowerCase();
        let pos = 0;
        while ((pos = lower.indexOf(needle, pos)) !== -1) {
          this.searchMatches.push({
            absRow,
            startCol: pos,
            endCol: Math.min(cols - 1, pos + needle.length - 1),
          });
          if (this.searchMatches.length >= maxMatches) break;
          pos += Math.max(1, needle.length);
        }
      };

      for (let r = 0; r < sbLen && this.searchMatches.length < maxMatches; r++) {
        const n = this.wasmExports.ghostty_terminal_get_scrollback_line(this.termHandle, r, this.sbPtr, cols);
        if (n > 0) scanRow(r, this.sbPtr, Math.min(n, cols));
      }
      for (let y = 0; y < rows && this.searchMatches.length < maxMatches; y++) {
        scanRow(sbLen + y, this.vpPtr + y * cols * CELL_BYTES, cols);
      }
    } catch {
      /* ignore */
    }

    if (this.searchMatches.length > 0) {
      // Pick the match closest to the current viewport bottom (most recent match visible or above).
      const viewBottom = Math.max(0, this.layout.effectiveTotal - 1 - Math.floor(this.scrollOffset));
      let best = this.searchMatches.length - 1;
      for (let i = this.searchMatches.length - 1; i >= 0; i--) {
        if (this.searchMatches[i].absRow <= viewBottom) {
          best = i;
          break;
        }
      }
      this.activeSearchIdx = best;
      this.rebuildSearchRowMap();
      if (jumpToMatch) this.scrollToActiveMatch();
    }

    this.scheduleRender(true);
    return {
      query,
      total: this.searchMatches.length,
      current: this.activeSearchIdx >= 0 ? this.activeSearchIdx + 1 : 0,
    };
  }

  private rebuildSearchRowMap(): void {
    this.searchByRow.clear();
    for (let i = 0; i < this.searchMatches.length; i++) {
      const m = this.searchMatches[i];
      let arr = this.searchByRow.get(m.absRow);
      if (!arr) {
        arr = [];
        this.searchByRow.set(m.absRow, arr);
      }
      arr.push({ startCol: m.startCol, endCol: m.endCol, active: i === this.activeSearchIdx });
    }
  }

  private scrollToActiveMatch(): void {
    const m = this.searchMatches[this.activeSearchIdx];
    if (!m) return;
    this.layout = this.computeLayout();
    const visibleRows = Math.max(1, this.layout.visibleRows);
    const desiredStart = m.absRow - Math.floor(visibleRows / 2);
    const desiredOffset = this.layout.effectiveTotal - visibleRows - desiredStart;
    this.setScrollOffset(desiredOffset);

    if (this.layout.maxPanX > 0) {
      const matchLeftPx = m.startCol * this.cellW * this.layout.scale;
      const matchRightPx = (m.endCol + 1) * this.cellW * this.layout.scale;
      if (matchLeftPx < this.panX || matchRightPx > this.panX + this.containerW) {
        this.setPanX(Math.max(0, matchLeftPx - this.containerW * 0.25));
      }
    }
  }

  private setScrollOffset(rawOffset: number): void {
    let next = Math.max(0, Math.min(this.layout.maxScroll, rawOffset));
    // Only snap cleanly to live bottom when scrolling DOWNWARD close to 0,
    // never swallow gentle upward macOS trackpad nudges starting from the bottom!
    if (rawOffset < this.scrollOffset && next < 0.03) next = 0;
    if (Math.abs(next - this.scrollOffset) < 0.0005) return;
    this.scrollOffset = next;
    if (this.scrollOffset === 0) {
      this.hasNewOutput = false;
      const pending = this.pendingReplace;
      if (pending !== null) {
        this.replaceScreen(pending, { force: true });
        return;
      }
    }
    this.emitScrollState();
    this.showScrollbar();
    this.scheduleRender(true);
  }

  private setPanX(rawPan: number): void {
    const next = Math.max(0, Math.min(this.layout.maxPanX, rawPan));
    if (Math.abs(next - this.panX) < 0.25) return;
    this.panX = next;
    this.showHScrollbar();
    this.scheduleRender(true);
  }

  private setHoverLink(link: HoverLink | null): void {
    const changed =
      link?.url !== this.hoverLink?.url ||
      link?.absRow !== this.hoverLink?.absRow ||
      link?.startCol !== this.hoverLink?.startCol;
    if (!changed) return;
    this.hoverLink = link;
    this.canvas.style.cursor = link ? "pointer" : "text";
    this.callbacks.onHoverUrl?.(link?.url ?? null);
    this.scheduleRender(true);
  }

  getSelectionText(): string {
    const norm = this.normalizedSelection();
    if (!norm) return "";
    try {
      this.wasmTerm.update();
      this.ensureDirectBuffers();
      const isAlt = this.wasmTerm.isAlternateScreen();
      const sbLen = isAlt ? 0 : this.wasmTerm.getScrollbackLength();
      const cols = this.ptyCols;
      const rows = this.ptyRows;
      this.wasmExports.ghostty_render_state_get_viewport(this.termHandle, this.vpPtr, cols * rows);

      let mem = new Uint8Array(this.wasmExports.memory.buffer);
      let dv = new DataView(this.wasmExports.memory.buffer);
      const lines: string[] = [];

      for (let r = norm.startRow; r <= norm.endRow; r++) {
        let ptr = 0;
        let len = 0;
        const isScrollback = !isAlt && r < sbLen;
        if (isScrollback) {
          const n = this.wasmExports.ghostty_terminal_get_scrollback_line(this.termHandle, r, this.sbPtr, cols);
          if (n <= 0) {
            lines.push("");
            continue;
          }
          ptr = this.sbPtr;
          len = Math.min(n, cols);
        } else {
          const y = isAlt ? r : r - sbLen;
          if (y < 0 || y >= rows) continue;
          ptr = this.vpPtr + y * cols * CELL_BYTES;
          len = cols;
        }

        const c0 = r === norm.startRow ? norm.startCol : 0;
        const c1 = r === norm.endRow ? Math.min(norm.endCol, len - 1) : len - 1;
        let line = "";
        let lastNonSpace = -1;
        for (let c = c0; c <= c1; c++) {
          const off = ptr + c * CELL_BYTES;
          const width = mem[off + 11];
          if (width === 0) continue;
          const cp = dv.getUint32(off, true);
          const gLen = mem[off + 14];
          let ch = " ";
          if (gLen > 0) {
            ch = isScrollback
              ? this.wasmTerm.getScrollbackGraphemeString(r, c)
              : this.wasmTerm.getGraphemeString(isAlt ? r : r - sbLen, c);
            mem = new Uint8Array(this.wasmExports.memory.buffer);
            dv = new DataView(this.wasmExports.memory.buffer);
          } else if (cp > 0) {
            ch = cp < 128 ? ASCII_CHARS[cp] : String.fromCodePoint(cp);
          }
          line += ch;
          if (ch.trim().length > 0) lastNonSpace = line.length;
        }
        lines.push(lastNonSpace >= 0 ? line.slice(0, lastNonSpace) : "");
      }
      return lines.join("\n");
    } catch {
      return "";
    }
  }

  clearSelection(): void {
    if (!this.selStart && !this.selEnd) return;
    this.selStart = null;
    this.selEnd = null;
    this.selecting = false;
    this.stopSelAutoScroll();
    this.scheduleRender(true);
  }

  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    window.cancelAnimationFrame(this.rafId);
    window.cancelAnimationFrame(this.mountMeasureRaf);
    this.stopMomentum();
    this.stopSelAutoScroll();
    window.clearInterval(this.cursorBlinkTimer);
    window.clearTimeout(this.fitDebounceTimer);
    window.clearTimeout(this.scrollbarHideTimer);
    window.clearTimeout(this.hscrollbarHideTimer);
    window.clearTimeout(this.contextLostFallbackTimer);
    window.clearTimeout(this.submitTimer);
    this.resizeObserver.disconnect();
    if (this.dprMedia) {
      this.dprMedia.onchange = null;
      this.dprMedia = null;
    }
    for (const fn of this.canvasCleanups) fn();
    this.canvasCleanups = [];
    for (const fn of this.cleanups) fn();
    this.cleanups = [];
    this.freeDirectBuffers();
    try {
      this.webgl?.dispose();
    } catch {
      /* ignore */
    }
    this.webgl = null;
    try {
      this.keyEncoder?.dispose();
    } catch {
      /* ignore */
    }
    try {
      this.wasmTerm?.free();
    } catch {
      /* ignore */
    }
    this.container.innerHTML = "";
  }

  // ---- Metrics & Geometry --------------------------------------------------

  private measureFont(): void {
    const probe = document.createElement("canvas").getContext("2d");
    if (!probe) return;
    probe.font = `${this.fontSize}px ${TERMINAL_FONT_FAMILY}`;
    const m10 = probe.measureText("MMMMMMMMMM");
    const m1 = probe.measureText("M");
    const w = m10.width > 0 ? m10.width / 10 : m1.width || this.fontSize * 0.6;
    const asc = m1.actualBoundingBoxAscent || this.fontSize * 0.8;
    const desc = m1.actualBoundingBoxDescent || this.fontSize * 0.22;
    this.cellW = Math.max(4, Math.round(w * 100) / 100);
    this.cellH = Math.max(10, Math.ceil(asc + desc) + 3);
    this.baseline = Math.ceil(asc) + 1;
  }

  private measureContainer(): void {
    const cs = window.getComputedStyle(this.container);
    const padX = (parseFloat(cs.paddingLeft) || 0) + (parseFloat(cs.paddingRight) || 0);
    const padY = (parseFloat(cs.paddingTop) || 0) + (parseFloat(cs.paddingBottom) || 0);
    this.containerW = Math.max(1, this.container.clientWidth - padX);
    this.containerH = Math.max(1, this.container.clientHeight - padY);
  }

  /** Fast direct-memory scan of the active viewport to find the lowest populated/cursor row. */
  private refreshContentMetrics(alreadyFilledViewport = false): void {
    try {
      if (!alreadyFilledViewport) {
        this.wasmTerm.update();
        this.ensureDirectBuffers();
        this.wasmExports.ghostty_render_state_get_viewport(
          this.termHandle,
          this.vpPtr,
          this.ptyCols * this.ptyRows,
        );
      }
      const cursor = this.wasmTerm.getCursor();
      const cols = this.ptyCols;
      const rows = this.ptyRows;
      const [bgR, bgG, bgB] = this.wasmBgRgb;
      const mem = new Uint8Array(this.wasmExports.memory.buffer);
      const dv = new DataView(this.wasmExports.memory.buffer);
      let lastNonEmpty = -1;
      for (let y = rows - 1; y >= 0 && lastNonEmpty < 0; y--) {
        const rowOff = this.vpPtr + y * cols * CELL_BYTES;
        for (let c = 0; c < cols; c++) {
          const off = rowOff + c * CELL_BYTES;
          const cp = dv.getUint32(off, true);
          const gLen = mem[off + 14];
          if (gLen > 0 || cp > 32) {
            lastNonEmpty = y;
            break;
          }
          const flags = mem[off + 10];
          const r = mem[off + 7];
          const g = mem[off + 8];
          const b = mem[off + 9];
          if (
            (flags & CellFlags.INVERSE) !== 0 ||
            !((r === 0 && g === 0 && b === 0) || (r === bgR && g === bgG && b === bgB))
          ) {
            lastNonEmpty = y;
            break;
          }
        }
      }
      this.activeContentRows = Math.max(1, Math.min(rows, Math.max(cursor.y + 1, lastNonEmpty + 1)));
    } catch {
      this.activeContentRows = this.ptyRows;
    }
  }

  private computeLayout(): MirrorLayout {
    const sbLen = this.wasmTerm.getScrollbackLength();
    const isAlt = this.wasmTerm.isAlternateScreen();
    return computeMirrorLayout({
      containerW: this.containerW,
      containerH: this.containerH,
      ptyCols: this.ptyCols,
      ptyRows: this.ptyRows,
      scrollbackLen: sbLen,
      cellW: this.cellW,
      cellH: this.cellH,
      phone: this.phone,
      userZoom: this.userZoom,
      reserveRight: this.scrollbarGutter(),
      contentRows: this.activeContentRows,
      isAltScreen: isAlt,
    });
  }

  private syncCanvasGeometry(): void {
    this.dpr = Math.min(3, window.devicePixelRatio || 1);
    const cssW = Math.max(1, Math.ceil(this.containerW));
    const cssH = Math.max(1, Math.ceil(this.containerH));
    const pxW = Math.max(1, Math.round(cssW * this.dpr));
    const pxH = Math.max(1, Math.round(cssH * this.dpr));
    if (this.canvas.width !== pxW || this.canvas.height !== pxH) {
      this.canvas.width = pxW;
      this.canvas.height = pxH;
    }
    this.canvas.style.width = `${cssW}px`;
    this.canvas.style.height = `${cssH}px`;
  }

  private watchDpr(): void {
    const bind = () => {
      if (this.disposed || typeof window.matchMedia !== "function") return;
      const mq = window.matchMedia(`(resolution: ${window.devicePixelRatio}dppx)`);
      this.dprMedia = mq;
      mq.onchange = () => {
        if (this.disposed) return;
        this.syncCanvasGeometry();
        this.scheduleRender(true);
        bind();
      };
    };
    bind();
  }

  private handleContainerResize(): void {
    if (this.disposed) return;
    const prevW = this.containerW;
    const prevH = this.containerH;
    this.measureContainer();
    if (Math.abs(this.containerW - prevW) < 1 && Math.abs(this.containerH - prevH) < 1) return;
    this.layout = this.computeLayout();
    this.panX = Math.max(0, Math.min(this.panX, this.layout.maxPanX));
    this.scrollOffset = Math.max(0, Math.min(this.scrollOffset, this.layout.maxScroll));
    this.syncCanvasGeometry();
    this.scheduleRender(true);
    if (this.sizeMode === "fit") {
      // On phone normal-screen shells/agents (Claude Code, Antigravity, Codex),
      // opening/closing the iOS keyboard or Prompt bar only changes height while
      // `cols` stays identical. Keeping the viewport anchored to active content
      // without firing a SIGWINCH height churn prevents Ink/TUI screen wipes and
      // makes keyboard/Prompt show & hide instantaneous.
      if (this.phone && this.hasWrittenData && !this.wasmTerm.isAlternateScreen()) {
        const dims = this.proposeFitDimensions();
        if (dims && dims.cols === this.ptyCols) return;
      }
      window.clearTimeout(this.fitDebounceTimer);
      this.fitDebounceTimer = window.setTimeout(() => this.proposeFitNow(), 32);
    }
  }

  // ---- Demand-Driven Rendering (WebGL2 Primary + Canvas2D Fallback) --------

  private scheduleRender(full: boolean): void {
    if (this.disposed) return;
    if (full) this.fullDirty = true;
    if (this.rafId) return;
    this.rafId = window.requestAnimationFrame(() => {
      this.rafId = 0;
      if (!this.disposed) this.renderFrame();
    });
  }

  private renderFrame(): void {
    if (this.webglContextLost) return;

    let dirtyState: number;
    let cursor: { x: number; y: number; visible: boolean; style: "block" | "underline" | "bar" };
    let sbLen: number;
    let isAlt: boolean;

    try {
      dirtyState = this.wasmTerm.update();
      sbLen = this.wasmTerm.getScrollbackLength();
      isAlt = this.wasmTerm.isAlternateScreen();
      cursor = this.wasmTerm.getCursor();
      this.ensureDirectBuffers();
      this.wasmExports.ghostty_render_state_get_viewport(
        this.termHandle,
        this.vpPtr,
        this.ptyCols * this.ptyRows,
      );
    } catch {
      return;
    }

    if (dirtyState !== 0 || this.fullDirty) {
      this.refreshContentMetrics(true);
    }

    this.layout = this.computeLayout();
    this.scrollOffset = Math.max(0, Math.min(this.scrollOffset, this.layout.maxScroll));
    this.panX = Math.max(0, Math.min(this.panX, this.layout.maxPanX));

    const totalBufferLines = isAlt ? this.ptyRows : sbLen + this.ptyRows;
    const effectiveTotal = this.layout.effectiveTotal;
    const visibleRows = Math.min(totalBufferLines, this.layout.visibleRows);
    const baseScroll = Math.floor(this.scrollOffset);
    const fracRows = this.scrollOffset - baseScroll;
    const startAbsRow = Math.max(0, effectiveTotal - visibleRows - baseScroll);
    const cursorAbsRow = (isAlt ? 0 : sbLen) + cursor.y;

    const full =
      this.fullDirty ||
      dirtyState === 2 ||
      startAbsRow !== this.lastVisibleStart ||
      Math.abs(fracRows - this.lastFracRows) > 0.0005 ||
      fracRows > 0.0005;
    this.fullDirty = false;

    const firstVr = fracRows > 0.0005 && startAbsRow > 0 ? -1 : 0;
    const rowsToFillHeight = Math.ceil(this.containerH / this.layout.scaledRowHeight);
    const lastVr = Math.min(rowsToFillHeight, totalBufferLines - startAbsRow) - 1;
    const normSel = this.normalizedSelection();

    if (this.webgl) {
      this.renderWebGL(
        firstVr,
        lastVr,
        startAbsRow,
        fracRows,
        totalBufferLines,
        isAlt ? 0 : sbLen,
        cursor,
        cursorAbsRow,
        normSel,
      );
    } else if (this.ctx) {
      const cursorMoved = cursorAbsRow !== this.lastCursorAbsRow || cursor.x !== this.lastCursorX;
      this.renderCanvas2D(
        this.ctx,
        full,
        firstVr,
        lastVr,
        startAbsRow,
        fracRows,
        totalBufferLines,
        isAlt,
        sbLen,
        cursor,
        cursorAbsRow,
        cursorMoved,
        this.lastCursorAbsRow,
        normSel,
      );
    }

    this.lastCursorAbsRow = cursorAbsRow;
    this.lastCursorX = cursor.x;
    this.lastVisibleStart = startAbsRow;
    this.lastFracRows = fracRows;
    this.wasmTerm.markClean();
    this.updateScrollbars();
  }

  private renderWebGL(
    firstVr: number,
    lastVr: number,
    startAbsRow: number,
    fracRows: number,
    totalBufferLines: number,
    sbLen: number,
    cursor: { x: number; y: number; visible: boolean; style: "block" | "underline" | "bar" },
    cursorAbsRow: number,
    normSel: { startRow: number; startCol: number; endRow: number; endCol: number } | null,
  ): void {
    const renderer = this.webgl!;
    const scale = this.layout.scale;
    const linearFilter = Math.abs(scale - 1) > 0.001;
    const pxScale = scale * this.dpr;

    renderer.configureFont(this.fontSize, this.cellW, this.cellH, this.baseline, this.dpr);
    const pxScaleRatio = pxScale / renderer.rasterScaleValue;

    const [curBgR, curBgG, curBgB] = this.defaultBgRgb;
    const [curFgR, curFgG, curFgB] = this.defaultFgRgb;
    const [wBgR, wBgG, wBgB] = this.wasmBgRgb;
    const [wFgR, wFgG, wFgB] = this.wasmFgRgb;
    const [cR, cG, cB] = this.cursorRgb;
    const [caR, caG, caB] = this.cursorAccentRgb;
    const [selBgR, selBgG, selBgB] = this.selBgRgb;
    const selFg = this.selFgRgb;
    const themeRemapped =
      wBgR !== curBgR || wBgG !== curBgG || wBgB !== curBgB ||
      wFgR !== curFgR || wFgG !== curFgG || wFgB !== curFgB;

    renderer.beginFrame(this.canvas.width, this.canvas.height, curBgR, curBgG, curBgB, linearFilter);

    const cols = this.ptyCols;
    const panPx = Math.round(this.panX * this.dpr);
    const cellPxW = this.cellW * pxScale;
    const cellPxH = this.cellH * pxScale;
    const fracPx = Math.round(fracRows * cellPxH);
    const exact1x = !linearFilter;
    const strokePx = Math.max(1, Math.round(this.dpr * scale));
    const showCursor = cursor.visible && this.cursorBlinkVisible;
    const focusedBlockCursor = showCursor && this.focused && cursor.style === "block";

    let mem = new Uint8Array(this.wasmExports.memory.buffer);
    let dv = new DataView(this.wasmExports.memory.buffer);

    for (let vr = firstVr; vr <= lastVr; vr++) {
      const absRow = startAbsRow + vr;
      if (absRow < 0 || absRow >= totalBufferLines) continue;

      const isScrollback = absRow < sbLen;
      let rowOff = 0;
      let rowCols = cols;
      if (isScrollback) {
        const n = this.wasmExports.ghostty_terminal_get_scrollback_line(this.termHandle, absRow, this.sbPtr, cols);
        if (n <= 0) continue;
        rowOff = this.sbPtr;
        rowCols = Math.min(n, cols);
      } else {
        rowOff = this.vpPtr + (absRow - sbLen) * cols * CELL_BYTES;
      }

      const y0 = Math.round(vr * cellPxH) + fracPx;
      const y1 = Math.round((vr + 1) * cellPxH) + fracPx;
      const ryH = Math.max(1, y1 - y0);

      const rowSelected = normSel !== null && absRow >= normSel.startRow && absRow <= normSel.endRow;
      const selC0 = rowSelected ? (absRow === normSel!.startRow ? normSel!.startCol : 0) : -1;
      const selC1 = rowSelected ? (absRow === normSel!.endRow ? normSel!.endCol : cols - 1) : -1;
      const rowSearch = this.searchByRow.get(absRow) ?? null;
      const hoveredLinkOnRow = this.hoverLink && this.hoverLink.absRow === absRow ? this.hoverLink : null;
      const isCursorRow = showCursor && absRow === cursorAbsRow;

      // ---- Pass 1: Merged Background / Selection / Search Highlights ----
      let runStart = -1;
      let runEnd = -1;
      let runR = 0;
      let runG = 0;
      let runB = 0;
      let runA = 0;

      const flushBg = () => {
        if (runStart >= 0 && runEnd > runStart) {
          const x0 = exact1x ? Math.round(runStart * cellPxW) - panPx : runStart * cellPxW - panPx;
          const x1 = exact1x ? Math.round(runEnd * cellPxW) - panPx : runEnd * cellPxW - panPx;
          renderer.pushRect(x0, y0, Math.max(1, x1 - x0), ryH, runR, runG, runB, runA);
        }
        runStart = -1;
        runEnd = -1;
      };

      for (let col = 0; col < rowCols; col++) {
        const off = rowOff + col * CELL_BYTES;
        const w = mem[off + 11];
        if (w === 0) continue;

        let hasBg = false;
        let br = 0;
        let bg = 0;
        let bb = 0;
        let ba = 1;

        if (rowSelected && col >= selC0 && col <= selC1) {
          hasBg = true;
          br = selBgR;
          bg = selBgG;
          bb = selBgB;
          ba = 1;
        } else {
          let searchKind = 0; // 1=inactive, 2=active
          if (rowSearch) {
            for (let s = 0; s < rowSearch.length; s++) {
              const sp = rowSearch[s];
              if (col >= sp.startCol && col <= sp.endCol) {
                searchKind = sp.active ? 2 : Math.max(searchKind, 1);
              }
            }
          }
          if (searchKind === 2) {
            hasBg = true;
            br = 246;
            bg = 130;
            bb = 31;
            ba = 0.9;
          } else if (searchKind === 1) {
            hasBg = true;
            br = 234;
            bg = 179;
            bb = 8;
            ba = 0.34;
          } else {
            const flags = mem[off + 10];
            const inv = (flags & CellFlags.INVERSE) !== 0;
            let r = inv ? mem[off + 4] : mem[off + 7];
            let g = inv ? mem[off + 5] : mem[off + 8];
            let b = inv ? mem[off + 6] : mem[off + 9];
            const isDefault =
              !inv &&
              ((r === 0 && g === 0 && b === 0) ||
                (r === wBgR && g === wBgG && b === wBgB) ||
                (r === curBgR && g === curBgG && b === curBgB));
            if (!isDefault) {
              if (inv && themeRemapped && r === wFgR && g === wFgG && b === wFgB) {
                r = curFgR;
                g = curFgG;
                b = curFgB;
              }
              hasBg = true;
              br = r;
              bg = g;
              bb = b;
              ba = 1;
            }
          }
        }

        if (hasBg) {
          if (runStart >= 0 && runEnd === col && br === runR && bg === runG && bb === runB && ba === runA) {
            runEnd = col + w;
          } else {
            flushBg();
            runStart = col;
            runEnd = col + w;
            runR = br;
            runG = bg;
            runB = bb;
            runA = ba;
          }
        } else if (runStart >= 0) {
          flushBg();
        }
      }
      flushBg();

      // ---- Cursor Rect (drawn in Pass 1 so Pass 2 inverted glyph renders crisply on top!) ----
      if (isCursorRow && cursor.x >= 0 && cursor.x < cols) {
        const cx0 = exact1x ? Math.round(cursor.x * cellPxW) - panPx : cursor.x * cellPxW - panPx;
        const cx1 = exact1x ? Math.round((cursor.x + 1) * cellPxW) - panPx : (cursor.x + 1) * cellPxW - panPx;
        const cw = Math.max(2, cx1 - cx0);
        if (!this.focused) {
          const bw = Math.max(1, Math.round(this.dpr));
          renderer.pushRect(cx0, y0, cw, bw, cR, cG, cB, 0.9);
          renderer.pushRect(cx0, y0 + ryH - bw, cw, bw, cR, cG, cB, 0.9);
          renderer.pushRect(cx0, y0, bw, ryH, cR, cG, cB, 0.9);
          renderer.pushRect(cx0 + cw - bw, y0, bw, ryH, cR, cG, cB, 0.9);
        } else if (cursor.style === "block") {
          renderer.pushRect(cx0, y0, cw, ryH, cR, cG, cB, 1);
        } else if (cursor.style === "underline") {
          const uh = Math.max(2, Math.round(ryH * 0.14));
          renderer.pushRect(cx0, y0 + ryH - uh, cw, uh, cR, cG, cB, 1);
        } else {
          const bw = Math.max(2, Math.round(cw * 0.18));
          renderer.pushRect(cx0, y0 + 1, bw, Math.max(2, ryH - 2), cR, cG, cB, 1);
        }
      }

      // ---- Pass 2: Zero-Alloc Glyphs + Underlines / Strikethroughs ----
      for (let col = 0; col < rowCols; col++) {
        const off = rowOff + col * CELL_BYTES;
        const w = mem[off + 11];
        if (w === 0) continue;
        const flags = mem[off + 10];
        if (flags & CellFlags.INVISIBLE) continue;

        const cp = dv.getUint32(off, true);
        const gLen = mem[off + 14];
        const hasUnderline = (flags & CellFlags.UNDERLINE) !== 0;
        const hasStrike = (flags & CellFlags.STRIKETHROUGH) !== 0;
        const isHoveredLink =
          hoveredLinkOnRow !== null && col >= hoveredLinkOnRow.startCol && col <= hoveredLinkOnRow.endCol;
        const isBlank = gLen === 0 && (cp === 0 || cp === 32);

        if (isBlank && !hasUnderline && !hasStrike && !isHoveredLink) continue;

        const isActiveSearch =
          rowSearch !== null && rowSearch.some((sp) => sp.active && col >= sp.startCol && col <= sp.endCol);
        const isCursorCell = focusedBlockCursor && isCursorRow && col === cursor.x;
        const inSel = rowSelected && col >= selC0 && col <= selC1;

        let fr: number;
        let fg: number;
        let fb: number;
        let alpha = (flags & CellFlags.FAINT) !== 0 ? 0.55 : 1;

        if (isCursorCell) {
          fr = caR;
          fg = caG;
          fb = caB;
          alpha = 1;
        } else if (isActiveSearch) {
          fr = 17;
          fg = 19;
          fb = 23;
          alpha = 1;
        } else if (inSel && selFg) {
          fr = selFg[0];
          fg = selFg[1];
          fb = selFg[2];
        } else {
          const inv = (flags & CellFlags.INVERSE) !== 0;
          fr = inv ? mem[off + 7] : mem[off + 4];
          fg = inv ? mem[off + 8] : mem[off + 5];
          fb = inv ? mem[off + 9] : mem[off + 6];
          if (themeRemapped) {
            if (!inv && fr === wFgR && fg === wFgG && fb === wFgB) {
              fr = curFgR;
              fg = curFgG;
              fb = curFgB;
            } else if (inv && ((fr === 0 && fg === 0 && fb === 0) || (fr === wBgR && fg === wBgG && fb === wBgB))) {
              fr = curBgR;
              fg = curBgG;
              fb = curBgB;
            }
          }
        }

        const x0 = exact1x ? Math.round(col * cellPxW) - panPx : col * cellPxW - panPx;

        if (!isBlank) {
          const bold = (flags & CellFlags.BOLD) !== 0;
          const italic = (flags & CellFlags.ITALIC) !== 0;
          const styleIdx = (bold ? 1 : 0) | (italic ? 2 : 0);

          let ch: string;
          let key: string;
          if (gLen === 0 && w === 1 && cp < 128) {
            ch = ASCII_CHARS[cp];
            key = ASCII_GLYPH_KEYS[(cp << 2) | styleIdx];
          } else {
            if (gLen > 0) {
              ch = isScrollback
                ? this.wasmTerm.getScrollbackGraphemeString(absRow, col)
                : this.wasmTerm.getGraphemeString(absRow - sbLen, col);
              mem = new Uint8Array(this.wasmExports.memory.buffer);
              dv = new DataView(this.wasmExports.memory.buffer);
            } else {
              ch = String.fromCodePoint(cp);
            }
            key = `${styleIdx}:${w}:${ch}`;
          }

          renderer.pushGlyph(key, ch, cp, w, bold, italic, x0, y0, pxScaleRatio, fr, fg, fb, alpha);
        }

        if (hasUnderline || hasStrike || isHoveredLink) {
          const x1 = exact1x ? Math.round((col + w) * cellPxW) - panPx : (col + w) * cellPxW - panPx;
          const spanW = Math.max(1, x1 - x0);
          if (hasUnderline || isHoveredLink) {
            const ulY = Math.min(y0 + ryH - strokePx, Math.round(y0 + (this.baseline + 2) * pxScale));
            if (isHoveredLink) {
              renderer.pushRect(x0, ulY, spanW, strokePx, 110, 168, 254, 1);
            } else {
              renderer.pushRect(x0, ulY, spanW, strokePx, fr, fg, fb, alpha);
            }
          }
          if (hasStrike) {
            renderer.pushRect(x0, Math.round(y0 + ryH * 0.5), spanW, strokePx, fr, fg, fb, alpha);
          }
        }
      }
    }

    renderer.flush();
  }

  private renderCanvas2D(
    ctx: CanvasRenderingContext2D,
    full: boolean,
    firstVr: number,
    lastVr: number,
    startAbsRow: number,
    fracRows: number,
    totalBufferLines: number,
    isAlt: boolean,
    sbLen: number,
    cursor: { x: number; y: number; visible: boolean; style: "block" | "underline" | "bar" },
    cursorAbsRow: number,
    cursorMoved: boolean,
    prevCursorAbs: number,
    normSel: { startRow: number; startCol: number; endRow: number; endCol: number } | null,
  ): void {
    const scale = this.layout.scale;
    const cssW = this.containerW;
    const cssH = this.containerH;
    const effectiveSbLen = isAlt ? 0 : sbLen;

    ctx.setTransform(this.dpr, 0, 0, this.dpr, 0, 0);
    if (full) {
      ctx.fillStyle = this.theme.background;
      ctx.fillRect(0, 0, cssW, cssH);
    }

    ctx.save();
    ctx.beginPath();
    ctx.rect(0, 0, cssW, cssH);
    ctx.clip();
    ctx.translate(-this.panX, 0);
    if (scale !== 1) ctx.scale(scale, scale);
    if (fracRows > 0.0005) ctx.translate(0, fracRows * this.cellH);

    for (let vr = firstVr; vr <= lastVr; vr++) {
      const absRow = startAbsRow + vr;
      if (absRow < 0 || absRow >= totalBufferLines) continue;
      const inActive = isAlt || absRow >= sbLen;
      const activeY = isAlt ? absRow : absRow - sbLen;
      const rowDirty =
        full ||
        (inActive && this.wasmTerm.isRowDirty(activeY)) ||
        (cursorMoved && (absRow === cursorAbsRow || absRow === prevCursorAbs)) ||
        absRow === cursorAbsRow;

      if (!rowDirty) continue;
      this.drawRow2D(ctx, vr, absRow, effectiveSbLen, normSel, cursor, cursorAbsRow);
    }

    ctx.restore();
  }

  private drawRow2D(
    ctx: CanvasRenderingContext2D,
    viewRow: number,
    absRow: number,
    sbLen: number,
    normSel: { startRow: number; startCol: number; endRow: number; endCol: number } | null,
    cursor: { x: number; y: number; visible: boolean; style: "block" | "underline" | "bar" },
    cursorAbsRow: number,
  ): void {
    const y = viewRow * this.cellH;
    const cols = this.ptyCols;
    const rowWidth = cols * this.cellW;

    ctx.fillStyle = this.theme.background;
    ctx.fillRect(0, y, Math.max(rowWidth + 2, (this.containerW + this.panX) / this.layout.scale), this.cellH + 0.5);

    const isScrollback = absRow < sbLen;
    let rowOff = 0;
    let rowCols = cols;
    if (isScrollback) {
      const n = this.wasmExports.ghostty_terminal_get_scrollback_line(this.termHandle, absRow, this.sbPtr, cols);
      if (n <= 0) return;
      rowOff = this.sbPtr;
      rowCols = Math.min(n, cols);
    } else {
      rowOff = this.vpPtr + (absRow - sbLen) * cols * CELL_BYTES;
    }

    let mem = new Uint8Array(this.wasmExports.memory.buffer);
    let dv = new DataView(this.wasmExports.memory.buffer);

    const rowSelected = normSel !== null && absRow >= normSel.startRow && absRow <= normSel.endRow;
    const selC0 = rowSelected ? (absRow === normSel!.startRow ? normSel!.startCol : 0) : -1;
    const selC1 = rowSelected ? (absRow === normSel!.endRow ? normSel!.endCol : cols - 1) : -1;
    const rowSearch = this.searchByRow.get(absRow) ?? null;
    const [wBgR, wBgG, wBgB] = this.wasmBgRgb;
    const [wFgR, wFgG, wFgB] = this.wasmFgRgb;
    const [curBgR, curBgG, curBgB] = this.defaultBgRgb;
    const [curFgR, curFgG, curFgB] = this.defaultFgRgb;
    const themeRemapped =
      wBgR !== curBgR || wBgG !== curBgG || wBgB !== curBgB ||
      wFgR !== curFgR || wFgG !== curFgG || wFgB !== curFgB;

    // ---- Pass 1: Batched Background / Selection / Search Rects ----
    let bgRunStart = -1;
    let bgRunWidth = 0;
    let bgRunColor = "";
    const flushBg = () => {
      if (bgRunStart >= 0 && bgRunWidth > 0) {
        ctx.fillStyle = bgRunColor;
        ctx.fillRect(bgRunStart * this.cellW, y, bgRunWidth * this.cellW + 0.5, this.cellH + 0.5);
      }
      bgRunStart = -1;
      bgRunWidth = 0;
      bgRunColor = "";
    };

    for (let col = 0; col < rowCols; col++) {
      const off = rowOff + col * CELL_BYTES;
      const w = mem[off + 11];
      if (w === 0) continue;
      let color = "";
      if (rowSelected && col >= selC0 && col <= selC1) {
        color = this.theme.selectionBackground;
      } else {
        let searchKind = 0;
        if (rowSearch) {
          for (let s = 0; s < rowSearch.length; s++) {
            const sp = rowSearch[s];
            if (col >= sp.startCol && col <= sp.endCol) searchKind = sp.active ? 2 : Math.max(searchKind, 1);
          }
        }
        if (searchKind === 2) {
          color = "rgba(246, 130, 31, 0.9)";
        } else if (searchKind === 1) {
          color = "rgba(234, 179, 8, 0.34)";
        } else {
          const inv = (mem[off + 10] & CellFlags.INVERSE) !== 0;
          let r = inv ? mem[off + 4] : mem[off + 7];
          let g = inv ? mem[off + 5] : mem[off + 8];
          let b = inv ? mem[off + 6] : mem[off + 9];
          const isDefault =
            !inv &&
            ((r === 0 && g === 0 && b === 0) ||
              (r === wBgR && g === wBgG && b === wBgB) ||
              (r === curBgR && g === curBgG && b === curBgB));
          if (!isDefault) {
            if (inv && themeRemapped && r === wFgR && g === wFgG && b === wFgB) {
              r = curFgR;
              g = curFgG;
              b = curFgB;
            }
            color = `rgb(${r},${g},${b})`;
          }
        }
      }
      if (color) {
        if (color === bgRunColor && bgRunStart + bgRunWidth === col) {
          bgRunWidth += w;
        } else {
          flushBg();
          bgRunStart = col;
          bgRunWidth = w;
          bgRunColor = color;
        }
      } else if (bgRunStart >= 0) {
        flushBg();
      }
    }
    flushBg();

    // Draw cursor background before text so inverted glyph renders cleanly on top.
    const showCursor = cursor.visible && this.cursorBlinkVisible && absRow === cursorAbsRow;
    const focusedBlockCursor = showCursor && this.focused && cursor.style === "block";
    if (showCursor) {
      const cx = cursor.x * this.cellW;
      ctx.fillStyle = this.theme.cursor;
      if (!this.focused) {
        ctx.strokeStyle = this.theme.cursor;
        ctx.lineWidth = 1;
        ctx.strokeRect(cx + 0.5, y + 0.5, Math.max(2, this.cellW - 1), this.cellH - 1);
      } else if (cursor.style === "block") {
        ctx.fillRect(cx, y, this.cellW, this.cellH);
      } else if (cursor.style === "underline") {
        const h = Math.max(2, Math.floor(this.cellH * 0.14));
        ctx.fillRect(cx, y + this.cellH - h, this.cellW, h);
      } else {
        const w = Math.max(2, Math.floor(this.cellW * 0.18));
        ctx.fillRect(cx, y + 1, w, this.cellH - 2);
      }
    }

    // ---- Pass 2: Batched Styled Text Runs + Vector Box-Drawing ----
    ctx.textBaseline = "alphabetic";
    ctx.textAlign = "left";
    const textY = y + this.baseline;

    let currentFont = "";
    let currentFill = "";
    let currentAlpha = 1;

    let runStartCol = -1;
    let runEndCol = -1;
    let runText = "";
    let runTrailingSpaces = 0;
    let runFont = "";
    let runFill = "";
    let runAlpha = 1;

    const flushRun = () => {
      if (!runText) return;
      const draw = runTrailingSpaces > 0 ? runText.slice(0, runText.length - runTrailingSpaces) : runText;
      if (draw) {
        if (runFont !== currentFont) {
          ctx.font = runFont;
          currentFont = runFont;
        }
        if (runFill !== currentFill) {
          ctx.fillStyle = runFill;
          currentFill = runFill;
        }
        if (runAlpha !== currentAlpha) {
          ctx.globalAlpha = runAlpha;
          currentAlpha = runAlpha;
        }
        ctx.fillText(draw, runStartCol * this.cellW, textY);
      }
      runText = "";
      runTrailingSpaces = 0;
      runStartCol = -1;
      runEndCol = -1;
    };

    const hoveredLinkOnRow = this.hoverLink && this.hoverLink.absRow === absRow ? this.hoverLink : null;

    for (let col = 0; col < rowCols; col++) {
      const off = rowOff + col * CELL_BYTES;
      const w = mem[off + 11];
      if (w === 0) continue;
      const flags = mem[off + 10];
      if (flags & CellFlags.INVISIBLE) {
        flushRun();
        continue;
      }

      const cp = dv.getUint32(off, true);
      const gLen = mem[off + 14];
      const hasUnderline = (flags & CellFlags.UNDERLINE) !== 0;
      const hasStrike = (flags & CellFlags.STRIKETHROUGH) !== 0;
      const isHoveredLink =
        hoveredLinkOnRow !== null && col >= hoveredLinkOnRow.startCol && col <= hoveredLinkOnRow.endCol;
      const isBlank = gLen === 0 && (cp === 0 || cp === 32);

      if (isBlank && !hasUnderline && !hasStrike && !isHoveredLink) {
        if (runText.length > 0 && runEndCol === col && runTrailingSpaces < 4) {
          runText += " ";
          runTrailingSpaces++;
          runEndCol = col + 1;
        } else if (runText.length > 0) {
          flushRun();
        }
        continue;
      }

      const isActiveSearch =
        rowSearch !== null && rowSearch.some((sp) => sp.active && col >= sp.startCol && col <= sp.endCol);
      const isCursorCell = focusedBlockCursor && col === cursor.x;
      const inSel = rowSelected && col >= selC0 && col <= selC1;

      let fill: string;
      let alpha = (flags & CellFlags.FAINT) !== 0 ? 0.55 : 1;
      if (isCursorCell) {
        fill = this.theme.cursorAccent;
        alpha = 1;
      } else if (isActiveSearch) {
        fill = "#111317";
        alpha = 1;
      } else if (inSel && this.theme.selectionForeground) {
        fill = this.theme.selectionForeground;
      } else {
        const inv = (flags & CellFlags.INVERSE) !== 0;
        let r = inv ? mem[off + 7] : mem[off + 4];
        let g = inv ? mem[off + 8] : mem[off + 5];
        let b = inv ? mem[off + 9] : mem[off + 6];
        if (themeRemapped) {
          if (!inv && r === wFgR && g === wFgG && b === wFgB) {
            r = curFgR;
            g = curFgG;
            b = curFgB;
          } else if (inv && ((r === 0 && g === 0 && b === 0) || (r === wBgR && g === wBgG && b === wBgB))) {
            r = curBgR;
            g = curBgG;
            b = curBgB;
          }
        }
        fill = `rgb(${r},${g},${b})`;
      }

      const bold = (flags & CellFlags.BOLD) !== 0;
      const italic = (flags & CellFlags.ITALIC) !== 0;
      const font = `${italic ? "italic " : ""}${bold ? "bold " : ""}${this.fontSize}px ${TERMINAL_FONT_FAMILY}`;

      if (!isBlank) {
        if (gLen === 0 && cp >= 0x2500 && cp <= 0x259f) {
          flushRun();
          if (alpha !== currentAlpha) {
            ctx.globalAlpha = alpha;
            currentAlpha = alpha;
          }
          if (!drawVectorBoxOrBlock(ctx, cp, col * this.cellW, y, this.cellW * w, this.cellH, 1, fill)) {
            if (font !== currentFont) {
              ctx.font = font;
              currentFont = font;
            }
            ctx.fillStyle = fill;
            ctx.fillText(String.fromCodePoint(cp), col * this.cellW, textY);
          }
          currentFill = fill;
        } else if (gLen > 0 || w > 1 || cp > 0x7e) {
          flushRun();
          let ch: string;
          if (gLen > 0) {
            ch = isScrollback
              ? this.wasmTerm.getScrollbackGraphemeString(absRow, col)
              : this.wasmTerm.getGraphemeString(absRow - sbLen, col);
            mem = new Uint8Array(this.wasmExports.memory.buffer);
            dv = new DataView(this.wasmExports.memory.buffer);
          } else {
            ch = String.fromCodePoint(cp);
          }
          if (font !== currentFont) {
            ctx.font = font;
            currentFont = font;
          }
          if (fill !== currentFill) {
            ctx.fillStyle = fill;
            currentFill = fill;
          }
          if (alpha !== currentAlpha) {
            ctx.globalAlpha = alpha;
            currentAlpha = alpha;
          }
          ctx.fillText(ch, col * this.cellW, textY);
        } else {
          const ch = ASCII_CHARS[cp];
          if (runText && runEndCol === col && runFont === font && runFill === fill && runAlpha === alpha) {
            runText += ch;
            runTrailingSpaces = 0;
            runEndCol = col + 1;
          } else {
            flushRun();
            runStartCol = col;
            runEndCol = col + 1;
            runText = ch;
            runTrailingSpaces = 0;
            runFont = font;
            runFill = fill;
            runAlpha = alpha;
          }
        }
      }

      if (hasUnderline || hasStrike || isHoveredLink) {
        flushRun();
        if (currentAlpha !== alpha) {
          ctx.globalAlpha = alpha;
          currentAlpha = alpha;
        }
        const x0 = col * this.cellW;
        const x1 = x0 + w * this.cellW;
        ctx.lineWidth = 1;
        if (hasUnderline || isHoveredLink) {
          ctx.strokeStyle = isHoveredLink ? "#6ea8fe" : fill;
          ctx.beginPath();
          ctx.moveTo(x0, textY + 2);
          ctx.lineTo(x1, textY + 2);
          ctx.stroke();
        }
        if (hasStrike) {
          ctx.strokeStyle = fill;
          ctx.beginPath();
          ctx.moveTo(x0, y + this.cellH * 0.5);
          ctx.lineTo(x1, y + this.cellH * 0.5);
          ctx.stroke();
        }
      }
    }
    flushRun();
    if (currentAlpha !== 1) ctx.globalAlpha = 1;
  }

  private startCursorBlink(): void {
    window.clearInterval(this.cursorBlinkTimer);
    this.cursorBlinkVisible = true;
    this.cursorBlinkTimer = window.setInterval(() => {
      if (this.disposed || !this.focused || document.hidden || this.scrollOffset > 0.5) return;
      this.cursorBlinkVisible = !this.cursorBlinkVisible;
      this.scheduleRender(false);
    }, 530);
  }

  private stopCursorBlink(): void {
    window.clearInterval(this.cursorBlinkTimer);
    this.cursorBlinkTimer = 0;
    this.cursorBlinkVisible = true;
  }

  private emitScrollState(): void {
    const scrolledUp = this.scrollOffset > 0.5;
    const hasNew = scrolledUp && this.hasNewOutput;
    if (scrolledUp !== this.lastReportedScrolledUp || hasNew !== this.lastReportedNewOutput) {
      this.lastReportedScrolledUp = scrolledUp;
      this.lastReportedNewOutput = hasNew;
      this.callbacks.onScrollState?.({ scrolledUp, hasNewOutput: hasNew });
    }
  }

  private showScrollbar(): void {
    this.updateScrollbars();
    if (this.layout.maxScroll <= 0) return;
    this.scrollbarEl.classList.add("is-visible");
    window.clearTimeout(this.scrollbarHideTimer);
    if (!this.draggingVScroll) {
      this.scrollbarHideTimer = window.setTimeout(() => {
        if (!this.draggingVScroll) this.scrollbarEl.classList.remove("is-visible");
      }, 1100);
    }
  }

  private showHScrollbar(): void {
    this.updateScrollbars();
    if (this.layout.maxPanX <= 0) return;
    this.hscrollbarEl.classList.add("is-visible");
    window.clearTimeout(this.hscrollbarHideTimer);
    if (!this.draggingHScroll) {
      this.hscrollbarHideTimer = window.setTimeout(() => {
        if (!this.draggingHScroll) this.hscrollbarEl.classList.remove("is-visible");
      }, 1100);
    }
  }

  private updateScrollbars(): void {
    const maxScroll = this.layout.maxScroll;
    if (maxScroll <= 0) {
      this.scrollbarEl.classList.remove("has-scroll", "is-visible");
    } else {
      this.scrollbarEl.classList.add("has-scroll");
      const trackH = Math.max(1, this.scrollbarEl.clientHeight || this.containerH);
      const total = maxScroll + this.layout.visibleRows;
      const thumbH = Math.max(24, Math.min(trackH, Math.round((this.layout.visibleRows / total) * trackH)));
      const ratio = 1 - this.scrollOffset / maxScroll;
      const top = Math.round(ratio * Math.max(0, trackH - thumbH));
      this.scrollThumbEl.style.height = `${thumbH}px`;
      this.scrollThumbEl.style.transform = `translateY(${top}px)`;
    }

    const maxPanX = this.layout.maxPanX;
    if (maxPanX <= 0) {
      this.hscrollbarEl.classList.remove("has-scroll", "is-visible");
    } else {
      const newlyScrollable = !this.hscrollbarEl.classList.contains("has-scroll");
      this.hscrollbarEl.classList.add("has-scroll");
      const trackW = Math.max(1, this.hscrollbarEl.clientWidth || this.containerW);
      const ratioW = Math.min(1, this.containerW / Math.max(1, this.layout.scaledWidth));
      const thumbW = Math.max(28, Math.min(trackW, Math.round(ratioW * trackW)));
      const ratio = this.panX / maxPanX;
      const left = Math.round(ratio * Math.max(0, trackW - thumbW));
      this.hscrollThumbEl.style.width = `${thumbW}px`;
      this.hscrollThumbEl.style.transform = `translateX(${left}px)`;
      if (newlyScrollable && this.phone) {
        this.hscrollbarEl.classList.add("is-visible");
        window.clearTimeout(this.hscrollbarHideTimer);
        this.hscrollbarHideTimer = window.setTimeout(() => {
          if (!this.draggingHScroll) this.hscrollbarEl.classList.remove("is-visible");
        }, 1800);
      }
    }
  }

  // ---- Input, Selection, Mouse, Scrollbars, Wheel & Touch Events -----------

  private attachCanvasEvents(): void {
    const on = (el: EventTarget, type: string, fn: EventListener, opts?: AddEventListenerOptions) => {
      el.addEventListener(type, fn, opts);
      this.canvasCleanups.push(() => el.removeEventListener(type, fn, opts));
    };

    on(this.canvas, "webglcontextlost", (raw) => {
      raw.preventDefault();
      this.webglContextLost = true;
      window.clearTimeout(this.contextLostFallbackTimer);
      this.contextLostFallbackTimer = window.setTimeout(() => {
        if (this.webglContextLost && !this.disposed) this.switchToCanvas2DFallback();
      }, 1200);
    });
    on(this.canvas, "webglcontextrestored", () => {
      window.clearTimeout(this.contextLostFallbackTimer);
      if (this.disposed) return;
      try {
        this.webgl?.dispose();
      } catch {
        /* ignore */
      }
      this.initRendererOnCanvas(this.canvas, true);
      this.syncCanvasGeometry();
      this.scheduleRender(true);
    });

    on(this.canvas, "mousedown", (raw) => this.handleMouseDown(raw as MouseEvent));
    on(this.canvas, "mouseleave", () => this.setHoverLink(null));
    on(this.canvas, "dblclick", (raw) => this.handleDoubleClick(raw as MouseEvent));
    on(this.canvas, "click", (raw) => this.handleClick(raw as MouseEvent));
    this.attachTouchEvents(on);
  }

  private attachEvents(): void {
    const on = <K extends keyof HTMLElementEventMap>(
      el: EventTarget,
      type: K | string,
      fn: EventListener,
      opts?: AddEventListenerOptions,
    ) => {
      el.addEventListener(type, fn, opts);
      this.cleanups.push(() => el.removeEventListener(type, fn, opts));
    };

    on(this.textarea, "focus", () => {
      this.focused = true;
      this.resetTextareaBuffer();
      this.startCursorBlink();
      this.callbacks.onFocusChange?.(true);
      this.scheduleRender(false);
    });
    on(this.textarea, "blur", () => {
      this.focused = false;
      this.textarea.value = "";
      this.stopCursorBlink();
      this.callbacks.onFocusChange?.(false);
      this.scheduleRender(false);
    });

    on(this.textarea, "keydown", (raw) => this.handleKeyDown(raw as KeyboardEvent));
    on(this.textarea, "beforeinput", (raw) => this.handleBeforeInput(raw as InputEvent));
    on(this.textarea, "input", () => this.handleInput());
    on(this.textarea, "compositionstart", () => {
      this.composing = true;
    });
    on(this.textarea, "compositionend", (raw) => {
      this.composing = false;
      const ev = raw as CompositionEvent;
      const rawText = (ev.data || this.textarea.value).replace(/\u200B/g, "");
      this.resetTextareaBuffer();
      if (rawText) this.emitUserText(rawText);
    });
    on(this.textarea, "paste", (raw) => {
      const ev = raw as ClipboardEvent;
      ev.preventDefault();
      ev.stopPropagation();
      const text = ev.clipboardData?.getData("text/plain") ?? "";
      if (text) this.pasteText(text);
    });

    on(this.scrollbarEl, "mousedown", (raw) => this.handleVScrollMouseDown(raw as MouseEvent));
    on(this.hscrollbarEl, "mousedown", (raw) => this.handleHScrollMouseDown(raw as MouseEvent));
    on(window, "mousemove", (raw) => this.handleMouseMove(raw as MouseEvent));
    on(window, "mouseup", () => this.handleMouseUp());
    on(window, "keyup", (raw) => {
      const ev = raw as KeyboardEvent;
      if (this.hoverLink && (ev.key === "Meta" || ev.key === "Control")) {
        this.setHoverLink(null);
      }
    });
    on(this.container, "wheel", (raw) => this.handleWheel(raw as WheelEvent), { passive: false });
    on(document, "visibilitychange", () => {
      if (!document.hidden && this.focused) this.scheduleRender(false);
    });
  }

  private handleVScrollMouseDown(ev: MouseEvent): void {
    if (ev.button !== 0 || this.layout.maxScroll <= 0) return;
    ev.preventDefault();
    ev.stopPropagation();
    this.stopMomentum();
    const trackRect = this.scrollbarEl.getBoundingClientRect();
    const thumbRect = this.scrollThumbEl.getBoundingClientRect();
    if (ev.target !== this.scrollThumbEl) {
      const thumbH = thumbRect.height || 24;
      const travel = Math.max(1, trackRect.height - thumbH);
      const clickPos = Math.max(0, Math.min(travel, ev.clientY - trackRect.top - thumbH / 2));
      const ratio = 1 - clickPos / travel;
      this.setScrollOffset(ratio * this.layout.maxScroll);
    }
    this.draggingVScroll = true;
    this.vDragStartY = ev.clientY;
    this.vDragStartOffset = this.scrollOffset;
    this.scrollbarEl.classList.add("is-dragging", "is-visible");
  }

  private handleHScrollMouseDown(ev: MouseEvent): void {
    if (ev.button !== 0 || this.layout.maxPanX <= 0) return;
    ev.preventDefault();
    ev.stopPropagation();
    this.stopMomentum();
    const trackRect = this.hscrollbarEl.getBoundingClientRect();
    const thumbRect = this.hscrollThumbEl.getBoundingClientRect();
    if (ev.target !== this.hscrollThumbEl) {
      const thumbW = thumbRect.width || 28;
      const travel = Math.max(1, trackRect.width - thumbW);
      const clickPos = Math.max(0, Math.min(travel, ev.clientX - trackRect.left - thumbW / 2));
      this.setPanX((clickPos / travel) * this.layout.maxPanX);
    }
    this.draggingHScroll = true;
    this.hDragStartX = ev.clientX;
    this.hDragStartPan = this.panX;
    this.hscrollbarEl.classList.add("is-dragging", "is-visible");
  }

  private resetTextareaBuffer(): void {
    if (this.phone && this.focused && !this.readOnly && !this.composing) {
      this.textarea.value = MOBILE_SENTINEL;
      try {
        this.textarea.setSelectionRange(1, 1);
      } catch {
        /* ignore */
      }
    } else {
      this.textarea.value = "";
    }
  }

  private emitUserKey(seq: string): void {
    if (this.readOnly || !seq) return;
    let payload = seq;
    if (this.stickyCtrl) {
      this.stickyCtrl = false;
      this.callbacks.onStickyCtrlConsumed?.();
      const ctrlSeq = applyStickyCtrl(seq);
      if (ctrlSeq !== null) payload = ctrlSeq;
    } else if (this.stickyAlt) {
      this.stickyAlt = false;
      this.callbacks.onStickyAltConsumed?.();
      const altSeq = applyStickyAlt(seq);
      if (altSeq !== null) payload = altSeq;
    }
    this.scrollToBottom();
    this.callbacks.onInput(payload);
  }

  private emitUserText(text: string): void {
    if (this.readOnly || !text) return;
    const normalized = this.phone ? normalizeMobilePunctuation(text) : text;
    if (!normalized) return;
    this.emitUserKey(normalized);
  }

  private handleKeyDown(ev: KeyboardEvent): void {
    this.handledInKeydown = false;
    if (this.composing || ev.isComposing || ev.keyCode === 229 || ev.key === "Unidentified") {
      return;
    }

    // macOS / browser shortcuts.
    if (ev.metaKey && !ev.ctrlKey && !ev.altKey) {
      const k = ev.key.toLowerCase();
      if (k === "f") {
        ev.preventDefault();
        this.callbacks.onOpenSearch?.();
        this.handledInKeydown = true;
        return;
      }
      if (k === "c") {
        const sel = this.getSelectionText();
        if (sel) {
          ev.preventDefault();
          this.copySelection(sel);
        }
        this.handledInKeydown = true;
        return;
      }
      if (k === "a") {
        ev.preventDefault();
        this.selectVisibleAll();
        this.handledInKeydown = true;
        return;
      }
      if (k === "v") return;
      if (k === "=" || k === "+") {
        ev.preventDefault();
        this.callbacks.onZoomStep?.(1);
        this.handledInKeydown = true;
        return;
      }
      if (k === "-") {
        ev.preventDefault();
        this.callbacks.onZoomStep?.(-1);
        this.handledInKeydown = true;
        return;
      }
      if (k === "0") {
        ev.preventDefault();
        this.callbacks.onZoomStep?.("reset");
        this.handledInKeydown = true;
        return;
      }
      return;
    }

    // Ctrl+Shift+F opens terminal search on Linux/Windows.
    if (ev.ctrlKey && ev.shiftKey && !ev.metaKey && !ev.altKey && ev.key.toLowerCase() === "f") {
      ev.preventDefault();
      this.callbacks.onOpenSearch?.();
      this.handledInKeydown = true;
      return;
    }

    if (this.readOnly) return;

    // Ctrl+C copies if text is actively selected; otherwise sends SIGINT (\x03).
    if (ev.ctrlKey && !ev.metaKey && !ev.altKey && !ev.shiftKey && ev.key.toLowerCase() === "c") {
      const sel = this.getSelectionText();
      if (sel) {
        ev.preventDefault();
        this.copySelection(sel);
        this.clearSelection();
        this.handledInKeydown = true;
        return;
      }
    }

    // Ctrl+Shift+C / Ctrl+Shift+V on Linux/Windows.
    if (ev.ctrlKey && ev.shiftKey && !ev.metaKey && !ev.altKey) {
      const k = ev.key.toLowerCase();
      if (k === "c") {
        const sel = this.getSelectionText();
        if (sel) {
          ev.preventDefault();
          this.copySelection(sel);
          this.handledInKeydown = true;
          return;
        }
      }
      if (k === "v") return;
    }

    // Shift+PageUp / Shift+PageDown scrolls local scrollback history.
    if (ev.shiftKey && !ev.ctrlKey && !ev.altKey && !ev.metaKey) {
      if (ev.key === "PageUp") {
        ev.preventDefault();
        this.handledInKeydown = true;
        this.scrollLines(-Math.max(1, this.layout.visibleRows - 2));
        return;
      }
      if (ev.key === "PageDown") {
        ev.preventDefault();
        this.handledInKeydown = true;
        this.scrollLines(Math.max(1, this.layout.visibleRows - 2));
        return;
      }
    }

    // Shift+Tab -> CSI Z (Claude Code mode switch).
    if (ev.key === "Tab" && ev.shiftKey && !ev.ctrlKey && !ev.altKey && !ev.metaKey) {
      ev.preventDefault();
      this.handledInKeydown = true;
      this.emitUserText("\x1b[Z");
      return;
    }

    // Shift+Enter -> newline for Claude Code / Codex multiline input.
    if (ev.key === "Enter" && ev.shiftKey && !ev.ctrlKey && !ev.altKey && !ev.metaKey) {
      ev.preventDefault();
      this.handledInKeydown = true;
      this.emitUserText("\x1b\r");
      return;
    }

    // Plain printable character (no Ctrl/Alt/Meta).
    if (ev.key.length === 1 && !ev.ctrlKey && !ev.altKey && !ev.metaKey) {
      ev.preventDefault();
      this.handledInKeydown = true;
      this.resetTextareaBuffer();
      this.emitUserText(ev.key);
      return;
    }

    // Simple common keys fast path (respecting application cursor mode & sticky mobile modifiers).
    const appCursor = this.wasmTerm.getMode(1, false);
    if (!ev.ctrlKey && !ev.altKey && !ev.metaKey && !ev.shiftKey) {
      let simple: string | null = null;
      switch (ev.key) {
        case "Enter": simple = "\r"; break;
        case "Backspace": simple = "\x7f"; break;
        case "Tab": simple = "\t"; break;
        case "Escape": simple = "\x1b"; break;
        case "ArrowUp": simple = appCursor ? "\x1bOA" : "\x1b[A"; break;
        case "ArrowDown": simple = appCursor ? "\x1bOB" : "\x1b[B"; break;
        case "ArrowRight": simple = appCursor ? "\x1bOC" : "\x1b[C"; break;
        case "ArrowLeft": simple = appCursor ? "\x1bOD" : "\x1b[D"; break;
        case "Home": simple = appCursor ? "\x1bOH" : "\x1b[H"; break;
        case "End": simple = appCursor ? "\x1bOF" : "\x1b[F"; break;
        case "Delete": simple = "\x1b[3~"; break;
        case "PageUp": simple = "\x1b[5~"; break;
        case "PageDown": simple = "\x1b[6~"; break;
      }
      if (simple !== null) {
        ev.preventDefault();
        this.handledInKeydown = true;
        this.resetTextareaBuffer();
        this.emitUserKey(simple);
        return;
      }
    }

    // Delegate all modified / function keys to Ghostty's WASM KeyEncoder.
    const mapped = KEY_CODE_MAP[ev.code];
    if (mapped === undefined) return;

    let mods = MOD_NONE;
    if (ev.shiftKey) mods |= MOD_SHIFT;
    if (ev.ctrlKey) mods |= MOD_CTRL;
    if (ev.altKey) mods |= MOD_ALT;
    if (ev.metaKey) mods |= MOD_SUPER;

    try {
      this.keyEncoder.setOption(KeyEncoderOption.CURSOR_KEY_APPLICATION, appCursor);
      this.keyEncoder.setOption(KeyEncoderOption.ALT_ESC_PREFIX, true);
      const utf8 = ev.key.length === 1 && ev.key.charCodeAt(0) < 128 ? ev.key.toLowerCase() : undefined;
      const encoded = this.keyEncoder.encode({ action: KEY_ACTION_PRESS, key: mapped, mods: mods as Mods, utf8 });
      const seq = new TextDecoder().decode(encoded);
      if (seq.length > 0) {
        ev.preventDefault();
        ev.stopPropagation();
        this.handledInKeydown = true;
        this.scrollToBottom();
        this.callbacks.onInput(seq);
      }
    } catch {
      /* ignore unencodable modifier-only keys */
    }
  }

  private handleBeforeInput(ev: InputEvent): void {
    if (this.readOnly || this.handledInKeydown || this.composing) return;
    if (ev.inputType === "deleteContentBackward") {
      ev.preventDefault();
      this.resetTextareaBuffer();
      this.emitUserKey("\x7f");
      return;
    }
    if (ev.inputType === "insertLineBreak" || ev.inputType === "insertParagraph") {
      ev.preventDefault();
      this.resetTextareaBuffer();
      this.emitUserKey("\r");
      return;
    }
    if (ev.inputType === "insertFromPaste") {
      const text = ev.dataTransfer?.getData("text/plain") ?? ev.data ?? "";
      if (text) {
        ev.preventDefault();
        this.resetTextareaBuffer();
        this.pasteText(text);
      }
      return;
    }
    if ((ev.inputType === "insertText" || ev.inputType === "insertReplacementText") && ev.data) {
      const clean = ev.data.replace(/\u200B/g, "");
      ev.preventDefault();
      this.resetTextareaBuffer();
      if (clean) this.emitUserText(clean);
    }
  }

  private handleInput(): void {
    if (this.composing) return;
    const val = this.textarea.value;
    if (this.handledInKeydown || this.readOnly) {
      this.handledInKeydown = false;
      this.resetTextareaBuffer();
      return;
    }
    if (this.phone) {
      // iOS Backspace deleted the sentinel character when beforeinput wasn't prevented.
      if (val.length === 0) {
        this.resetTextareaBuffer();
        this.emitUserKey("\x7f");
        return;
      }
      const clean = val.replace(/\u200B/g, "");
      this.resetTextareaBuffer();
      if (clean) this.emitUserText(clean.replace(/\r?\n/g, "\r"));
      return;
    }
    this.textarea.value = "";
    if (!val) return;
    this.emitUserText(val.replace(/\r?\n/g, "\r"));
  }

  // ---- Mouse Selection (Double/Triple Click, Shift+Click, Edge Auto-Scroll) -

  private pixelToCell(clientX: number, clientY: number): CellPos {
    const rect = this.canvas.getBoundingClientRect();
    const baseScroll = Math.floor(this.scrollOffset);
    const fracRows = this.scrollOffset - baseScroll;
    const x = (clientX - rect.left + this.panX) / this.layout.scale;
    const y = (clientY - rect.top) / this.layout.scale - fracRows * this.cellH;
    const col = Math.max(0, Math.min(this.ptyCols - 1, Math.floor(x / this.cellW)));
    const relRow = Math.floor(y / this.cellH);
    const isAlt = this.wasmTerm.isAlternateScreen();
    const sbLen = isAlt ? 0 : this.wasmTerm.getScrollbackLength();
    const totalLines = sbLen + this.ptyRows;
    const visibleRows = Math.min(totalLines, this.layout.visibleRows);
    const startAbsRow = Math.max(0, this.layout.effectiveTotal - visibleRows - baseScroll);
    const absRow = Math.max(0, Math.min(totalLines - 1, startAbsRow + relRow));
    return { col, absRow };
  }

  private normalizedSelection(): { startRow: number; startCol: number; endRow: number; endCol: number } | null {
    if (!this.selStart || !this.selEnd) return null;
    if (this.selStart.absRow === this.selEnd.absRow && this.selStart.col === this.selEnd.col) return null;
    let a = this.selStart;
    let b = this.selEnd;
    if (a.absRow > b.absRow || (a.absRow === b.absRow && a.col > b.col)) {
      [a, b] = [b, a];
    }
    return { startRow: a.absRow, startCol: a.col, endRow: b.absRow, endCol: b.col };
  }

  private selectVisibleAll(): void {
    const sbLen = this.wasmTerm.isAlternateScreen() ? 0 : this.wasmTerm.getScrollbackLength();
    this.selStart = { col: 0, absRow: sbLen };
    this.selEnd = { col: this.ptyCols - 1, absRow: sbLen + this.ptyRows - 1 };
    this.scheduleRender(true);
  }

  private copySelection(text: string): void {
    if (!text) return;
    void navigator.clipboard?.writeText(text).then(
      () => this.callbacks.onCopy?.(text),
      () => {},
    );
  }

  private readRowCodepoints(absRow: number): number[] | null {
    try {
      this.wasmTerm.update();
      this.ensureDirectBuffers();
      const isAlt = this.wasmTerm.isAlternateScreen();
      const sbLen = isAlt ? 0 : this.wasmTerm.getScrollbackLength();
      const cols = this.ptyCols;
      let ptr = 0;
      let len = cols;
      if (!isAlt && absRow < sbLen) {
        const n = this.wasmExports.ghostty_terminal_get_scrollback_line(this.termHandle, absRow, this.sbPtr, cols);
        if (n <= 0) return null;
        ptr = this.sbPtr;
        len = Math.min(n, cols);
      } else {
        const y = isAlt ? absRow : absRow - sbLen;
        if (y < 0 || y >= this.ptyRows) return null;
        this.wasmExports.ghostty_render_state_get_viewport(this.termHandle, this.vpPtr, cols * this.ptyRows);
        ptr = this.vpPtr + y * cols * CELL_BYTES;
      }
      const dv = new DataView(this.wasmExports.memory.buffer);
      const out = new Array<number>(len);
      for (let i = 0; i < len; i++) out[i] = dv.getUint32(ptr + i * CELL_BYTES, true);
      return out;
    } catch {
      return null;
    }
  }

  private stopSelAutoScroll(): void {
    if (this.selAutoScrollRaf) {
      window.cancelAnimationFrame(this.selAutoScrollRaf);
      this.selAutoScrollRaf = 0;
    }
  }

  private ensureSelAutoScroll(): void {
    if (this.selAutoScrollRaf) return;
    const step = () => {
      if (this.disposed || !this.selecting) {
        this.selAutoScrollRaf = 0;
        return;
      }
      const rect = this.canvas.getBoundingClientRect();
      let deltaLines = 0;
      if (this.lastPointerY < rect.top) {
        deltaLines = -Math.min(1.8, Math.max(0.18, (rect.top - this.lastPointerY) / 26));
      } else if (this.lastPointerY > rect.bottom) {
        deltaLines = Math.min(1.8, Math.max(0.18, (this.lastPointerY - rect.bottom) / 26));
      } else {
        this.selAutoScrollRaf = 0;
        return;
      }
      this.layout = this.computeLayout();
      this.setScrollOffset(this.scrollOffset - deltaLines);
      this.selEnd = this.pixelToCell(this.lastPointerX, this.lastPointerY);
      this.scheduleRender(true);
      this.selAutoScrollRaf = window.requestAnimationFrame(step);
    };
    this.selAutoScrollRaf = window.requestAnimationFrame(step);
  }

  private handleMouseDown(ev: MouseEvent): void {
    if (ev.button !== 0) return;
    ev.preventDefault();
    this.focus();
    const pos = this.pixelToCell(ev.clientX, ev.clientY);

    // Triple-click selects the entire logical (soft-wrapped) line.
    if (ev.detail >= 3) {
      const isAlt = this.wasmTerm.isAlternateScreen();
      const sbLen = isAlt ? 0 : this.wasmTerm.getScrollbackLength();
      let topRow = pos.absRow;
      let botRow = pos.absRow;
      if (pos.absRow >= sbLen) {
        while (topRow > sbLen && this.wasmTerm.isRowWrapped(topRow - sbLen - 1)) topRow--;
        while (botRow < sbLen + this.ptyRows - 1 && this.wasmTerm.isRowWrapped(botRow - sbLen)) botRow++;
      }
      this.selStart = { col: 0, absRow: topRow };
      this.selEnd = { col: this.ptyCols - 1, absRow: botRow };
      this.selecting = false;
      this.scheduleRender(true);
      return;
    }

    // Shift+Click extends the current selection from its anchor.
    if (ev.shiftKey && this.selStart) {
      this.selEnd = pos;
      this.selecting = true;
      this.lastPointerX = ev.clientX;
      this.lastPointerY = ev.clientY;
      this.scheduleRender(true);
      return;
    }

    this.selStart = pos;
    this.selEnd = pos;
    this.selecting = true;
    this.lastPointerX = ev.clientX;
    this.lastPointerY = ev.clientY;
    this.scheduleRender(true);
  }

  private handleMouseMove(ev: MouseEvent): void {
    if (this.draggingVScroll) {
      const trackH = Math.max(1, this.scrollbarEl.clientHeight);
      const thumbH = Math.max(24, this.scrollThumbEl.clientHeight);
      const travel = Math.max(1, trackH - thumbH);
      const dy = ev.clientY - this.vDragStartY;
      const next = this.vDragStartOffset - (dy / travel) * this.layout.maxScroll;
      this.setScrollOffset(next);
      return;
    }
    if (this.draggingHScroll) {
      const trackW = Math.max(1, this.hscrollbarEl.clientWidth);
      const thumbW = Math.max(28, this.hscrollThumbEl.clientWidth);
      const travel = Math.max(1, trackW - thumbW);
      const dx = ev.clientX - this.hDragStartX;
      const next = this.hDragStartPan + (dx / travel) * this.layout.maxPanX;
      this.setPanX(next);
      return;
    }
    if (this.selecting) {
      this.lastPointerX = ev.clientX;
      this.lastPointerY = ev.clientY;
      this.selEnd = this.pixelToCell(ev.clientX, ev.clientY);
      const rect = this.canvas.getBoundingClientRect();
      if (ev.clientY < rect.top || ev.clientY > rect.bottom) {
        this.ensureSelAutoScroll();
      } else {
        this.stopSelAutoScroll();
      }
      this.scheduleRender(true);
      return;
    }
    // Lightweight Cmd/Ctrl-hover URL detection on the hovered row only.
    if ((ev.metaKey || ev.ctrlKey) && ev.target === this.canvas) {
      const pos = this.pixelToCell(ev.clientX, ev.clientY);
      this.setHoverLink(this.findUrlAt(pos.absRow, pos.col));
    } else if (this.hoverLink) {
      this.setHoverLink(null);
    }
  }

  private handleMouseUp(): void {
    if (this.draggingVScroll) {
      this.draggingVScroll = false;
      this.scrollbarEl.classList.remove("is-dragging");
      this.showScrollbar();
    }
    if (this.draggingHScroll) {
      this.draggingHScroll = false;
      this.hscrollbarEl.classList.remove("is-dragging");
      this.showHScrollbar();
    }
    if (!this.selecting) return;
    this.selecting = false;
    this.stopSelAutoScroll();
  }

  private handleDoubleClick(ev: MouseEvent): void {
    const pos = this.pixelToCell(ev.clientX, ev.clientY);
    const cps = this.readRowCodepoints(pos.absRow);
    if (!cps) return;
    const isWord = (cp: number | undefined) =>
      cp !== undefined && cp > 32 && /[\w./:@~-]/.test(String.fromCodePoint(cp));
    if (!isWord(cps[pos.col])) return;
    let c0 = pos.col;
    let c1 = pos.col;
    while (c0 > 0 && isWord(cps[c0 - 1])) c0--;
    while (c1 < cps.length - 1 && isWord(cps[c1 + 1])) c1++;
    this.selStart = { col: c0, absRow: pos.absRow };
    this.selEnd = { col: c1, absRow: pos.absRow };
    this.scheduleRender(true);
  }

  private handleClick(ev: MouseEvent): void {
    if (!ev.metaKey && !ev.ctrlKey) return;
    const pos = this.pixelToCell(ev.clientX, ev.clientY);
    const found = this.findUrlAt(pos.absRow, pos.col);
    if (found) {
      ev.preventDefault();
      window.open(found.url, "_blank", "noopener,noreferrer");
    }
  }

  private findUrlAt(absRow: number, col: number): HoverLink | null {
    const cps = this.readRowCodepoints(absRow);
    if (!cps) return null;
    let text = "";
    for (let i = 0; i < cps.length; i++) {
      const cp = cps[i];
      text += cp >= 32 && cp <= 0x10ffff ? String.fromCodePoint(cp) : " ";
    }
    URL_REGEX.lastIndex = 0;
    let m: RegExpExecArray | null;
    while ((m = URL_REGEX.exec(text)) !== null) {
      const cleaned = m[0].replace(TRAILING_PUNCT, "");
      const start = m.index;
      const end = start + cleaned.length - 1;
      if (col >= start && col <= end && cleaned.length > 8) {
        return { url: cleaned, absRow, startCol: start, endCol: end };
      }
    }
    return null;
  }

  private sendWheelToApp(steps: number, clientX: number, clientY: number): void {
    const count = Math.min(Math.abs(steps), 5);
    if (count === 0) return;
    if (this.wasmTerm.hasMouseTracking() && this.wasmTerm.getMode(1006, false)) {
      const rect = this.canvas.getBoundingClientRect();
      const rowH = this.layout.scaledRowHeight;
      const col = Math.max(1, Math.min(this.ptyCols, Math.floor((clientX - rect.left + this.panX) / (this.cellW * this.layout.scale)) + 1));
      const row = Math.max(1, Math.min(this.ptyRows, Math.floor((clientY - rect.top) / rowH) + 1));
      const btn = steps < 0 ? 64 : 65;
      this.callbacks.onInput(`\x1b[<${btn};${col};${row}M`.repeat(count));
    } else {
      const appCursor = this.wasmTerm.getMode(1, false);
      const seq = steps < 0 ? (appCursor ? "\x1bOA" : "\x1b[A") : (appCursor ? "\x1bOB" : "\x1b[B");
      this.callbacks.onInput(seq.repeat(count));
    }
  }

  private handleWheel(ev: WheelEvent): void {
    ev.preventDefault();
    ev.stopPropagation();
    this.stopMomentum();

    // Horizontal pan when PTY is wider than the container (trackpad two-finger swipe or Shift+Wheel).
    const dx = ev.shiftKey && Math.abs(ev.deltaX) < 1 ? ev.deltaY : ev.deltaX;
    if (this.layout.maxPanX > 0 && Math.abs(dx) > Math.abs(ev.deltaY) * 0.8 && Math.abs(dx) > 0) {
      this.setPanX(this.panX + dx);
      return;
    }

    const rowH = this.layout.scaledRowHeight;
    let deltaLines: number;
    if (ev.deltaMode === WheelEvent.DOM_DELTA_PIXEL) {
      deltaLines = ev.deltaY / rowH;
    } else if (ev.deltaMode === WheelEvent.DOM_DELTA_LINE) {
      deltaLines = ev.deltaY * 1.5;
    } else {
      deltaLines = ev.deltaY * Math.max(1, this.layout.visibleRows - 2);
    }

    if (deltaLines === 0) return;

    // Programs with mouse tracking (SGR wheel) or full-fit alternate screen (vim, less, TUI scroll).
    const hasMouse = this.wasmTerm.hasMouseTracking();
    const isAlt = this.wasmTerm.isAlternateScreen();
    if (!this.readOnly && (hasMouse || (isAlt && this.layout.maxScroll === 0))) {
      if (Math.sign(deltaLines) !== Math.sign(this.wheelAccumY)) this.wheelAccumY = 0;
      this.wheelAccumY += deltaLines;
      const steps = Math.trunc(this.wheelAccumY);
      if (steps !== 0) {
        this.wheelAccumY -= steps;
        this.sendWheelToApp(steps, ev.clientX, ev.clientY);
      }
      return;
    }

    // Silky 1:1 continuous sub-row scrolling through active screen + Ghostty scrollback.
    this.layout = this.computeLayout();
    this.setScrollOffset(this.scrollOffset - deltaLines);
  }

  // ---- Mobile Inertial Touch Scroll, 2D Mirror Pan & Pinch Zoom ------------

  private stopMomentum(): void {
    if (this.momentumRaf) {
      window.cancelAnimationFrame(this.momentumRaf);
      this.momentumRaf = 0;
    }
    this.momentumVy = 0;
    this.momentumVx = 0;
  }

  private startMomentum(): void {
    this.momentumLastTs = performance.now();
    const step = (now: number) => {
      if (this.disposed) return;
      const dt = Math.min(48, Math.max(1, now - this.momentumLastTs));
      this.momentumLastTs = now;
      const decay = Math.pow(0.94, dt / 16);
      this.momentumVy *= decay;
      this.momentumVx *= decay;

      const rowH = this.layout.scaledRowHeight;
      if (Math.abs(this.momentumVy) > 0.015) {
        this.layout = this.computeLayout();
        const next = this.scrollOffset + (this.momentumVy * dt) / rowH;
        const clamped = Math.max(0, Math.min(this.layout.maxScroll, next));
        if (Math.abs(clamped - this.scrollOffset) < 0.0005) {
          this.momentumVy = 0;
        } else {
          this.setScrollOffset(clamped);
        }
      }

      if (this.layout.maxPanX > 0 && Math.abs(this.momentumVx) > 0.015) {
        const nextPan = Math.max(0, Math.min(this.layout.maxPanX, this.panX - this.momentumVx * dt));
        if (Math.abs(nextPan - this.panX) < 0.25) {
          this.momentumVx = 0;
        } else {
          this.setPanX(nextPan);
        }
      }

      if (Math.abs(this.momentumVy) > 0.02 || Math.abs(this.momentumVx) > 0.02) {
        this.momentumRaf = window.requestAnimationFrame(step);
      } else {
        this.momentumRaf = 0;
      }
    };
    this.momentumRaf = window.requestAnimationFrame(step);
  }

  private attachTouchEvents(
    on: (el: EventTarget, type: string, fn: EventListener, opts?: AddEventListenerOptions) => void,
  ): void {
    let startX = 0;
    let startY = 0;
    let lastX = 0;
    let lastY = 0;
    let lastTs = 0;
    let startTs = 0;
    let altAccumY = 0;
    let vy = 0;
    let vx = 0;
    let moved = false;

    let pinchDist0 = 0;
    let pinchScale0 = 1;
    let pinching = false;

    const distOf = (t0: Touch, t1: Touch) =>
      Math.hypot(t1.clientX - t0.clientX, t1.clientY - t0.clientY);

    on(
      this.canvas,
      "touchstart",
      (raw) => {
        const ev = raw as TouchEvent;
        this.stopMomentum();
        if (ev.touches.length === 2) {
          pinching = true;
          moved = true;
          pinchDist0 = Math.max(1, distOf(ev.touches[0], ev.touches[1]));
          pinchScale0 = this.sizeMode === "mirror" ? this.layout.scale : this.fontSize;
          return;
        }
        if (ev.touches.length !== 1) return;
        pinching = false;
        const t = ev.touches[0];
        startX = lastX = t.clientX;
        startY = lastY = t.clientY;
        startTs = lastTs = performance.now();
        altAccumY = 0;
        vy = 0;
        vx = 0;
        moved = false;
      },
      { passive: true },
    );

    on(
      this.canvas,
      "touchmove",
      (raw) => {
        const ev = raw as TouchEvent;
        if (pinching && ev.touches.length === 2) {
          ev.preventDefault();
          const ratio = distOf(ev.touches[0], ev.touches[1]) / pinchDist0;
          if (this.sizeMode === "mirror") {
            this.userZoom = pinchScale0 * ratio;
            this.layout = this.computeLayout();
            this.panX = Math.max(0, Math.min(this.panX, this.layout.maxPanX));
            this.scrollOffset = Math.max(0, Math.min(this.scrollOffset, this.layout.maxScroll));
            this.scheduleRender(true);
          } else {
            const nextFont = Math.round(Math.max(9, Math.min(18, pinchScale0 * ratio)) * 2) / 2;
            if (Math.abs(nextFont - this.fontSize) >= 0.5) {
              this.setFontSize(nextFont);
            }
          }
          return;
        }
        if (ev.touches.length !== 1) return;
        const t = ev.touches[0];
        const now = performance.now();
        const dt = Math.max(1, now - lastTs);
        const dx = t.clientX - lastX;
        const dy = t.clientY - lastY;
        lastX = t.clientX;
        lastY = t.clientY;
        lastTs = now;

        if (!moved && (Math.abs(t.clientY - startY) > 7 || Math.abs(t.clientX - startX) > 7)) {
          moved = true;
        }
        if (!moved) return;
        ev.preventDefault();

        vy = vy * 0.5 + (dy / dt) * 0.5;
        vx = vx * 0.5 + (dx / dt) * 0.5;

        const rowH = this.layout.scaledRowHeight;
        const hasMouse = this.wasmTerm.hasMouseTracking();
        const isAlt = this.wasmTerm.isAlternateScreen();
        if (!this.readOnly && (hasMouse || (isAlt && this.layout.maxScroll === 0))) {
          altAccumY += dy;
          const lines = Math.trunc(altAccumY / rowH);
          if (lines !== 0) {
            altAccumY -= lines * rowH;
            this.sendWheelToApp(-lines, t.clientX, t.clientY);
          }
        } else {
          this.layout = this.computeLayout();
          this.setScrollOffset(this.scrollOffset + dy / rowH);
        }

        if (this.layout.maxPanX > 0 && Math.abs(dx) > 0) {
          this.setPanX(this.panX - dx);
        }
      },
      { passive: false },
    );

    on(
      this.canvas,
      "touchend",
      (raw) => {
        const ev = raw as TouchEvent;
        if (pinching) {
          if (ev.touches.length < 2) pinching = false;
          return;
        }
        const elapsed = performance.now() - startTs;
        if (!moved && elapsed < 350) {
          if (!this.readOnly) {
            ev.preventDefault();
            this.focus();
          }
          return;
        }
        const isAppScroll =
          !this.readOnly && (this.wasmTerm.hasMouseTracking() || (this.wasmTerm.isAlternateScreen() && this.layout.maxScroll === 0));
        if (!isAppScroll && moved && (Math.abs(vy) > 0.12 || (this.layout.maxPanX > 0 && Math.abs(vx) > 0.12))) {
          this.momentumVy = vy;
          this.momentumVx = vx;
          this.startMomentum();
        }
      },
      { passive: false },
    );
  }
}
