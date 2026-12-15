//! The effect ledger's types (docs/fleet-v2.md §25.3): every outward GitHub
//! write Review and Build make, its exact payload bytes and digest, its
//! states, approval basis, provider receipts, typed lookups, and the view
//! the owner API and change feed serve.

use serde::{Deserialize, Serialize};

use super::codes::ReasonCode;
use super::ids::{Digest, EffectId, GitOid, RunId};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectKind {
    Push,
    PrCreate,
    ReviewPost,
    CommentReply,
    IssueComment,
    ReviewersRequest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectState {
    Proposed,
    Authorized,
    Sending,
    Confirmed,
    Unknown,
    Denied,
    Invalidated,
    Failed,
}

impl EffectState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Confirmed | Self::Denied | Self::Invalidated | Self::Failed)
    }
}

/// Exactly what goes out: stored as a blob (`exec_effects.payload` is its digest),
/// its bytes `serde_json::to_vec(&payload)` (declaration order).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Payload {
    Push {
        repo: String,
        branch: String,
        new: GitOid,    // the tip to push
        bundle: Digest, // the ReturnBundle it comes from (§26.5): verified before sending
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease: Option<GitOid>, // the remote tip it must replace; none: the branch must not exist yet
        rewrite: bool,  // a rebase: `--force-with-lease=<ref>:<lease>`; else fast-forward only
    },
    /// One `POST repos/{repo}/pulls` (M4r1-B6): reviewers are their own `ReviewersRequest`.
    PrCreate {
        repo: String,
        base: String,
        branch: String,
        head: GitOid,
        title: String,
        body: Digest, // the body's blob: the exact text checked at the gate
        draft: bool,
    },
    ReviewPost {
        repo: String,
        pr: u64,
        head: GitOid,
        marker: String,            // `round=R head=SHA v=N` (M4r1-B3)
        review: serde_json::Value, // `post::render`'s payload, as rendered at proposal
    },
    CommentReply {
        repo: String,
        pr: u64,
        reply_to: u64,
        body: String, // body ends with the op_key's marker
    },
    IssueComment {
        repo: String,
        number: u64,
        body: String, // the same
    },
    /// `pr` is `{"from_parent": "pr_number"}` when its parent is the `pr_create` that opens the PR (r2-N2b).
    ReviewersRequest { repo: String, pr: PrRef, reviewers: Vec<String> },
}

impl Payload {
    /// The kind this payload carries.
    pub fn kind(&self) -> EffectKind {
        match self {
            Payload::Push { .. } => EffectKind::Push,
            Payload::PrCreate { .. } => EffectKind::PrCreate,
            Payload::ReviewPost { .. } => EffectKind::ReviewPost,
            Payload::CommentReply { .. } => EffectKind::CommentReply,
            Payload::IssueComment { .. } => EffectKind::IssueComment,
            Payload::ReviewersRequest { .. } => EffectKind::ReviewersRequest,
        }
    }

    /// The exact bytes stored as a blob and digested (§25.3): declaration order.
    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("Payload serializes to JSON")
    }

    /// `exec_effects.payload`: SHA-256 of [`Self::to_bytes`].
    pub fn digest(&self) -> Digest {
        Digest::of(&self.to_bytes())
    }

    /// Whether this payload refers to its parent's receipt through `ParentRef`.
    pub fn uses_parent_ref(&self) -> bool {
        matches!(self, Payload::ReviewersRequest { pr: PrRef::Parent(_), .. })
    }
}

/// A PR number, given or taken from the parent's receipt (r2-N2b).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PrRef {
    Number(u64),
    Parent(ParentRef),
}

/// A field of the parent effect's Confirmed receipt, resolved by the publisher at send time (r2-N2b).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParentRef {
    pub from_parent: ParentField,
}

impl ParentRef {
    /// Whether `kind` with parent `parent_kind` may use `ParentRef` (r2-N2b):
    /// only `reviewers_request` under a `pr_create` parent.
    pub fn allowed(kind: EffectKind, parent_kind: Option<EffectKind>) -> bool {
        kind == EffectKind::ReviewersRequest && parent_kind == Some(EffectKind::PrCreate)
    }

