// Pure TypeScript helpers for Wheelhouse's Ghostty web terminal.
// Zero DOM/React imports so `node --test` runs directly in Node.

export type TermPrefs = {
  drawerHeight: number;
  fontSize?: number;
  mobileFontSize?: number;
};

export const TERM_PREFS_KEY = "wh:term-prefs:v3";

export const DEFAULT_TERM_PREFS: TermPrefs = {
  drawerHeight: 360,
};

export const MIN_DRAWER_HEIGHT = 200;
export const MAX_DRAWER_HEIGHT = 760;

export const DEFAULT_DESKTOP_FONT_SIZE = 13;
export const DEFAULT_MOBILE_FONT_SIZE = 11.5;
export const MIN_FONT_SIZE = 9;
export const MAX_FONT_SIZE = 20;

export function clampFontSize(px: number, fallback = DEFAULT_DESKTOP_FONT_SIZE): number {
  if (!Number.isFinite(px)) return fallback;
  return Math.round(Math.max(MIN_FONT_SIZE, Math.min(MAX_FONT_SIZE, px)) * 2) / 2;
}

export function clampDrawerHeight(px: number, viewportHeight?: number): number {
  if (!Number.isFinite(px)) return DEFAULT_TERM_PREFS.drawerHeight;
  const max = viewportHeight && Number.isFinite(viewportHeight)
    ? Math.max(MIN_DRAWER_HEIGHT, Math.min(MAX_DRAWER_HEIGHT, Math.floor(viewportHeight - 96)))
    : MAX_DRAWER_HEIGHT;
  return Math.round(Math.max(MIN_DRAWER_HEIGHT, Math.min(max, px)));
}

export function normalizeTermPrefs(raw: unknown): TermPrefs {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return { ...DEFAULT_TERM_PREFS };
  const o = raw as Record<string, unknown>;
  const out: TermPrefs = {
    drawerHeight:
      typeof o.drawerHeight === "number" ? clampDrawerHeight(o.drawerHeight) : DEFAULT_TERM_PREFS.drawerHeight,
  };
  if (typeof o.fontSize === "number" && Number.isFinite(o.fontSize)) {
    out.fontSize = clampFontSize(o.fontSize, DEFAULT_DESKTOP_FONT_SIZE);
  }
  if (typeof o.mobileFontSize === "number" && Number.isFinite(o.mobileFontSize)) {
    out.mobileFontSize = clampFontSize(o.mobileFontSize, DEFAULT_MOBILE_FONT_SIZE);
  }
  return out;
}

export function loadTermPrefs(): TermPrefs {
  try {
    if (typeof localStorage === "undefined") return { ...DEFAULT_TERM_PREFS };
    const raw = localStorage.getItem(TERM_PREFS_KEY);
    if (!raw) return { ...DEFAULT_TERM_PREFS };
    return normalizeTermPrefs(JSON.parse(raw));
  } catch {
    return { ...DEFAULT_TERM_PREFS };
  }
}

export function saveTermPrefs(prefs: TermPrefs): void {
  try {
    if (typeof localStorage === "undefined") return;
    localStorage.setItem(TERM_PREFS_KEY, JSON.stringify(prefs));
  } catch {
    /* private window or storage disabled */
  }
}

// ---- Base64 -> Uint8Array (raw VT stream frames) ---------------------------

/** Decode a base64 string into raw VT bytes without UTF-8 corruption. */
export function decodeBase64Bytes(b64: string): Uint8Array {
  if (!b64) return new Uint8Array(0);
  if (typeof atob === "function") {
    const bin = atob(b64);
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
    return out;
  }
  return Uint8Array.from(Buffer.from(b64, "base64"));
}

// ---- Input coalescing for ordered PTY writes -------------------------------

/** Whether a VT input chunk is plain printable text safe to coalesce while typing fast. */
export function isPlainPrintableChunk(data: string): boolean {
  if (!data) return false;
  for (let i = 0; i < data.length; i++) {
    const code = data.charCodeAt(i);
    if (code < 0x20 || code === 0x7f) return false;
  }
  return true;
}

