import assert from "node:assert/strict";
import { test } from "node:test";
import {
  bindingScreenPath,
  mergeRemoteState,
  remoteAgentFromState,
  remoteAgents,
} from "../src/bindings.ts";
import type { RemoteLive } from "../src/api.ts";
import type { RunState } from "../src/runs.ts";
import {
  DEFAULT_TERM_PREFS,
  GHOSTTY_DARK_THEME,
  MAX_DRAWER_HEIGHT,
  MIN_DRAWER_HEIGHT,
  MOBILE_KEYS,
  MOBILE_SYMBOL_KEYS,
  Osc8Stripper,
  WS_BIN_DATA,
  WS_BIN_REPLACE,
  applyStickyAlt,
  applyStickyCtrl,
  clampDrawerHeight,
  clampFontSize,
  computeFitGrid,
  computeMirrorLayout,
  computeScrubSteps,
  decodeBase64Bytes,
  decodeBinaryFrame,
  defaultSizeMode,
  enqueueTerminalChunk,
  isPlainPrintableChunk,
  isTerminalInteractive,
  matchSlashCommands,
  mergeRexTheme,
  normalizeMobilePunctuation,
  normalizeTermPrefs,
  shouldShowComposeBar,
  shouldShowMobileAccessoryBar,
  terminalWsUrl,
} from "../src/terminal-data.ts";

test("clampDrawerHeight and normalizeTermPrefs guard bounds and bad storage defensively", () => {
  assert.deepEqual(normalizeTermPrefs(null), DEFAULT_TERM_PREFS);
  assert.deepEqual(normalizeTermPrefs("broken"), DEFAULT_TERM_PREFS);
  assert.equal(clampDrawerHeight(Number.NaN), DEFAULT_TERM_PREFS.drawerHeight);
  assert.equal(clampDrawerHeight(40), MIN_DRAWER_HEIGHT);
  assert.equal(clampDrawerHeight(9999), MAX_DRAWER_HEIGHT);
  assert.equal(clampDrawerHeight(600, 500), 404);
  assert.deepEqual(normalizeTermPrefs({ drawerHeight: 480 }), { drawerHeight: 480 });
});

test("decodeBase64Bytes decodes raw binary and multi-byte UTF-8 VT frames losslessly", () => {
  const sample = "\x1b[1;32m✓ passed\x1b[0m\r\n";
  const b64 = Buffer.from(sample, "utf8").toString("base64");
  const bytes = decodeBase64Bytes(b64);
  assert.equal(new TextDecoder().decode(bytes), sample);
  assert.equal(decodeBase64Bytes("").length, 0);
});

test("enqueueTerminalChunk coalesces plain typing but preserves control keys separately", () => {
  assert.equal(isPlainPrintableChunk("abc 123"), true);
  assert.equal(isPlainPrintableChunk("\r"), false);
  assert.equal(isPlainPrintableChunk("\x1b[Z"), false);
  assert.equal(isPlainPrintableChunk("\x7f"), false);

  const q: string[] = [];
  enqueueTerminalChunk(q, "h");
  enqueueTerminalChunk(q, "i");
  enqueueTerminalChunk(q, "\r");
  enqueueTerminalChunk(q, "\x1b");
  enqueueTerminalChunk(q, "y");
  assert.deepEqual(q, ["hi", "\r", "\x1b", "y"]);
});

test("mergeRexTheme applies valid hex colors and Rex index=RRGGBB entries while ignoring malformed ones", () => {
  const merged = mergeRexTheme(GHOSTTY_DARK_THEME, {
    fg: "f0f0f0",
    bg: "#101214",
    cursor: "not-a-color",
    palette: ["0=000000", "1=#ff0000", "2=javascript:alert(1)", "99=abcdef"],
  });
  assert.equal(merged.foreground, "#f0f0f0");
  assert.equal(merged.background, "#101214");
  assert.equal(merged.cursor, GHOSTTY_DARK_THEME.cursor);
  assert.equal(merged.black, "#000000");
  assert.equal(merged.red, "#ff0000");
  assert.equal(merged.green, GHOSTTY_DARK_THEME.green);
});

test("MOBILE_KEYS include backtab and matchSlashCommands filters slash hints", () => {
  const shiftTab = MOBILE_KEYS.find((k) => k.id === "shift+tab");
  assert.ok(shiftTab);
  assert.equal(shiftTab.seq, "\x1b[Z");
  assert.deepEqual(
    matchSlashCommands("/co").map((c) => c.cmd),
    ["/compact", "/cost"],
  );
  assert.deepEqual(matchSlashCommands("/compact extra"), []);
});

