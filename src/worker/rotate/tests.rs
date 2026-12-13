//! The worker's side of rotation (§19.4, r2-call5) is proven against a
//! real control plane in `worker::remote::m3`; here, what needs no peer.

use super::*;

#[test]
fn a_seed_reads_back_as_its_key() {
    let seed: Vec<u8> = (96u8..128).collect();
    let k = seed_key(&format!("{}\n", crate::record::hex::encode(&seed))).unwrap();
    assert_eq!(k.keyid(), Key::from_seed("worker", &seed).unwrap().keyid());
    assert!(seed_key("not hex").is_err());
}

/// A worker seed file's key, as `worker.seed` holds it.
pub(crate) fn key_of_seed(text: &str) -> String {
    seed_key(text).unwrap().keyid()
}
