//! `worker::ReceiptSigner`: a handle on the
//! worker's key. The tracker's release of an embedded attempt (A19t) asks
//! it for the `observed_exit` receipt, under the hub's lock, so it reads no
//! journal; its one lock is a leaf, held only to copy the key out. `wh
//! worker leave --new-key` replaces the key.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use std::sync::{Arc, RwLock};

use crate::execution::receipt::{RECEIPT_PAYLOAD_TYPE, Receipt};
use crate::record::envelope::{Envelope, Signature, pae};
use crate::record::keys::Key;

#[derive(Clone)]
pub struct ReceiptSigner {
    key: Arc<RwLock<Arc<Key>>>,
}

impl ReceiptSigner {
    pub fn new(key: Key) -> Self {
        ReceiptSigner { key: Arc::new(RwLock::new(Arc::new(key))) }
    }

    fn now(&self) -> Arc<Key> {
        self.key.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The worker's key itself: a remote link signs its requests with it,
    /// the key it enrolled.
    pub fn key(&self) -> Key {
        (*self.now()).clone()
    }

    /// Compact key id (`mldsa65:<hex>` or legacy `ed25519:<hex>`): the key a
    /// control plane verifies the receipt by.
    pub fn keyid(&self) -> String {
        self.now().keyid()
    }

    /// Public key corresponding to the active worker signing key.
    pub fn public_key(&self) -> crate::crypto::PublicKey {
        self.now().public_key().clone()
    }

    /// Sign with `key` from now on (every clone of this handle does).
    pub fn replace(&self, key: Key) {
        *self.key.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(key);
    }

    /// The receipt's DSSE envelope, as the exact bytes the control plane
    /// keeps as its blob: the payload is the `Receipt` serialized as the
    /// types do, with one signature over its pre-authentication encoding.
    pub fn sign(&self, r: &Receipt) -> String {
        let payload = serde_json::to_vec(r).expect("a receipt always serializes");
        let key = self.now();
        let sig = key.sign(&pae(RECEIPT_PAYLOAD_TYPE, &payload));
        let env =
            Envelope { payload_type: RECEIPT_PAYLOAD_TYPE.to_string(), payload: B64.encode(&payload), signatures: vec![Signature { keyid: key.keyid(), sig: B64.encode(sig) }] };
        env.to_string_compact()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fixture's embedded attempt, ended by the tracker (A19t):
    /// signed again with M1's embedded worker key (seed bytes 0 to 31), the
    /// envelope is the fixture's, byte for byte.
    #[test]
    fn the_observed_exit_receipt_is_the_fixtures_byte_for_byte() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1/api/canceled.json");
        let fixture: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let want = fixture["embedded_after_activation"]["receipt_envelope"].as_str().unwrap();
        let env: serde_json::Value = serde_json::from_str(want).unwrap();
        let payload = B64.decode(env["payload"].as_str().unwrap()).unwrap();
        let receipt: Receipt = serde_json::from_slice(&payload).unwrap();
        let seed: [u8; 32] = std::array::from_fn(|i| i as u8);
        let signer = ReceiptSigner::new(Key::from_seed("worker", &seed).unwrap());
        assert_eq!(signer.sign(&receipt), want);
        assert_eq!(env["signatures"][0]["keyid"], signer.keyid());
    }
}
