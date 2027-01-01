//! First-class cryptographic primitives for Wheelhouse, powered by `aws-lc-rs`.
//!
//! - Asymmetric signatures: NIST FIPS 204 **ML-DSA-65** (default for all new
//!   local record keys) and legacy **Ed25519** (permanently verifiable, and
//!   preserved for existing bare-hex `.seed` files until explicitly rotated).
//! - Compact, collision-resistant key identifiers (`mldsa65:<64 hex>` and
//!   `ed25519:<64 hex>`), reusable across DSSE records, exports, Fleet v2,
//!   and Teams.
//! - Atomic `0600` tagged `.seed` file I/O with zeroizing seed buffers.
//! - CSPRNG (`SystemRandom`), constant-time equality (`verify_slices_are_equal`),
//!   and deterministic HKDF-SHA-256 + HMAC-SHA-256 PRF for `whrun1_` run tokens.
//! - Explicit `rustls` `aws_lc_rs` provider preferring hybrid post-quantum
//!   `X25519MLKEM768` for outbound HTTPS clients.

use anyhow::{Context, Result, anyhow, ensure};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use aws_lc_rs::signature::{ED25519, Ed25519KeyPair, KeyPair as _, ML_DSA_65, ML_DSA_65_SIGNING, PqdsaKeyPair, UnparsedPublicKey};
use aws_lc_rs::{constant_time, hkdf, hmac};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64URL};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Once};

use crate::record::hex;

/// Domain-separation prefix for compact ML-DSA-65 key identifiers:
/// `mldsa65:<hex(SHA-256("wh-keyid/v1\nmldsa65\n" || raw_1952b_pubkey))>`.
pub const MLDSA65_KEYID_DOMAIN: &[u8] = b"wh-keyid/v1\nmldsa65\n";

/// Raw FIPS 204 ML-DSA-65 public key length (bytes).
pub const MLDSA65_PUBLIC_KEY_LEN: usize = 1952;
/// Raw FIPS 204 ML-DSA-65 signature length (bytes).
pub const MLDSA65_SIGNATURE_LEN: usize = 3309;
/// Raw Ed25519 public key length (bytes).
pub const ED25519_PUBLIC_KEY_LEN: usize = 32;
/// Raw Ed25519 signature length (bytes).
pub const ED25519_SIGNATURE_LEN: usize = 64;
/// Upper bound on base64-encoded signature headers (ML-DSA-65 base64 is 4,412 chars).
#[allow(dead_code)]
pub const MAX_SIG_B64_LEN: usize = 8192;

/// Signature algorithms supported by Wheelhouse.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Algorithm {
    /// NIST FIPS 204 ML-DSA-65 (Category 3 post-quantum, default for new keys).
    #[default]
    MlDsa65,
    /// Classical Ed25519 (legacy verify-only for historical records and unrotated keys).
    Ed25519,
}

impl Algorithm {
    pub const fn as_str(self) -> &'static str {
        match self {
            Algorithm::MlDsa65 => "mldsa65",
            Algorithm::Ed25519 => "ed25519",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Algorithm::MlDsa65 => "ML-DSA-65",
            Algorithm::Ed25519 => "Ed25519",
        }
    }

    #[allow(dead_code)]
    pub const fn keyid_prefix(self) -> &'static str {
        match self {
            Algorithm::MlDsa65 => "mldsa65:",
            Algorithm::Ed25519 => "ed25519:",
        }
    }

    pub const fn public_key_len(self) -> usize {
        match self {
            Algorithm::MlDsa65 => MLDSA65_PUBLIC_KEY_LEN,
            Algorithm::Ed25519 => ED25519_PUBLIC_KEY_LEN,
        }
    }

    pub const fn signature_len(self) -> usize {
        match self {
            Algorithm::MlDsa65 => MLDSA65_SIGNATURE_LEN,
            Algorithm::Ed25519 => ED25519_SIGNATURE_LEN,
        }
    }

    pub const fn is_legacy(self) -> bool {
        matches!(self, Algorithm::Ed25519)
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s {
            "mldsa65" => Some(Algorithm::MlDsa65),
            "ed25519" => Some(Algorithm::Ed25519),
            _ => None,
        }
    }

    /// Parse the algorithm of a syntactically valid compact key id
    /// (`mldsa65:<64 lowercase hex>` or `ed25519:<64 lowercase hex>`).
    pub fn from_keyid(keyid: &str) -> Option<Self> {
        if let Some(h) = keyid.strip_prefix("mldsa65:")
            && is_lower_hex64(h)
        {
            return Some(Algorithm::MlDsa65);
        }
        if let Some(h) = keyid.strip_prefix("ed25519:")
            && is_lower_hex64(h)
        {
            return Some(Algorithm::Ed25519);
        }
        None
    }
}

