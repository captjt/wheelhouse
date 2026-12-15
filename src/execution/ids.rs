//! Identifiers (docs/fleet-v2.md §2.1, §3.1): opaque 128-bit IDs, attempt
//! references, generations, digests and git object ids.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::Digest as _;
use std::fmt;

/// 128 random bits. On the wire: exactly 32 lowercase hex digits.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Id128([u8; 16]);

/// Why a string isn't an ID, a digest or a git object id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdError {
    pub what: &'static str,
    pub got: String,
}

impl fmt::Display for IdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut shown: String = self.got.chars().take(80).collect();
        if shown.len() < self.got.len() {
            shown.push('…');
        }
        write!(f, "{shown:?} isn't {}", self.what)
    }
}

impl std::error::Error for IdError {}

const ID_WHAT: &str = "an ID: 32 lowercase hex digits";

impl Id128 {
    pub fn from_bytes(b: [u8; 16]) -> Self {
        Id128(b)
    }

    pub fn bytes(&self) -> [u8; 16] {
        self.0
    }

    /// Exactly 32 of `[0-9a-f]`; anything else is an error.
    pub fn parse(s: &str) -> Result<Self, IdError> {
        let err = || IdError { what: ID_WHAT, got: s.to_string() };
        if s.len() != 32 || !is_lower_hex(s) {
            return Err(err());
        }
        let mut b = [0u8; 16];
        for (i, out) in b.iter_mut().enumerate() {
            *out = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).map_err(|_| err())?;
        }
        Ok(Id128(b))
    }

    pub fn hex(&self) -> String {
        hex(&self.0)
    }

    /// The first 8 hex digits, for display.
    pub fn short(&self) -> String {
        self.hex()[..8].to_string()
    }
}

// §3.1's derive list has no Debug, but every ID type derives it.
impl fmt::Debug for Id128 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.hex())
    }
}

impl fmt::Display for Id128 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.hex())
    }
}

// Serialize as `hex()`, Deserialize with `parse`.
impl Serialize for Id128 {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.hex())
    }
}

impl<'de> Deserialize<'de> for Id128 {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Id128::parse(&s).map_err(serde::de::Error::custom)
    }
}

macro_rules! ids { ($($n:ident),*) => { $(
    #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct $n(pub Id128);

    impl $n {
        pub fn parse(s: &str) -> Result<Self, IdError> {
            Id128::parse(s).map($n)
        }

        pub fn hex(&self) -> String {
            self.0.hex()
        }

        pub fn short(&self) -> String {
            self.0.short()
        }
    }

    impl fmt::Display for $n {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            fmt::Display::fmt(&self.0, f)
        }
    }
)* } }
ids!(
    RunId, BindingId, RequestId, WorkerId, ProviderId, OfferId, CommandId, EventId, ActivationId, CorrelationId, SessionId, BootId, ControlId, InviteId, TokenId, DeliveryId,
    EffectId
);

/// One attempt of one run.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
pub struct AttemptRef {
    pub run: RunId,
    pub n: u32, // from 1
}

impl fmt::Display for AttemptRef {
    /// `<run>.<n>`, as stream names and query strings write it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.run, self.n)
    }
}

pub type Revision = u64; // run and attempt state, from 1, +1 per committed change
pub type AuthorityGen = u64; // from 1
pub type EnrollmentGen = u32; // from 1
pub type ConnectionGen = u64; // from 1, per worker
pub type BindingGen = u32; // from 1, per attempt

/// `sha256:<64 lowercase hex>` of exact bytes. Validated on deserialize.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Digest(String);

const DIGEST_WHAT: &str = "a digest: sha256: and 64 lowercase hex digits";

impl Digest {
    pub fn of(bytes: &[u8]) -> Self {
        Digest(format!("sha256:{}", hex(&sha2::Sha256::digest(bytes))))
    }

