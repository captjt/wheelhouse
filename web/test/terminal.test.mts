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
  clampDrawerHeight,
  decodeBase64Bytes,
  enqueueTerminalChunk,
  isPlainPrintableChunk,
  isTerminalInteractive,
  matchSlashCommands,
  mergeRexTheme,
  normalizeTermPrefs,
  shouldShowComposeBar,
  shouldShowMobileAccessoryBar,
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
