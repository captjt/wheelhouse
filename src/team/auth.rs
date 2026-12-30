//! Signed requests from a member's hub to the workspace hub. The Tailscale
//! login gets a request in the door; this proves which member's hub sent it.

use anyhow::{Result, anyhow, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use sha2::Digest;
use std::collections::HashMap;

use crate::crypto::{MAX_SIG_B64_LEN, PublicKey};
use crate::record::{Key, hex};

/// How far a request's time may be from the workspace hub's.
pub const WINDOW_MS: i64 = 5 * 60 * 1000;

/// What a member's key signs for one request.
pub fn message(workspace: &str, method: &str, path: &str, time_ms: i64, body: &[u8]) -> Vec<u8> {
    format!("wh-team-req/v1\n{workspace}\n{}\n{path}\n{time_ms}\n{}", method.to_ascii_uppercase(), hex::encode(&sha2::Sha256::digest(body))).into_bytes()
}

/// The headers that sign a request: (`x-wh-key`, `x-wh-time`, `x-wh-sig`).
pub fn sign(key: &Key, workspace: &str, method: &str, path: &str, body: &[u8], now_ms: i64) -> [(&'static str, String); 3] {
    let sig = key.sign(&message(workspace, method, path, now_ms, body));
    [("x-wh-key", key.keyid()), ("x-wh-time", now_ms.to_string()), ("x-wh-sig", B64.encode(sig))]
}

/// A request as the workspace hub got it, with its signing headers.
pub struct Req<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub body: &'a [u8],
    pub key: Option<&'a str>,
    pub time: Option<&'a str>,
    pub sig: Option<&'a str>,
}

/// Signatures seen lately, so a request is accepted once.
#[derive(Default)]
pub struct Replay {
    seen: HashMap<String, i64>,
}

impl Replay {
    /// Check a request's signature and its time using `resolve` to map `x-wh-key`
    /// to its verified [`PublicKey`] (supports both `mldsa65:` and `ed25519:`).
    pub fn verify_with(&self, workspace: &str, req: &Req, now_ms: i64, resolve: impl Fn(&str) -> Option<PublicKey>) -> Result<(String, String)> {
        let Req { method, path, body, key, time, sig } = *req;
        let (key, time, sig) = match (key, time, sig) {
            (Some(k), Some(t), Some(s)) => (k, t, s),
            _ => return Err(anyhow!("an unsigned request")),
        };
        ensure!(sig.len() <= MAX_SIG_B64_LEN, "x-wh-sig is too long");
        let t: i64 = time.parse().map_err(|_| anyhow!("x-wh-time isn't a number"))?;
        ensure!((t - now_ms).abs() <= WINDOW_MS, "the request's clock is more than 5 minutes off the workspace's");
        let pk = resolve(key).ok_or_else(|| anyhow!("unknown signing key"))?;
        ensure!(pk.keyid() == key, "resolved public key does not match x-wh-key");
        let raw = B64.decode(sig).map_err(|_| anyhow!("x-wh-sig isn't base64"))?;
        ensure!(pk.verify(&message(workspace, method, path, t, body), &raw), "the request's signature doesn't match");
        ensure!(!self.seen.contains_key(sig), "a request sent twice");
        Ok((key.to_string(), sig.to_string()))
    }

    /// Remember a member's request's signature, so it's accepted once.
    /// Only a member's: nobody else can fill this up.
    pub fn remember(&mut self, sig: &str, now_ms: i64) -> Result<()> {
        self.seen.retain(|_, at| now_ms - *at <= 2 * WINDOW_MS);
        ensure!(self.seen.len() < 100_000, "too many requests");
        ensure!(self.seen.insert(sig.to_string(), now_ms).is_none(), "a request sent twice");
        Ok(())
    }

    /// `verify_with` and `remember` at once, for tests.
    #[cfg(test)]
    pub fn check_with(&mut self, workspace: &str, req: &Req, now_ms: i64, resolve: impl Fn(&str) -> Option<PublicKey>) -> Result<String> {
        let (k, sig) = self.verify_with(workspace, req, now_ms, resolve)?;
        self.remember(&sig, now_ms)?;
        Ok(k)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Algorithm;

    #[test]
    fn a_signed_request_checks_once() {
        for alg in [Algorithm::MlDsa65, Algorithm::Ed25519] {
            let k = Key::generate_alg("owner", alg);
            let pk = k.public_key().clone();
            let id = k.keyid();
            let now = 1_800_000_000_000;
            let h = sign(&k, "ws", "post", "/team/v1/log", b"{}", now);
            let mut r = Replay::default();
            let req = Req { method: "POST", path: "/team/v1/log", body: b"{}", key: Some(&h[0].1), time: Some(&h[1].1), sig: Some(&h[2].1) };
            assert_eq!(r.check_with("ws", &req, now + 1000, |x| (x == id).then(|| pk.clone())).unwrap(), id);
            assert!(r.check_with("ws", &req, now + 2000, |x| (x == id).then(|| pk.clone())).is_err(), "{alg}: replayed");
        }
    }

    #[test]
    fn anything_changed_fails() {
        let k = Key::generate("owner");
        let pk = k.public_key().clone();
        let id = k.keyid();
        let now = 1_800_000_000_000;
        let h = sign(&k, "ws", "POST", "/team/v1/log", b"{}", now);
        let c = |ws: &str, method: &str, path: &str, body: &[u8], t: i64| {
            Replay::default().check_with(ws, &Req { method, path, body, key: Some(&h[0].1), time: Some(&h[1].1), sig: Some(&h[2].1) }, t, |x| (x == id).then(|| pk.clone()))
        };
        assert!(c("other", "POST", "/team/v1/log", b"{}", now).is_err(), "another workspace");
        assert!(c("ws", "GET", "/team/v1/log", b"{}", now).is_err(), "another method");
        assert!(c("ws", "POST", "/team/v1/dockets", b"{}", now).is_err(), "another path");
        assert!(c("ws", "POST", "/team/v1/log", b"{\"a\":1}", now).is_err(), "another body");
        assert!(c("ws", "POST", "/team/v1/log", b"{}", now + WINDOW_MS + 1).is_err(), "too late");
        let unsigned = Req { method: "POST", path: "/team/v1/log", body: b"{}", key: Some(&h[0].1), time: None, sig: Some(&h[2].1) };
        assert!(Replay::default().check_with("ws", &unsigned, now, |x| (x == id).then(|| pk.clone())).is_err(), "unsigned");
    }

    #[test]
    fn mldsa65_auth_headers_stay_under_5_kib_and_oversized_sig_rejected() {
        let k = Key::generate_alg("owner", Algorithm::MlDsa65);
        let pk = k.public_key().clone();
        let id = k.keyid();
        let now = 1_800_000_000_000;
        let h = sign(&k, "ws", "POST", "/team/v1/dockets/ACME-1", b"{\"envelope\":\"...\"}", now);
        assert_eq!(h[0].1.len(), 72, "compact 72-char mldsa65 keyid in x-wh-key");
        assert_eq!(h[2].1.len(), 4412, "ML-DSA-65 base64 signature length");
        // Total HTTP auth header footprint: "name: value\r\n" for all three headers.
        let total_header_bytes: usize = h.iter().map(|(n, v)| n.len() + 2 + v.len() + 2).sum();
        assert!(total_header_bytes < 5 * 1024, "total Teams ML-DSA-65 auth headers must stay under 5 KiB (got {total_header_bytes})");

        // Oversized x-wh-sig (> MAX_SIG_B64_LEN) is rejected before decoding.
        let huge = "A".repeat(MAX_SIG_B64_LEN + 1);
        let bad_req = Req { method: "POST", path: "/team/v1/dockets/ACME-1", body: b"{}", key: Some(&id), time: Some(&h[1].1), sig: Some(&huge) };
        let err = Replay::default().verify_with("ws", &bad_req, now, |x| (x == id).then(|| pk.clone())).unwrap_err();
        assert!(err.to_string().contains("too long"), "{err}");
    }
}
