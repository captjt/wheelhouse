//! Publisher-owned GitHub lookups and absence rules (docs/fleet-v2.md §25.5,
//! M4r1-B2, r1-S4, r1-S10).
//!
//! Every lookup returns a typed [`Lookup`] (`Found`, `Absent`, `Failed`). A
//! failed lookup is never absence. Whenever `sent_at` is set (after E5 or after
//! an E13 restore, r1-S10), absence requires at least `ABSENCE_AFTER_MS` (2 min)
//! after `sent_at`, and two `Absent` reads at least `ABSENCE_GAP_MS` (60 s)
//! apart for `review_post`, `comment_reply`, and `issue_comment`.
//! `reviewers_request` is absent by rule at once.

use std::path::Path;

use serde_json::Value;

use super::{Credential, HttpResponse, ProviderError};
use crate::execution::codes::ReasonCode;
use crate::execution::effect::{ABSENCE_AFTER_MS, ABSENCE_GAP_MS, EffectKind, Lookup, Payload, ProviderReceipt, effect_marker};
use crate::execution::ids::GitOid;

/// Lookup retry backoff schedule on failed lookups (§25.4):
/// 1 min, 2 min, 5 min, 10 min, then every 30 min.
pub const FAILED_LOOKUP_BACKOFF_MS: [u64; 5] = [60_000, 120_000, 300_000, 600_000, 1_800_000];

/// Maximum pages fetched before treating a paginated list as truncated (Failed, never Absent).
const MAX_LIST_PAGES: usize = 100;

/// Backoff duration (ms) for the `failures`-th consecutive failed lookup (1-based).
pub fn failed_lookup_backoff_ms(failures: u32) -> u64 {
    let idx = failures.saturating_sub(1) as usize;
    FAILED_LOOKUP_BACKOFF_MS[idx.min(FAILED_LOOKUP_BACKOFF_MS.len() - 1)]
}

/// Whether `kind` requires two `Absent` reads `ABSENCE_GAP_MS` apart after
/// `ABSENCE_AFTER_MS` (§25.5, M4r1-B2).
pub fn needs_two_reads(kind: EffectKind) -> bool {
    matches!(kind, EffectKind::ReviewPost | EffectKind::CommentReply | EffectKind::IssueComment)
}

/// Result of evaluating §25.5's absence proof rules on one `Absent` read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AbsenceVerdict {
    /// Absence is proved (ready for E5 / E10 / E10p / E11 / `absence_proved_at`).
    Proved,
    /// Too early (either < 2 min after `sent_at` or < 60 s after first `absent_at`).
    WaitUntil(String),
    /// First `Absent` read after 2 min for a two-read kind: persist `absent_at`
    /// (raising `revision`) and wait until `next_at` (+60 s).
    RecordFirstAbsent { absent_at: String, next_at: String },
    /// An unparseable timestamp was encountered; fail closed (never treat as proved).
    InvalidTimestamp(String),
}

/// Add `ms` milliseconds to an RFC 3339 timestamp string.
pub fn add_ms(ts: &str, ms: u64) -> String {
    let Some(dt) = crate::time::parse(ts) else {
        return ts.to_string();
    };
    let unix_ms = (dt.unix_timestamp_nanos() / 1_000_000) as i64 + ms as i64;
    crate::time::from_unix_ms(unix_ms).unwrap_or_else(|| ts.to_string())
}

/// Difference in milliseconds (`b - a`), or `None` if either timestamp fails to parse.
pub fn diff_ms(a: &str, b: &str) -> Option<i64> {
    let (ta, tb) = (crate::time::parse(a)?, crate::time::parse(b)?);
    Some((tb - ta).whole_milliseconds() as i64)
}