    pub fn parse(s: &str) -> Result<Self, IdError> {
        match s.strip_prefix("sha256:") {
            Some(h) if h.len() == 64 && is_lower_hex(h) => Ok(Digest(s.to_string())),
            _ => Err(IdError { what: DIGEST_WHAT, got: s.to_string() }),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The 64 hex digits, without `sha256:`.
    pub fn hex(&self) -> &str {
        &self.0["sha256:".len()..]
    }
}

impl TryFrom<String> for Digest {
    type Error = IdError;
    fn try_from(s: String) -> Result<Self, IdError> {
        Digest::parse(&s)
    }
}

impl From<Digest> for String {
    fn from(d: Digest) -> String {
        d.0
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A full git object id: 40 (SHA-1) or 64 (SHA-256) lowercase hex.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct GitOid(String);

const OID_WHAT: &str = "a git object id: 40 or 64 lowercase hex digits";

impl GitOid {
    pub fn parse(s: &str) -> Result<Self, IdError> {
        if (s.len() == 40 || s.len() == 64) && is_lower_hex(s) { Ok(GitOid(s.to_string())) } else { Err(IdError { what: OID_WHAT, got: s.to_string() }) }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for GitOid {
    type Error = IdError;
    fn try_from(s: String) -> Result<Self, IdError> {
        GitOid::parse(&s)
    }
}

impl From<GitOid> for String {
    fn from(o: GitOid) -> String {
        o.0
    }
}

impl fmt::Display for GitOid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn is_lower_hex(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Lowercase hex of bytes.
pub(super) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0xf) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUN: &str = "7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c";

    #[test]
    fn an_id_is_exactly_32_lowercase_hex() {
        let id = Id128::parse(RUN).unwrap();
        assert_eq!(id.hex(), RUN);
        assert_eq!(id.short(), "7c1e5a0b");
        assert_eq!(format!("{id:?}"), RUN);
        for bad in ["", "7c1e5a0b", &RUN.to_uppercase(), &format!("{RUN}0"), &RUN[..31], "7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6g", "+c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c"] {
            assert!(Id128::parse(bad).is_err(), "{bad:?} parsed");
        }
    }

    #[test]
    fn ids_travel_as_their_hex_string() {
        let run = RunId::parse(RUN).unwrap();
        assert_eq!(serde_json::to_string(&run).unwrap(), format!("\"{RUN}\""));
        assert_eq!(serde_json::from_str::<RunId>(&format!("\"{RUN}\"")).unwrap(), run);
        assert!(serde_json::from_str::<RunId>(&format!("\"{}\"", RUN.to_uppercase())).is_err());
        assert!(serde_json::from_str::<RunId>("12").is_err());
        let a = AttemptRef { run, n: 2 };
        assert_eq!(serde_json::to_string(&a).unwrap(), format!("{{\"run\":\"{RUN}\",\"n\":2}}"));
        assert_eq!(a.to_string(), format!("{RUN}.2"));
    }

    #[test]
    fn a_digest_is_sha256_of_exact_bytes() {
        // SHA-256 of the empty string.
        let d = Digest::of(b"");
        assert_eq!(d.as_str(), "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(d.hex().len(), 64);
        assert_eq!(serde_json::from_str::<Digest>(&serde_json::to_string(&d).unwrap()).unwrap(), d);
        for bad in [
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "sha256:E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855",
            "sha256:abc",
            "sha512:e3b0",
        ] {
            assert!(serde_json::from_str::<Digest>(&format!("\"{bad}\"")).is_err(), "{bad} decoded");
        }
    }

    #[test]
    fn a_git_oid_is_40_or_64_lowercase_hex() {
        assert!(GitOid::parse(&"1".repeat(40)).is_ok());
        assert!(GitOid::parse(&"a".repeat(64)).is_ok());
        for bad in ["1".repeat(39), "1".repeat(41), "A".repeat(40), "g".repeat(40), String::new()] {
            assert!(serde_json::from_str::<GitOid>(&format!("\"{bad}\"")).is_err(), "{bad} decoded");
        }
    }
}
