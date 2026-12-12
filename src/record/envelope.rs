//! DSSE envelopes: https://github.com/secure-systems-lab/dsse

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};

use super::keys::{Key, public_from_keyid};

pub const PAYLOAD_TYPE: &str = "application/vnd.wheelhouse.entry+json";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Envelope {
    pub payload_type: String,
    pub payload: String,
    pub signatures: Vec<Signature>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Signature {
    pub keyid: String,
    pub sig: String,
}

/// DSSE's pre-authentication encoding: what is actually signed.
pub fn pae(payload_type: &str, payload: &[u8]) -> Vec<u8> {
    let mut out = format!("DSSEv1 {} {} {} ", payload_type.len(), payload_type, payload.len()).into_bytes();
    out.extend_from_slice(payload);
    out
}

impl Envelope {
    /// Sign `payload` (an entry's exact bytes) with `key`.
    pub fn sign(payload: &[u8], key: &Key) -> Envelope {
        Self::sign_as(PAYLOAD_TYPE, payload, key)
    }

    /// Sign `payload` under another payload type than an entry's: a Fleet
    /// v2 receipt (`application/vnd.wheelhouse.receipt+json`,
    /// docs/fleet-v2.md §3.10) is a DSSE envelope like an entry.
    pub fn sign_as(payload_type: &str, payload: &[u8], key: &Key) -> Envelope {
        let sig = key.sign(&pae(payload_type, payload));
        Envelope { payload_type: payload_type.to_string(), payload: B64.encode(payload), signatures: vec![Signature { keyid: key.keyid(), sig: B64.encode(sig) }] }
    }

    pub fn payload_bytes(&self) -> Result<Vec<u8>> {
        B64.decode(&self.payload).context("payload isn't base64")
    }

    /// Check the one signature. `known` says whether a key id belongs to
    /// this record; the key itself is in the id.
    pub fn verify(&self, known: impl Fn(&str) -> bool) -> Result<String> {
        self.verify_as(PAYLOAD_TYPE, known)
    }

    /// `verify`, for an envelope of `payload_type`: any other is refused.
    pub fn verify_as(&self, payload_type: &str, known: impl Fn(&str) -> bool) -> Result<String> {
        if self.payload_type != payload_type {
            bail!("payload type is {}, not {payload_type}", self.payload_type);
        }
        let [s] = self.signatures.as_slice() else { bail!("{} signatures; v1 has exactly one", self.signatures.len()) };
        if !known(&s.keyid) {
            bail!("signed by {}, which this record doesn't know", s.keyid);
        }
        let pk = public_from_keyid(&s.keyid).ok_or_else(|| anyhow!("key id {} isn't an Ed25519 key", s.keyid))?;
        let sig = B64.decode(&s.sig).context("signature isn't base64")?;
        let sig = ed25519_compact::Signature::from_slice(&sig).map_err(|e| anyhow!("bad signature: {e}"))?;
        pk.verify(pae(&self.payload_type, &self.payload_bytes()?), &sig).map_err(|_| anyhow!("signature doesn't match"))?;
        Ok(s.keyid.clone())
    }

    /// The envelope's bytes, as stored. Made once per entry.
    pub fn to_string_compact(&self) -> String {
        serde_json::to_string(self).expect("an envelope always serializes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pae_matches_the_spec() {
        // DSSE's own example: PAE("http://example.com/HelloWorld", "hello world")
        let got = pae("http://example.com/HelloWorld", b"hello world");
        assert_eq!(got, b"DSSEv1 29 http://example.com/HelloWorld 11 hello world".to_vec());
    }

    #[test]
    fn sign_and_verify() {
        let key = Key::generate("owner");
        let env = Envelope::sign(br#"{"v":1}"#, &key);
        let id = key.keyid();
        assert_eq!(env.verify(|k| k == id).unwrap(), id);
        assert!(env.verify(|_| false).is_err(), "an unknown key fails");

        let mut bad = env.clone();
        bad.payload = B64.encode(br#"{"v":2}"#);
        assert!(bad.verify(|k| k == id).is_err(), "a changed payload fails");

        let other = Key::generate("other");
        let mut swapped = env.clone();
        swapped.signatures[0].keyid = other.keyid();
        assert!(swapped.verify(|_| true).is_err(), "another key's id fails");
    }

    /// A receipt is signed and checked under its own payload type, and
    /// never passes for an entry, nor an entry for a receipt.
    #[test]
    fn a_receipt_is_its_own_payload_type() {
        const RECEIPT: &str = "application/vnd.wheelhouse.receipt+json";
        let key = Key::generate("worker");
        let id = key.keyid();
        let r = Envelope::sign_as(RECEIPT, br#"{"v":1,"class":"observed_exit"}"#, &key);
        assert_eq!(r.payload_type, RECEIPT);
        assert_eq!(r.verify_as(RECEIPT, |k| k == id).unwrap(), id);
        assert!(r.verify(|_| true).unwrap_err().to_string().contains("not application/vnd.wheelhouse.entry+json"));
        let e = Envelope::sign(br#"{"v":1}"#, &key);
        assert!(e.verify_as(RECEIPT, |_| true).is_err());
        assert_eq!(e.to_string_compact(), Envelope::sign_as(PAYLOAD_TYPE, br#"{"v":1}"#, &key).to_string_compact(), "sign is sign_as for an entry");
    }

    /// The v1 fixtures' receipts verify under the M1 worker's key (bytes 0
    /// to 31), and their bytes are kept exactly.
    #[test]
    fn the_fixture_receipts_verify() {
        let key = Key::from_seed("worker", &(0u8..32).collect::<Vec<_>>()).unwrap();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1/api");
        let mut seen = 0;
        for f in ["canceled.json", "pen-away.json"] {
            let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(root.join(f)).unwrap()).unwrap();
            let mut found = Vec::new();
            fn walk(v: &serde_json::Value, out: &mut Vec<String>) {
                match v {
                    serde_json::Value::Object(m) => m.iter().for_each(|(k, x)| match x.as_str() {
                        Some(s) if k == "receipt_envelope" => out.push(s.to_string()),
                        _ => walk(x, out),
                    }),
                    serde_json::Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
                    _ => {}
                }
            }
            walk(&v, &mut found);
            for text in found {
                let env: Envelope = serde_json::from_str(&text).unwrap();
                assert_eq!(env.verify_as("application/vnd.wheelhouse.receipt+json", |k| k == key.keyid()).unwrap(), key.keyid(), "{f}");
                seen += 1;
            }
        }
        assert!(seen >= 2, "read {seen} receipts");
    }
}
