// Parity test: every Kind emitted by Rust's `src/settings/registry.rs`
// (`Kind::type_json`) is supported by Web's `SUPPORTED_SCHEMA_KINDS` and
// `canRenderSchemaEntry`.
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { test } from "node:test";
import { SUPPORTED_SCHEMA_KINDS, canRenderSchemaEntry, type SchemaEntry } from "../src/settings/api.ts";

test("Web Settings renderer supports every Kind in src/settings/registry.rs", () => {
  const regPath = path.resolve(import.meta.dirname, "../../src/settings/registry.rs");
  const src = fs.readFileSync(regPath, "utf8");
  const fnStart = src.indexOf("pub fn type_json(&self)");
  assert.ok(fnStart >= 0, "type_json not found in src/settings/registry.rs");
  const fnEnd = src.indexOf("pub fn validate(", fnStart);
  assert.ok(fnEnd > fnStart, "validate not found after type_json");
  const body = src.slice(fnStart, fnEnd);

  const kinds = new Set<string>();
  for (const m of body.matchAll(/"kind":\s*"([a-z_]+)"/g)) {
    kinds.add(m[1]);
  }
  assert.ok(kinds.size >= 18, `expected at least 18 registry kinds, found ${kinds.size}`);

  for (const kind of kinds) {
    assert.ok(SUPPORTED_SCHEMA_KINDS.has(kind), `Web SUPPORTED_SCHEMA_KINDS missing kind "${kind}"`);
    const synthetic: SchemaEntry = {
      key: `test.${kind}`,
      section: "Hub",
      label: `Test ${kind}`,
      help: "Parity check",
      type: { kind },
      default: null,
      access: "edit",
      restart: false,
      value: null,
      source: "default",
    };
    assert.equal(canRenderSchemaEntry(synthetic), true, `Web canRenderSchemaEntry returned false for "${kind}"`);
  }
});