/// RFC 3986 percent-encoding for a query parameter value.
pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Evaluate §25.5's absence rule for a lookup that returned `Lookup::Absent`
/// starting at `started_at`.
///
/// Whenever `sent_at` is set (after E5 or after an E13 restore, r1-S10),
/// absence requires at least 2 min after `sent_at` and two reads 60 s apart for
/// two-read kinds. Unparseable timestamps always fail closed.
pub fn evaluate_absence(kind: EffectKind, sent_at: Option<&str>, absent_at: Option<&str>, started_at: &str) -> AbsenceVerdict {
    // ReviewersRequest is absent by rule at once: no 2 min wait, no second read.
    if kind == EffectKind::ReviewersRequest {
        return AbsenceVerdict::Proved;
    }
    // Never sent and not restored (or E10 cleared sent_at after proved absence):
    // one Absent counts at once.
    let Some(sent) = sent_at else {
        return AbsenceVerdict::Proved;
    };
    let Some(elapsed) = diff_ms(sent, started_at) else {
        return AbsenceVerdict::InvalidTimestamp(format!("cannot parse sent_at {sent:?} or started_at {started_at:?}"));
    };
    if elapsed < ABSENCE_AFTER_MS as i64 {
        return AbsenceVerdict::WaitUntil(add_ms(sent, ABSENCE_AFTER_MS));
    }
    if needs_two_reads(kind) {
        match absent_at {
            None => AbsenceVerdict::RecordFirstAbsent { absent_at: started_at.to_string(), next_at: add_ms(started_at, ABSENCE_GAP_MS) },
            Some(first) => {
                // Defense in depth (r2-N-B1): refuse any `absent_at` earlier than `sent_at + ABSENCE_AFTER_MS`.
                let Some(first_after_sent) = diff_ms(sent, first) else {
                    return AbsenceVerdict::InvalidTimestamp(format!("cannot parse sent_at {sent:?} or absent_at {first:?}"));
                };
                if first_after_sent < ABSENCE_AFTER_MS as i64 {
                    return AbsenceVerdict::RecordFirstAbsent { absent_at: started_at.to_string(), next_at: add_ms(started_at, ABSENCE_GAP_MS) };
                }
                let Some(gap) = diff_ms(first, started_at) else {
                    return AbsenceVerdict::InvalidTimestamp(format!("cannot parse absent_at {first:?} or started_at {started_at:?}"));
                };
                if gap < ABSENCE_GAP_MS as i64 { AbsenceVerdict::WaitUntil(add_ms(first, ABSENCE_GAP_MS)) } else { AbsenceVerdict::Proved }
            }
        }
    } else {
        // Push and PrCreate need one Absent read >= 2 min after sent_at.
        AbsenceVerdict::Proved
    }
}

/// Result of one full lookup + precondition check (§25.5).
#[derive(Clone, Debug, PartialEq)]
pub struct CheckOutcome {
    pub lookup: Lookup,
    /// When `lookup` is `Lookup::Absent`, whether the effect's preconditions
    /// still hold (`Ok(())`) or are broken (`Err(reason)` for E5i / E11).
    pub precondition: std::result::Result<(), ReasonCode>,
}

/// Perform the §25.5 lookup and precondition check for an effect.
/// `found_before_first_send` is true only for preflight lookups before the
/// effect's first send (never for E9 or E13 restored rows).
pub async fn check(cred: &dyn Credential, payload: &Payload, op_key: &str, found_before_first_send: bool, resolved_pr: Option<u64>, clone_dir: Option<&Path>) -> CheckOutcome {
    match payload {
        Payload::Push { repo, branch, new, lease, .. } => check_push(cred, repo, branch, new, lease.as_ref(), clone_dir).await,
        Payload::PrCreate { repo, branch, head, .. } => check_pr_create(cred, repo, branch, head, found_before_first_send, clone_dir).await,
        Payload::ReviewPost { repo, pr, head, marker, .. } => check_review_post(cred, repo, *pr, head, marker).await,
        Payload::CommentReply { repo, pr, reply_to, .. } => check_comment_reply(cred, repo, *pr, *reply_to, op_key).await,
        Payload::IssueComment { repo, number, .. } => check_issue_comment(cred, repo, *number, op_key).await,
        Payload::ReviewersRequest { repo, pr, .. } => {
            let num = match (resolved_pr, pr) {
                (Some(n), _) => n,
                (None, crate::execution::effect::PrRef::Number(n)) => *n,
                (None, crate::execution::effect::PrRef::Parent(_)) => {
                    return CheckOutcome { lookup: Lookup::Failed { why: "parent PR number not resolved".into() }, precondition: Ok(()) };
                }
            };
            check_reviewers_request(cred, repo, num).await
        }
    }
}