test("isTerminalInteractive, shouldShowComposeBar, and shouldShowMobileAccessoryBar unlock remote terminal.v1 panes cleanly", () => {
  // Local live pane: interactive, mobile bar shown on phone, compose toggled.
  assert.equal(isTerminalInteractive({ isRemote: false, staleWhy: null, gone: false, state: "idle" }), true);
  assert.equal(shouldShowComposeBar({ isRemote: false, terminalInteractive: true, composeOpen: false }), false);
  assert.equal(shouldShowComposeBar({ isRemote: false, terminalInteractive: true, composeOpen: true }), true);
  assert.equal(shouldShowMobileAccessoryBar({ phone: true, isRemote: false, terminalInteractive: true }), true);

  // Reachable remote terminal.v1 pane: interactive, mobile 7-key bar shown on phone, compose toggled.
  assert.equal(
    isTerminalInteractive({ isRemote: true, remoteTerminalInteractive: true, staleWhy: null, gone: false, state: "working" }),
    true,
  );
  assert.equal(shouldShowComposeBar({ isRemote: true, terminalInteractive: true, composeOpen: false }), false);
  assert.equal(shouldShowComposeBar({ isRemote: true, terminalInteractive: true, composeOpen: true }), true);
  assert.equal(shouldShowMobileAccessoryBar({ phone: true, isRemote: true, terminalInteractive: true }), true);
  assert.equal(shouldShowMobileAccessoryBar({ phone: false, isRemote: true, terminalInteractive: true }), false);

  // Older remote worker (without terminal.v1): degrades to read-only + auto compose bar + no mobile key bar.
  assert.equal(
    isTerminalInteractive({ isRemote: true, remoteTerminalInteractive: false, staleWhy: null, gone: false, state: "idle" }),
    false,
  );
  assert.equal(shouldShowComposeBar({ isRemote: true, terminalInteractive: false, composeOpen: false }), true);
  assert.equal(shouldShowMobileAccessoryBar({ phone: true, isRemote: true, terminalInteractive: false }), false);

  // Unreachable remote worker: read-only + auto compose bar even if terminal.v1 was negotiated.
  assert.equal(
    isTerminalInteractive({ isRemote: true, remoteTerminalInteractive: true, staleWhy: "Not heard from mbp", gone: false, state: "idle" }),
    false,
  );
  assert.equal(shouldShowComposeBar({ isRemote: true, terminalInteractive: false, composeOpen: false }), true);
});

test("remoteAgents, remoteAgentFromState, mergeRemoteState, and bindingScreenPath propagate terminal.v1 capability and vt format", () => {
  const run = {
    run: "r1",
    alias: "S-167/r1",
    docket: "S-167",
    status: "running",
    current_attempt: 1,
    attempts: [
      {
        n: 1,
        worker: "w-mbp",
        worker_label: "mbp",
        phase: "running",
        binding: { binding: "b-1", generation: 1, state: "live", block: "block:1" },
      },
    ],
  } as unknown as RunState;

  const withTerminal = remoteAgents([run], [
    {
      worker: "w-mbp",
      kind: "host",
      label: "mbp",
      capabilities: { features: ["interactive.v1", "terminal.v1"] } as never,
    },
  ]);
  assert.equal(withTerminal.length, 1);
  assert.equal(withTerminal[0].terminalInteractive, true);

  const olderWorker = remoteAgents([run], [
    {
      worker: "w-mbp",
      kind: "host",
      label: "mbp",
      capabilities: { features: ["interactive.v1"] } as never,
    },
  ]);
  assert.equal(olderWorker[0].terminalInteractive, false);

  const stateEntry: RemoteLive = {
    block: "block:1",
    app: "claude-code",
    state: "idle",
    worker: "mbp",
    host: "worker:mbp",
    binding: "b-1",
    run: "r1",
    alias: "S-167/r1",
    generation: 1,
    remote: true,
    unreachable: false,
    terminal_interactive: true,
  };
  assert.equal(remoteAgentFromState(stateEntry).terminalInteractive, true);
  assert.equal(remoteAgentFromState({ ...stateEntry, unreachable: true }).terminalInteractive, false);

  const merged = mergeRemoteState(olderWorker, [stateEntry]);
  assert.equal(merged[0].terminalInteractive, true);
  const mergedUnreachable = mergeRemoteState(withTerminal, [{ ...stateEntry, unreachable: true }]);
  assert.equal(mergedUnreachable[0].terminalInteractive, false);

  assert.equal(bindingScreenPath("b-1", 400), "/api/v1/bindings/b-1/screen?lines=400");
  assert.equal(bindingScreenPath("b-1", 400, "vt"), "/api/v1/bindings/b-1/screen?lines=400&format=vt");
});