impl fmt::Display for Algorithm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn is_lower_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether `keyid` is a syntactically valid `mldsa65:<64 hex>` or `ed25519:<64 hex>`.
pub fn is_valid_keyid(keyid: &str) -> bool {
    Algorithm::from_keyid(keyid).is_some()
}

/// Short display label preserving algorithm prefix (`mldsa65:abcd1234…` or `ed25519:abcd1234…`).
pub fn short_keyid(keyid: &str) -> String {
    if let Some(h) = keyid.strip_prefix("mldsa65:") {
        format!("mldsa65:{}…", &h[..h.len().min(12)])
    } else if let Some(h) = keyid.strip_prefix("ed25519:") {
        format!("ed25519:{}…", &h[..h.len().min(12)])
    } else {
        format!("{}…", &keyid[..keyid.len().min(12)])
    }
}

// ---- CSPRNG & constant-time comparison ------------------------------------------------

/// Fill `dst` with cryptographically secure random bytes from `aws-lc-rs`.
pub fn random_bytes(dst: &mut [u8]) {
    SystemRandom::new().fill(dst).expect("OS CSPRNG unavailable");
}

/// 32 random bytes from `aws_lc_rs::rand::SystemRandom`.
pub fn random32() -> [u8; 32] {
    let mut out = [0u8; 32];
    random_bytes(&mut out);
    out
}

/// Constant-time equality over two byte slices via `aws_lc_rs::constant_time`.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    constant_time::verify_slices_are_equal(a, b).is_ok()
}

/// Scrub a mutable byte slice in place with a volatile write and compiler fence.
fn zeroize_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: `b` is a valid, aligned, writable reference to a `u8`.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

// ---- Zeroizing 32-byte seed -----------------------------------------------------------

/// A 32-byte secret seed whose memory is scrubbed on drop and never printed in `Debug`.
#[derive(Clone)]
pub struct ZeroizingSeed([u8; 32]);

impl ZeroizingSeed {
    pub fn random() -> Self {
        Self(random32())
    }

    pub fn from_slice(slice: &[u8]) -> Result<Self> {
        ensure!(slice.len() == 32, "seed must be 32 bytes (got {})", slice.len());
        let mut out = [0u8; 32];
        out.copy_from_slice(slice);
        Ok(Self(out))
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl Drop for ZeroizingSeed {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

impl fmt::Debug for ZeroizingSeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ZeroizingSeed([REDACTED])")
    }
}

// ---- Public key & keyid / wire binding / fingerprint ----------------------------------

/// An algorithm-tagged asymmetric public key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicKey {
    pub alg: Algorithm,
    pub bytes: Vec<u8>,
}

impl PublicKey {
    /// Construct a `PublicKey`, validating its exact raw length for `alg`.
    pub fn new(alg: Algorithm, bytes: Vec<u8>) -> Result<Self> {
        ensure!(bytes.len() == alg.public_key_len(), "{} public key must be {} bytes (got {})", alg.display_name(), alg.public_key_len(), bytes.len());
        Ok(Self { alg, bytes })
    }

