//! The member log (`ACME-0`) and the roster it folds to: who's in a
//! workspace, their keys, and the admins. docs/teams.md is the contract.
//!
//! Every hub folds the log the same way, and checks every entry against the
//! rules before it applies it: the workspace hub before it orders one, and
//! each member's hub as it follows the log. So a workspace hub can't add a
//! member or a key that no admin (or member) signed for.

use anyhow::{Result, anyhow, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

use crate::crypto::PublicKey;
use crate::record::{Entry, Envelope, Stored, chain, hex};

/// How long an invite lasts unless it says otherwise.
pub const INVITE_HOURS: i64 = 24;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Roster {
    /// The workspace's id: 16 random bytes, hex.
    pub id: String,
    pub name: String,
    /// What its shared dockets are numbered with: `ACME` for `ACME-12`.
    pub prefix: String,
    pub members: BTreeMap<String, Member>,
    /// Every key the log has named, by key id: members' own and the ones
    /// they issued. A removed member's keys stay, marked, so what they
    /// signed before still verifies.
    pub keys: BTreeMap<String, KeyInfo>,
    /// Invites, by the id of their entry.
    pub invites: BTreeMap<String, Invite>,
    /// Entries applied, and the chain value after the last.
    pub seq: i64,
    pub head: String,
    /// Every entry's id: an entry is taken once, so an old one can't be
    /// ordered again to bring back what a later one took away.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub ids: std::collections::BTreeSet<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Member {
    pub handle: String,
    #[serde(default)]
    pub name: String,
    /// Their Tailscale login, as they gave it when they joined.
    #[serde(default)]
    pub login: Option<String>,
    /// Their member key: their hub's `owner` key.
    pub key: String,
    /// `admin` or `member`.
    pub role: String,
    pub joined_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_at: Option<String>,
}

impl Member {
    pub fn active(&self) -> bool {
        self.removed_at.is_none()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct KeyInfo {
    pub handle: String,
    /// `member` (their own key), `hub`, or `agent`.
    #[serde(rename = "use")]
    pub use_: String,
    /// The key's name on its hub: `owner`, `hub`, `agent-codex@local`.
    pub name: String,
    /// The member log entry that named it.
    pub since: i64,
    /// When its member was removed: it signs nothing after, even if the
    /// same handle is invited again (that joins with new keys).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<String>,
    /// Standard-base64 raw public key for compact ML-DSA-65 key ids (`None` for Ed25519).
    #[serde(rename = "pub", default, skip_serializing_if = "Option::is_none")]
    pub pubkey: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Invite {
    pub handle: String,
    pub role: String,
    /// The invite key's id: the key the code's secret makes.
    #[serde(rename = "pub")]
    pub pub_: String,
    /// Standard-base64 raw public key when `pub_` is a compact `mldsa65:` key id (`None` for Ed25519).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pubkey: Option<String>,
    pub expires: String,
    pub by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_by: Option<String>,
}

/// A handle: lowercase letters, digits, `-` and `_`, starting with a
/// letter, at most 32. It goes into actor ids (`codex@sam`) and addresses.
pub fn handle_ok(h: &str) -> bool {
    let mut c = h.chars();
    matches!(c.next(), Some('a'..='z'))
        && h.len() <= 32
        && c.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        // Words Wheelhouse's own addresses and actors use.
        && !matches!(h, "me" | "wheelhouse" | "hub" | "local" | "team" | "agent" | "owner" | "you")
}

/// A prefix: 2 to 10 capital letters and digits, starting with a letter.
/// `D` is the local dockets' own.
pub fn prefix_ok(p: &str) -> bool {
    let mut c = p.chars();
    matches!(c.next(), Some('A'..='Z')) && (2..=10).contains(&p.len()) && c.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

/// A key id that names a supported signing key (`mldsa65:<64 hex>` or `ed25519:<64 hex>`).
pub fn keyid_ok(k: &str) -> bool {
    crate::crypto::is_valid_keyid(k)
}

/// What a key signs to show its member holds it, when they name it in a
/// `key` entry: nobody can claim another's key as theirs.
pub fn key_message(workspace: &str, handle: &str, key: &str) -> Vec<u8> {
    format!("wh-key/v1\n{workspace}\n{handle}\n{key}").into_bytes()
}

/// What an invite key signs to admit a member key.
pub fn join_message(workspace: &str, invite: &str, key: &str) -> Vec<u8> {
    format!("wh-join/v1\n{workspace}\n{invite}\n{key}").into_bytes()
}

fn s<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().ok_or_else(|| anyhow!("its data has no {k}"))
}

impl Roster {
    /// The member whose own key this is, if they're active.
    pub fn member_by_key(&self, keyid: &str) -> Option<&Member> {
        let k = self.keys.get(keyid)?;
        let m = self.members.get(&k.handle)?;
        (k.use_ == "member" && k.revoked_at.is_none() && m.key == keyid && m.active()).then_some(m)
    }

    /// The active member a key belongs to (their own, or one they issued),
    /// with the key's use.
    pub fn active_key(&self, keyid: &str) -> Option<(&Member, &KeyInfo)> {
        let k = self.keys.get(keyid)?;
        let m = self.members.get(&k.handle)?;
        (m.active() && k.revoked_at.is_none()).then_some((m, k))
    }

    /// The roster as it stood at `at`, for checking what was signed then:
    /// a member removed (and keys revoked) since are as they were.
    pub fn as_of(&self, at: &str) -> Roster {
        let Some(t) = crate::time::parse(at) else { return self.clone() };
        let after = |x: &Option<String>| x.as_deref().and_then(crate::time::parse).is_some_and(|r| r > t);
        let mut r = self.clone();
        for m in r.members.values_mut() {
            if after(&m.removed_at) {
                m.removed_at = None;
            }
        }
        for k in r.keys.values_mut() {
            if after(&k.revoked_at) {
                k.revoked_at = None;
            }
        }
        r
    }

    /// The member a key belongs to, active or not: for checking what was
    /// signed before a removal.
    pub fn any_key(&self, keyid: &str) -> Option<(&Member, &KeyInfo)> {
        let k = self.keys.get(keyid)?;
        Some((self.members.get(&k.handle)?, k))
    }

    pub fn admins(&self) -> impl Iterator<Item = &Member> {
        self.members.values().filter(|m| m.active() && m.role == "admin")
    }

    fn admin_by_key(&self, keyid: &str) -> Result<&Member> {
        let m = self.member_by_key(keyid).ok_or_else(|| anyhow!("signed by {}, which isn't an active member's own key", short(keyid)))?;
        ensure!(m.role == "admin", "{} isn't an admin", m.handle);
        Ok(m)
    }

    /// The verified public key of `keyid` on this roster (active or revoked).
    pub fn pubkey_of(&self, keyid: &str) -> Option<PublicKey> {
        let info = self.keys.get(keyid)?;
        PublicKey::from_wire(keyid, info.pubkey.as_deref()).ok()
    }

    /// Snapshot of all verified `keyid -> PublicKey` mappings on this roster.
    pub fn pubkeys(&self) -> BTreeMap<String, PublicKey> {
        self.keys.iter().filter_map(|(k, info)| PublicKey::from_wire(k, info.pubkey.as_deref()).ok().map(|pk| (k.clone(), pk))).collect()
    }

    fn key_is_new(&self, keyid: &str) -> Result<()> {
        ensure!(keyid_ok(keyid), "{keyid} isn't a valid signing key id");
        ensure!(!self.keys.contains_key(keyid), "the key {} is already in the workspace", short(keyid));
        ensure!(!self.invites.values().any(|i| i.pub_ == keyid), "the key {} is an invite's", short(keyid));
        Ok(())
    }

    /// Whether `e`, signed by `keyid`, may be the next entry. Nothing
    /// changes. `id` is the entry's id (`sha256:…`).
    pub fn check(&self, e: &Entry, keyid: &str, id: &str) -> Result<()> {
        let d = &e.data;
        let at = crate::time::parse(&e.at).ok_or_else(|| anyhow!("its time {} doesn't read", e.at))?;
        ensure!(e.actor.typ == "person", "member log entries are people's, not {}'s", e.actor.typ);
        ensure!(id.is_empty() || !self.ids.contains(id), "that entry is in the member log already");
        if self.seq == 0 {
            ensure!(e.kind == "workspace", "a member log starts with `workspace`, not `{}`", e.kind);
        }
        match e.kind.as_str() {
            "workspace" => {
                ensure!(self.seq == 0, "a workspace is created once");
                let wid = s(d, "id")?;
                ensure!(wid.len() == 32 && hex::decode(wid).is_some(), "a workspace id is 16 bytes of hex");
                ensure!(!s(d, "name")?.trim().is_empty() && s(d, "name")?.len() <= 64, "a workspace needs a name of at most 64 characters");
                ensure!(prefix_ok(s(d, "prefix")?), "a prefix is 2 to 10 capital letters and digits, starting with a letter");
                ensure!(e.docket == format!("{}-0", s(d, "prefix")?), "the member log is {}-0", s(d, "prefix")?);
                let h = s(d, "handle")?;
                ensure!(handle_ok(h), "{h} isn't a handle: lowercase letters, digits, - and _, starting with a letter");
                ensure!(e.actor.id == h, "the creator writes as {h}");
                ensure!(s(d, "key")? == keyid, "the creator signs with the key they name");
                self.key_is_new(keyid)?;
                PublicKey::from_wire(keyid, d["pub"].as_str())?;
            }
            "invite" => {
                let admin = self.admin_by_key(keyid)?;
                ensure!(e.actor.id == admin.handle, "an admin writes as themselves");
                let h = s(d, "handle")?;
                ensure!(handle_ok(h), "{h} isn't a handle");
                ensure!(self.members.get(h).is_none_or(|m| !m.active()), "{h} is already a member");
                ensure!(matches!(s(d, "role")?, "member" | "admin"), "an invite's role is member or admin");
                let inv_pub = s(d, "pub")?;
                self.key_is_new(inv_pub)?;
                PublicKey::from_wire(inv_pub, d["pubkey"].as_str())?;
                let exp = crate::time::parse(s(d, "expires")?).ok_or_else(|| anyhow!("its expiry doesn't read"))?;
                ensure!(exp > at, "an invite that's expired already");
            }
            "join" => {
                let iid = s(d, "invite")?;
                let inv = self.invites.get(iid).ok_or_else(|| anyhow!("no invite {}", short(iid)))?;
                ensure!(inv.used_by.is_none(), "that invite was used");
                let exp = crate::time::parse(&inv.expires).ok_or_else(|| anyhow!("the invite's expiry doesn't read"))?;
                ensure!(at < exp, "that invite expired at {}", inv.expires);
                ensure!(s(d, "handle")? == inv.handle && e.actor.id == inv.handle, "the invite is for {}", inv.handle);
                ensure!(self.members.get(&inv.handle).is_none_or(|m| !m.active()), "{} is already a member", inv.handle);
                ensure!(s(d, "key")? == keyid, "a join is signed by the key it names");
                self.key_is_new(keyid)?;
                PublicKey::from_wire(keyid, d["pub"].as_str())?;
                let inv_pk = PublicKey::from_wire(&inv.pub_, inv.pubkey.as_deref())?;
                let proof = B64.decode(s(d, "proof")?).map_err(|_| anyhow!("its proof isn't base64"))?;
                ensure!(inv_pk.verify(&join_message(&self.id, iid, keyid), &proof), "its proof isn't the invite key's signature: the code wasn't this invite's");
                if let Some(l) = d["login"].as_str() {
                    ensure!(l.len() <= 128 && !l.chars().any(char::is_control), "a login of at most 128 characters");
                }
                ensure!(d["name"].as_str().unwrap_or("").len() <= 64, "a name of at most 64 characters");
            }
            "key" => {
                let m = self.member_by_key(keyid).ok_or_else(|| anyhow!("a key is issued by an active member's own key"))?;
                ensure!(e.actor.id == m.handle, "a member issues keys as themselves");
                let k = s(d, "keyid")?;
                self.key_is_new(k)?;
                let pk = PublicKey::from_wire(k, d["pub"].as_str())?;
                let proof = B64.decode(s(d, "proof")?).map_err(|_| anyhow!("its proof isn't base64"))?;
                ensure!(pk.verify(&key_message(&self.id, &m.handle, k), &proof), "its proof isn't that key's signature: a member names only keys they hold");
                ensure!(matches!(s(d, "use")?, "member" | "hub" | "agent"), "a key's use is member, hub or agent");
                let n = s(d, "name")?;
                ensure!(!n.is_empty() && n.len() <= 64 && !n.chars().any(char::is_control), "a key's name is 1 to 64 characters");
            }
            "role" => {
                let admin = self.admin_by_key(keyid)?;
                ensure!(e.actor.id == admin.handle, "an admin writes as themselves");
                let h = s(d, "handle")?;
                let m = self.members.get(h).filter(|m| m.active()).ok_or_else(|| anyhow!("{h} isn't an active member"))?;
                let role = s(d, "role")?;
                ensure!(matches!(role, "member" | "admin"), "a role is member or admin");
                ensure!(!(m.role == "admin" && role == "member" && self.admins().count() == 1), "the last admin stays an admin");
            }
            "remove" => {
                let h = s(d, "handle")?;
                let target = self.members.get(h).filter(|m| m.active()).ok_or_else(|| anyhow!("{h} isn't an active member"))?;
                let signer = self.member_by_key(keyid).ok_or_else(|| anyhow!("signed by a key that isn't an active member's own"))?;
                ensure!(e.actor.id == signer.handle, "a member writes as themselves");
                ensure!(signer.handle == h || signer.role == "admin", "only an admin removes someone else");
                ensure!(!(target.role == "admin" && self.admins().count() == 1), "the last admin can't be removed: make someone else an admin first");
            }
            other => bail!("`{other}` isn't a member log kind"),
        }
        let _ = id;
        Ok(())
    }

    /// Apply an entry `check` passed.
    pub fn apply(&mut self, seq: i64, chain: &str, id: &str, e: &Entry, keyid: &str) {
        let d = &e.data;
        let st = |k: &str| d[k].as_str().unwrap_or_default().to_string();
        match e.kind.as_str() {
            "workspace" => {
                self.id = st("id");
                self.name = st("name");
                self.prefix = st("prefix");
                let h = st("handle");
                self.members.insert(
                    h.clone(),
                    Member {
                        handle: h.clone(),
                        name: st("name_shown"),
                        login: d["login"].as_str().map(str::to_string),
                        key: keyid.into(),
                        role: "admin".into(),
                        joined_at: e.at.clone(),
                        removed_at: None,
                    },
                );
                self.keys.insert(
                    keyid.into(),
                    KeyInfo { handle: h, use_: "member".into(), name: "owner".into(), since: seq, revoked_at: None, pubkey: d["pub"].as_str().map(str::to_string) },
                );
            }
            "invite" => {
                self.invites.insert(
                    id.into(),
                    Invite {
                        handle: st("handle"),
                        role: st("role"),
                        pub_: st("pub"),
                        pubkey: d["pubkey"].as_str().map(str::to_string),
                        expires: st("expires"),
                        by: e.actor.id.clone(),
                        used_by: None,
                    },
                );
            }
            "join" => {
                let iid = st("invite");
                let role = self.invites.get(&iid).map(|i| i.role.clone()).unwrap_or_else(|| "member".into());
                if let Some(i) = self.invites.get_mut(&iid) {
                    i.used_by = Some(keyid.into());
                }
                let h = st("handle");
                self.members.insert(
                    h.clone(),
                    Member {
                        handle: h.clone(),
                        name: st("name"),
                        login: d["login"].as_str().map(str::to_string),
                        key: keyid.into(),
                        role,
                        joined_at: e.at.clone(),
                        removed_at: None,
                    },
                );
                self.keys.insert(
                    keyid.into(),
                    KeyInfo { handle: h, use_: "member".into(), name: "owner".into(), since: seq, revoked_at: None, pubkey: d["pub"].as_str().map(str::to_string) },
                );
            }
            "key" => {
                let new_kid = st("keyid");
                let use_ = st("use");
                if use_ == "member"
                    && let Some(m) = self.members.get_mut(&e.actor.id)
                {
                    let old_kid = std::mem::replace(&mut m.key, new_kid.clone());
                    if let Some(old_info) = self.keys.get_mut(&old_kid)
                        && old_info.revoked_at.is_none()
                    {
                        old_info.revoked_at = Some(e.at.clone());
                    }
                }
                self.keys
                    .insert(new_kid, KeyInfo { handle: e.actor.id.clone(), use_, name: st("name"), since: seq, revoked_at: None, pubkey: d["pub"].as_str().map(str::to_string) });
            }
            "role" => {
                if let Some(m) = self.members.get_mut(&st("handle")) {
                    m.role = st("role");
                }
            }
            "remove" => {
                let h = st("handle");
                if let Some(m) = self.members.get_mut(&h) {
                    m.removed_at = Some(e.at.clone());
                }
                for k in self.keys.values_mut().filter(|k| k.handle == h && k.revoked_at.is_none()) {
                    k.revoked_at = Some(e.at.clone());
                }
            }
            _ => {}
        }
        self.seq = seq;
        self.head = chain.to_string();
        self.ids.insert(id.to_string());
    }

    /// Check and apply the next stored entry: its place in the chain, its
    /// signature, and the rules.
    pub fn admit(&mut self, s: &Stored) -> Result<()> {
        ensure!(s.seq == self.seq + 1, "#{} doesn't follow #{}", s.seq, self.seq);
        let id = chain::entry_id(s.envelope.as_bytes());
        ensure!(chain::id_string(&id) == s.id, "#{}: its bytes don't match its id", s.seq);
        let prev = if self.seq == 0 { chain::GENESIS } else { chain::parse_chain(&self.head).ok_or_else(|| anyhow!("the head isn't hex"))? };
        ensure!(hex::encode(&chain::next(&prev, &id)) == s.chain, "#{}: the chain breaks here", s.seq);
        let (e, keyid) = open_envelope_for_roster(&s.envelope, Some(self))?;
        ensure!(e.docket == s.docket, "#{}: an entry for {}, not {}", s.seq, e.docket, s.docket);
        if self.seq > 0 {
            ensure!(s.docket == format!("{}-0", self.prefix), "#{}: the member log is {}-0", s.seq, self.prefix);
        }
        self.check(&e, &keyid, &s.id).map_err(|err| anyhow!("#{}: {err}", s.seq))?;
        self.apply(s.seq, &s.chain, &s.id, &e, &keyid);
        Ok(())
    }

    /// The roster a whole member log folds to, checking every entry.
    pub fn fold(entries: &[Stored]) -> Result<Roster> {
        let mut r = Roster::default();
        for s in entries {
            r.admit(s)?;
        }
        Ok(r)
    }
}

/// An envelope's entry and its signer, verifying against `resolve` (or inline
/// Ed25519, or a self-signed `workspace`/`join` entry's verified `data.pub`).
/// Whether that key may sign is the caller's rule to check.
pub fn open_envelope_with(envelope: &str, resolve: impl Fn(&str) -> Option<PublicKey>) -> Result<(Entry, String)> {
    ensure!(envelope.len() <= MAX_ENVELOPE, "an entry of {} bytes; at most {MAX_ENVELOPE}", envelope.len());
    let env: Envelope = serde_json::from_str(envelope).map_err(|e| anyhow!("not an envelope: {e}"))?;
    let e: Entry = serde_json::from_slice(&env.payload_bytes()?).map_err(|e| anyhow!("the payload isn't an entry: {e}"))?;
    ensure!(e.v == 1, "entry version {}", e.v);
    let keyid = env
        .verify_entry_with(|k| {
            resolve(k).or_else(|| PublicKey::from_ed25519_keyid(k)).or_else(|| {
                if matches!(e.kind.as_str(), "workspace" | "join") && e.data["key"].as_str() == Some(k) { PublicKey::from_wire(k, e.data["pub"].as_str()).ok() } else { None }
            })
        })
        .map_err(|err| if err.to_string().contains("which this record doesn't know") { anyhow!("signed by a key that isn't an active member's ({err})") } else { err })?;
    Ok((e, keyid))
}

/// Like [`open_envelope_with`], resolving keys against an optional [`Roster`].
pub fn open_envelope_for_roster(envelope: &str, roster: Option<&Roster>) -> Result<(Entry, String)> {
    open_envelope_with(envelope, |k| roster.and_then(|r| r.pubkey_of(k)))
}

/// The largest envelope a workspace takes: 256 KB. Files go as blobs.
pub const MAX_ENVELOPE: usize = 256 * 1024;

pub fn short(keyid: &str) -> String {
    crate::crypto::short_keyid(keyid)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::record::entry::Actor;
    use crate::record::{Key, keys};
    use serde_json::json;

    /// A member log being written, as a workspace hub would order it.
    pub struct Log {
        pub entries: Vec<Stored>,
        pub roster: Roster,
        pub prefix: String,
    }

    impl Log {
        pub fn new(prefix: &str) -> Self {
            Log { entries: Vec::new(), roster: Roster::default(), prefix: prefix.into() }
        }

        /// Sign `e` with `key`, order it, and admit it.
        pub fn push(&mut self, e: Entry, key: &Key) -> Result<Stored> {
            let s = self.order(e, key);
            self.roster.admit(&s)?;
            self.entries.push(s.clone());
            Ok(s)
        }

        pub fn order(&self, e: Entry, key: &Key) -> Stored {
            let env = Envelope::sign(&e.to_bytes(), key).to_string_compact();
            let id = chain::entry_id(env.as_bytes());
            let prev = self.entries.last().map(|s| chain::parse_chain(&s.chain).unwrap()).unwrap_or(chain::GENESIS);
            Stored {
                docket: e.docket.clone(),
                node: String::new(),
                seq: self.entries.len() as i64 + 1,
                id: chain::id_string(&id),
                chain: hex::encode(&chain::next(&prev, &id)),
                envelope: env,
            }
        }

        pub fn log(&self) -> String {
            format!("{}-0", self.prefix)
        }
    }

    pub const T0: &str = "2026-11-24T10:00:00.000Z";

    pub fn entry(log: &str, kind: &str, who: &str, data: Value) -> Entry {
        let mut e = Entry::new(log, kind, T0, Actor::new("person", who));
        e.data = data;
        e
    }

    /// A `key` entry: `handle` names `key`, which proves it holds it.
    pub fn key_entry(l: &Log, handle: &str, key: &Key, use_: &str, name: &str) -> Entry {
        let proof = B64.encode(key.sign(&key_message(&l.roster.id, handle, &key.keyid())));
        let mut data = json!({ "keyid": key.keyid(), "use": use_, "name": name, "proof": proof });
        if let Some(p) = key.pubkey_base64() {
            data["pub"] = json!(p);
        }
        entry(&l.log(), "key", handle, data)
    }

    pub fn create(jordan: &Key) -> Log {
        let mut l = Log::new("ACME");
        let wid = hex::encode(&[7u8; 16]);
        let mut data = json!({ "id": wid, "name": "Acme", "prefix": "ACME", "handle": "jordan", "key": jordan.keyid() });
        if let Some(p) = jordan.pubkey_base64() {
            data["pub"] = json!(p);
        }
        l.push(entry("ACME-0", "workspace", "jordan", data), jordan).unwrap();
        l
    }

    /// Invite `handle` (by `admin`), and join with `key` from the code (using ML-DSA-65 invite key by default).
    pub fn invite_and_join(l: &mut Log, admin: (&str, &Key), handle: &str, role: &str, key: &Key) -> Result<()> {
        let seed = keys::random32();
        let ik = Key::from_seed_with_alg("invite", crate::crypto::Algorithm::MlDsa65, &seed).unwrap();
        let log = l.log();
        let mut inv_data = json!({ "handle": handle, "role": role, "pub": ik.keyid(), "expires": "2026-11-25T10:00:00.000Z" });
        if let Some(p) = ik.pubkey_base64() {
            inv_data["pubkey"] = json!(p);
        }
        let inv = l.push(entry(&log, "invite", admin.0, inv_data), admin.1)?;
        let proof = B64.encode(ik.sign(&join_message(&l.roster.id, &inv.id, &key.keyid())));
        let mut data = json!({ "invite": inv.id, "handle": handle, "key": key.keyid(), "login": format!("{handle}@acme.dev"), "name": handle, "proof": proof });
        if let Some(p) = key.pubkey_base64() {
            data["pub"] = json!(p);
        }
        l.push(entry(&log, "join", handle, data), key)?;
        Ok(())
    }

    #[test]
    fn create_invite_join_and_issue_keys() {
        let jordan = Key::generate("owner");
        let sam = Key::generate("owner");
        let sam_hub = Key::generate("hub");
        let mut l = create(&jordan);
        invite_and_join(&mut l, ("jordan", &jordan), "sam", "member", &sam).unwrap();
        l.push(key_entry(&l, "sam", &sam_hub, "hub", "hub"), &sam).unwrap();
        let r = &l.roster;
        assert_eq!(r.prefix, "ACME");
        assert_eq!(r.members["jordan"].role, "admin");
        assert_eq!(r.members["sam"].role, "member");
        assert_eq!(r.members["sam"].login.as_deref(), Some("sam@acme.dev"));
        assert_eq!(r.active_key(&sam_hub.keyid()).map(|(m, k)| (m.handle.as_str(), k.use_.as_str())), Some(("sam", "hub")));
        assert!(r.member_by_key(&sam_hub.keyid()).is_none(), "a hub key isn't a member key");
        // Folding the log again gives the same roster.
        assert_eq!(&Roster::fold(&l.entries).unwrap(), r);
    }

    #[test]
    fn a_member_cant_invite_or_issue_keys_for_others() {
        let jordan = Key::generate("owner");
        let sam = Key::generate("owner");
        let mut l = create(&jordan);
        invite_and_join(&mut l, ("jordan", &jordan), "sam", "member", &sam).unwrap();
        let ik = Key::generate_ed25519("invite");
        let err =
            l.push(entry("ACME-0", "invite", "sam", json!({ "handle": "lee", "role": "member", "pub": ik.keyid(), "expires": "2026-11-25T10:00:00.000Z" })), &sam).unwrap_err();
        assert!(err.to_string().contains("isn't an admin"), "{err}");
        // Sam signs a key entry claiming to be Jordan.
        let k = Key::generate("hub");
        let err = l.push(key_entry(&l, "jordan", &k, "hub", "hub"), &sam).unwrap_err();
        assert!(err.to_string().contains("as themselves"), "{err}");
    }

    #[test]
    fn an_invite_can_only_admit_the_key_its_secret_signed_for() {
        let jordan = Key::generate("owner");
        let mut l = create(&jordan);
        let seed = keys::random32();
        let ik = Key::from_seed("invite", &seed).unwrap();
        let inv =
            l.push(entry("ACME-0", "invite", "jordan", json!({ "handle": "sam", "role": "member", "pub": ik.keyid(), "expires": "2026-11-25T10:00:00.000Z" })), &jordan).unwrap();
        let sam = Key::generate("owner");
        let proof = B64.encode(ik.sign(&join_message(&l.roster.id, &inv.id, &sam.keyid())));
        // A workspace hub that saw Sam's proof swaps in a key of its own.
        let thief = Key::generate("owner");
        let mut thief_data = json!({ "invite": inv.id, "handle": "sam", "key": thief.keyid(), "proof": proof.clone() });
        if let Some(p) = thief.pubkey_base64() {
            thief_data["pub"] = json!(p);
        }
        let err = l.push(entry("ACME-0", "join", "sam", thief_data), &thief).unwrap_err();
        assert!(err.to_string().contains("proof"), "{err}");
        // Sam's own join goes in, once.
        let mut sam_data = json!({ "invite": inv.id, "handle": "sam", "key": sam.keyid(), "proof": proof });
        if let Some(p) = sam.pubkey_base64() {
            sam_data["pub"] = json!(p);
        }
        l.push(entry("ACME-0", "join", "sam", sam_data), &sam).unwrap();
        let again = Key::generate("owner");
        let p2 = B64.encode(ik.sign(&join_message(&l.roster.id, &inv.id, &again.keyid())));
        let mut again_data = json!({ "invite": inv.id, "handle": "sam", "key": again.keyid(), "proof": p2 });
        if let Some(p) = again.pubkey_base64() {
            again_data["pub"] = json!(p);
        }
        let err = l.push(entry("ACME-0", "join", "sam", again_data), &again).unwrap_err();
        assert!(err.to_string().contains("used"), "{err}");
    }

    #[test]
    fn an_expired_invite_admits_nobody() {
        let jordan = Key::generate("owner");
        let mut l = create(&jordan);
        let ik = Key::generate_ed25519("invite");
        let inv =
            l.push(entry("ACME-0", "invite", "jordan", json!({ "handle": "sam", "role": "member", "pub": ik.keyid(), "expires": "2026-11-24T11:00:00.000Z" })), &jordan).unwrap();
        let sam = Key::generate("owner");
        let proof = B64.encode(ik.sign(&join_message(&l.roster.id, &inv.id, &sam.keyid())));
        let mut late_data = json!({ "invite": inv.id, "handle": "sam", "key": sam.keyid(), "proof": proof });
        if let Some(p) = sam.pubkey_base64() {
            late_data["pub"] = json!(p);
        }
        let mut late = entry("ACME-0", "join", "sam", late_data);
        late.at = "2026-11-24T12:00:00.000Z".into();
        let err = l.push(late, &sam).unwrap_err();
        assert!(err.to_string().contains("expired"), "{err}");
    }

    #[test]
    fn removal_stops_a_members_keys_and_the_last_admin_stays() {
        let jordan = Key::generate("owner");
        let sam = Key::generate("owner");
        let sam_hub = Key::generate("hub");
        let mut l = create(&jordan);
        invite_and_join(&mut l, ("jordan", &jordan), "sam", "member", &sam).unwrap();
        l.push(key_entry(&l, "sam", &sam_hub, "hub", "hub"), &sam).unwrap();
        let err = l.push(entry("ACME-0", "remove", "jordan", json!({ "handle": "jordan" })), &jordan).unwrap_err();
        assert!(err.to_string().contains("last admin"), "{err}");
        let err = l.push(entry("ACME-0", "role", "jordan", json!({ "handle": "jordan", "role": "member" })), &jordan).unwrap_err();
        assert!(err.to_string().contains("last admin"), "{err}");
        l.push(entry("ACME-0", "remove", "jordan", json!({ "handle": "sam", "reason": "left the team" })), &jordan).unwrap();
        assert!(l.roster.active_key(&sam_hub.keyid()).is_none());
        assert!(l.roster.any_key(&sam_hub.keyid()).is_some(), "what Sam signed before still has a key to check against");
        let k = Key::generate("agent");
        assert!(l.push(key_entry(&l, "sam", &k, "agent", "agent-codex@local"), &sam).is_err());
    }

    #[test]
    fn a_rewritten_or_reordered_log_doesnt_fold() {
        let jordan = Key::generate("owner");
        let sam = Key::generate("owner");
        let mut l = create(&jordan);
        invite_and_join(&mut l, ("jordan", &jordan), "sam", "member", &sam).unwrap();
        let mut swapped = l.entries.clone();
        swapped.swap(1, 2);
        assert!(Roster::fold(&swapped).is_err());
        let mut dropped = l.entries.clone();
        dropped.remove(1);
        assert!(Roster::fold(&dropped).is_err());
        // A workspace hub that slips in a key entry signed by its own key.
        let mut slipped = l.clone_entries();
        let rogue = Key::generate("owner");
        let e = key_entry(&l, "sam", &rogue, "hub", "hub");
        slipped.push(Log { entries: slipped.clone(), roster: Roster::default(), prefix: "ACME".into() }.order(e, &rogue));
        let err = Roster::fold(&slipped).unwrap_err();
        assert!(err.to_string().contains("active member"), "{err}");
    }

    impl Log {
        fn clone_entries(&self) -> Vec<Stored> {
            self.entries.clone()
        }
    }

    #[test]
    fn nobody_names_a_key_they_dont_hold() {
        let jordan = Key::generate("owner");
        let sam = Key::generate("owner");
        let jordans_agent = Key::generate("agent-codex@local");
        let mut l = create(&jordan);
        invite_and_join(&mut l, ("jordan", &jordan), "sam", "member", &sam).unwrap();
        // Sam saw Jordan's agent's key id somewhere and claims it, without its signature.
        let mut forged = key_entry(&l, "sam", &jordans_agent, "agent", "agent-codex@local");
        forged.data["proof"] = json!(B64.encode(sam.sign(&key_message(&l.roster.id, "sam", &jordans_agent.keyid()))));
        let err = l.push(forged, &sam).unwrap_err();
        assert!(err.to_string().contains("proof"), "{err}");
        l.push(key_entry(&l, "jordan", &jordans_agent, "agent", "agent-codex@local"), &jordan).unwrap();
    }

    #[test]
    fn an_entry_is_taken_once() {
        let jordan = Key::generate("owner");
        let sam = Key::generate("owner");
        let mut l = create(&jordan);
        invite_and_join(&mut l, ("jordan", &jordan), "sam", "member", &sam).unwrap();
        let up = l.push(entry("ACME-0", "role", "jordan", json!({ "handle": "sam", "role": "admin" })), &jordan).unwrap();
        l.push(entry("ACME-0", "role", "jordan", json!({ "handle": "sam", "role": "member" })), &jordan).unwrap();
        // The workspace hub orders the old promotion again.
        let mut again = l.order(Entry::new("ACME-0", "x", T0, Actor::new("person", "x")), &jordan);
        again.envelope = up.envelope.clone();
        let id = chain::entry_id(again.envelope.as_bytes());
        let prev = chain::parse_chain(&l.entries.last().unwrap().chain).unwrap();
        again.id = chain::id_string(&id);
        again.chain = hex::encode(&chain::next(&prev, &id));
        let err = l.roster.clone().admit(&again).unwrap_err();
        assert!(err.to_string().contains("already"), "{err}");
        assert_eq!(l.roster.members["sam"].role, "member");
    }

    #[test]
    fn a_removed_handle_invited_again_has_only_its_new_keys() {
        let jordan = Key::generate("owner");
        let sam = Key::generate("owner");
        let sam_hub = Key::generate("hub");
        let mut l = create(&jordan);
        invite_and_join(&mut l, ("jordan", &jordan), "sam", "member", &sam).unwrap();
        l.push(key_entry(&l, "sam", &sam_hub, "hub", "hub"), &sam).unwrap();
        let mut rm = entry("ACME-0", "remove", "jordan", json!({ "handle": "sam" }));
        rm.at = "2026-11-24T10:30:00.000Z".into();
        l.push(rm, &jordan).unwrap();
        let new_sam = Key::generate("owner");
        invite_and_join(&mut l, ("jordan", &jordan), "sam", "member", &new_sam).unwrap();
        assert!(l.roster.active_key(&new_sam.keyid()).is_some());
        assert!(l.roster.active_key(&sam_hub.keyid()).is_none(), "the old hub key stays revoked");
        assert!(l.roster.active_key(&sam.keyid()).is_none(), "the old member key stays revoked");
        // What the old keys signed before the removal still checks, as of then.
        assert!(l.roster.as_of("2026-11-24T10:10:00.000Z").active_key(&sam_hub.keyid()).is_some());
        assert!(l.roster.as_of("2026-11-24T10:40:00.000Z").active_key(&sam_hub.keyid()).is_none());
    }

    #[test]
    fn handles_and_prefixes() {
        assert!(handle_ok("sam") && handle_ok("p-r_1"));
        assert!(!handle_ok("Sam") && !handle_ok("1sam") && !handle_ok("") && !handle_ok("a/b") && !handle_ok("a@b"));
        assert!(!handle_ok("me") && !handle_ok("wheelhouse") && !handle_ok("hub"));
        assert!(prefix_ok("ACME") && prefix_ok("ENG2"));
        assert!(!prefix_ok("A") && !prefix_ok("acme") && !prefix_ok("2X") && !prefix_ok("ABCDEFGHIJK"));
    }

    /// S-173: Mixed legacy Ed25519 + ML-DSA-65 `ACME-0` member log:
    /// legacy Ed25519 creator, legacy Ed25519 invite (no `pubkey`), ML-DSA-65
    /// invite (with `pubkey` and tampered `pubkey` rejection), and member key
    /// upgrade (`use: "member"`) from Ed25519 -> ML-DSA-65 while preserving
    /// historical `as_of` verification.
    #[test]
    fn s173_mixed_ed25519_and_mldsa65_roster_invites_and_member_key_upgrade() {
        let jordan_ed = Key::generate_ed25519("owner");
        let sam_ed = Key::generate_ed25519("owner");
        let priya_pq = Key::generate("owner");
        assert!(jordan_ed.keyid().starts_with("ed25519:"));
        assert!(priya_pq.keyid().starts_with("mldsa65:"));

        // 1. Legacy Ed25519 creator creates workspace (no "pub" field).
        let mut l = create(&jordan_ed);

        // 2. Legacy Ed25519 invite (no "pubkey" field) admits legacy Ed25519 member sam.
        let t_exp = "2026-11-25T10:00:00.000Z";
        let legacy_inv_seed = keys::random32();
        let legacy_inv_key = Key::from_seed("invite", &legacy_inv_seed).unwrap();
        let inv1 = l.push(entry("ACME-0", "invite", "jordan", json!({ "handle": "sam", "role": "member", "pub": legacy_inv_key.keyid(), "expires": t_exp })), &jordan_ed).unwrap();
        let proof1 = B64.encode(legacy_inv_key.sign(&join_message(&l.roster.id, &inv1.id, &sam_ed.keyid())));
        l.push(
            entry("ACME-0", "join", "sam", json!({ "invite": inv1.id, "handle": "sam", "key": sam_ed.keyid(), "login": "sam@acme.com", "name": "Sam", "proof": proof1 })),
            &sam_ed,
        )
        .unwrap();
        assert!(l.roster.active_key(&sam_ed.keyid()).is_some());

        // 3. ML-DSA-65 invite with tampered pubkey is rejected; valid ML-DSA-65 invite admits ML-DSA-65 priya.
        let pq_inv_key = Key::generate("invite-pq");
        let wrong_pq_key = Key::generate("invite-other");
        let bad_inv = entry(
            "ACME-0",
            "invite",
            "jordan",
            json!({ "handle": "priya", "role": "member", "pub": pq_inv_key.keyid(), "pubkey": wrong_pq_key.pubkey_base64(), "expires": t_exp }),
        );
        assert!(l.push(bad_inv, &jordan_ed).is_err(), "tampered invite pubkey must be rejected");
        invite_and_join(&mut l, ("jordan", &jordan_ed), "priya", "member", &priya_pq).unwrap();
        assert!(l.roster.active_key(&priya_pq.keyid()).is_some());
        assert!(l.roster.active_key(&priya_pq.keyid()).unwrap().1.pubkey.is_some());

        // 4. Sam upgrades their member key from Ed25519 -> ML-DSA-65 via `key` with `use: "member"`.
        let sam_pq = Key::generate("owner-pq");
        let mut upgrade = key_entry(&l, "sam", &sam_pq, "member", "owner");
        upgrade.at = "2026-11-24T10:30:00.000Z".into();
        l.push(upgrade, &sam_ed).unwrap();

        assert_eq!(l.roster.members["sam"].key, sam_pq.keyid());
        assert!(l.roster.active_key(&sam_pq.keyid()).is_some());
        assert!(l.roster.active_key(&sam_ed.keyid()).is_none(), "retired Ed25519 member key is no longer active");

        // Historical as_of verification preserves pre-rotation Ed25519 entries and rejects post-rotation Ed25519 entries.
        assert!(l.roster.as_of("2026-11-24T10:15:00.000Z").active_key(&sam_ed.keyid()).is_some());
        assert!(l.roster.as_of("2026-11-24T10:35:00.000Z").active_key(&sam_ed.keyid()).is_none());

        // Sam can now register a new ML-DSA-65 hub key signed by their upgraded ML-DSA-65 member key; old Ed25519 key is refused.
        let sam_hub_pq = Key::generate("hub-pq");
        assert!(l.push(key_entry(&l, "sam", &sam_hub_pq, "hub", "hub"), &sam_ed).is_err(), "old Ed25519 member key cannot sign new entries");
        l.push(key_entry(&l, "sam", &sam_hub_pq, "hub", "hub"), &sam_pq).unwrap();
        assert!(l.roster.active_key(&sam_hub_pq.keyid()).is_some());
    }
}
