//! One PR's review state: rex-reviewer's ledger entry, kept field for field
//! so its ledger imports as it is, plus what Wheelhouse adds (pane blocks).

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// States a PR is never looked at again in (until it's reopened).
pub const FINISHED: [&str; 3] = ["merged", "closed", "cleaned"];

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Pr {
    pub repo: String,
    pub pr: i64,
    #[serde(default)]
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default)]
    pub round: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The head when last seen on GitHub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// When `head` last changed: a push mid-round waits until the head has
    /// held still a while (`settle_seconds`), so pushes minutes apart are
    /// followed once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_changed_at: Option<String>,
    /// The head the round in progress reviews.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round_head: Option<String>,
    /// The head of the last review posted or dismissed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_risk: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub implementation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_id: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub posted_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleaned_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additions: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletions: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_files: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared_round: Option<i64>,
    /// The primary reviewer's worktree; the checker works in it too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checker_pane: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checker_block: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checker_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checker_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checker_effort: Option<String>,
    #[serde(default, deserialize_with = "list", skip_serializing_if = "Vec::is_empty")]
    pub checker_threads: Vec<String>,
    /// How posting was set when the round's checker started: `ask`, `auto`
    /// or `rule`. Under a rule, the hub decides once the review is checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checker_post: Option<String>,
    /// What the hub decided under a rule, for one checked review:
    /// `{round, head, digest, auto, why}`, and `refused` if its post was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_decision: Option<Value>,
    #[serde(default, deserialize_with = "map")]
    pub reviewers: BTreeMap<String, Reviewer>,
    #[serde(default, deserialize_with = "list")]
    pub round_reviewers: Vec<String>,
    /// A push mid-round went to the checker alone (`on_push`): it reviews
    /// what's new since each reviewer's head, and checks the drafts there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checker_follows: bool,
    /// A checked review from before the head moved
    /// (`review.verified-<head>.json` in the round's folder), for the next
    /// checker to start from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_check: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewers_done: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewers_total: Option<i64>,
    #[serde(default, deserialize_with = "list", skip_serializing_if = "Vec::is_empty")]
    pub extra_worktrees: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_failed_epoch: Option<i64>,
    /// When the hub last read what the PR is for (its Linear issues and
    /// the docket's intent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrated_at: Option<String>,
    /// Execution engine for this PR: `"legacy"` or `"v2"` (§25.1, M4r1-S11).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// Resolved 40-hex commit SHA of the PR's base branch, for v2 workspaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_head: Option<String>,
    /// Current checker run ID (hex) for v2 rounds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checker_run: Option<String>,
    /// Latest proposed/active `review_post` effect ID (hex) for this round.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_effect: Option<String>,
    /// Latest proposed/active `comment_reply` effect IDs (hex) for this round.
    #[serde(default, deserialize_with = "list", skip_serializing_if = "Vec::is_empty")]
    pub reply_effects: Vec<String>,
    /// Prior checked review blob digest kept across a v2 checker-only refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_check_blob: Option<String>,
    /// Context input blobs prepared for this round (serialized `InputRef`s).
    #[serde(default, deserialize_with = "list", skip_serializing_if = "Vec::is_empty")]
    pub context_blobs: Vec<Value>,
    #[serde(default, deserialize_with = "list")]
    pub history: Vec<Value>,
    /// Fields this version doesn't know, kept as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Reviewer {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub agent: String,
    #[serde(default)]
    pub index: i64,
    #[serde(default)]
    pub primary: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<String>,
    /// The Rex block of its pane, while it's open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_round: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_seen: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The head this reviewer's draft is of, or will be once it finishes
    /// what it was last sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// Sent the commits up to this head (short) mid-round: it's done only
    /// when its status says `READY_TO_POST <this head>`, so a status it
    /// wrote before the message arrived doesn't count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awaits: Option<String>,
    /// Sent new commits mid-turn (a steer), from the head it was on then,
    /// until it's seen to take them up: an agent can end its turn without
    /// reading what was typed in (Codex did, on explorer#113), and then
    /// it's sent them again as its next task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steered_from: Option<String>,
    /// When opening its pane again, or sending it again a steer it dropped,
    /// to hand it new commits, last failed (epoch seconds): the next try
    /// waits a while.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reopen_failed_at: Option<i64>,
    /// Dispatched reviewer run ID (hex) for v2 rounds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    /// Admitted `draft` result version for this round.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_version: Option<u32>,
    /// Admitted `review.json` blob digest for this round.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_review: Option<String>,
    /// Admitted `report.md` blob digest for this round.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_report: Option<String>,
    /// Commit SHA covered by the admitted draft.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_head: Option<String>,
    /// Head SHA for which `Command::Refresh` was queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_sent_head: Option<String>,
    /// Head SHA for which the delta `Deliver` was sent after `Refreshed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_delivered_head: Option<String>,
    /// True when this reviewer's v2 run ended without an admitted draft (§26.6).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub missing_draft: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A list, also from Lua's `{}` for an empty one.
