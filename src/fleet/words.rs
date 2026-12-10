//! Six words to compare by eye, and a pairing code to carry from one Mac to
//! the other (Spec: Identity, "Pairing").
//!
//! A joining node shows its **fingerprint**: six words from a hash of who it
//! says it is (its node id, prefix and keys). The node adding it reads the
//! same six words off what it fetched; if you see the same six on both
//! screens, nothing in between swapped the keys. Six words of 256 are 48
//! bits: plenty for a comparison made once, by you, between your own Macs.
//!
//! The **pairing code** is the joining hub's address and a secret only you
//! carry over: whoever has it can ask that hub for its keys' proofs, and
//! only whoever has it can answer it with the fleet log.

use anyhow::{Result, anyhow, ensure};
use sha2::{Digest, Sha256};

use crate::record::hex;

/// The words, one per byte.
pub const WORDS: [&str; 256] = [
    "acorn", "adult", "agent", "album", "alert", "alley", "amber", "angle", "ankle", "apple", "apron", "arena", "armor", "arrow", "aspen", "atlas", "attic", "audio", "award",
    "bacon", "badge", "bagel", "baker", "bamboo", "banjo", "barn", "basil", "basin", "beach", "beacon", "bench", "berry", "bison", "blade", "blank", "blaze", "blimp", "bloom",
    "board", "boat", "bonus", "booth", "boxer", "brain", "brave", "bread", "brick", "bride", "brook", "broom", "brush", "bucket", "buddy", "bugle", "bunny", "cabin", "cable",
    "cactus", "camel", "candy", "canoe", "canyon", "cargo", "carol", "carpet", "cedar", "chalk", "charm", "chess", "chief", "chimp", "chord", "cider", "cinema", "civic", "clamp",
    "cliff", "clock", "cloud", "clover", "coach", "cobra", "cocoa", "comet", "coral", "couch", "cove", "crane", "crate", "crayon", "creek", "crisp", "crown", "cube", "cupid",
    "curve", "cycle", "daisy", "dance", "delta", "denim", "depot", "desert", "diary", "dime", "diner", "disco", "dock", "dolphin", "donut", "dove", "dozen", "draft", "dragon",
    "drum", "duck", "dune", "eagle", "easel", "echo", "eel", "elbow", "elder", "ember", "emerald", "engine", "envoy", "epic", "fable", "falcon", "fancy", "fern", "ferry", "fiber",
    "field", "fig", "film", "finch", "fjord", "flame", "flask", "fleet", "flint", "flute", "focus", "fog", "forest", "fossil", "fox", "frame", "frost", "fudge", "galaxy",
    "garden", "gecko", "gem", "giant", "ginger", "glacier", "globe", "glove", "goat", "gold", "goose", "grape", "gravel", "grill", "guitar", "gulf", "habit", "harbor", "harp",
    "hazel", "heron", "hiker", "hinge", "honey", "hook", "horse", "hotel", "hound", "igloo", "index", "iris", "island", "ivory", "jacket", "jade", "jaguar", "jazz", "jelly",
    "jewel", "jockey", "judge", "juice", "jungle", "kayak", "kernel", "kettle", "kiosk", "kite", "kiwi", "koala", "ladder", "lagoon", "lamp", "lantern", "laser", "lava", "lemon",
    "lily", "linen", "lion", "llama", "lobster", "locket", "lotus", "lunar", "lyric", "magnet", "mango", "maple", "marble", "marsh", "meadow", "melon", "metro", "mint", "mirror",
    "mocha", "moose", "mosaic", "moss", "motor", "mural", "nectar", "needle", "nest", "noble", "noodle", "north", "novel", "nutmeg", "oasis", "ocean", "olive", "omega", "onion",
    "opal", "orbit", "orchid", "otter", "oven", "owl", "oyster", "paddle",
];

/// Six words from the first six bytes of `bytes`' hash.
pub fn fingerprint(bytes: &[u8]) -> String {
    let h = Sha256::digest(bytes);
    h[..6].iter().map(|b| WORDS[*b as usize]).collect::<Vec<_>>().join(" ")
}

/// What a joining node's fingerprint is made from: its node id, prefix and
/// key ids, in one spelling.
pub fn identity_bytes(node: &str, prefix: &str, keyids: &[String]) -> Vec<u8> {
    let mut ks = keyids.to_vec();
    ks.sort();
    format!("wh-fleet-fp/v1\n{node}\n{prefix}\n{}", ks.join("\n")).into_bytes()
}

/// Six words as typed: any case, any spaces between, the same words.
pub fn same_words(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.split_whitespace().map(str::to_ascii_lowercase).collect::<Vec<_>>();
    let (a, b) = (norm(a), norm(b));
    a.len() == 6 && a == b
}