    /// Resolve this reference against the parent effect's Confirmed receipt.
    pub fn resolve(self, parent_receipt: &ProviderReceipt) -> Option<u64> {
        match (self.from_parent, parent_receipt) {
            (ParentField::PrNumber, ProviderReceipt::Pr { number, .. }) => Some(*number),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParentField {
    PrNumber, // the parent's `ProviderReceipt::Pr.number`
}

/// Why it may be sent: an owner's approval on the record, or a standing order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Basis {
    pub kind: BasisKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>, // the `approval` entry's id (`sha256:…`), for `approval`
    pub detail: String, // "post = auto in review.lua", "rule allowed it: low risk, 0 blocking", "you approved the push"
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BasisKind {
    Approval,
    Policy,
    Rule,
}

/// What the provider said it did.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderReceipt {
    Pushed {
        branch: String,
        sha: GitOid,
    },
    /// `reused`: the PR existed before this effect's first send (M4r1-S20).
    Pr {
        number: u64,
        url: String,
        reused: bool,
    },
    Review {
        id: u64,
        url: String,
        state: String,
    },
    Comment {
        id: u64,
        url: String,
    },
    Requested {
        reviewers: Vec<String>,
    },
}

/// What one lookup found (M4r1-B2). Never an `Option`: a lookup that failed is not absence.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "found", rename_all = "snake_case")]
pub enum Lookup {
    Found { receipt: ProviderReceipt },
    Absent,
    Failed { why: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EffectView {
    pub effect: EffectId,
    pub op_key: String,
    pub kind: EffectKind,
    pub controller: String, // `review` | `build` | `owner`
    pub docket: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunId>,
    pub repo: String,
    pub target: String, // display: `acme/api#61`, `acme/api refs/heads/wh/D-40`
    pub payload: Digest,
    pub state: EffectState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis: Option<Basis>,
    pub sends: u32, // sends that may have reached GitHub; deferrals don't count (M4r1-S8)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<ProviderReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ReasonCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>, // GitHub's words, or the owner's text on E12
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<String>, // E12's `by` (M4r1-S17)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<EffectId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handled_at: Option<String>, // its controller's hook ran (M4r1-S1)
    pub revision: u64,
    pub permitted: Vec<String>, // `authorize`, `deny`, `resolve`, `lookup`, `retry`
    pub created_at: String,
    pub updated_at: String,
}

pub const MAX_SENDS: u32 = 3; // E10: sends after a proved absence, then the owner decides
pub const ABSENCE_AFTER_MS: u64 = 120_000; // M4r1-B2: an Absent counts only from a lookup started this long after `sent_at`
pub const ABSENCE_GAP_MS: u64 = 60_000; // M4r1-B2: review and comment kinds need two Absent reads this far apart

/// The HTML comment marker for `comment_reply` and `issue_comment` (§25.3, M4r1-B3):
/// `<!-- wh-effect <first 16 hex of sha256(op_key)> -->`.
pub fn effect_marker(op_key: &str) -> String {
    format!("<!-- wh-effect {} -->", &Digest::of(op_key.as_bytes()).hex()[..16])
}

/// The HTML comment marker for `review_post` (§25.3, M4r1-B3):
/// `<!-- pr-review round=R head=SHA v=N -->`.
pub fn review_marker(round: u32, head: &GitOid, version: u32) -> String {
    format!("<!-- pr-review round={round} head={head} v={version} -->")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_states_match_section_25_3() {
        use EffectState::*;
        for s in [Confirmed, Denied, Invalidated, Failed] {
            assert!(s.is_terminal(), "{s:?}");
        }
        for s in [Proposed, Authorized, Sending, Unknown] {
            assert!(!s.is_terminal(), "{s:?}");
        }
    }

    #[test]
    fn parent_ref_is_only_allowed_for_reviewers_request_under_pr_create() {
        let all = [EffectKind::Push, EffectKind::PrCreate, EffectKind::ReviewPost, EffectKind::CommentReply, EffectKind::IssueComment, EffectKind::ReviewersRequest];
        for kind in all {
            assert!(!ParentRef::allowed(kind, None), "{kind:?} with no parent");
            for parent in all {
                let want = kind == EffectKind::ReviewersRequest && parent == EffectKind::PrCreate;
                assert_eq!(ParentRef::allowed(kind, Some(parent)), want, "{kind:?} under {parent:?}");
            }
        }
        let r = ParentRef { from_parent: ParentField::PrNumber };
        assert_eq!(r.resolve(&ProviderReceipt::Pr { number: 88, url: "https://github.com/acme/api/pull/88".into(), reused: false }), Some(88));
        assert_eq!(r.resolve(&ProviderReceipt::Requested { reviewers: vec!["dana".into()] }), None);
    }

    #[test]
    fn markers_match_op_key_rules() {
        assert_eq!(effect_marker("review:acme/api#61:r2:reply:9001:v1"), "<!-- wh-effect f0afabbd8eb6f08e -->");
        assert_eq!(effect_marker("review:acme/api#61:r2:reply:9001:v2"), "<!-- wh-effect 0cea115ed59e637e -->");
        let head = GitOid::parse("2222222222222222222222222222222222222222").unwrap();
        assert_eq!(review_marker(2, &head, 1), "<!-- pr-review round=2 head=2222222222222222222222222222222222222222 v=1 -->");
    }

    #[test]
    fn lookup_is_strictly_tagged() {
        assert_eq!(serde_json::to_string(&Lookup::Absent).unwrap(), r#"{"found":"absent"}"#);
        assert_eq!(serde_json::to_string(&Lookup::Failed { why: "HTTP 502".into() }).unwrap(), r#"{"found":"failed","why":"HTTP 502"}"#);
        let found = Lookup::Found { receipt: ProviderReceipt::Comment { id: 9002, url: "https://github.com/acme/api/pull/61#discussion_r9002".into() } };
        let back: Lookup = serde_json::from_str(&serde_json::to_string(&found).unwrap()).unwrap();
        assert_eq!(back, found);
    }
}