/// `push`: `git ls-remote <url> refs/heads/<branch>` (§25.5).
async fn check_push(cred: &dyn Credential, repo: &str, branch: &str, new: &GitOid, lease: Option<&GitOid>, clone_dir: Option<&Path>) -> CheckOutcome {
    let Some(dir) = clone_dir else {
        return CheckOutcome { lookup: Lookup::Failed { why: format!("no publisher bare clone path for {repo}") }, precondition: Ok(()) };
    };
    match cred.ls_remote(dir, repo, branch).await {
        Err(e) => CheckOutcome { lookup: Lookup::Failed { why: e.to_string() }, precondition: Ok(()) },
        Ok(Some(tip)) if &tip == new => {
            CheckOutcome { lookup: Lookup::Found { receipt: ProviderReceipt::Pushed { branch: branch.to_string(), sha: new.clone() } }, precondition: Ok(()) }
        }
        Ok(tip) if tip.as_ref() == lease => CheckOutcome { lookup: Lookup::Absent, precondition: Ok(()) },
        Ok(_) => CheckOutcome { lookup: Lookup::Absent, precondition: Err(ReasonCode::BranchMoved) },
    }
}

/// `pr_create`: `GET repos/{r}/pulls?head={owner}:{branch}&state=all` paginated (§25.5, M4r1-S20).
/// Found: any PR in any state whose `head.sha == head`. `reused` is `found_before_first_send`.
pub async fn check_pr_create(cred: &dyn Credential, repo: &str, branch: &str, head: &GitOid, found_before_first_send: bool, clone_dir: Option<&Path>) -> CheckOutcome {
    let owner = repo.split('/').next().unwrap_or("");
    let head_q = url_encode(&format!("{owner}:{branch}"));
    let path = format!("repos/{repo}/pulls?head={head_q}&state=all");
    let items = match fetch_paginated_list(cred, &path).await {
        Ok(v) => v,
        Err(why) => return CheckOutcome { lookup: Lookup::Failed { why }, precondition: Ok(()) },
    };
    for pr in &items {
        let sha = pr.pointer("/head/sha").and_then(Value::as_str).unwrap_or("");
        if sha.eq_ignore_ascii_case(head.as_str())
            && let Some(number) = pr.get("number").and_then(Value::as_u64)
        {
            let url =
                pr.get("html_url").or_else(|| pr.get("url")).and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| format!("https://github.com/{repo}/pull/{number}"));
            return CheckOutcome { lookup: Lookup::Found { receipt: ProviderReceipt::Pr { number, url, reused: found_before_first_send } }, precondition: Ok(()) };
        }
    }
    // Absent: precondition is that the branch's remote tip is `head` (§25.5).
    if let Some(dir) = clone_dir {
        match cred.ls_remote(dir, repo, branch).await {
            Ok(Some(tip)) if &tip == head => CheckOutcome { lookup: Lookup::Absent, precondition: Ok(()) },
            Ok(_) => CheckOutcome { lookup: Lookup::Absent, precondition: Err(ReasonCode::BranchMoved) },
            Err(e) => CheckOutcome { lookup: Lookup::Failed { why: e.to_string() }, precondition: Ok(()) },
        }
    } else {
        CheckOutcome { lookup: Lookup::Absent, precondition: Ok(()) }
    }
}

/// `review_post`: `GET repos/{r}/pulls/{pr}/reviews`, paginated (§25.5).
async fn check_review_post(cred: &dyn Credential, repo: &str, pr: u64, head: &GitOid, marker: &str) -> CheckOutcome {
    let login = match cred.login().await {
        Ok(l) => l,
        Err(e) => return CheckOutcome { lookup: Lookup::Failed { why: e.to_string() }, precondition: Ok(()) },
    };
    let path = format!("repos/{repo}/pulls/{pr}/reviews");
    let reviews = match fetch_paginated_list(cred, &path).await {
        Ok(v) => v,
        Err(why) => return CheckOutcome { lookup: Lookup::Failed { why }, precondition: Ok(()) },
    };
    let tag = format!("<!-- pr-review {marker} -->");
    for r in &reviews {
        let user = r.pointer("/user/login").and_then(Value::as_str).unwrap_or("");
        let body = r.get("body").and_then(Value::as_str).unwrap_or("");
        if user.eq_ignore_ascii_case(&login)
            && body.contains(&tag)
            && let Some(id) = r.get("id").and_then(Value::as_u64)
        {
            let url = r.get("html_url").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| format!("https://github.com/{repo}/pull/{pr}#pullrequestreview-{id}"));
            let state = r.get("state").and_then(Value::as_str).unwrap_or("COMMENTED").to_string();
            return CheckOutcome { lookup: Lookup::Found { receipt: ProviderReceipt::Review { id, url, state } }, precondition: Ok(()) };
        }
    }
    // Absent: precondition is PR open at `head`.
    match fetch_pr_state_and_head(cred, repo, pr).await {
        Err(why) => CheckOutcome { lookup: Lookup::Failed { why }, precondition: Ok(()) },
        Ok((state, live_head)) => {
            if !state.eq_ignore_ascii_case("open") {
                CheckOutcome { lookup: Lookup::Absent, precondition: Err(ReasonCode::PrClosed) }
            } else if !live_head.eq_ignore_ascii_case(head.as_str()) {
                CheckOutcome { lookup: Lookup::Absent, precondition: Err(ReasonCode::HeadMoved) }
            } else {
                CheckOutcome { lookup: Lookup::Absent, precondition: Ok(()) }
            }
        }
    }
}