    /// Compact 72-character key identifier:
    /// - `MlDsa65`: `"mldsa65:<hex(SHA-256(\"wh-keyid/v1\\nmldsa65\\n\" || pk))>"`
    /// - `Ed25519`: `"ed25519:<hex(pk)>"`
    pub fn keyid(&self) -> String {
        match self.alg {
            Algorithm::MlDsa65 => {
                let mut h = Sha256::new();
                h.update(MLDSA65_KEYID_DOMAIN);
                h.update(&self.bytes);
                format!("mldsa65:{}", hex::encode(&h.finalize()))
            }
            Algorithm::Ed25519 => format!("ed25519:{}", hex::encode(&self.bytes)),
        }
    }

    /// Standard base64 encoding of the raw public key bytes.
    pub fn encode_base64(&self) -> String {
        B64.encode(&self.bytes)
    }

    /// Decode a standard-base64 public key for `alg`.
    pub fn decode(alg: Algorithm, b64: &str) -> Result<Self> {
        let raw = B64.decode(b64.trim()).with_context(|| format!("invalid base64 for {} public key", alg.display_name()))?;
        Self::new(alg, raw)
    }

    /// Parse a legacy `ed25519:<64 lowercase hex>` key id directly into a `PublicKey`.
    pub fn from_ed25519_keyid(keyid: &str) -> Option<Self> {
        let hex_str = keyid.strip_prefix("ed25519:")?;
        if !is_lower_hex64(hex_str) {
            return None;
        }
        let bytes = hex::decode(hex_str)?;
        Self::new(Algorithm::Ed25519, bytes).ok()
    }

    /// Parse and bind a wire `(keyid, optional pubkey_b64)` pair (reused across
    /// exports, SQLite key tables, Teams `ACME-0`, and S-173 Fleet v2 wire messages).
    ///
    /// - For `ed25519:<64 hex>`: extracts the inline 32-byte key (if `pubkey_b64`
    ///   is also present, verifies it decodes to the exact same bytes).
    /// - For `mldsa65:<64 hex>`: requires `pubkey_b64`, decodes 1,952 bytes, and
    ///   asserts `pk.keyid() == keyid` to defeat public-key substitution.
    pub fn from_wire(keyid: &str, pubkey_b64: Option<&str>) -> Result<Self> {
        let alg = Algorithm::from_keyid(keyid).ok_or_else(|| anyhow!("unrecognized or malformed keyid {keyid}"))?;
        match alg {
            Algorithm::Ed25519 => {
                let pk = Self::from_ed25519_keyid(keyid).ok_or_else(|| anyhow!("invalid Ed25519 keyid {keyid}"))?;
                if let Some(b64) = pubkey_b64 {
                    let supplied = Self::decode(Algorithm::Ed25519, b64)?;
                    ensure!(supplied.bytes == pk.bytes, "supplied Ed25519 public key does not match {keyid}");
                }
                Ok(pk)
            }
            Algorithm::MlDsa65 => {
                let b64 = pubkey_b64.ok_or_else(|| anyhow!("ML-DSA-65 key {keyid} requires raw public key bytes"))?;
                let pk = Self::decode(Algorithm::MlDsa65, b64)?;
                ensure!(pk.keyid() == keyid, "ML-DSA-65 public key does not match keyid {keyid}");
                Ok(pk)
            }
        }
    }

    /// Unified 128-bit (32 lowercase hex) fingerprint: first 16 bytes of
    /// `SHA-256(raw_public_key_bytes)`. Matches legacy Ed25519 `enroll::fingerprint`
    /// byte-for-byte and extends cleanly to ML-DSA-65 for S-173 invite codes.
    pub fn fingerprint(&self) -> String {
        hex::encode(&Sha256::digest(&self.bytes)[..16])
    }

    /// Verify `sig` over `msg` using `aws-lc-rs`.
    pub fn verify(&self, msg: &[u8], sig: &[u8]) -> bool {
        if sig.len() != self.alg.signature_len() {
            return false;
        }
        match self.alg {
            Algorithm::MlDsa65 => UnparsedPublicKey::new(&ML_DSA_65, &self.bytes).verify(msg, sig).is_ok(),
            Algorithm::Ed25519 => UnparsedPublicKey::new(&ED25519, &self.bytes).verify(msg, sig).is_ok(),
        }
    }
}

