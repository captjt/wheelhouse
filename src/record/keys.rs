//! Hub signing keys: FIPS 204 **ML-DSA-65** by default for new local keys,
//! with permanent backward compatibility for legacy **Ed25519** bare-hex `.seed`
//! files. All cryptographic primitives live in [`crate::crypto`].

use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub use crate::crypto::{Algorithm, PublicKey, ZeroizingSeed, random32};

#[derive(Clone, Debug)]
pub struct Key {
    pub name: String,
    inner: crate::crypto::SigningKey,
}

impl Key {
    /// Generate a fresh random key using the default algorithm (**ML-DSA-65**).
    #[cfg(test)]
    pub fn generate(name: &str) -> Self {
        Self::generate_alg(name, Algorithm::MlDsa65)
    }

    /// Generate a fresh random key for a specific algorithm.
    #[cfg(test)]
    pub fn generate_alg(name: &str, alg: Algorithm) -> Self {
        let inner = crate::crypto::SigningKey::generate(alg).expect("key generation");
        Key { name: name.to_string(), inner }
    }

    /// Generate a legacy Ed25519 key (for historical `F-0`, Fleet v2 S-172,
    /// and legacy migration tests).
    #[cfg(test)]
    pub fn generate_ed25519(name: &str) -> Self {
        Self::generate_alg(name, Algorithm::Ed25519)
    }

    /// Derive a legacy **Ed25519** key from a 32-byte seed: used for frozen v1
    /// fixtures, Fleet v2 worker keys (until S-173), and Teams `whi1.` invites.
    pub fn from_seed(name: &str, seed: &[u8]) -> Result<Self> {
        Self::from_seed_with_alg(name, Algorithm::Ed25519, seed)
    }

    /// Derive a key for `alg` deterministically from a 32-byte seed (`ξ` for ML-DSA-65).
    pub fn from_seed_with_alg(name: &str, alg: Algorithm, seed: &[u8]) -> Result<Self> {
        let inner = crate::crypto::SigningKey::from_seed(alg, seed).with_context(|| format!("bad seed for {name}"))?;
        Ok(Key { name: name.to_string(), inner })
    }

    fn from_zeroizing_seed(name: &str, alg: Algorithm, seed: ZeroizingSeed) -> Result<Self> {
        let inner = crate::crypto::SigningKey::from_zeroizing_seed(alg, seed).with_context(|| format!("bad seed for {name}"))?;
        Ok(Key { name: name.to_string(), inner })
    }

    pub const fn algorithm(&self) -> Algorithm {
        self.inner.algorithm()
    }

    #[allow(dead_code)]
    pub fn public_key(&self) -> &PublicKey {
        self.inner.public_key()
    }

    /// Standard-base64 public key bytes for ML-DSA-65 (`None` for Ed25519 whose
    /// 32-byte public key is embedded inline in `keyid`).
    pub fn pubkey_base64(&self) -> Option<String> {
        match self.algorithm() {
            Algorithm::MlDsa65 => Some(self.inner.public_key().encode_base64()),
            Algorithm::Ed25519 => None,
        }
    }

    pub fn keyid(&self) -> String {
        self.inner.keyid()
    }

    /// Raw 32-byte seed for deterministic symmetric PRF derivation (`whrun1_`).
    pub fn seed_bytes(&self) -> &[u8; 32] {
        self.inner.seed_bytes()
    }

    /// Sign `msg` with this key's algorithm (ML-DSA-65 or Ed25519).
    pub fn sign(&self, msg: &[u8]) -> Vec<u8> {
        self.inner.sign(msg)
    }
}

/// Check a signature by an inline legacy `ed25519:<64 hex>` key id.
pub fn verify_by(keyid: &str, msg: &[u8], sig: &[u8]) -> bool {
    let Some(pk) = public_from_keyid(keyid) else { return false };
    pk.verify(msg, sig)
}

/// Extract a legacy `ed25519:<64 hex>` public key directly from its key id.
pub fn public_from_keyid(keyid: &str) -> Option<PublicKey> {
    PublicKey::from_ed25519_keyid(keyid)
}

/// The hub's keys, by name, loaded from (and saved to) a folder.
pub struct Keyring {
    dir: Option<PathBuf>,
    keys: BTreeMap<String, Key>,
}

impl Keyring {
    pub fn open(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        set_mode(dir, 0o700);
        let mut keys = BTreeMap::new();
        for e in std::fs::read_dir(dir)? {
            let path = e?.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".seed")) else { continue };
            let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
            let (alg, seed) = crate::crypto::parse_seed_file(&text).with_context(|| format!("parsing {}", path.display()))?;
            keys.insert(name.to_string(), Key::from_zeroizing_seed(name, alg, seed)?);
        }
        Ok(Keyring { dir: Some(dir.to_path_buf()), keys })
    }

    /// Keys that live only in memory, for tests.
    #[cfg(test)]
    pub fn in_memory() -> Self {
        Keyring { dir: None, keys: BTreeMap::new() }
    }

    /// The key named `name`, created as **ML-DSA-65** (and saved atomically
    /// with mode `0600`) the first time it's asked for. Existing keys are
    /// loaded unchanged without mutating their algorithm.
    pub fn get_or_create(&mut self, name: &str) -> Result<(&Key, bool)> {
        self.get_or_create_with_alg(name, Algorithm::MlDsa65)
    }

    /// Like [`Keyring::get_or_create`], choosing `alg` if the key does not exist yet.
    pub fn get_or_create_with_alg(&mut self, name: &str, alg: Algorithm) -> Result<(&Key, bool)> {
        let mut new = false;
        if !self.keys.contains_key(name) {
            let seed = ZeroizingSeed::random();
            if let Some(dir) = &self.dir {
                let path = dir.join(format!("{name}.seed"));
                crate::crypto::write_seed_atomic_0600(&path, alg, &seed)?;
            }
            self.keys.insert(name.to_string(), Key::from_zeroizing_seed(name, alg, seed)?);
            new = true;
        }
        Ok((&self.keys[name], new))
    }

    /// Replace the active key for `name` with a freshly generated key of `alg`,
    /// writing the new `.seed` file atomically with mode `0600`. Returns the
    /// previous key id (if any) and the new key.
    pub fn rotate(&mut self, name: &str, alg: Algorithm) -> Result<(Option<String>, Key)> {
        let old = self.keys.get(name).map(Key::keyid);
        let seed = ZeroizingSeed::random();
        if let Some(dir) = &self.dir {
            let path = dir.join(format!("{name}.seed"));
            crate::crypto::write_seed_atomic_0600(&path, alg, &seed)?;
        }
        let next = Key::from_zeroizing_seed(name, alg, seed)?;
        self.keys.insert(name.to_string(), next.clone());
        Ok((old, next))
    }

    pub fn get(&self, name: &str) -> Option<&Key> {
        self.keys.get(name)
    }

    /// Put a key made from a known seed (a fixture's), for a test.
    #[cfg(test)]
    pub fn insert(&mut self, key: Key) {
        self.keys.insert(key.name.clone(), key);
    }

    pub fn iter(&self) -> impl Iterator<Item = &Key> {
        self.keys.values()
    }
}

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}