/** Push a chunk into an ordered FIFO queue, coalescing adjacent plain typing when small. */
export function enqueueTerminalChunk(queue: string[], chunk: string, maxChunkLen = 1024): void {
  if (!chunk) return;
  const last = queue.length > 0 ? queue[queue.length - 1] : null;
  if (
    last !== null &&
    isPlainPrintableChunk(last) &&
    isPlainPrintableChunk(chunk) &&
    last.length + chunk.length <= maxChunkLen
  ) {
    queue[queue.length - 1] = last + chunk;
    return;
  }
  queue.push(chunk);
}

// ---- Ghostty Theme Palettes (harmonized with Wheelhouse Kumo light/dark) ---

export type GhosttyTheme = {
  foreground: string;
  background: string;
  cursor: string;
  cursorAccent: string;
  selectionBackground: string;
  selectionForeground?: string;
  black: string;
  red: string;
  green: string;
  yellow: string;
  blue: string;
  magenta: string;
  cyan: string;
  white: string;
  brightBlack: string;
  brightRed: string;
  brightGreen: string;
  brightYellow: string;
  brightBlue: string;
  brightMagenta: string;
  brightCyan: string;
  brightWhite: string;
};

export const GHOSTTY_DARK_THEME: GhosttyTheme = {
  background: "#141416",
  foreground: "#e8eaed",
  cursor: "#f6821f",
  cursorAccent: "#141416",
  selectionBackground: "#2f4a75",
  selectionForeground: "#ffffff",
  black: "#26272b",
  red: "#f07178",
  green: "#67d69f",
  yellow: "#f2c97d",
  blue: "#6ea8fe",
  magenta: "#c792ea",
  cyan: "#64d2d9",
  white: "#d4d7dd",
  brightBlack: "#6c7079",
  brightRed: "#ff8c93",
  brightGreen: "#88e6b7",
  brightYellow: "#ffdc99",
  brightBlue: "#93bfff",
  brightMagenta: "#dab4f5",
  brightCyan: "#8be3e8",
  brightWhite: "#ffffff",
};

export const GHOSTTY_LIGHT_THEME: GhosttyTheme = {
  background: "#fafafa",
  foreground: "#1d1e21",
  cursor: "#f6821f",
  cursorAccent: "#ffffff",
  selectionBackground: "#cfe0fc",
  selectionForeground: "#111317",
  black: "#24262b",
  red: "#c93838",
  green: "#1f7a4c",
  yellow: "#9a6300",
  blue: "#1d5fd1",
  magenta: "#8839bf",
  cyan: "#0e7482",
  white: "#5a5e66",
  brightBlack: "#767b85",
  brightRed: "#df4848",
  brightGreen: "#28915c",
  brightYellow: "#b47608",
  brightBlue: "#2e73ea",
  brightMagenta: "#9f4cd8",
  brightCyan: "#148c9c",
  brightWhite: "#111317",
};

export type RexThemePayload = {
  fg?: string | null;
  bg?: string | null;
  cursor?: string | null;
  palette?: (string | null | undefined)[] | null;
  scheme?: string | null;
};

const HEX_COLOR_RE = /^#?[0-9a-fA-F]{6}$/;

function cleanHex(v: unknown): string | undefined {
  if (typeof v !== "string") return undefined;
  const s = v.trim();
  if (!HEX_COLOR_RE.test(s)) return undefined;
  return s.startsWith("#") ? s : `#${s}`;
}

const PALETTE_KEYS = [
  "black",
  "red",
  "green",
  "yellow",
  "blue",
  "magenta",
  "cyan",
  "white",
  "brightBlack",
  "brightRed",
  "brightGreen",
  "brightYellow",
  "brightBlue",
  "brightMagenta",
  "brightCyan",
  "brightWhite",
] as const;

/** Merge a Rex SSE `theme` event onto a base Ghostty theme, validating hex colors strictly.
 * Supports both Rex's `index=RRGGBB` palette format and positional `#RRGGBB` arrays. */
