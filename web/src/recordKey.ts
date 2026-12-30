/** Shorten a compact key id (`mldsa65:<64 hex>` or `ed25519:<64 hex>`) for key chips. */
export function shortKeyId(keyid: string): string {
  return keyid.replace(/^(mldsa65|ed25519):/, "").slice(0, 8);
}

/** Human-readable signature algorithm badge for a DSSE key id. */
export function keyAlgorithmLabel(keyid?: string | null): string {
  if (keyid?.startsWith("mldsa65:")) return "ML-DSA-65";
  if (keyid?.startsWith("ed25519:")) return "Ed25519 (legacy)";
  return "unknown";
}
