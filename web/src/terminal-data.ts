// Pure TypeScript helpers for Wheelhouse's Ghostty web terminal.
// Zero DOM/React imports so `node --test` runs directly in Node.

export type TermPrefs = {
  drawerHeight: number;
};

export const TERM_PREFS_KEY = "wh:term-prefs:v3";

export const DEFAULT_TERM_PREFS: TermPrefs = {
  drawerHeight: 360,
};

export const MIN_DRAWER_HEIGHT = 200;
export const MAX_DRAWER_HEIGHT = 760;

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
  return {
    drawerHeight:
      typeof o.drawerHeight === "number" ? clampDrawerHeight(o.drawerHeight) : DEFAULT_TERM_PREFS.drawerHeight,
  };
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
};

/** Thin Rex-iOS style accessory bar shown only on phone screens. */
export const MOBILE_KEYS: readonly MobileTermKey[] = [
  { id: "escape", label: "Esc", hint: "Escape / interrupt", seq: "\x1b", tone: "danger" },
  { id: "tab", label: "Tab", hint: "Tab", seq: "\t" },
  { id: "shift+tab", label: "⇧Tab", hint: "Switch agent mode (Shift+Tab)", seq: "\x1b[Z" },
  { id: "ctrl+c", label: "^C", hint: "Interrupt (Ctrl+C)", seq: "\x03", tone: "danger" },
  { id: "up", label: "↑", hint: "Up arrow", seq: "\x1b[A" },
  { id: "down", label: "↓", hint: "Down arrow", seq: "\x1b[B" },
  { id: "enter", label: "↵", hint: "Enter", seq: "\r", tone: "accent" },
];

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