export function mergeRexTheme(base: GhosttyTheme, payload: RexThemePayload | null | undefined): GhosttyTheme {
  if (!payload || typeof payload !== "object") return base;
  const next: GhosttyTheme = { ...base };
  const fg = cleanHex(payload.fg);
  const bg = cleanHex(payload.bg);
  const cursor = cleanHex(payload.cursor);
  if (fg) next.foreground = fg;
  if (bg) next.background = bg;
  if (cursor) next.cursor = cursor;
  if (Array.isArray(payload.palette)) {
    for (let i = 0; i < payload.palette.length; i++) {
      const entry = payload.palette[i];
      if (typeof entry !== "string") continue;
      const eq = entry.indexOf("=");
      if (eq > 0) {
        const idx = Number.parseInt(entry.slice(0, eq), 10);
        const hex = cleanHex(entry.slice(eq + 1));
        if (hex && idx >= 0 && idx < PALETTE_KEYS.length) next[PALETTE_KEYS[idx]] = hex;
      } else if (i < PALETTE_KEYS.length) {
        const hex = cleanHex(entry);
        if (hex) next[PALETTE_KEYS[i]] = hex;
      }
    }
  }
  return next;
}

// ---- Mobile Accessory Keys & Optional Compose Slash Hints ------------------

export type MobileTermKey = {
  id: string;
  label: string;
  hint: string;
  seq: string;
  tone?: "danger" | "accent";
  repeatable?: boolean;
};

/** Thin Rex-iOS style primary key strip shown on phone screens, ordered for agent workflows. */
export const MOBILE_KEYS: readonly MobileTermKey[] = [
  { id: "escape", label: "Esc", hint: "Escape / interrupt", seq: "\x1b", tone: "danger" },
  { id: "tab", label: "Tab", hint: "Tab", seq: "\t" },
  { id: "up", label: "↑", hint: "Up arrow (hold to repeat, drag to scrub)", seq: "\x1b[A", repeatable: true },
  { id: "down", label: "↓", hint: "Down arrow (hold to repeat, drag to scrub)", seq: "\x1b[B", repeatable: true },
  { id: "enter", label: "↵", hint: "Enter", seq: "\r", tone: "accent" },
  { id: "shift+tab", label: "⇧Tab", hint: "Switch agent mode (Shift+Tab)", seq: "\x1b[Z" },
  { id: "ctrl+c", label: "^C", hint: "Interrupt (Ctrl+C)", seq: "\x03", tone: "danger" },
  { id: "left", label: "←", hint: "Left arrow (hold to repeat, drag to scrub)", seq: "\x1b[D", repeatable: true },
  { id: "right", label: "→", hint: "Right arrow (hold to repeat, drag to scrub)", seq: "\x1b[C", repeatable: true },
];

/** Instant shell & coding symbols strip toggled from the mobile dock (avoids iOS 123 → #+= hops). */
export const MOBILE_SYMBOL_KEYS: readonly MobileTermKey[] = [
  { id: "sym-slash", label: "/", hint: "Forward slash", seq: "/" },
  { id: "sym-dash", label: "-", hint: "Hyphen / flag", seq: "-" },
  { id: "sym-pipe", label: "|", hint: "Pipe", seq: "|" },
  { id: "sym-tilde", label: "~", hint: "Home directory (~)", seq: "~" },
  { id: "sym-underscore", label: "_", hint: "Underscore", seq: "_" },
  { id: "sym-backslash", label: "\\", hint: "Backslash", seq: "\\" },
  { id: "sym-dquote", label: '"', hint: "Double quote", seq: '"' },
  { id: "sym-squote", label: "'", hint: "Single quote", seq: "'" },
  { id: "sym-backtick", label: "`", hint: "Backtick", seq: "`" },
  { id: "sym-dollar", label: "$", hint: "Dollar ($)", seq: "$" },
  { id: "sym-colon", label: ":", hint: "Colon", seq: ":" },
  { id: "sym-semi", label: ";", hint: "Semicolon", seq: ";" },
  { id: "sym-lbrace", label: "{", hint: "Left brace", seq: "{" },
  { id: "sym-rbrace", label: "}", hint: "Right brace", seq: "}" },
  { id: "sym-lbrack", label: "[", hint: "Left bracket", seq: "[" },
  { id: "sym-rbrack", label: "]", hint: "Right bracket", seq: "]" },
  { id: "sym-lt", label: "<", hint: "Less than", seq: "<" },
  { id: "sym-gt", label: ">", hint: "Greater than", seq: ">" },
  { id: "sym-amp", label: "&", hint: "Ampersand", seq: "&" },
  { id: "sym-star", label: "*", hint: "Asterisk", seq: "*" },
  { id: "sym-eq", label: "=", hint: "Equals", seq: "=" },
  { id: "sym-at", label: "@", hint: "At sign (@)", seq: "@" },
];