// ---- Signing key ----------------------------------------------------------------------

enum InnerPair {
    MlDsa65(PqdsaKeyPair),
    Ed25519(Ed25519KeyPair),
}

/// An algorithm-tagged asymmetric signing key backed by `aws-lc-rs` and a zeroizing 32-byte seed.
#[derive(Clone)]
pub struct SigningKey {
    alg: Algorithm,
    seed: ZeroizingSeed,
    public_key: PublicKey,
    pair: Arc<InnerPair>,
}

impl fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SigningKey").field("alg", &self.alg).field("keyid", &self.public_key.keyid()).finish()
    }
}

impl SigningKey {
    /// Generate a fresh random signing key for `alg`.
    #[allow(dead_code)]
    pub fn generate(alg: Algorithm) -> Result<Self> {
        let seed = ZeroizingSeed::random();
        Self::from_zeroizing_seed(alg, seed)
    }

    /// Derive a signing key deterministically from a 32-byte seed (`ξ` for ML-DSA-65,
    /// RFC 8032 seed for Ed25519).
    pub fn from_seed(alg: Algorithm, seed: &[u8]) -> Result<Self> {
        Self::from_zeroizing_seed(alg, ZeroizingSeed::from_slice(seed)?)
    }

    pub fn from_zeroizing_seed(alg: Algorithm, seed: ZeroizingSeed) -> Result<Self> {
        match alg {
            Algorithm::MlDsa65 => {
                let kp = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, seed.as_bytes()).map_err(|e| anyhow!("invalid ML-DSA-65 seed: {e}"))?;
                let public_key = PublicKey::new(Algorithm::MlDsa65, kp.public_key().as_ref().to_vec())?;
                Ok(Self { alg, seed, public_key, pair: Arc::new(InnerPair::MlDsa65(kp)) })
            }
            Algorithm::Ed25519 => {
                let kp = Ed25519KeyPair::from_seed_unchecked(seed.as_bytes()).map_err(|e| anyhow!("invalid Ed25519 seed: {e}"))?;
                let public_key = PublicKey::new(Algorithm::Ed25519, kp.public_key().as_ref().to_vec())?;
                Ok(Self { alg, seed, public_key, pair: Arc::new(InnerPair::Ed25519(kp)) })
            }
        }
    }

    pub const fn algorithm(&self) -> Algorithm {
        self.alg
    }

    pub fn public_key(&self) -> &PublicKey {
        &self.public_key
    }

    pub fn keyid(&self) -> String {
        self.public_key.keyid()
    }

    /// Raw 32-byte seed for symmetric PRF derivation (`whrun1_`). Never log this value.
    pub fn seed_bytes(&self) -> &[u8; 32] {
        self.seed.as_bytes()
    }

    /// Sign `msg`: FIPS 204 ML-DSA-65 (3,309 bytes) or RFC 8032 Ed25519 (64 bytes).
    pub fn sign(&self, msg: &[u8]) -> Vec<u8> {
        match self.pair.as_ref() {
            InnerPair::MlDsa65(kp) => {
                let mut sig = vec![0u8; MLDSA65_SIGNATURE_LEN];
                let n = kp.sign(msg, &mut sig).expect("ML-DSA-65 signing failed");
                sig.truncate(n);
                sig
            }
            InnerPair::Ed25519(kp) => kp.sign(msg).as_ref().to_vec(),
        }
    }
}

// ---- Tagged .seed files & atomic 0600 secret I/O --------------------------------------