/// `comment_reply`: `GET repos/{r}/pulls/{pr}/comments`, paginated (§25.5, M4r1-B2).
async fn check_comment_reply(cred: &dyn Credential, repo: &str, pr: u64, reply_to: u64, op_key: &str) -> CheckOutcome {
    let login = match cred.login().await {
        Ok(l) => l,
        Err(e) => return CheckOutcome { lookup: Lookup::Failed { why: e.to_string() }, precondition: Ok(()) },
    };
    let path = format!("repos/{repo}/pulls/{pr}/comments");
    let comments = match fetch_paginated_list(cred, &path).await {
        Ok(v) => v,
        Err(why) => return CheckOutcome { lookup: Lookup::Failed { why }, precondition: Ok(()) },
    };
    let tag = effect_marker(op_key);
    let mut parent_exists = false;
    for c in &comments {
        let id = c.get("id").and_then(Value::as_u64);
        if id == Some(reply_to) {
            parent_exists = true;
        }
        let user = c.pointer("/user/login").and_then(Value::as_str).unwrap_or("");
        let body = c.get("body").and_then(Value::as_str).unwrap_or("");
        let in_reply_to = c.get("in_reply_to_id").and_then(Value::as_u64);
        if user.eq_ignore_ascii_case(&login)
            && in_reply_to == Some(reply_to)
            && body.contains(&tag)
            && let Some(cid) = id
        {
            let url = c.get("html_url").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| format!("https://github.com/{repo}/pull/{pr}#discussion_r{cid}"));
            return CheckOutcome { lookup: Lookup::Found { receipt: ProviderReceipt::Comment { id: cid, url } }, precondition: Ok(()) };
        }
    }
    // Absent: precondition is PR open and the comment being replied to exists (§25.5).
    match fetch_pr_state_and_head(cred, repo, pr).await {
        Err(why) => CheckOutcome { lookup: Lookup::Failed { why }, precondition: Ok(()) },
        Ok((state, _)) => {
            if !state.eq_ignore_ascii_case("open") {
                CheckOutcome { lookup: Lookup::Absent, precondition: Err(ReasonCode::PrClosed) }
            } else if !parent_exists {
                CheckOutcome { lookup: Lookup::Absent, precondition: Err(ReasonCode::InvalidInput) }
            } else {
                CheckOutcome { lookup: Lookup::Absent, precondition: Ok(()) }
            }
        }
    }
}

/// `issue_comment`: `GET repos/{r}/issues/{n}/comments`, paginated (§25.5).
async fn check_issue_comment(cred: &dyn Credential, repo: &str, number: u64, op_key: &str) -> CheckOutcome {
    let login = match cred.login().await {
        Ok(l) => l,
        Err(e) => return CheckOutcome { lookup: Lookup::Failed { why: e.to_string() }, precondition: Ok(()) },
    };
    let path = format!("repos/{repo}/issues/{number}/comments");
    let comments = match fetch_paginated_list(cred, &path).await {
        Ok(v) => v,
        Err(why) => return CheckOutcome { lookup: Lookup::Failed { why }, precondition: Ok(()) },
    };
    let tag = effect_marker(op_key);
    for c in &comments {
        let user = c.pointer("/user/login").and_then(Value::as_str).unwrap_or("");
        let body = c.get("body").and_then(Value::as_str).unwrap_or("");
        if user.eq_ignore_ascii_case(&login)
            && body.contains(&tag)
            && let Some(cid) = c.get("id").and_then(Value::as_u64)
        {
            let url = c.get("html_url").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| format!("https://github.com/{repo}/pull/{number}#issuecomment-{cid}"));
            return CheckOutcome { lookup: Lookup::Found { receipt: ProviderReceipt::Comment { id: cid, url } }, precondition: Ok(()) };
        }
    }
    match fetch_issue_state(cred, repo, number).await {
        Err(why) => CheckOutcome { lookup: Lookup::Failed { why }, precondition: Ok(()) },
        Ok(state) if !state.eq_ignore_ascii_case("open") => CheckOutcome { lookup: Lookup::Absent, precondition: Err(ReasonCode::PrClosed) },
        Ok(_) => CheckOutcome { lookup: Lookup::Absent, precondition: Ok(()) },
    }
}

