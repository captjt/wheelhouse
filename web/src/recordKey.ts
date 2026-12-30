/** Shorten a compact key id (`mldsa65:<64 hex>` or `ed25519:<64 hex>`) for key chips. */
export function shortKeyId(keyid: string): string {
  return keyid.replace(/^(mldsa65|ed25519):/, "").slice(0, 8);
}

/** Human-readable signature algorithm badge for a key id or algorithm token. */
export function keyAlgorithmLabel(keyOrAlg?: string | null): string {
  if (!keyOrAlg) return "unknown";
  if (keyOrAlg === "mldsa65" || keyOrAlg.startsWith("mldsa65:")) return "ML-DSA-65";
  if (keyOrAlg === "ed25519" || keyOrAlg.startsWith("ed25519:")) return "Ed25519 (legacy)";
  return "unknown";
}

/** Whether a key id or algorithm token names a legacy Ed25519 signing key. */
export function isLegacyKeyAlgorithm(keyOrAlg?: string | null): boolean {
  if (!keyOrAlg) return false;
  return keyOrAlg === "ed25519" || keyOrAlg.startsWith("ed25519:");
}