/// Parse a `.seed` file's contents without mutating legacy identities:
/// - `mldsa65:<64 hex>` -> `Algorithm::MlDsa65`
/// - `ed25519:<64 hex>` -> `Algorithm::Ed25519`
/// - `<64 hex>` (legacy bare hex) -> `Algorithm::Ed25519`
pub fn parse_seed_file(text: &str) -> Result<(Algorithm, ZeroizingSeed)> {
    let trimmed = text.trim();
    let (alg, hex_part) = if let Some(rest) = trimmed.strip_prefix("mldsa65:") {
        (Algorithm::MlDsa65, rest)
    } else if let Some(rest) = trimmed.strip_prefix("ed25519:") {
        (Algorithm::Ed25519, rest)
    } else {
        (Algorithm::Ed25519, trimmed)
    };
    let mut raw = hex::decode(hex_part).ok_or_else(|| anyhow!("seed file isn't valid hex"))?;
    let res = ZeroizingSeed::from_slice(&raw);
    zeroize_bytes(&mut raw);
    Ok((alg, res?))
}

/// Format a `.seed` file's contents:
/// - `MlDsa65`: tagged `mldsa65:<64 hex>\n`
/// - `Ed25519`: legacy bare `<64 hex>\n` (preserving compatibility with existing tooling)
pub fn format_seed_file(alg: Algorithm, seed: &ZeroizingSeed) -> String {
    let h = hex::encode(seed.as_bytes());
    match alg {
        Algorithm::MlDsa65 => format!("mldsa65:{h}\n"),
        Algorithm::Ed25519 => format!("{h}\n"),
    }
}

/// Atomically write secret bytes to `path` with mode `0600` from creation (no umask race):
/// creates a unique sibling temp file with `OpenOptions::mode(0o600)`, writes, `sync_all`,
/// and renames into place.
pub fn write_secret_atomic_0600(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    let parent = path.parent().ok_or_else(|| anyhow!("secret path {} has no parent directory", path.display()))?;
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("secret");
    let suffix = hex::encode(&random32()[..8]);
    let tmp = parent.join(format!(".{fname}.tmp.{suffix}"));

    let write_res = (|| -> Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(bytes).with_context(|| format!("writing {}", tmp.display()))?;
        f.sync_all().with_context(|| format!("syncing {}", tmp.display()))?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("renaming temp secret into {}", path.display()));
    }
    Ok(())
}

/// Atomically write a `.seed` file with mode `0600` and scrub the temporary text buffer.
pub fn write_seed_atomic_0600(path: &Path, alg: Algorithm, seed: &ZeroizingSeed) -> Result<()> {
    let mut text = format_seed_file(alg, seed).into_bytes();
    let res = write_secret_atomic_0600(path, &text);
    zeroize_bytes(&mut text);
    res
}

// ---- Symmetric HKDF-SHA-256 + HMAC-SHA-256 PRF ----------------------------------------

/// Deterministic 32-byte PRF via HKDF-SHA-256 (extract + expand) followed by HMAC-SHA-256.
pub fn hkdf_hmac_sha256_prf(ikm: &[u8], salt: &[u8], info: &[u8], msg: &[u8]) -> [u8; 32] {
    let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, salt);
    let prk = salt.extract(ikm);
    let info_slices = [info];
    let okm = prk.expand(&info_slices, hkdf::HKDF_SHA256.hmac_algorithm()).expect("HKDF-SHA256 expand for 32-byte HMAC key");
    let key = hmac::Key::from(okm);
    let tag = hmac::sign(&key, msg);
    let mut out = [0u8; 32];
    out.copy_from_slice(tag.as_ref());
    out
}

const RUN_TOKEN_SALT_V2: &[u8] = b"wh-run-token-salt/v2";
const RUN_TOKEN_INFO_V2: &[u8] = b"wh-run-token-prf/v2";

/// Derive a deterministic `whrun1_` managed run token from a worker's 32-byte seed:
/// decoupled from asymmetric signing so hedged FIPS 204 ML-DSA-65 workers produce
/// identical tokens across restarts.
///
/// Format: `whrun1_<43 base64url chars>` (50 chars total).
pub fn derive_run_token_v2(worker_seed: &[u8; 32], control: &str, binding: &str, generation: u32) -> String {
    let msg = format!("wh-run-token/v2\n{control}\n{binding}\n{generation}");
    let mut tag = hkdf_hmac_sha256_prf(worker_seed, RUN_TOKEN_SALT_V2, RUN_TOKEN_INFO_V2, msg.as_bytes());
    let token = format!("{}{}", crate::execution::spec::RUN_TOKEN_PREFIX, B64URL.encode(tag));
    zeroize_bytes(&mut tag);
    token
}