/// `reviewers_request`: absent by rule at once; precondition is that the PR is open (§25.5).
async fn check_reviewers_request(cred: &dyn Credential, repo: &str, pr: u64) -> CheckOutcome {
    match fetch_pr_state_and_head(cred, repo, pr).await {
        Err(why) => CheckOutcome { lookup: Lookup::Failed { why }, precondition: Ok(()) },
        Ok((state, _)) if !state.eq_ignore_ascii_case("open") => CheckOutcome { lookup: Lookup::Absent, precondition: Err(ReasonCode::PrClosed) },
        Ok(_) => CheckOutcome { lookup: Lookup::Absent, precondition: Ok(()) },
    }
}

/// Fetch a paginated JSON array endpoint with `per_page=100`, following
/// `Link: <...>; rel="next"`. A list truncated at `MAX_LIST_PAGES` fails closed
/// (`Err`, producing `Lookup::Failed`, never `Lookup::Absent`).
async fn fetch_paginated_list(cred: &dyn Credential, initial_path: &str) -> std::result::Result<Vec<Value>, String> {
    let mut path = if initial_path.contains("per_page=") {
        initial_path.to_string()
    } else if initial_path.contains('?') {
        format!("{initial_path}&per_page=100")
    } else {
        format!("{initial_path}?per_page=100")
    };
    let mut out = Vec::new();
    for _ in 0..MAX_LIST_PAGES {
        let resp = api_ok(cred.api("GET", &path, None).await)?;
        let items: Vec<Value> = serde_json::from_str(&resp.body).map_err(|e| format!("invalid JSON list from {path}: {e}"))?;
        out.extend(items);
        match next_link(&resp) {
            Some(next) => path = next,
            None => return Ok(out),
        }
    }
    Err(format!("paginated list exceeded {MAX_LIST_PAGES} pages (truncated)"))
}

async fn fetch_pr_state_and_head(cred: &dyn Credential, repo: &str, pr: u64) -> std::result::Result<(String, String), String> {
    let path = format!("repos/{repo}/pulls/{pr}");
    let resp = api_ok(cred.api("GET", &path, None).await)?;
    let v: Value = serde_json::from_str(&resp.body).map_err(|e| format!("invalid PR JSON: {e}"))?;
    let state = v.get("state").and_then(Value::as_str).unwrap_or("").to_string();
    let head = v.pointer("/head/sha").and_then(Value::as_str).unwrap_or("").to_string();
    Ok((state, head))
}

async fn fetch_issue_state(cred: &dyn Credential, repo: &str, number: u64) -> std::result::Result<String, String> {
    let path = format!("repos/{repo}/issues/{number}");
    let resp = api_ok(cred.api("GET", &path, None).await)?;
    let v: Value = serde_json::from_str(&resp.body).map_err(|e| format!("invalid issue JSON: {e}"))?;
    Ok(v.get("state").and_then(Value::as_str).unwrap_or("").to_string())
}

fn api_ok(res: std::result::Result<HttpResponse, ProviderError>) -> std::result::Result<HttpResponse, String> {
    match res {
        Ok(r) if (200..300).contains(&r.status) => Ok(r),
        Ok(r) => Err(format!("HTTP {}", r.status)),
        Err(ProviderError::Http(r)) => Err(format!("HTTP {}", r.status)),
        Err(e) => Err(e.to_string()),
    }
}

/// Extract the `rel="next"` path from a `Link` header if present.
pub fn next_link(resp: &HttpResponse) -> Option<String> {
    let link = resp.headers.get("link")?;
    for part in link.split(',') {
        let part = part.trim();
        if part.contains("rel=\"next\"")
            && let Some(start) = part.find('<')
            && let Some(end) = part[start + 1..].find('>')
        {
            let url = &part[start + 1..start + 1 + end];
            if let Some(rest) = url.strip_prefix("https://api.github.com/") {
                return Some(rest.to_string());
            }
            return Some(url.trim_start_matches('/').to_string());
        }
    }
    None
}