const SMART_PUNCT_RE = /[\u2018\u2019\u201a\u201c\u201d\u201e\u2013\u2014\u2026\u00a0]/g;

/** Normalize iOS smart quotes, em/en dashes, ellipsis, and NBSP back to ASCII for raw terminal input. */
export function normalizeMobilePunctuation(input: string): string {
  if (!input) return input;
  let hasHigh = false;
  for (let i = 0; i < input.length; i++) {
    if (input.charCodeAt(i) >= 0x80) {
      hasHigh = true;
      break;
    }
  }
  if (!hasHigh) return input;
  return input.replace(SMART_PUNCT_RE, (ch) => {
    switch (ch) {
      case "\u2018":
      case "\u2019":
      case "\u201a":
        return "'";
      case "\u201c":
      case "\u201d":
      case "\u201e":
        return '"';
      case "\u2014":
        return "--";
      case "\u2013":
        return "-";
      case "\u2026":
        return "...";
      case "\u00a0":
        return " ";
      default:
        return ch;
    }
  });
}

/** Apply a sticky mobile Ctrl modifier to the first character typed on a soft keyboard.
 * Returns the control sequence (e.g. "c" -> "\x03", "l" -> "\x0c") or null if not a Ctrl combo. */
export function applyStickyCtrl(input: string): string | null {
  if (!input) return null;
  const ch = input[0];
  const code = ch.toUpperCase().charCodeAt(0);
  if (code >= 0x40 && code <= 0x5f) {
    // @, A-Z, [, \, ], ^, _ -> 0x00..0x1f
    return String.fromCharCode(code - 0x40) + input.slice(1);
  }
  if (ch === " ") return "\x00" + input.slice(1);
  if (ch === "?") return "\x7f" + input.slice(1);
  return null;
}

/** Apply a sticky mobile Alt/Option modifier to typed text or special terminal keys.
 * Maps Alt+Backspace -> ESC DEL (word delete), Alt+Left/Right -> ESC b / ESC f (word jump),
 * and printable ASCII -> ESC + char. */
export function applyStickyAlt(input: string): string | null {
  if (!input) return null;
  if (input === "\x7f") return "\x1b\x7f";
  if (input === "\x1b[D" || input === "\x1bOD") return "\x1bb";
  if (input === "\x1b[C" || input === "\x1bOC") return "\x1bf";
  if (input === "\x1b[A" || input === "\x1bOA") return "\x1b[1;3A";
  if (input === "\x1b[B" || input === "\x1bOB") return "\x1b[1;3B";
  const code = input.charCodeAt(0);
  if (code >= 0x20 && code <= 0x7e) {
    return "\x1b" + input;
  }
  return null;
}

/** Convert continuous touch-scrub distance on the mobile arrow trackpad into discrete arrow key bursts. */
export function computeScrubSteps(
  accumX: number,
  accumY: number,
  axis: "x" | "y" | null,
  stepPx = 18,
): { axis: "x" | "y" | null; seq: string; remX: number; remY: number } {
  let nextAxis = axis;
  if (!nextAxis && (Math.abs(accumX) >= 8 || Math.abs(accumY) >= 8)) {
    nextAxis = Math.abs(accumX) >= Math.abs(accumY) ? "x" : "y";
  }
  if (nextAxis === "x") {
    const steps = Math.trunc(accumX / stepPx);
    if (steps === 0) return { axis: nextAxis, seq: "", remX: accumX, remY: 0 };
    const seq = (steps > 0 ? "\x1b[C" : "\x1b[D").repeat(Math.abs(steps));
    return { axis: nextAxis, seq, remX: accumX - steps * stepPx, remY: 0 };
  }
  if (nextAxis === "y") {
    const steps = Math.trunc(accumY / stepPx);
    if (steps === 0) return { axis: nextAxis, seq: "", remX: 0, remY: accumY };
    const seq = (steps > 0 ? "\x1b[B" : "\x1b[A").repeat(Math.abs(steps));
    return { axis: nextAxis, seq, remX: 0, remY: accumY - steps * stepPx };
  }
  return { axis: null, seq: "", remX: accumX, remY: accumY };
}