// ---- Post-Quantum Hybrid TLS (X25519MLKEM768) & HTTP client helper --------------------

/// Construct a `rustls` `CryptoProvider` backed by `aws-lc-rs` with hybrid
/// post-quantum `X25519MLKEM768` explicitly preferred first for TLS 1.3 key exchange.
pub fn tls_crypto_provider() -> rustls::crypto::CryptoProvider {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = vec![
        rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768,
        rustls::crypto::aws_lc_rs::kx_group::X25519,
        rustls::crypto::aws_lc_rs::kx_group::SECP256R1,
        rustls::crypto::aws_lc_rs::kx_group::SECP384R1,
    ];
    provider
}

/// Explicitly install the `aws_lc_rs` `X25519MLKEM768`-preferring `rustls`
/// provider as the process default (idempotent).
pub fn install_tls_provider() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = tls_crypto_provider().install_default();
    });
}

/// Whether the process-default `rustls` `CryptoProvider` prefers `X25519MLKEM768`.
pub fn pq_tls_active() -> bool {
    install_tls_provider();
    rustls::crypto::CryptoProvider::get_default().is_some_and(|p| p.kx_groups.first().is_some_and(|g| g.name() == rustls::NamedGroup::X25519MLKEM768))
}

/// Ordered key-exchange group names on the active `rustls` provider (for diagnostics).
pub fn tls_kx_names() -> Vec<String> {
    install_tls_provider();
    rustls::crypto::CryptoProvider::get_default().map(|p| p.kx_groups.iter().map(|g| format!("{:?}", g.name())).collect()).unwrap_or_default()
}

/// Outbound HTTPS `reqwest::ClientBuilder` explicitly pinned to `rustls` using
/// the `aws_lc_rs` provider preferring `X25519MLKEM768`.
pub fn http_client_builder() -> reqwest::ClientBuilder {
    install_tls_provider();
    reqwest::Client::builder().tls_backend_rustls()
}

/// Optional TCP TLS-passthrough relay (`host:port`) from `WH_CONTROL_RELAY`.
pub fn control_relay() -> Option<String> {
    std::env::var("WH_CONTROL_RELAY").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Extract the hostname (without scheme, port, or IPv6 brackets) from an HTTP/HTTPS URL.
pub fn url_host(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")).or_else(|| url.strip_prefix("wss://")).or_else(|| url.strip_prefix("ws://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let end = after_open.find(']')?;
        let host = &after_open[..end];
        return (!host.is_empty()).then(|| host.to_string());
    }
    let host = authority.rsplit_once(':').filter(|(_, p)| p.chars().all(|c| c.is_ascii_digit())).map_or(authority, |(h, _)| h);
    (!host.is_empty()).then(|| host.to_string())
}

/// Resolve `host:port` to its first socket address (asynchronously).
pub async fn resolve_socket_addr(host_port: &str) -> Result<std::net::SocketAddr> {
    let mut addrs = tokio::net::lookup_host(host_port).await.with_context(|| format!("resolving relay address {host_port}"))?;
    addrs.next().ok_or_else(|| anyhow!("relay address {host_port} resolved to no socket addresses"))
}

/// Outbound HTTPS `reqwest::ClientBuilder` configured for `endpoint`, routing
/// TCP through `relay_override` (or `WH_CONTROL_RELAY`) while preserving full
/// end-to-end TLS SNI and certificate verification for `endpoint`'s hostname.
///
/// When a relay is active, `.no_proxy()` is applied so container-level
/// `HTTPS_PROXY` (such as Yard's egress proxy) never intercepts in-cluster
/// relay traffic.
pub async fn http_client_builder_for(endpoint: &str, relay_override: Option<&str>) -> Result<reqwest::ClientBuilder> {
    let mut builder = http_client_builder();
    let env_relay = control_relay();
    let relay = relay_override.map(str::trim).filter(|s| !s.is_empty()).or(env_relay.as_deref());
    if let Some(relay_hp) = relay
        && let Some(host) = url_host(endpoint)
    {
        let addr = resolve_socket_addr(relay_hp).await?;
        builder = builder.no_proxy().resolve(&host, addr);
    }
    Ok(builder)
}

