import { describe, it } from "node:test";
import assert from "node:assert/strict";
import { isLegacyKeyAlgorithm, keyAlgorithmLabel, shortKeyId } from "../src/recordKey.ts";

describe("recordKey formatting", () => {
  it("strips mldsa65: and ed25519: prefixes for short key chips", () => {
    assert.equal(shortKeyId("mldsa65:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"), "abcdef01");
    assert.equal(shortKeyId("ed25519:9876543210fedcba9876543210fedcba9876543210fedcba9876543210fedcba"), "98765432");
  });

  it("displays ML-DSA-65 vs legacy Ed25519 algorithm labels for keyids and algorithm tokens", () => {
    assert.equal(keyAlgorithmLabel("mldsa65:01234567"), "ML-DSA-65");
    assert.equal(keyAlgorithmLabel("mldsa65"), "ML-DSA-65");
    assert.equal(keyAlgorithmLabel("ed25519:01234567"), "Ed25519 (legacy)");
    assert.equal(keyAlgorithmLabel("ed25519"), "Ed25519 (legacy)");
    assert.equal(keyAlgorithmLabel(null), "unknown");
    assert.equal(keyAlgorithmLabel(undefined), "unknown");
    assert.equal(isLegacyKeyAlgorithm("ed25519"), true);
    assert.equal(isLegacyKeyAlgorithm("ed25519:01234567"), true);
    assert.equal(isLegacyKeyAlgorithm("mldsa65"), false);
    assert.equal(isLegacyKeyAlgorithm("mldsa65:01234567"), false);
    assert.equal(isLegacyKeyAlgorithm(null), false);
  });
});
