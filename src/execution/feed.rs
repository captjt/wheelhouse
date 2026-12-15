//! The change feed's types (docs/fleet-v2.md §21.2): a snapshot's pages, a
//! changes page, and the cursor and subject they name. The feed orders a
//! subject's changes by the change row's `seq`, never by the object's
//! revision (M3r1-B1).

use serde::{Deserialize, Serialize};

use super::ids::{EffectId, ProviderId, RunId, WorkerId};

/// Opaque to clients: `c1.<epoch: 16 hex>.<seq: decimal>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Cursor(pub String);

impl Cursor {
    /// The cursor at `seq` in `epoch` (meta `exec.changes_epoch`, 16 hex).
    pub fn at(epoch: &str, seq: u64) -> Cursor {
        Cursor(format!("c1.{epoch}.{seq}"))
    }

    /// Its epoch and seq; none when it isn't one this build writes (a 400).
    pub fn parts(&self) -> Option<(&str, u64)> {
        let rest = self.0.strip_prefix("c1.")?;
        let (epoch, seq) = rest.split_once('.')?;
        let hex = epoch.len() == 16 && epoch.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        let digits = !seq.is_empty() && seq.bytes().all(|b| b.is_ascii_digit()) && (seq == "0" || !seq.starts_with('0'));
        if !hex || !digits {
            return None;
        }
        Some((epoch, seq.parse().ok()?))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Subject {
    Run {
        run: RunId,
    },
    Worker {
        worker: WorkerId,
    },
    Provider {
        provider: ProviderId,
    },
    Pool {
        pool: String,
    },
    Docket {
        docket: String,
    },
    Effect {
        effect: EffectId,
    },
    Lineage {
        lineage: String,
    },
    /// A subject this client doesn't know (a newer server's): skipped, never an error.
    #[serde(other)]
    Other,
}

impl Subject {
    /// `exec_changes.subject` (§21.7): `run:<id>`, `worker:<id>`,
    /// `provider:<id>`, `pool:<name>`, `docket:<D-n>`, `effect:<id>`,
    /// `lineage:<name>`. None for `Other`.
    pub fn key(&self) -> Option<String> {
        Some(match self {
            Subject::Run { run } => format!("run:{run}"),
            Subject::Worker { worker } => format!("worker:{worker}"),
            Subject::Provider { provider } => format!("provider:{provider}"),
            Subject::Pool { pool } => format!("pool:{pool}"),
            Subject::Docket { docket } => format!("docket:{docket}"),
            Subject::Effect { effect } => format!("effect:{effect}"),
            Subject::Lineage { lineage } => format!("lineage:{lineage}"),
            Subject::Other => return None,
        })
    }

    /// The subject an `exec_changes.subject` names; `Other` for a kind this
    /// build doesn't serve, none when it isn't a subject at all.
    pub fn from_key(key: &str) -> Option<Subject> {
        let (kind, id) = key.split_once(':')?;
        if id.is_empty() {
            return None;
        }
        Some(match kind {
            "run" => Subject::Run { run: RunId::parse(id).ok()? },
            "worker" => Subject::Worker { worker: WorkerId::parse(id).ok()? },
            "provider" => Subject::Provider { provider: ProviderId::parse(id).ok()? },
            "pool" => Subject::Pool { pool: id.to_string() },
            "docket" => Subject::Docket { docket: id.to_string() },
            "effect" => Subject::Effect { effect: EffectId::parse(id).ok()? },
            "lineage" => Subject::Lineage { lineage: id.to_string() },
            _ => Subject::Other,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeOp {
    Upsert,
    Remove,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Change {
    /// What orders it (M3r1-B1): its row in exec_changes; in a snapshot page,
    /// the snapshot's cursor seq, so any later change replaces it.
    pub seq: u64,
    pub subject: Subject,
    pub op: ChangeOp,
    pub revision: u64, // the object's own revision, as served: for display and commands, never for ordering
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<serde_json::Value>, // none for a removal
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SnapshotPage {
    pub cursor: Cursor, // the same on every page of one snapshot: where its changes start
    pub items: Vec<Change>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<String>, // the next page's token; none on the last
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChangesPage {
    pub changes: Vec<Change>,
    pub next: Cursor,
    pub more: bool, // more rows past `next`: ask again at once
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_is_its_epoch_and_seq() {
        let c = Cursor::at("3f9a2c4e5b6d7081", 1342);
        assert_eq!(c.0, "c1.3f9a2c4e5b6d7081.1342");
        assert_eq!(c.parts(), Some(("3f9a2c4e5b6d7081", 1342)));
        for bad in [
            "", "c1", "c1.3f9a2c4e5b6d7081", "c2.3f9a2c4e5b6d7081.1", "c1.3F9A2C4E5B6D7081.1", "c1.3f9a.1", "c1.3f9a2c4e5b6d7081.-1", "c1.3f9a2c4e5b6d7081.01",
            "c1.3f9a2c4e5b6d7081.x",
        ] {
            assert_eq!(Cursor(bad.into()).parts(), None, "{bad:?}");
        }
        assert_eq!(Cursor("c1.0000000000000000.0".into()).parts(), Some(("0000000000000000", 0)));
    }

    #[test]
    fn a_subject_is_its_key() {
        let run = RunId::parse("d3a8b6676c7f581c469403bd19b45747").unwrap();
        let effect = EffectId::parse("5ff69b3ad5bb7e468bc7b922752f60d2").unwrap();
        for s in [
            Subject::Run { run },
            Subject::Pool { pool: "mac".into() },
            Subject::Docket { docket: "D-12".into() },
            Subject::Effect { effect },
            Subject::Lineage { lineage: "build:D-40".into() },
        ] {
            assert_eq!(Subject::from_key(&s.key().unwrap()), Some(s));
        }
        assert_eq!(Subject::from_key("effect:nope"), None);
        assert_eq!(Subject::from_key("future:abc"), Some(Subject::Other));
        assert_eq!(Subject::from_key("run:nope"), None);
        assert_eq!(Subject::from_key("docket:"), None);
        assert_eq!(Subject::Other.key(), None);
        // A newer server's subject decodes as Other.
        let s: Subject = serde_json::from_str(r#"{"kind":"future","future":"x"}"#).unwrap();
        assert_eq!(s, Subject::Other);
    }
}