/// Default outbound HTTPS client configured with `aws_lc_rs` + `X25519MLKEM768`.
#[allow(dead_code)]
pub fn http_client() -> Result<reqwest::Client> {
    http_client_builder().build().context("building HTTPS client")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mldsa65_sign_verify_compact_keyid_and_tamper_rejection() {
        let key = SigningKey::from_seed(Algorithm::MlDsa65, &[0x42u8; 32]).unwrap();
        assert_eq!(key.algorithm(), Algorithm::MlDsa65);
        assert_eq!(key.public_key().bytes.len(), MLDSA65_PUBLIC_KEY_LEN);

        let keyid = key.keyid();
        assert!(keyid.starts_with("mldsa65:"));
        assert_eq!(keyid.len(), 8 + 64, "compact 72-char keyid matching ed25519 width");
        assert_eq!(Algorithm::from_keyid(&keyid), Some(Algorithm::MlDsa65));

        // Deterministic key derivation from the same 32-byte FIPS 204 seed.
        let same = SigningKey::from_seed(Algorithm::MlDsa65, &[0x42u8; 32]).unwrap();
        assert_eq!(same.public_key().bytes, key.public_key().bytes);
        assert_eq!(same.keyid(), keyid);

        // Sign & verify.
        let msg = b"DSSEv1 37 application/vnd.wheelhouse.entry+json 7 {\"v\":1}";
        let sig = key.sign(msg);
        assert_eq!(sig.len(), MLDSA65_SIGNATURE_LEN);
        assert!(key.public_key().verify(msg, &sig));
        assert!(!key.public_key().verify(b"tampered", &sig));

        let mut bad_sig = sig.clone();
        bad_sig[0] ^= 0xff;
        assert!(!key.public_key().verify(msg, &bad_sig));

        // `PublicKey::from_wire` binds keyid <-> raw 1,952-byte pubkey and rejects tampering.
        let b64 = key.public_key().encode_base64();
        let parsed = PublicKey::from_wire(&keyid, Some(&b64)).unwrap();
        assert_eq!(parsed, *key.public_key());
        assert!(PublicKey::from_wire(&keyid, None).is_err(), "mldsa65 requires pubkey bytes");

        let other = SigningKey::from_seed(Algorithm::MlDsa65, &[0x43u8; 32]).unwrap();
        assert!(PublicKey::from_wire(&keyid, Some(&other.public_key().encode_base64())).is_err(), "mismatched pubkey for keyid must fail");
        assert!(PublicKey::from_wire(&other.keyid(), Some(&b64)).is_err(), "mismatched keyid for pubkey must fail");
    }

    #[test]
    fn ed25519_sign_verify_wire_and_unified_fingerprint() {
        let seed: [u8; 32] = std::array::from_fn(|i| i as u8);
        let key = SigningKey::from_seed(Algorithm::Ed25519, &seed).unwrap();
        let keyid = key.keyid();
        assert!(keyid.starts_with("ed25519:"));
        assert_eq!(keyid.len(), 8 + 64);

        // Matches inline extraction and optional pubkey validation.
        let pk_inline = PublicKey::from_wire(&keyid, None).unwrap();
        assert_eq!(pk_inline, *key.public_key());
        assert_eq!(PublicKey::from_wire(&keyid, Some(&key.public_key().encode_base64())).unwrap(), pk_inline);

        // Mismatched optional pubkey is rejected even for Ed25519.
        let other = SigningKey::from_seed(Algorithm::Ed25519, &[9u8; 32]).unwrap();
        assert!(PublicKey::from_wire(&keyid, Some(&other.public_key().encode_base64())).is_err());

        // Unified fingerprint matches SHA-256(raw_pk)[..16] for both algorithms.
        assert_eq!(pk_inline.fingerprint().len(), 32);
        assert_eq!(pk_inline.fingerprint(), hex::encode(&Sha256::digest(&pk_inline.bytes)[..16]));
        let pq = SigningKey::from_seed(Algorithm::MlDsa65, &seed).unwrap();
        assert_eq!(pq.public_key().fingerprint().len(), 32);
        assert_eq!(pq.public_key().fingerprint(), hex::encode(&Sha256::digest(&pq.public_key().bytes)[..16]));

        let sig = key.sign(b"hello");
        assert_eq!(sig.len(), ED25519_SIGNATURE_LEN);
        assert!(pk_inline.verify(b"hello", &sig));
        assert!(!pk_inline.verify(b"world", &sig));
    }

    #[test]
    fn seed_file_format_preserves_legacy_bare_hex_and_writes_atomic_0600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-crypto-seed-{}", hex::encode(&random32()[..8]))));
        std::fs::create_dir_all(&dir.0).unwrap();

        // Bare hex loads strictly as Ed25519 without mutating anything.
        let legacy_hex = hex::encode(&[0x11u8; 32]);
        let (alg, seed) = parse_seed_file(&format!("{legacy_hex}\n")).unwrap();
        assert_eq!(alg, Algorithm::Ed25519);
        assert_eq!(seed.as_bytes(), &[0x11u8; 32]);

        // Tagged mldsa65 writes atomically with mode 0600 and round-trips as MlDsa65.
        let pq_path = dir.0.join("owner.seed");
        let pq_seed = ZeroizingSeed::from_slice(&[0x22u8; 32]).unwrap();
        write_seed_atomic_0600(&pq_path, Algorithm::MlDsa65, &pq_seed).unwrap();
        let mode = std::fs::metadata(&pq_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let text = std::fs::read_to_string(&pq_path).unwrap();
        assert!(text.starts_with("mldsa65:"));
        let (parsed_alg, parsed_seed) = parse_seed_file(&text).unwrap();
        assert_eq!(parsed_alg, Algorithm::MlDsa65);
        assert_eq!(parsed_seed.as_bytes(), &[0x22u8; 32]);
    }

    #[test]
    fn constant_time_eq_and_run_token_prf_determinism() {
        assert!(ct_eq(b"secret-token", b"secret-token"));
        assert!(!ct_eq(b"secret-token", b"secret-tokeN"));
        assert!(!ct_eq(b"secret-token", b"short"));

        // Hedged ML-DSA-65 signing is randomized, but derive_run_token_v2 is 100% deterministic.
        let k1 = SigningKey::from_seed(Algorithm::MlDsa65, &[0x7au8; 32]).unwrap();
        let k2 = SigningKey::from_seed(Algorithm::MlDsa65, &[0x7au8; 32]).unwrap();
        let t1 = derive_run_token_v2(k1.seed_bytes(), "c-1", "b-1", 1);
        let t2 = derive_run_token_v2(k2.seed_bytes(), "c-1", "b-1", 1);
        let t3 = derive_run_token_v2(k1.seed_bytes(), "c-1", "b-1", 2);
        let t4 = derive_run_token_v2(k1.seed_bytes(), "c-2", "b-1", 1);
        assert_eq!(t1, t2);
        assert_eq!(t1.len(), 50);
        assert!(t1.starts_with("whrun1_"));
        assert_ne!(t1, t3);
        assert_ne!(t1, t4);

        // Debug redacts seed bytes.
        let dbg = format!("{:?}", k1.seed);
        assert!(dbg.contains("REDACTED"));
        assert!(!dbg.contains("7a"));
    }

    #[test]
    fn pq_tls_provider_prefers_x25519mlkem768() {
        install_tls_provider();
        assert!(pq_tls_active(), "X25519MLKEM768 must be preferred first on default rustls provider");
        let names = tls_kx_names();
        assert_eq!(names.first().map(String::as_str), Some("X25519MLKEM768"));
        assert!(http_client().is_ok());
    }
}