// ---- WebSocket Binary Framing & URL Helpers --------------------------------

export const WS_BIN_DATA = 0x00;
export const WS_BIN_REPLACE = 0x01;

/** Decode a tagged binary frame from `/api/dockets/{id}/terminal/ws`. */
export function decodeBinaryFrame(buf: ArrayBuffer | Uint8Array): { kind: "data" | "replace"; bytes: Uint8Array } | null {
  const view = buf instanceof Uint8Array ? buf : new Uint8Array(buf);
  if (view.length < 2) return null;
  const tag = view[0];
  const bytes = view.subarray(1);
  if (tag === WS_BIN_DATA) return { kind: "data", bytes };
  if (tag === WS_BIN_REPLACE) return { kind: "replace", bytes };
  return null;
}

/** Build the WebSocket URL for a docket terminal stream on the current origin.
 * Passing `dims` lets the server fit-resize Rex before capturing the initial VT snapshot (zero flash). */
export function terminalWsUrl(
  docketId: string,
  block?: string,
  loc: { protocol: string; host: string } | undefined = typeof window !== "undefined" ? window.location : undefined,
  dims?: { cols: number; rows: number } | null,
): string {
  const proto = loc?.protocol === "https:" ? "wss:" : "ws:";
  const host = loc?.host ?? "";
  const params: string[] = [];
  if (block) params.push(`block=${encodeURIComponent(block)}`);
  if (dims && dims.cols > 0 && dims.rows > 0) {
    params.push(`cols=${Math.round(dims.cols)}`, `rows=${Math.round(dims.rows)}`);
  }
  const qs = params.length > 0 ? `?${params.join("&")}` : "";
  return `${proto}//${host}/api/dockets/${encodeURIComponent(docketId)}/terminal/ws${qs}`;
}

// ---- Rex PTY Sizing Modes & Mirror/Fit Layout Math -------------------------

export type TerminalSizeMode = "fit" | "mirror";

export const MIN_PTY_COLS = 20;
export const MAX_PTY_COLS = 1000;
export const MIN_PTY_ROWS = 4;
export const MAX_PTY_ROWS = 500;

/** Default sizing mode per viewport surface:
 * - Desktop bottom drawer: Mirror Rex by default so Rex.app never shrinks while glancing side-by-side.
 * - Mobile, maximized drawer, and Docket Terminal tab: Fit/reflow Rex PTY cleanly (disowning on close). */
export function defaultSizeMode(opts: { phone: boolean; embedded: boolean; maximized: boolean }): TerminalSizeMode {
  if (opts.phone || opts.embedded || opts.maximized) return "fit";
  return "mirror";
}

/** Compute proposed Rex PTY (cols, rows) to cleanly fill the container in Fit mode. */
export function computeFitGrid(
  containerW: number,
  containerH: number,
  cellW: number,
  cellH: number,
  reserveRight = 0,
): { cols: number; rows: number } | null {
  const usableW = containerW - Math.max(0, reserveRight);
  if (usableW <= 0 || containerH <= 0 || cellW <= 0 || cellH <= 0) return null;
  const cols = Math.max(MIN_PTY_COLS, Math.min(MAX_PTY_COLS, Math.floor(usableW / cellW)));
  const rows = Math.max(MIN_PTY_ROWS, Math.min(MAX_PTY_ROWS, Math.floor(containerH / cellH)));
  return { cols, rows };
}

export type MirrorLayout = {
  scale: number;
  visibleRows: number;
  activeEnd: number;
  effectiveTotal: number;
  scaledWidth: number;
  scaledRowHeight: number;
  maxPanX: number;
  maxScroll: number;
};

/** Compute unified, never-clipping viewport layout for both Mirror and Fit modes.
 * - Whenever the actual PTY fits horizontally, renders at crisp 1:1 scale (`maxPanX = 0`).
 * - Whenever the actual PTY is wider than the container (Mirror mode, transient Fit before
 *   Rex resizes, or Poll mode when `canResize === false`), scales smoothly down to a
 *   readable floor and enables horizontal panning (`maxPanX > 0`) instead of clipping.
 * - Whenever the container is shorter than `ptyRows`, anchors the bottom to the lowest
 *   populated/cursor row (`activeEnd`) rather than trailing blank rows, with unified
 *   vertical scroll seamlessly spanning upper active rows + scrollback. */