fn list<'de, D: Deserializer<'de>, T: serde::de::DeserializeOwned>(d: D) -> Result<Vec<T>, D::Error> {
    match Value::deserialize(d)? {
        Value::Array(a) => a.into_iter().map(|v| serde_json::from_value(v).map_err(serde::de::Error::custom)).collect(),
        _ => Ok(Vec::new()),
    }
}

/// A map, also from Lua's `[]`-looking empty table.
fn map<'de, D: Deserializer<'de>, T: serde::de::DeserializeOwned>(d: D) -> Result<BTreeMap<String, T>, D::Error> {
    match Value::deserialize(d)? {
        Value::Object(o) => o.into_iter().map(|(k, v)| serde_json::from_value(v).map(|v| (k, v)).map_err(serde::de::Error::custom)).collect(),
        _ => Ok(BTreeMap::new()),
    }
}

impl Pr {
    pub fn new(repo: &str, pr: i64) -> Self {
        Pr { repo: repo.to_string(), pr, state: "queued".into(), ..Default::default() }
    }

    /// `owner/name#n`: the PR's key everywhere in Wheelhouse.
    pub fn key(&self) -> String {
        format!("{}#{}", self.repo, self.pr)
    }

    /// `name#n`, as titles and items show it.
    pub fn short(&self) -> String {
        format!("{}#{}", self.repo.rsplit('/').next().unwrap_or(&self.repo), self.pr)
    }

    pub fn finished(&self) -> bool {
        FINISHED.contains(&self.state.as_str())
    }

    pub fn phase(&self) -> &str {
        self.phase.as_deref().unwrap_or("reviewer")
    }

    /// Resolve this PR's effective engine (§25.1, D8): explicit wins; missing
    /// is `"v2"`, except `"legacy"` when this hub's spawn runtime is Herdr.
    pub fn effective_engine(&self) -> &'static str {
        let herdr = crate::runtime::spawn_kind() == crate::runtime::Kind::Herdr;
        crate::control::store::effective_engine(self.engine.as_deref(), herdr)
    }

    /// True when this PR runs through the Fleet v2 dispatcher and publisher.
    pub fn is_v2(&self) -> bool {
        self.effective_engine() == crate::control::store::ENGINE_V2
    }

    /// The round's reviewers, primary first.
    pub fn round_reviewer_list(&self) -> Vec<Reviewer> {
        self.round_reviewers.iter().filter_map(|n| self.reviewers.get(n).cloned()).collect()
    }

    /// Every worktree this PR has used.
    pub fn worktrees(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut add = |w: &str| {
            if !w.is_empty() && !out.iter().any(|x| x == w) {
                out.push(w.to_string());
            }
        };
        if let Some(w) = &self.worktree {
            add(w);
        }
        for w in &self.extra_worktrees {
            add(w);
        }
        for r in self.reviewers.values() {
            if let Some(w) = &r.worktree {
                add(w);
            }
        }
        out
    }
}

/// `owner/name#n` → (`owner/name`, n).
pub fn parse_key(s: &str) -> Option<(String, i64)> {
    let (repo, n) = s.trim().rsplit_once('#')?;
    let n: i64 = n.parse().ok()?;
    (repo.contains('/') && n > 0).then(|| (repo.to_string(), n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_ledger_entry_round_trips_with_lua_empties_and_unknown_fields() {
        let v = json!({
            "repo": "acme/api", "pr": 12, "state": "posted", "round": 9,
            "history": {}, "round_reviewers": {}, "reviewers": [], "extra_worktrees": {},
            "review_id": 1234567890u64, "someday_field": { "x": 1 }
        });
        let pr: Pr = serde_json::from_value(v).unwrap();
        assert_eq!(pr.key(), "acme/api#12");
        assert_eq!(pr.short(), "api#12");
        assert!(pr.history.is_empty() && pr.reviewers.is_empty() && pr.round_reviewers.is_empty());
        let back = serde_json::to_value(&pr).unwrap();
        assert_eq!(back["someday_field"]["x"], 1);
        assert_eq!(back["review_id"], 1234567890u64);
        assert_eq!(parse_key("acme/api#12"), Some(("acme/api".into(), 12)));
        assert_eq!(parse_key("api#12"), None);
    }
}