test("defaultSizeMode mirrors on desktop drawer and fits on mobile, maximized, and Docket tab", () => {
  assert.equal(defaultSizeMode({ phone: false, embedded: false, maximized: false }), "mirror");
  assert.equal(defaultSizeMode({ phone: true, embedded: false, maximized: false }), "fit");
  assert.equal(defaultSizeMode({ phone: false, embedded: true, maximized: false }), "fit");
  assert.equal(defaultSizeMode({ phone: false, embedded: false, maximized: true }), "fit");
});

test("computeFitGrid and computeMirrorLayout compute crisp grids, floors, pan, and unified scroll", () => {
  assert.equal(computeFitGrid(0, 400, 8, 16), null);
  assert.deepEqual(computeFitGrid(960, 320, 8, 16), { cols: 120, rows: 20 });
  assert.deepEqual(computeFitGrid(80, 32, 8, 16), { cols: 20, rows: 4 });

  // Desktop drawer mirroring a tall 120x50 Rex pane in a 1000x320 box:
  // width fits at 1:1 (960 <= 1000), 20 rows visible, unified maxScroll includes the 30 upper rows + 200 scrollback!
  const desk = computeMirrorLayout({
    containerW: 1000,
    containerH: 320,
    ptyCols: 120,
    ptyRows: 50,
    scrollbackLen: 200,
    cellW: 8,
    cellH: 16,
    phone: false,
  });
  assert.equal(desk.scale, 1);
  assert.equal(desk.maxPanX, 0);
  assert.equal(desk.visibleRows, 20);
  assert.equal(desk.maxScroll, 230);

  // Narrow phone mirroring a wide 160x45 pane: clamps scale at readable 0.52 floor and enables horizontal pan.
  const mob = computeMirrorLayout({
    containerW: 375,
    containerH: 500,
    ptyCols: 160,
    ptyRows: 45,
    scrollbackLen: 100,
    cellW: 7,
    cellH: 15,
    phone: true,
  });
  assert.equal(mob.scale, 0.52);
  assert.ok(mob.maxPanX > 0, `expected horizontal pan on wide PTY, got ${mob.maxPanX}`);

  // Half-empty tall PTY (50 rows, only 6 populated rows) mirrored in a 20-row drawer:
  // anchors to rows 0..19 instead of blank rows 30..49!
  const sparse = computeMirrorLayout({
    containerW: 1000,
    containerH: 320,
    ptyCols: 120,
    ptyRows: 50,
    scrollbackLen: 0,
    cellW: 8,
    cellH: 16,
    phone: false,
    contentRows: 6,
  });
  assert.equal(sparse.visibleRows, 20);
  assert.equal(sparse.activeEnd, 20);
  assert.equal(sparse.maxScroll, 0);

  // Partially filled tall PTY (50 rows, prompt at row 35) with 100 lines of scrollback:
  // anchors bottom at row 35 so rows 16..35 show immediately and user can scroll up through 115 lines.
  const mid = computeMirrorLayout({
    containerW: 1000,
    containerH: 320,
    ptyCols: 120,
    ptyRows: 50,
    scrollbackLen: 100,
    cellW: 8,
    cellH: 16,
    phone: false,
    contentRows: 35,
  });
  assert.equal(mid.activeEnd, 35);
  assert.equal(mid.effectiveTotal, 135);
  assert.equal(mid.maxScroll, 115);

  // Scrollbar gutter reservation keeps the rightmost column clear of the scrollbar.
  assert.deepEqual(computeFitGrid(960, 320, 8, 16, 10), { cols: 118, rows: 20 });

  // Alternate screen ignores scrollback length.
  const alt = computeMirrorLayout({
    containerW: 1000,
    containerH: 320,
    ptyCols: 120,
    ptyRows: 50,
    scrollbackLen: 500,
    cellW: 8,
    cellH: 16,
    phone: false,
    isAltScreen: true,
  });
  assert.equal(alt.effectiveTotal, 50);
  assert.equal(alt.maxScroll, 30);
});