export function computeMirrorLayout(opts: {
  containerW: number;
  containerH: number;
  ptyCols: number;
  ptyRows: number;
  scrollbackLen: number;
  cellW: number;
  cellH: number;
  phone: boolean;
  userZoom?: number | null;
  reserveRight?: number;
  contentRows?: number;
  isAltScreen?: boolean;
}): MirrorLayout {
  const {
    containerW,
    containerH,
    ptyCols,
    ptyRows,
    scrollbackLen,
    cellW,
    cellH,
    phone,
    userZoom,
    reserveRight = 0,
    contentRows,
    isAltScreen = false,
  } = opts;
  const availW = Math.max(1, containerW - Math.max(0, reserveRight));
  const naturalW = Math.max(1, ptyCols * cellW);
  const fitW = availW / naturalW;
  const minAuto = phone ? 0.52 : 0.72;
  let scale: number;
  if (typeof userZoom === "number" && Number.isFinite(userZoom) && userZoom > 0) {
    scale = Math.max(Math.min(fitW, minAuto), Math.min(2.2, userZoom));
  } else {
    scale = naturalW <= availW ? 1 : Math.max(minAuto, fitW);
  }
  const scaledWidth = naturalW * scale;
  const scaledRowHeight = Math.max(4, cellH * scale);
  const visibleRows = Math.max(1, Math.min(ptyRows, Math.floor(Math.max(scaledRowHeight, containerH) / scaledRowHeight)));
  const activeEnd =
    isAltScreen || visibleRows >= ptyRows
      ? ptyRows
      : contentRows !== undefined
        ? Math.max(visibleRows, Math.min(ptyRows, Math.max(1, contentRows)))
        : ptyRows;
  const effectiveTotal = isAltScreen ? ptyRows : scrollbackLen + activeEnd;
  const maxPanX = Math.max(0, Math.ceil(scaledWidth - availW));
  const maxScroll = Math.max(0, effectiveTotal - visibleRows);
  return { scale, visibleRows, activeEnd, effectiveTotal, scaledWidth, scaledRowHeight, maxPanX, maxScroll };
}

export type SlashCmd = {
  cmd: string;
  desc: string;
};

export const SLASH_COMMANDS: readonly SlashCmd[] = [
  { cmd: "/compact", desc: "Summarize context to free up room" },
  { cmd: "/clear", desc: "Start a fresh conversation in this pane" },
  { cmd: "/status", desc: "Show session status and model info" },
  { cmd: "/diff", desc: "Inspect uncommitted changes" },
  { cmd: "/cost", desc: "Show token usage and session cost" },
  { cmd: "/model", desc: "Switch the agent's model" },
  { cmd: "/review", desc: "Ask the agent to review its changes" },
];

export function matchSlashCommands(input: string): readonly SlashCmd[] {
  const trimmed = input.trimStart();
  if (!trimmed.startsWith("/") || trimmed.includes("\n") || trimmed.includes(" ")) return [];
  const q = trimmed.toLowerCase();
  return SLASH_COMMANDS.filter((c) => c.cmd.startsWith(q));
}

// ---- Terminal Interactivity & Bar Visibility -------------------------------

/** Whether direct Ghostty PTY typing + keys are enabled for this terminal pane.
 * True for live local panes and reachable remote bindings whose worker negotiated `terminal.v1`. */
export function isTerminalInteractive(opts: {
  isRemote: boolean;
  remoteTerminalInteractive?: boolean;
  staleWhy: string | null;
  gone: boolean;
  state: string | null;
}): boolean {
  if (opts.staleWhy || opts.gone || !opts.state) return false;
  if (opts.isRemote) return !!opts.remoteTerminalInteractive;
  return true;
}

/** Show the compose bar automatically for unreachable or older (non-`terminal.v1`) remote
 * workers, or whenever toggled open by the user. */
