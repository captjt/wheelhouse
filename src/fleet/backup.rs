//! The root key's offline copy (decision 10): its seed, encrypted under a
//! passphrase, in a file you keep off both Macs. Losing the root key means
//! no new Mac can ever join, so it's backed up before the first peer is
//! added, and restored once on another Mac as a drill.
//!
//! The file is JSON: the key's id in the clear (to tell which key it is),
//! and the seed sealed with XChaCha20-Poly1305 under a key scrypt makes
//! from the passphrase (N = 2^17, r = 8, p = 1). Opening it with the wrong
//! passphrase, or a file changed by a byte, fails; nothing half-opens.

use anyhow::{Context, Result, anyhow, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};

use crate::record::{Key, hex, keys};

pub const FORMAT: &str = "wh-fleet-root/v1";
/// scrypt's cost: 2^17 rounds, 128 MiB, about a second on a Mac.
const LOG_N: u8 = 17;
/// Shorter than this, a passphrase is refused: it guards the whole fleet.
pub const MIN_PASSPHRASE: usize = 12;

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct Sealed {
    pub format: String,
    /// The root key's id: which key this is, without opening it.
    pub keyid: String,
    pub log_n: u8,
    pub r: u32,
    pub p: u32,
    pub salt: String,
    pub nonce: String,
    pub sealed: String,
}

fn cipher(pass: &str, salt: &[u8], log_n: u8, r: u32, p: u32) -> Result<XChaCha20Poly1305> {
    ensure!((10..=20).contains(&log_n) && (1..=16).contains(&r) && p == 1, "the file's scrypt cost isn't one this build opens");
    let params = scrypt::Params::new(log_n, r, p, 32).map_err(|e| anyhow!("scrypt: {e}"))?;
    let mut key = [0u8; 32];
    scrypt::scrypt(pass.as_bytes(), salt, &params, &mut key).map_err(|e| anyhow!("scrypt: {e}"))?;
    Ok(XChaCha20Poly1305::new(&key.into()))
}

/// What's bound to the sealed seed besides the passphrase: the format and
/// the key id, so neither can be swapped on the file.
fn aad(keyid: &str) -> Vec<u8> {
    format!("{FORMAT}\n{keyid}").into_bytes()
}

/// Seal a root key's seed under `pass`.
pub fn seal(seed: &[u8; 32], pass: &str) -> Result<Sealed> {
    seal_with(seed, pass, LOG_N)
}

fn seal_with(seed: &[u8; 32], pass: &str, log_n: u8) -> Result<Sealed> {
    ensure!(pass.chars().count() >= MIN_PASSPHRASE, "a passphrase of at least {MIN_PASSPHRASE} characters: it guards the whole fleet");
    let keyid = Key::from_seed("root", seed)?.keyid();
    let salt = keys::random32();
    let nonce: [u8; 24] = keys::random32()[..24].try_into().expect("24 bytes");
    let sealed =
        cipher(pass, &salt, log_n, 8, 1)?.encrypt(XNonce::from_slice(&nonce), Payload { msg: seed, aad: &aad(&keyid) }).map_err(|_| anyhow!("sealing the root key failed"))?;
    Ok(Sealed { format: FORMAT.into(), keyid, log_n, r: 8, p: 1, salt: B64.encode(salt), nonce: B64.encode(nonce), sealed: B64.encode(sealed) })
}

/// Open a sealed root key: its seed, checked against the key id it names.
pub fn open(s: &Sealed, pass: &str) -> Result<[u8; 32]> {
    ensure!(s.format == FORMAT, "not a root key backup ({FORMAT})");
    let salt = B64.decode(&s.salt).context("its salt isn't base64")?;
    let nonce = B64.decode(&s.nonce).context("its nonce isn't base64")?;
    ensure!(salt.len() == 32 && nonce.len() == 24, "its salt or nonce is the wrong size");
    let sealed = B64.decode(&s.sealed).context("its key isn't base64")?;
    let seed = cipher(pass, &salt, s.log_n, s.r, s.p)?
        .decrypt(XNonce::from_slice(&nonce), Payload { msg: &sealed, aad: &aad(&s.keyid) })
        .map_err(|_| anyhow!("that passphrase doesn't open it (or the file was changed)"))?;
    let seed: [u8; 32] = seed.try_into().map_err(|_| anyhow!("what it holds isn't a key's seed"))?;
    ensure!(Key::from_seed("root", &seed)?.keyid() == s.keyid, "the key inside isn't the one the file names");
    Ok(seed)
}

/// A seed file's bytes, as `Keyring` keeps them: hex, a newline.
pub fn seed_text(seed: &[u8; 32]) -> String {
    format!("{}\n", hex::encode(seed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sealed_root_opens_only_with_its_passphrase_and_unchanged() {
        let seed = keys::random32();
        // A cheap cost for the test; the real one is LOG_N.
        let s = seal_with(&seed, "correct horse battery", 10).unwrap();
        assert_eq!(open(&s, "correct horse battery").unwrap(), seed);
        assert!(open(&s, "correct horse batterz").unwrap_err().to_string().contains("doesn't open it"));
        // A byte changed anywhere that matters.
        let mut x = serde_json::to_value(&s).unwrap();
        x["keyid"] = serde_json::json!(Key::generate("x").keyid());
        assert!(open(&serde_json::from_value(x).unwrap(), "correct horse battery").is_err(), "a swapped key id");
        let mut c = B64.decode(&s.sealed).unwrap();
        c[3] ^= 1;
        assert!(open(&Sealed { sealed: B64.encode(&c), ..serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap() }, "correct horse battery").is_err());
        assert!(open(&Sealed { log_n: 40, ..serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap() }, "correct horse battery").is_err());
        assert!(open(&Sealed { format: "x".into(), ..serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap() }, "correct horse battery").is_err());
        // Short passphrases are refused; two seals of one key differ.
        assert!(seal_with(&seed, "short", 10).is_err());
        assert_ne!(seal_with(&seed, "correct horse battery", 10).unwrap().sealed, s.sealed);
        assert_eq!(s.keyid, Key::from_seed("root", &seed).unwrap().keyid());
    }
}
