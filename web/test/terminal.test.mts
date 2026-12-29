import assert from "node:assert/strict";
import { test } from "node:test";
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
  matchSlashCommands,
  mergeRexTheme,
  normalizeTermPrefs,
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