export function shouldShowComposeBar(opts: {
  isRemote: boolean;
  terminalInteractive: boolean;
  composeOpen: boolean;
}): boolean {
  if (opts.isRemote && !opts.terminalInteractive) return true;
  return opts.composeOpen;
}

/** Show the mobile 7-key accessory bar on phone viewports for local panes and
 * interactive (`terminal.v1`) remote panes. */
export function shouldShowMobileAccessoryBar(opts: {
  phone: boolean;
  isRemote: boolean;
  terminalInteractive: boolean;
}): boolean {
  return opts.phone && (!opts.isRemote || opts.terminalInteractive);
}

// ---- Streaming OSC 8 Hyperlink Stripper (ghostty-web@0.4.0 WASM workaround) ----

const OSC8_MAX_BODY = 8192;
const textEncoder = new TextEncoder();

/**
 * Streaming byte-level filter that strips OSC 8 hyperlink sequences
 * (`ESC ] 8 ; ... BEL` or `ESC ] 8 ; ... ESC \`) across arbitrary chunk splits
 * while preserving every other byte and escape sequence untouched.
 *
 * `ghostty-web@0.4.0`'s WASM build corrupts page-list rows (`Screen.adjustCapacity`
 * hyperlink allocator failure) and can hang on column-shrink resize when OSC 8
 * hyperlinks are written. Wheelhouse's Canvas2D surface detects URLs directly on
 * rendered rows for Cmd/Ctrl+Click, so stripping OSC 8 keeps rendering 100% clean.
 */
export class Osc8Stripper {
  // 0=normal, 1=saw ESC, 2=saw ESC ], 3=saw ESC ] 8, 4=in OSC 8 body, 5=in OSC 8 body saw ESC
  private state = 0;
  private bodyLen = 0;

  reset(): void {
    this.state = 0;
    this.bodyLen = 0;
  }

  strip(input: Uint8Array | string): Uint8Array {
    const bytes = typeof input === "string" ? textEncoder.encode(input) : input;
    if (bytes.length === 0) return bytes;

    // Fast path: already in normal state and chunk contains no ESC (0x1b).
    if (this.state === 0 && bytes.indexOf(0x1b) === -1) {
      return bytes;
    }

    const out = new Uint8Array(bytes.length + 4);
    let len = 0;
    const push = (b: number) => {
      out[len++] = b;
    };

    for (let i = 0; i < bytes.length; i++) {
      const b = bytes[i];
      switch (this.state) {
        case 0:
          if (b === 0x1b) {
            this.state = 1;
          } else {
            push(b);
          }
          break;
        case 1:
          if (b === 0x5d /* ']' */) {
            this.state = 2;
          } else if (b === 0x1b) {
            push(0x1b);
            this.state = 1;
          } else {
            push(0x1b);
            push(b);
            this.state = 0;
          }
          break;
        case 2:
          if (b === 0x38 /* '8' */) {
            this.state = 3;
          } else {
            push(0x1b);
            push(0x5d);
            if (b === 0x1b) {
              this.state = 1;
            } else {
              push(b);
              this.state = 0;
            }
          }
          break;
        case 3:
          if (b === 0x3b /* ';' */) {
            this.state = 4;
            this.bodyLen = 0;
          } else {
            push(0x1b);
            push(0x5d);
            push(0x38);
            if (b === 0x1b) {
              this.state = 1;
            } else {
              push(b);
              this.state = 0;
            }
          }
          break;
        case 4:
          if (b === 0x07 /* BEL */) {
            this.state = 0;
            this.bodyLen = 0;
          } else if (b === 0x1b) {
            this.state = 5;
          } else if (++this.bodyLen > OSC8_MAX_BODY) {
            // Defensive cap against malformed unterminated OSC 8 sequences.
            this.state = 0;
            this.bodyLen = 0;
          }
          break;
        case 5:
          if (b === 0x5c /* '\' */) {
            this.state = 0;
            this.bodyLen = 0;
          } else if (b === 0x1b) {
            this.state = 5;
          } else if (b === 0x07) {
            this.state = 0;
            this.bodyLen = 0;
          } else {
            this.state = 4;
            if (++this.bodyLen > OSC8_MAX_BODY) {
              this.state = 0;
              this.bodyLen = 0;
            }
          }
          break;
      }
    }

    return out.subarray(0, len);
  }
}