/// The prefix a pairing code starts with.
const CODE: &str = "whpair1";

/// A pairing code: `whpair1.<secret hex>.<url>`.
pub fn code(secret: &[u8; 16], url: &str) -> String {
    format!("{CODE}.{}.{url}", hex::encode(secret))
}

/// A pairing code's secret and the joining hub's address.
pub fn parse_code(c: &str) -> Result<([u8; 16], String)> {
    let c = c.trim();
    let rest = c.strip_prefix(&format!("{CODE}.")).ok_or_else(|| anyhow!("not a pairing code (they start {CODE}.)"))?;
    let (secret, url) = rest.split_once('.').ok_or_else(|| anyhow!("a pairing code is {CODE}.<secret>.<address>"))?;
    let secret: [u8; 16] = hex::decode(secret).and_then(|s| s.try_into().ok()).ok_or_else(|| anyhow!("the code's secret isn't 16 bytes of hex"))?;
    ensure!(url_ok(url), "the code's address isn't an http(s) URL: {url}");
    Ok((secret, url.trim_end_matches('/').to_string()))
}

/// A peer's address: http(s), a host, maybe a port, no path, query or
/// credentials; nothing that hides or moves text.
pub fn url_ok(u: &str) -> bool {
    let Some(rest) = u.strip_prefix("https://").or_else(|| u.strip_prefix("http://")) else { return false };
    let rest = rest.trim_end_matches('/');
    !rest.is_empty() && rest.len() <= 253 && rest.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']')) && !rest.starts_with(['.', '-', ':'])
}

/// HMAC-SHA256: what proves a pairing call holds the code's secret.
pub fn hmac(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let pad = |b: u8| k.iter().map(|x| x ^ b).collect::<Vec<u8>>();
    let inner = Sha256::new().chain_update(pad(0x36)).chain_update(msg).finalize();
    Sha256::new().chain_update(pad(0x5c)).chain_update(inner).finalize().into()
}

/// Equal, in time that doesn't depend on where they differ.
pub fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_distinct_and_plain() {
        let set: std::collections::BTreeSet<&str> = WORDS.iter().copied().collect();
        assert_eq!(set.len(), 256);
        assert!(WORDS.iter().all(|w| (2..=8).contains(&w.len()) && w.bytes().all(|b| b.is_ascii_lowercase())));
    }

    #[test]
    fn a_fingerprint_is_six_words_of_who_a_node_says_it_is() {
        let ks = vec!["ed25519:aa".to_string(), "ed25519:bb".to_string()];
        let f = fingerprint(&identity_bytes("studio", "S", &ks));
        assert_eq!(f.split(' ').count(), 6);
        // Key order doesn't matter; anything else does.
        assert_eq!(f, fingerprint(&identity_bytes("studio", "S", &[ks[1].clone(), ks[0].clone()])));
        assert_ne!(f, fingerprint(&identity_bytes("studio", "T", &ks)));
        assert_ne!(f, fingerprint(&identity_bytes("studio", "S", &ks[..1])));
        assert!(same_words(&f, &format!("  {}  ", f.to_uppercase().replace(' ', "   "))));
        assert!(!same_words(&f, &f.split(' ').take(5).collect::<Vec<_>>().join(" ")));
    }

    #[test]
    fn a_pairing_code_round_trips_and_refuses_what_isnt_one() {
        let secret = [7u8; 16];
        let c = code(&secret, "https://studio.tail1.ts.net:7500");
        assert_eq!(parse_code(&c).unwrap(), (secret, "https://studio.tail1.ts.net:7500".to_string()));
        assert_eq!(parse_code(&code(&secret, "http://127.0.0.1:7741")).unwrap().1, "http://127.0.0.1:7741");
        for bad in [
            "",
            "whpair1",
            "whpair1.zz.https://x",
            "whpair2.07070707070707070707070707070707.https://x",
            "whpair1.0707.https://x",
            "whpair1.07070707070707070707070707070707.ftp://x",
            "whpair1.07070707070707070707070707070707.https://x/path",
            "whpair1.07070707070707070707070707070707.https://user@x",
            "whpair1.07070707070707070707070707070707.https://x?q",
            "whpair1.07070707070707070707070707070707.https://x\u{202e}y",
            "whpair1.07070707070707070707070707070707.https://",
        ] {
            assert!(parse_code(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn hmac_matches_rfc_4231() {
        // RFC 4231, test case 2.
        let mac = hmac(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(hex::encode(&mac), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
        // Test case 6: a key longer than the block.
        let mac = hmac(&[0xaa; 131], b"Test Using Larger Than Block-Size Key - Hash Key First");
        assert_eq!(hex::encode(&mac), "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54");
        assert!(same(b"abc", b"abc") && !same(b"abc", b"abd") && !same(b"abc", b"ab"));
    }
}