test("decodeBinaryFrame, terminalWsUrl, applyStickyCtrl, and clampFontSize work cleanly", () => {
  const liveFrame = new Uint8Array([WS_BIN_DATA, 0x68, 0x69]);
  const decLive = decodeBinaryFrame(liveFrame);
  assert.equal(decLive?.kind, "data");
  assert.equal(new TextDecoder().decode(decLive?.bytes), "hi");

  const replFrame = new Uint8Array([WS_BIN_REPLACE, 0x41]);
  assert.equal(decodeBinaryFrame(replFrame)?.kind, "replace");
  assert.equal(decodeBinaryFrame(new Uint8Array([WS_BIN_DATA])), null);
  assert.equal(decodeBinaryFrame(new Uint8Array([0x99, 0x41])), null);

  assert.equal(
    terminalWsUrl("D-12", "block:a/b", { protocol: "http:", host: "127.0.0.1:7500" }),
    "ws://127.0.0.1:7500/api/dockets/D-12/terminal/ws?block=block%3Aa%2Fb",
  );
  assert.equal(
    terminalWsUrl("D-12", undefined, { protocol: "https:", host: "studio.ts.net" }),
    "wss://studio.ts.net/api/dockets/D-12/terminal/ws",
  );
  assert.equal(
    terminalWsUrl("D-12", "block:1", { protocol: "https:", host: "studio.ts.net" }, { cols: 120, rows: 40 }),
    "wss://studio.ts.net/api/dockets/D-12/terminal/ws?block=block%3A1&cols=120&rows=40",
  );
  assert.equal(
    terminalWsUrl("D-12", undefined, { protocol: "http:", host: "127.0.0.1:7555" }, { cols: 48, rows: 36 }),
    "ws://127.0.0.1:7555/api/dockets/D-12/terminal/ws?cols=48&rows=36",
  );

  assert.equal(applyStickyCtrl("c"), "\x03");
  assert.equal(applyStickyCtrl("L"), "\x0c");
  assert.equal(applyStickyCtrl("d"), "\x04");
  assert.equal(applyStickyCtrl(" "), "\x00");
  assert.equal(applyStickyCtrl("?"), "\x7f");
  assert.equal(applyStickyCtrl("1"), null);

  assert.equal(applyStickyAlt("\x7f"), "\x1b\x7f");
  assert.equal(applyStickyAlt("\x1b[D"), "\x1bb");
  assert.equal(applyStickyAlt("\x1b[C"), "\x1bf");
  assert.equal(applyStickyAlt("b"), "\x1bb");
  assert.equal(applyStickyAlt("."), "\x1b.");
  assert.equal(applyStickyAlt("\n"), null);

  assert.equal(normalizeMobilePunctuation("git commit -m “hello” —amend ‘ok’…"), 'git commit -m "hello" --amend \'ok\'...');
  assert.equal(normalizeMobilePunctuation("ls -la /tmp\u00a0foo–bar"), "ls -la /tmp foo-bar");
  assert.equal(normalizeMobilePunctuation("plain ascii --flag"), "plain ascii --flag");

  assert.ok(MOBILE_SYMBOL_KEYS.some((k) => k.seq === "/"));
  assert.ok(MOBILE_SYMBOL_KEYS.some((k) => k.seq === "|"));
  assert.ok(MOBILE_SYMBOL_KEYS.some((k) => k.seq === "~"));
  assert.ok(MOBILE_KEYS.filter((k) => k.repeatable).length === 4);

  const sx = computeScrubSteps(40, 3, null, 18);
  assert.equal(sx.axis, "x");
  assert.equal(sx.seq, "\x1b[C\x1b[C");
  assert.equal(sx.remX, 4);

  const sy = computeScrubSteps(2, -20, null, 18);
  assert.equal(sy.axis, "y");
  assert.equal(sy.seq, "\x1b[A");
  assert.equal(sy.remY, -2);

  assert.equal(clampFontSize(5), 9);
  assert.equal(clampFontSize(99), 20);
  assert.equal(clampFontSize(12.4), 12.5);
  assert.deepEqual(normalizeTermPrefs({ drawerHeight: 400, fontSize: 15, mobileFontSize: 11 }), {
    drawerHeight: 400,
    fontSize: 15,
    mobileFontSize: 11,
  });
});

test("Osc8Stripper strips BEL and ST OSC 8 hyperlinks across chunk boundaries while keeping other escapes", () => {
  const dec = new TextDecoder();
  const s = new Osc8Stripper();

  // Fast path: plain text with no ESC returns the exact input buffer untouched.
  const plain = new TextEncoder().encode("hello world");
  assert.equal(s.strip(plain), plain);

  // ST-terminated and BEL-terminated OSC 8 stripped; SGR and OSC 0 window titles preserved.
  const sample =
    "\x1b]0;my-title\x07\x1b[1mPR \x1b]8;id=abc;https://example.com\x1b\\#88\x1b]8;;\x1b\\ " +
    "\x1b]8;;https://foo.test\x07link\x1b]8;;\x07\x1b[0m";
  assert.equal(dec.decode(s.strip(sample)), "\x1b]0;my-title\x07\x1b[1mPR #88 link\x1b[0m");

  // Streaming byte-by-byte produces identical output even when chunks split inside ESC ] 8 ; ... ESC \.
  s.reset();
  let streamed = "";
  const raw = new TextEncoder().encode(sample);
  for (let i = 0; i < raw.length; i++) {
    streamed += dec.decode(s.strip(raw.subarray(i, i + 1)));
  }
  assert.equal(streamed, "\x1b]0;my-title\x07\x1b[1mPR #88 link\x1b[0m");
});
