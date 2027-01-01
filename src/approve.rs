//! Guarded approve and deny for an agent's permission prompt (from rex-inbox).
//!
//! Keys go to a pane only if, read from its runtime right now, the prompt is the one
//! you were shown: the same record, still `blocked` on `permission`, with the
//! same message and the same report time, and it's the only prompt waiting
//! in that pane. Otherwise nothing is sent. Each answer is an `approval`
//! entry on the docket, witnessed by the hub.

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

use crate::execution::ids::Digest;
pub use crate::execution::input::{OptionKind, PromptOption};
use crate::hub::{Shared, Who};
use crate::mirror::{Record, app_name};
use crate::runtime;

/// Resolved key sequence and audited option metadata for answering a prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedAnswer {
    pub keys: &'static [&'static str],
    pub option: Option<PromptOption>,
}

/// The prompt as the app showed it.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Seen {
    pub record: String,
    pub updated_at: Option<String>,
    pub msg: Option<String>,
    /// The agent's pane, on a docket with several: its lead when not given.
    #[serde(default)]
    pub block: Option<String>,
    /// The hex sha256 of the prompt's text ([`prompt_sha256`]), as another
    /// Mac's hub sends it in place of the text: the prompt read now must
    /// hash to it.
    #[serde(default)]
    pub prompt_sha256: Option<String>,
    /// The app's mark for this one press (32 hex digits): an answer for
    /// another Mac's agent with a mark already used there is refused, so a
    /// press sent twice goes in once. The hub makes one when it's missing.
    #[serde(default)]
    pub nonce: Option<String>,
    /// Explicit 1-based option selected on a multi-option permission prompt
    /// (e.g. Antigravity's `1..=N`), verified against `option_label` on screen.
    #[serde(default)]
    pub option: Option<u8>,
    /// Exact option label the person saw when selecting `option`.
    #[serde(default)]
    pub option_label: Option<String>,
}

/// The hex sha256 of a prompt's text: what another Mac's hub sends to say
/// which prompt you saw.
pub fn prompt_sha256(msg: &str) -> String {
    use sha2::Digest;
    crate::record::hex::encode(&sha2::Sha256::digest(msg.as_bytes()))
}

/// The digest that names a prompt as it's shown (a binding's
/// `prompt`): its record, its report time and its words (the hex sha256 of
/// its text, or none). The worker that holds the pane computes it from the
/// prompt it reads now, and an answer by binding names the one the person
/// saw: the same words asked again, or another prompt in its place, never
/// match.
pub fn prompt_digest(record: &str, updated_at: &str, words: Option<&str>) -> Digest {
    Digest::of(format!("wh-prompt/v1\n{record}\n{updated_at}\n{}", words.unwrap_or("-")).as_bytes())
}

/// A prompt's digest, using `r.msg` when present or `derived_words`
/// (such as a screen-derived Codex prompt summary) when `r.msg` is wordless.
/// None without a report time (it can't be told from a later one), nor when
/// neither words nor a record id is present (nothing to tell it by).
pub fn digest_of_with_words(r: &Record, derived_words: Option<&str>) -> Option<Digest> {
    let at = r.updated_at.as_deref()?;
    let effective = if !wordless(r.msg.as_deref()) { r.msg.as_deref() } else { derived_words.filter(|m| !wordless(Some(m))) };
    let words = effective.map(prompt_sha256);
    if words.is_none() && r.id.is_empty() {
        return None;
    }
    Some(prompt_digest(&r.id, at, words.as_deref()))
}

/// A prompt's digest as Rex's record says it: none without a report time
/// (it can't be told from a later one), nor for a prompt with no words and
/// no record id (nothing to tell it by).
pub fn digest_of(r: &Record) -> Option<Digest> {
    digest_of_with_words(r, None)
}

/// The digest of the prompt the person saw, from what the app sent: its
/// words (or their hash, from another Mac), its record and its report time.
/// None when that can't name one prompt: no time, words and a hash that
/// disagree, or no words and no record id.
pub fn digest_seen(seen: &Seen) -> Option<Digest> {
    let at = seen.updated_at.as_deref()?;
    let said = seen.msg.as_deref().filter(|m| !wordless(Some(m))).map(prompt_sha256);
    let hashed = seen.prompt_sha256.clone().filter(|h| *h != wordless_sha256(&seen.record, at));
    let words = match (said, hashed) {
        (Some(a), Some(b)) if a != b => return None,
        (a, b) => a.or(b),
    };
    if words.is_none() && seen.record.is_empty() {
        return None;
    }
    Some(prompt_digest(&seen.record, at, words.as_deref()))
}

/// Whether a prompt says nothing of what it asks: no words, or only blanks
/// (many of Claude Code's permission reports).
pub fn wordless(msg: Option<&str>) -> bool {
    msg.is_none_or(|m| m.trim().is_empty())
}

/// What another Mac's hub sends for a prompt with no words: the hash of
/// that prompt's record and generation, marked as wordless. A NUL never
/// passes in a prompt that's answered ([`plain`]), nor in a record or a
/// generation, so no prompt's words hash the same.
pub fn wordless_sha256(record: &str, generation: &str) -> String {
    prompt_sha256(&format!("wheelhouse: a prompt with no words\0{record}\0{generation}\0"))
}

/// Keys that answer a permission prompt: `(approve, deny)`.
type Keys = (&'static [&'static str], &'static [&'static str]);

/// The agents whose permission prompts Wheelhouse answers: only those whose
/// prompt was checked live.
pub fn answers(app: &str) -> bool {
    matches!(app, "claude-code" | "agy" | "codex")
}

/// Whether answering `app`'s prompt reads the pane's screen (to pick keys or
/// fail closed on an unrecognized overlay).
pub fn needs_screen(app: &str) -> bool {
    matches!(app, "claude-code" | "agy" | "codex")
}

/// Unified key dispatch for every agent Wheelhouse answers, read off `screen`.
/// Fails closed (`None`) on any unrecognized overlay or unsupported agent.
pub fn keys_for(app: &str, screen: &str) -> Option<Keys> {
    match app {
        "claude-code" => claude_keys(screen),
        "agy" => agy_keys(screen),
        "codex" => codex_keys(screen),
        _ => None,
    }
}

/// Resolve the exact keys (and optional audited [`PromptOption`]) to press for
/// `app` on `screen`, given `approve` and an optional explicit `(option, option_label)`
/// selection. Fails closed (`None`) on any unrecognized overlay, hidden character,
/// option/label drift, or option/decision disagreement.
pub fn resolve_answer(app: &str, screen: &str, approve: bool, option: Option<u8>, option_label: Option<&str>) -> Option<ResolvedAnswer> {
    match option {
        None => {
            if option_label.is_some() {
                return None;
            }
            if app == "agy" {
                let p = parse_agy_prompt(screen)?;
                if approve {
                    return Some(ResolvedAnswer { keys: p.approve_keys, option: p.options.first().cloned() });
                }
                let deny_opt = p.options.iter().find(|o| o.kind == OptionKind::Deny).cloned();
                return Some(ResolvedAnswer { keys: p.deny_keys, option: deny_opt });
            }
            let (yes, no) = keys_for(app, screen)?;
            Some(ResolvedAnswer { keys: if approve { yes } else { no }, option: None })
        }
        Some(n) => {
            let seen_label = option_label.map(str::trim).filter(|s| !s.is_empty())?;
            if !plain(Some(seen_label)) || app != "agy" {
                return None;
            }
            let p = parse_agy_prompt(screen)?;
            let opt = p.options.into_iter().find(|o| o.n == n)?;
            if opt.kind.is_approve() != approve {
                return None;
            }
            if !crate::picker::same_words(&opt.label, seen_label) {
                return None;
            }
            let keys = digit_key(opt.n)?;
            Some(ResolvedAnswer { keys, option: Some(opt) })
        }
    }
}

/// Maximum UTF-8 byte length of a single permission prompt option label.
pub const MAX_OPTION_LABEL: usize = 1024;

/// Validate a permission prompt option list (e.g. from a remote worker's `PromptSeen`)
/// before exposing it: bounded count (`2..=9`), consecutive `1..=N`, plain non-empty
/// labels (`<= MAX_OPTION_LABEL` bytes), option `1.` strictly one-time `Approve`, and
/// at least one plain `Deny` option.
pub fn valid_prompt_options(options: &[PromptOption]) -> bool {
    if options.is_empty() {
        return true;
    }
    if !(2..=9).contains(&options.len()) {
        return false;
    }
    let consecutive = options.iter().enumerate().all(|(i, o)| usize::from(o.n) == i + 1);
    let labels_ok = options.iter().all(|o| !o.label.trim().is_empty() && o.label.len() <= MAX_OPTION_LABEL && plain(Some(&o.label)));
    let first_ok = options.first().is_some_and(|o| o.kind == OptionKind::Approve);
    let last_ok = options.last().is_some_and(|o| matches!(o.kind, OptionKind::Deny | OptionKind::AlwaysDeny));
    let has_plain_deny = options.iter().any(|o| o.kind == OptionKind::Deny);
    consecutive && labels_ok && first_ok && last_ok && has_plain_deny
}

/// Codex startup OSC 7501 record ids that report `blocked` + `kind=permission`
/// but are not permission approvals (e.g. "Hooks need review", update notice).
pub fn codex_non_approval_record(id: &str) -> bool {
    matches!(id, "startup/hooks" | "startup/update")
}

/// The keys for an agent whose prompt always takes the same ones. Claude
/// Code: "Do you want to proceed?" with "1. Yes" first and "Esc to cancel";
/// a digit picks its option outright. Antigravity's and Codex's depend on the
/// prompt, so they're read off the screen ([`agy_keys`], [`codex_keys`]).
pub fn prompt_keys(app: &str) -> Option<Keys> {
    match app {
        "claude-code" => Some((&["1"], &["escape"])),
        _ => None,
    }
}

/// The keys for Claude Code's prompt on `screen`. Its permission prompts
/// take [`prompt_keys`]'s ("1", Esc). Its trust dialog ("Accessing
/// workspace:", 2.1.x), when it's at the bottom of the screen, has no
/// numbers and opens on "No, exit", where "1" does nothing: approving moves to "Yes, I trust this folder" first, read
/// off where the cursor is now; Esc is its "No, exit". None when the screen
/// shows the trust dialog but not two options this code knows, with the
/// cursor on one: no key is guessed there.
pub fn claude_keys(screen: &str) -> Option<Keys> {
    let lines: Vec<&str> = screen.lines().map(str::trim_end).filter(|l| !l.trim().is_empty()).collect();
    // The prompt is what's at the bottom: a trust dialog further up is
    // scrollback, above whatever asks now.
    let foot = lines.len().saturating_sub(1);
    if lines.get(foot).is_none_or(|l| l.trim() != "enter to confirm · esc to cancel") {
        return prompt_keys("claude-code");
    }
    let above = &lines[foot.saturating_sub(20)..foot];
    if !above.iter().any(|l| l.trim() == "Accessing workspace:") {
        return prompt_keys("claude-code");
    }
    let option = |l: &str| {
        let t = l.trim_start();
        match t.strip_prefix("❯ ") {
            Some(rest) => (true, rest.trim().to_string()),
            None => (false, t.trim().to_string()),
        }
    };
    let [.., first, second] = above else { return None };
    match (option(first), option(second)) {
        ((true, no), (false, yes)) if no == "No, exit" && yes == "Yes, I trust this folder" => Some((&["down", "enter"], &["escape"])),
        ((false, no), (true, yes)) if no == "No, exit" && yes == "Yes, I trust this folder" => Some((&["enter"], &["escape"])),
        _ => None,
    }
}

fn digit_key(n: u8) -> Option<&'static [&'static str]> {
    match n {
        1 => Some(&["1"]),
        2 => Some(&["2"]),
        3 => Some(&["3"]),
        4 => Some(&["4"]),
        5 => Some(&["5"]),
        6 => Some(&["6"]),
        7 => Some(&["7"]),
        8 => Some(&["8"]),
        9 => Some(&["9"]),
        _ => None,
    }
}

struct AgyPrompt {
    approve_keys: &'static [&'static str],
    deny_keys: &'static [&'static str],
    options: Vec<PromptOption>,
}

/// Parse one numbered option row from an Antigravity permission prompt:
/// `(number_column, has_cursor, option_number, label_text)`.
fn parse_agy_option_line(l: &str) -> Option<(usize, bool, u8, &str)> {
    let spaces = l.bytes().take_while(|&b| b == b' ').count();
    let rest = &l[spaces..];
    let (selected, after_cursor, col) = if let Some(r) = rest.strip_prefix("> ") {
        (true, r, spaces + 2)
    } else if let Some(r) = rest.strip_prefix("› ") {
        (true, r, spaces + 2)
    } else {
        (false, rest, spaces)
    };
    if col > 4 {
        return None;
    }
    let digits = after_cursor.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits != 1 {
        return None;
    }
    let num: u8 = after_cursor[..digits].parse().ok()?;
    if num == 0 {
        return None;
    }
    let label = after_cursor[digits..].strip_prefix(". ")?;
    Some((col, selected, num, label))
}

fn is_agy_persistent_allow(lower: &str) -> bool {
    const PERSISTENT: [&str; 11] =
        ["always", "persist", "settings", "conversation", "session", "for this task", "auto mode", "until exit", "until you exit", "non-workspace", "what to do"];
    PERSISTENT.iter().any(|k| lower.contains(k))
}

fn is_agy_persistent_deny(lower: &str) -> bool {
    const PERSISTENT: [&str; 5] = ["always", "persist", "settings", "conversation", "session"];
    PERSISTENT.iter().any(|k| lower.contains(k))
}

fn classify_agy_option(num: u8, label: &str) -> Option<OptionKind> {
    let trimmed = label.trim();
    if trimmed.is_empty() || !plain(Some(trimmed)) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    // Options that prompt for follow-up free-text ("... and tell X what to do ...")
    // open an editor box rather than submitting outright on a single digit.
    if lower.contains("what to do") {
        return None;
    }
    if num == 1 {
        return (trimmed.starts_with("Yes") && !is_agy_persistent_allow(&lower)).then_some(OptionKind::Approve);
    }
    if trimmed.starts_with("Yes") {
        return Some(OptionKind::AlwaysAllow);
    }
    if trimmed.starts_with("No") {
        return Some(if is_agy_persistent_deny(&lower) { OptionKind::AlwaysDeny } else { OptionKind::Deny });
    }
    None
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    trimmed.chars().count() >= 3 && trimmed.chars().all(|c| matches!(c, '─' | '━' | '═' | '-'))
}

/// Minimum visible width of a preceding line before an unindented (column-0)
/// terminal-wrapped continuation line is accepted. Keeps short options like
/// `  4. No, cancel` (15 chars) from swallowing stray text below them, while
/// accepting real terminal hard-wraps in narrow panes (e.g. 58 columns).
const AGY_MIN_SOFTWRAP_PREV: usize = 24;

/// Parse consecutive numbered options `1..=N` from a contiguous non-blank slice
/// `block` ending at the last option (or its wrapped continuation lines), joining
/// both hanging-indented and terminal column-0 wrapped continuation lines into
/// their owning option's full label. Returns `(first_option_index_in_block, options)`.
fn parse_agy_options(block: &[&str]) -> Option<(usize, Vec<PromptOption>)> {
    let mut opts: Vec<(u8, bool, String)> = Vec::new();
    let mut opt_col: Option<usize> = None;
    let mut wrap: Vec<(usize, usize, &str)> = Vec::new();
    let mut first_idx: Option<usize> = None;

    for (i, &l) in block.iter().enumerate().rev() {
        if l.trim().is_empty() || !plain(Some(l)) {
            return None;
        }
        if let Some((col, selected, num, text)) = parse_agy_option_line(l) {
            if opt_col.is_some_and(|c| c != col) {
                return None;
            }
            for &(w_idx, sp, _) in &wrap {
                if sp <= col {
                    let prev_len = w_idx.checked_sub(1).map_or(0, |p| block[p].chars().count());
                    if prev_len < AGY_MIN_SOFTWRAP_PREV {
                        return None;
                    }
                }
            }
            opt_col = Some(col);
            let mut full = text.trim().to_string();
            for (_, _, cont) in wrap.drain(..).rev() {
                let c = cont.trim();
                if !c.is_empty() {
                    if !full.is_empty() {
                        full.push(' ');
                    }
                    full.push_str(c);
                }
            }
            opts.push((num, selected, full));
            if num == 1 {
                first_idx = Some(i);
                break;
            }
            continue;
        }
        let spaces = l.bytes().take_while(|&b| b == b' ').count();
        let rest = &l[spaces..];
        let trimmed = rest.trim();
        let has_cursor = rest.starts_with("> ") || rest.starts_with("› ");
        if has_cursor || is_horizontal_rule(trimmed) || trimmed == "Your answer:" || trimmed.starts_with("Question ") || wrap.len() >= 16 {
            return None;
        }
        wrap.push((i, spaces, rest));
    }

    let first_idx = first_idx?;
    if !wrap.is_empty() {
        return None;
    }
    opts.reverse();
    let consecutive = opts.iter().enumerate().all(|(i, (n, _, _))| usize::from(*n) == i + 1);
    let cursor_count = opts.iter().filter(|(_, sel, _)| *sel).count();
    if !consecutive || !(2..=9).contains(&opts.len()) || cursor_count != 1 {
        return None;
    }
    let mut parsed = Vec::with_capacity(opts.len());
    for (num, _, label) in opts {
        let kind = classify_agy_option(num, &label)?;
        parsed.push(PromptOption { n: num, label, kind });
    }
    if !valid_prompt_options(&parsed) {
        return None;
    }
    Some((first_idx, parsed))
}

fn is_agy_nav_footer(line: &str) -> bool {
    let trimmed = line.trim_start();
    let Some(rest) = trimmed.strip_prefix("↑/↓") else { return false };
    let rest = rest.trim_start();
    rest.get(..8).is_some_and(|w| w.eq_ignore_ascii_case("navigate")) && rest.as_bytes().get(8).is_none_or(|b| !b.is_ascii_alphabetic())
}

fn is_agy_picker_footer(line: &str) -> bool {
    let lower = line.trim().to_ascii_lowercase();
    lower.contains("esc skip") || lower.ends_with("esc back")
}

fn agy_trailing_is_status(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return true;
    }
    if !plain(Some(t)) {
        return false;
    }
    // Reject anything below the footer that looks like an active composer,
    // picker input box, wrapped picker skip/back hint, or non-prompt UI.
    !(t == ">" || t.starts_with("> ") || t.contains("? for shortcuts") || t == "Your answer:" || t.contains("Press up to edit") || is_agy_picker_footer(t))
}

/// Parse an Antigravity permission prompt or workspace trust dialog at the
/// bottom of `screen`. Both [`agy_keys`], [`agy_options`], and
/// [`resolve_answer`] flow through this single fail-closed parser so displayed
/// options and pressed keys can never disagree.
fn parse_agy_prompt(screen: &str) -> Option<AgyPrompt> {
    let mut raw: Vec<&str> = screen.lines().map(str::trim_end).collect();
    while raw.last().is_some_and(|l| l.trim().is_empty()) {
        raw.pop();
    }
    if raw.is_empty() {
        return None;
    }
    // The footer sits near the bottom, above the status bar plus optional
    // warning/background-task/wrapped-footer lines (e.g. `Esc disabled during
    // file edits` or active background-task status rows). Scan up to 12
    // non-empty lines from the bottom.
    let mut non_empty_seen = 0usize;
    let mut at: Option<usize> = None;
    for i in (0..raw.len()).rev() {
        if raw[i].trim().is_empty() {
            continue;
        }
        non_empty_seen += 1;
        if is_agy_nav_footer(raw[i]) {
            at = Some(i);
            break;
        }
        if non_empty_seen >= 12 {
            break;
        }
    }
    let at = at?;
    if !plain(Some(raw[at])) || is_agy_picker_footer(raw[at]) {
        return None;
    }
    if !raw[at + 1..].iter().all(|l| agy_trailing_is_status(l)) {
        return None;
    }

    // Skip blank lines immediately above the footer to reach the bottom of the
    // option block.
    let mut end = at;
    while end > 0 && raw[end - 1].trim().is_empty() {
        end -= 1;
    }
    if end == 0 {
        return None;
    }

    // Unnumbered folder trust dialog: last two non-empty lines above the footer.
    let non_empty_above: Vec<&str> = raw[end.saturating_sub(24)..end].iter().copied().filter(|l| !l.trim().is_empty()).collect();
    if let [.., yes, no] = non_empty_above.as_slice()
        && matches!(yes.trim(), "> Yes, I trust this folder" | "› Yes, I trust this folder")
        && no.trim() == "No, exit"
    {
        let start = non_empty_above.iter().rposition(|l| l.trim() == "Accessing workspace:").unwrap_or(0);
        if !non_empty_above[start..].iter().all(|l| plain(Some(l))) {
            return None;
        }
        return Some(AgyPrompt { approve_keys: &["enter"], deny_keys: &["escape"], options: Vec::new() });
    }

    // Bounded contiguous non-blank option block immediately above the footer.
    let window_start = end.saturating_sub(55);
    let mut block_start = end;
    while block_start > window_start && !raw[block_start - 1].trim().is_empty() {
        block_start -= 1;
    }
    let block = &raw[block_start..end];
    let (first_idx, options) = parse_agy_options(block)?;

    // Question line immediately above option `1.` (allowing at most one blank
    // line between the question and `1.`).
    let q_idx = block_start + first_idx;
    let ask = if q_idx > 0 && !raw[q_idx - 1].trim().is_empty() {
        raw[q_idx - 1]
    } else if q_idx > 1 && raw[q_idx - 1].trim().is_empty() && !raw[q_idx - 2].trim().is_empty() {
        raw[q_idx - 2]
    } else {
        return None;
    };
    if !ask.trim_end().ends_with('?') || !plain(Some(ask)) {
        return None;
    }
    let deny_opt = options.iter().find(|o| o.kind == OptionKind::Deny)?;
    let deny_keys = digit_key(deny_opt.n)?;
    Some(AgyPrompt { approve_keys: &["1"], deny_keys, options })
}

/// The keys for the Antigravity prompt at the bottom of `screen`, if it's
/// one Wheelhouse knows.
///
/// - A tool's ("Run this command?", "Allow creation of this file?", "Accept
///   this file edit?", etc.): its numbered options start at "1. Yes…" (one-time
///   allow) and end with "No…". Approving sends `"1"`; denying sends the plain
///   `No` option's digit (e.g. `"2"` or `"4"`), which also works on file edits
///   where `agy` disables `Esc`.
/// - "Do you trust the contents of this project?" on a new folder: no
///   numbers, so Enter takes "Yes, I trust this folder" only while the
///   cursor is on it. Esc there is its "No, exit": Antigravity quits.
///
/// Anything else (its question picker, a prompt it adds later) gets no keys.
pub fn agy_keys(screen: &str) -> Option<Keys> {
    parse_agy_prompt(screen).map(|p| (p.approve_keys, p.deny_keys))
}

/// Numbered permission options shown by an Antigravity prompt at the bottom of
/// `screen`, or `None` when the screen isn't a verified numbered Antigravity
/// permission prompt (including its unnumbered trust dialog and question picker).
pub fn agy_options(screen: &str) -> Option<Vec<PromptOption>> {
    let p = parse_agy_prompt(screen)?;
    (!p.options.is_empty()).then_some(p.options)
}

struct CodexOption {
    num: u8,
    selected: bool,
    label: String,
}

enum CodexAskKind {
    Command,
    Edit,
    Permissions,
    Network(String),
    TerminalInput(Option<String>),
}

struct CodexOverlay {
    keys: Keys,
    summary: String,
}

/// Parse one numbered option row from a Codex `ApprovalOverlay` or
/// `TrustDirectoryWidget`: `(column, has_cursor, option_number, label_text)`.
fn parse_codex_option_line(l: &str) -> Option<(usize, bool, u8, &str)> {
    let spaces = l.bytes().take_while(|&b| b == b' ').count();
    let rest = &l[spaces..];
    let (selected, after_cursor, col) = if let Some(r) = rest.strip_prefix("› ") {
        (true, r, spaces + 2)
    } else if let Some(r) = rest.strip_prefix("> ") {
        (true, r, spaces + 2)
    } else {
        (false, rest, spaces)
    };
    if col > 4 {
        return None;
    }
    let digits = after_cursor.bytes().take_while(|b| b.is_ascii_digit()).count();
    if !(1..=2).contains(&digits) {
        return None;
    }
    let label = after_cursor[digits..].strip_prefix(". ")?;
    let num: u8 = after_cursor[..digits].parse().ok()?;
    Some((col, selected, num, label))
}

/// Parse consecutive numbered options `1..=N` immediately above the footer,
/// joining indented wrapped continuation lines into their owning option's
/// full label. Returns `(first_option_index_in_above, options)`.
fn parse_codex_options(above: &[&str]) -> Option<(usize, Vec<CodexOption>)> {
    let mut opts: Vec<CodexOption> = Vec::new();
    let mut opt_col: Option<usize> = None;
    let mut wrap: Vec<(usize, &str)> = Vec::new();
    let mut first_idx: Option<usize> = None;

    for (i, &l) in above.iter().enumerate().rev() {
        if let Some((col, selected, num, text)) = parse_codex_option_line(l)
            && opt_col.is_none_or(|c| c == col)
        {
            // Any wrapped lines buffered below this option must be indented
            // strictly further right than the option's number column.
            if wrap.iter().any(|(sp, _)| *sp <= col) {
                return None;
            }
            opt_col = Some(col);
            let mut full = text.trim().to_string();
            for (_, cont) in wrap.drain(..).rev() {
                let c = cont.trim();
                if !c.is_empty() {
                    if !full.is_empty() {
                        full.push(' ');
                    }
                    full.push_str(c);
                }
            }
            opts.push(CodexOption { num, selected, label: full });
            if num == 1 {
                first_idx = Some(i);
                break;
            }
            continue;
        }
        // Not a numbered option line: only an indented continuation line (no
        // cursor, indented past the option column) is permitted inside the
        // option list.
        let spaces = l.bytes().take_while(|&b| b == b' ').count();
        let rest = &l[spaces..];
        let has_cursor = rest.starts_with("› ") || rest.starts_with("> ");
        let min_indent = opt_col.map_or(4, |c| c + 1);
        if has_cursor || spaces < min_indent || wrap.len() >= 6 {
            return None;
        }
        wrap.push((spaces, rest));
    }

    let first_idx = first_idx?;
    if !wrap.is_empty() {
        return None;
    }
    opts.reverse();
    let consecutive = opts.iter().enumerate().all(|(i, o)| usize::from(o.num) == i + 1);
    let cursor_count = opts.iter().filter(|o| o.selected).count();
    if !consecutive || opts.len() < 2 || opts.len() > 6 || cursor_count != 1 {
        return None;
    }
    Some((first_idx, opts))
}

/// Strictly verify that option `1.` of a Codex `ApprovalOverlay` is a
/// one-time allow and never a persistent, session, or full-access rule.
fn codex_one_time_allow(label: &str) -> bool {
    let trimmed = label.trim();
    let lower = trimmed.to_ascii_lowercase();
    const FORBIDDEN: [&str; 10] = ["don't ask again", "session", "future", "always", "forever", "permanently", "continue anyway", "full access", "conversation", "for these files"];
    if FORBIDDEN.iter().any(|bad| lower.contains(bad)) {
        return false;
    }
    // Permit only the one-time `(y)` shortcut hint or no suffix; reject `(p)`/`(a)`.
    let core = trimmed.strip_suffix(" (y)").unwrap_or(trimmed).trim();
    matches!(core, "Yes, proceed" | "Yes, just this once" | "Yes, grant these permissions for this turn")
}

fn codex_forbidden_header(line: &str) -> bool {
    let t = line.trim();
    t == "Enable full access?" || t == "Hooks need review" || t.starts_with("Hooks need review")
}

fn match_codex_approval_header(above: &[&str], idx: usize) -> Option<(CodexAskKind, usize)> {
    let t = above[idx].trim();
    if t == "Would you like to run the following command?" {
        return Some((CodexAskKind::Command, idx + 1));
    }
    if t == "Would you like to make the following edits?" {
        return Some((CodexAskKind::Edit, idx + 1));
    }
    if t == "Would you like to grant these permissions?" {
        return Some((CodexAskKind::Permissions, idx + 1));
    }
    if t == "Would you like to send input to the existing terminal?" {
        return Some((CodexAskKind::TerminalInput(None), idx + 1));
    }
    if let Some(rest) = t.strip_prefix("Would you like to send input to terminal ")
        && let Some(target) = rest.strip_suffix('?')
    {
        let target = target.trim();
        return Some((CodexAskKind::TerminalInput((!target.is_empty()).then(|| target.to_string())), idx + 1));
    }
    if let Some(rest) = t.strip_prefix("Do you want to approve network access to \"") {
        if let Some(host) = rest.strip_suffix("\"?") {
            return Some((CodexAskKind::Network(host.trim().to_string()), idx + 1));
        }
        // Handle a very long hostname wrapped onto the immediately following line.
        if let Some(next) = above.get(idx + 1).map(|l| l.trim()) {
            let joined = format!("{rest}{next}");
            if let Some(host) = joined.strip_suffix("\"?") {
                return Some((CodexAskKind::Network(host.trim().to_string()), idx + 2));
            }
        }
    }
    None
}

/// Collapse ASCII whitespace runs to a single space and cap to `SHORT` chars.
fn cap_codex_summary(raw: &str) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= SHORT {
        return collapsed;
    }
    let mut out: String = collapsed.chars().take(SHORT - 1).collect();
    while out.ends_with(' ') {
        out.pop();
    }
    out.push('…');
    out
}

fn is_codex_meta_line(trimmed: &str) -> bool {
    trimmed.starts_with("Environment:")
        || trimmed.starts_with("Reason:")
        || trimmed.starts_with("Description:")
        || trimmed.starts_with("Destination:")
        || trimmed.starts_with("Permission rule:")
        || trimmed.starts_with("File:")
        || trimmed.starts_with("Files:")
        || trimmed.starts_with("$ ")
}

/// Extract a labeled field value (plus wrapped continuation lines up to the
/// next metadata field) from a Codex overlay body.
fn extract_codex_field(body: &[&str], prefix: &str) -> Option<String> {
    let pos = body.iter().position(|l| l.trim_start().starts_with(prefix))?;
    let first = body[pos].trim_start().strip_prefix(prefix)?.trim();
    let mut parts: Vec<&str> = Vec::new();
    if !first.is_empty() {
        parts.push(first);
    }
    for &next in &body[pos + 1..] {
        let t = next.trim();
        if t.is_empty() || is_codex_meta_line(t) {
            break;
        }
        parts.push(t);
    }
    let joined = parts.join(" ");
    (!joined.trim().is_empty()).then_some(joined)
}

/// Parse a Codex approval overlay or directory trust dialog at the bottom of
/// `screen`. Both [`codex_keys`] and [`codex_prompt_summary`] flow through this
/// single fail-closed parser so summary extraction and key selection can never
/// disagree.
fn parse_codex_overlay(screen: &str) -> Option<CodexOverlay> {
    let lines: Vec<&str> = screen.lines().map(str::trim_end).filter(|l| !l.trim().is_empty()).collect();
    let foot = lines.len().checked_sub(1)?;
    let foot_line = lines[foot].trim();
    if !plain(Some(foot_line)) {
        return None;
    }

    // 1. Codex ApprovalOverlay (command, edit/patch, permissions, network, terminal input).
    if foot_line == "Press enter to confirm or esc to cancel" {
        let above = &lines[foot.saturating_sub(40)..foot];
        let (first_opt_idx, opts) = parse_codex_options(above)?;
        if !codex_one_time_allow(&opts[0].label) {
            return None;
        }
        if !opts.last()?.label.trim().starts_with("No,") {
            return None;
        }
        // Scan upward from option 1 for the nearest verified approval header,
        // stopping immediately if a forbidden overlay header is encountered.
        let search_start = first_opt_idx.saturating_sub(25);
        let mut found: Option<(usize, CodexAskKind, usize)> = None;
        for i in (search_start..first_opt_idx).rev() {
            if codex_forbidden_header(above[i]) {
                return None;
            }
            if let Some((kind, body_start)) = match_codex_approval_header(above, i) {
                found = Some((i, kind, body_start));
                break;
            }
        }
        let (header_idx, kind, body_start) = found?;
        // Refuse hidden characters anywhere inside the active overlay before
        // any whitespace normalization (e.g. U+2028/U+2029, bidi overrides, ZWSP).
        if !above[header_idx..].iter().all(|l| plain(Some(l))) {
            return None;
        }
        let body = &above[body_start.min(first_opt_idx)..first_opt_idx];
        let raw_summary = match kind {
            CodexAskKind::Command => match extract_codex_field(body, "$ ") {
                Some(cmd) => format!("Run command: {cmd}"),
                None => "Run command".into(),
            },
            CodexAskKind::Edit => {
                let detail = extract_codex_field(body, "Destination:")
                    .or_else(|| extract_codex_field(body, "Files:"))
                    .or_else(|| extract_codex_field(body, "File:"))
                    .or_else(|| extract_codex_field(body, "Description:"));
                match detail {
                    Some(d) => format!("Edit files: {d}"),
                    None => "Edit files".into(),
                }
            }
            CodexAskKind::Permissions => {
                let detail = extract_codex_field(body, "Permission rule:").or_else(|| extract_codex_field(body, "Reason:"));
                match detail {
                    Some(d) => format!("Grant permissions: {d}"),
                    None => "Grant permissions".into(),
                }
            }
            CodexAskKind::Network(host) => {
                if host.is_empty() {
                    "Network access".into()
                } else {
                    format!("Network access: {host}")
                }
            }
            CodexAskKind::TerminalInput(target) => match target {
                Some(t) => format!("Send terminal input: {t}"),
                None => "Send input to terminal".into(),
            },
        };
        let summary = cap_codex_summary(&raw_summary);
        if !plain(Some(&summary)) || !short(Some(&summary)) {
            return None;
        }
        // Verified live on codex-cli 0.180.0: digit "1" submits option 1
        // immediately (even if cursor was on option 2), and "escape" cleanly
        // declines without exiting Codex.
        return Some(CodexOverlay { keys: (&["1"], &["escape"]), summary });
    }

    // 2. Codex TrustDirectoryWidget ("Folder access" / "Trust this folder?").
    if foot_line.starts_with("enter ") && foot_line.contains("esc ") && !foot_line.contains("esc skip") {
        let above = &lines[foot.saturating_sub(25)..foot];
        let (first_opt_idx, opts) = parse_codex_options(above)?;
        if opts[0].label.trim() != "Trust and continue" {
            return None;
        }
        let last = opts.last()?.label.trim();
        let known_decline = matches!(last, "Back to Agent Command Center" | "Keep current directory" | "Quit" | "No, quit" | "No, exit") || last.starts_with("No,");
        if !known_decline {
            return None;
        }
        let header_slice = &above[..first_opt_idx];
        if header_slice.iter().any(|l| codex_forbidden_header(l)) {
            return None;
        }
        let folder_idx = header_slice.iter().rposition(|l| l.trim() == "Folder access")?;
        let trust_idx = header_slice[folder_idx + 1..].iter().position(|l| l.trim_start().starts_with("Trust this folder?"))?;
        let trust_abs = folder_idx + 1 + trust_idx;
        if !above[folder_idx..].iter().all(|l| plain(Some(l))) {
            return None;
        }
        let path_line = (folder_idx + 1 < trust_abs).then(|| header_slice[folder_idx + 1].trim()).filter(|p| !p.is_empty());
        let raw_summary = match path_line {
            Some(p) => format!("Trust this folder? {p}"),
            None => "Trust this folder?".into(),
        };
        let summary = cap_codex_summary(&raw_summary);
        if !plain(Some(&summary)) || !short(Some(&summary)) {
            return None;
        }
        // Verified live on codex-cli 0.180.0: on TrustDirectoryWidget, digit
        // "1" moves the cursor to option 1 without submitting; Enter confirms
        // option 1, and Esc declines cleanly.
        let approve_keys: &'static [&'static str] = if opts[0].selected { &["enter"] } else { &["1", "enter"] };
        return Some(CodexOverlay { keys: (approve_keys, &["escape"]), summary });
    }

    None
}

/// The keys for a Codex permission approval overlay or directory trust dialog
/// at the bottom of `screen`. Fails closed (`None`) on `"Enable full access?"`,
/// `"Hooks need review"`, `request_user_input`, truncated or scrollback-only
/// overlays, persistent option `1.` labels, missing `"No,"` rows, hidden
/// characters, or any unrecognized screen.
pub fn codex_keys(screen: &str) -> Option<Keys> {
    parse_codex_overlay(screen).map(|o| o.keys)
}

/// A concise, single-line, `plain` + `short` human-readable prompt summary
/// extracted from a verified Codex approval overlay or directory trust dialog
/// (for Codex's wordless OSC 7501 records). Returns `None` whenever
/// [`codex_keys`] would refuse the screen.
pub fn codex_prompt_summary(screen: &str) -> Option<String> {
    parse_codex_overlay(screen).map(|o| o.summary)
}

async fn live_records(session: &str, block: &str) -> Result<Vec<Record>> {
    runtime::for_id(block).records(session, block).await
}

fn describe(r: Option<&Record>) -> String {
    match r {
        None => "gone".into(),
        Some(r) => {
            let mut s = r.state.clone();
            if let Some(k) = &r.kind {
                s.push_str(&format!(" ({k})"));
            }
            if let Some(m) = &r.msg {
                s.push_str(&format!(": {m}"));
            }
            s
        }
    }
}

/// Whether the prompt in the pane now is the one that was seen. A prompt
/// with no time can't be told from a later one with the same words, so it
/// never matches.
pub fn same_prompt(now: Option<&Record>, seen: &Seen) -> bool {
    // Its words: the text you saw, or (from another Mac) the hash of it,
    // over a prompt that has words. Both, when both are given. From another
    // Mac, a prompt with none is told by its record and generation alone:
    // only one with a record id, still wordless now.
    let words = |r: &Record| match &seen.prompt_sha256 {
        Some(h) if wordless(r.msg.as_deref()) => {
            !seen.record.is_empty() && r.id == seen.record && seen.msg.is_none() && seen.updated_at.as_deref().is_some_and(|g| wordless_sha256(&seen.record, g) == *h)
        }
        Some(h) => r.msg.as_deref().is_some_and(|m| prompt_sha256(m) == *h) && (seen.msg.is_none() || r.msg == seen.msg),
        None => r.msg == seen.msg,
    };
    now.is_some_and(|r| r.state == "blocked" && r.kind.as_deref() == Some("permission") && words(r) && r.updated_at.is_some() && r.updated_at == seen.updated_at)
}

/// A character that changes how text shows, or is there, without being
/// seen: controls (but newline and tab), and Unicode's format characters
/// and their kin: bidirectional marks, overrides and isolates, zero-width
/// characters, soft hyphens, invisible operators and fillers, the
/// byte-order mark, interlinear annotation, and tag characters (text a
/// model reads that nobody sees). Refused, so ordinary text with one (a
/// subdivision flag's tags, a joined emoji's ZWJ) is answered in the pane.
/// Variation selectors only choose how a character shows: not hidden.
pub fn hidden(c: char) -> bool {
    (c.is_control() && c != '\n' && c != '\t')
        || matches!(c,
            '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}' | '\u{180E}'
            | '\u{200B}'..='\u{200F}' | '\u{2028}' | '\u{2029}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{3164}'
            | '\u{FEFF}' | '\u{FFA0}' | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}' | '\u{110CD}' | '\u{1BCA0}'..='\u{1BCA3}' | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0000}'..='\u{E007F}')
}

/// Whether a prompt's text is what it shows: nothing hidden in it. One that
/// isn't is never answered from Wheelhouse, since what you'd approve isn't
/// what you'd read: answer it in the pane.
/// A prompt with no text (most of Claude Code's) has nothing hidden.
pub fn plain(msg: Option<&str>) -> bool {
    msg.is_none_or(|m| !m.chars().any(hidden))
}

/// Whether a prompt can be approved where it's shown cut short (a banner, a
/// menu): plain, on one line, short, with no run of spaces that could push
/// the rest out of sight. Otherwise those offer Open, and you approve it
/// where it's shown whole.
pub fn short(msg: Option<&str>) -> bool {
    plain(msg) && msg.is_none_or(|m| !m.contains(['\n', '\t']) && m.chars().count() <= SHORT && !m.contains("   "))
}

/// The longest prompt a banner or a menu approves.
pub const SHORT: usize = 120;

/// The panes being answered now: one answer per pane at a time, so a second
/// answer (from another screen, at the same moment) can't send a second key
/// to whatever prompt comes next.
static ANSWERING: std::sync::Mutex<std::collections::BTreeSet<String>> = std::sync::Mutex::new(std::collections::BTreeSet::new());

pub(crate) struct Answering(String);

impl Answering {
    pub(crate) fn take(block: &str) -> Option<Self> {
        let mut busy = ANSWERING.lock().unwrap_or_else(|e| e.into_inner());
        busy.insert(block.to_string()).then(|| Answering(block.to_string()))
    }
}

impl Drop for Answering {
    fn drop(&mut self) {
        ANSWERING.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
    }
}

/// Approve (`true`) or deny (`false`) the prompt on a docket's agent.
pub async fn answer(shared: &Shared, docket: &str, approve: bool, seen: &Seen) -> Result<Value> {
    let verb = if approve { "approve" } else { "deny" };
    // A pane another Mac's worker drives: answered by that worker, by its
    // binding, checked against the prompt it reads there now.
    let remote = crate::control::bindings::remote_on(&shared.lock(), docket, seen.block.as_deref()).map_err(|e| anyhow!(e))?;
    if let Some(b) = remote {
        return answer_remote(shared, approve, seen, &b).await;
    }
    let (session, block, app, mirrored) = {
        let core = shared.lock();
        let st = core.store.state(docket)?.ok_or_else(|| anyhow!("no docket {docket}"))?;
        let b = crate::agents::pane_on(&core, &st, seen.block.as_deref()).map_err(|e| anyhow!(e))?;
        let p = core.mirror.panes.get(&b).ok_or_else(|| anyhow!("{docket}'s pane isn't open in {}", runtime::of(&b).title()))?;
        // Every prompt the mirror has for it, a subagent's too.
        let mirrored = p.records.values().filter(|r| r.state == "blocked").count();
        (p.session_id.clone(), p.block_id.clone(), p.app().unwrap_or_default().to_string(), mirrored)
    };
    let where_ = runtime::of(&block).title();
    if !answers(&app) {
        bail!("Wheelhouse doesn't answer {}'s prompts yet. Answer it in {where_}.", app_name(&app));
    }
    if !plain(seen.msg.as_deref()) || !plain(seen.option_label.as_deref()) {
        bail!("That prompt has characters in it that don't show, so what you'd approve isn't what you read. Answer it in {where_}.");
    }
    if seen.option.is_some() && seen.option_label.as_deref().is_none_or(|s| s.trim().is_empty()) {
        bail!("That option is missing its label, so Wheelhouse won't guess which key to press. Answer it in {where_}.");
    }
    if seen.option.is_none() && seen.option_label.is_some() {
        bail!("That option label has no option number, so Wheelhouse won't press keys there. Answer it in {where_}.");
    }
    // One answer per pane at a time, held until the prompt goes away.
    let Some(_answering) = Answering::take(&block) else {
        bail!("That prompt is being answered already. Nothing was sent.");
    };

    // The guard: read the prompt from the runtime now, not from the mirror.
    let records = live_records(&session, &block).await?;
    let now_raw = records.iter().find(|r| r.id == seen.record);
    // For wordless Codex permission prompts, capture the live screen once and
    // re-derive the summary from it before `same_prompt` so any drift fails
    // closed and the same screen snapshot drives `keys_for`.
    let mut screen: Option<String> = None;
    let effective_now: Option<Record> = match now_raw {
        Some(r) if app == "codex" && r.state == "blocked" && r.kind.as_deref() == Some("permission") && wordless(r.msg.as_deref()) && !codex_non_approval_record(&r.id) => {
            let captured = runtime::for_id(&block).capture(&session, &block, 80).await?;
            let mut enriched = r.clone();
            enriched.msg = codex_prompt_summary(&captured);
            screen = Some(captured);
            Some(enriched)
        }
        other => other.cloned(),
    };
    if !same_prompt(effective_now.as_ref(), seen) {
        bail!("The prompt changed since you saw it: it's now {}. Nothing was sent.", describe(effective_now.as_ref()));
    }
    // What goes on the record is the prompt as read now, which is the one
    // you saw; from another Mac only its hash came, so it's checked here too.
    let live_msg = effective_now.as_ref().and_then(|r| r.msg.clone());
    if !plain(live_msg.as_deref()) {
        bail!("That prompt has characters in it that don't show, so what you'd approve isn't what you read. Answer it in {where_}.");
    }
    let waiting = records.iter().filter(|r| r.state == "blocked").count().max(mirrored);
    if waiting > 1 {
        bail!("{waiting} prompts are waiting in that pane, so a key could answer the wrong one. Answer it in {where_}.");
    }

    // Keys that depend on the prompt come from the screen, read now too.
    let screen = match screen {
        Some(s) => s,
        None if needs_screen(&app) => {
            if app == "claude-code" {
                // An empty screen, when the read fails, gives "1" as before.
                runtime::for_id(&block).capture(&session, &block, 80).await.unwrap_or_default()
            } else {
                runtime::for_id(&block).capture(&session, &block, 80).await?
            }
        }
        None => String::new(),
    };
    let resolved = resolve_answer(&app, &screen, approve, seen.option, seen.option_label.as_deref()).ok_or_else(|| {
        if seen.option.is_some() {
            anyhow!("That option changed on {}'s screen since you saw it, so nothing was sent. Answer it in {where_}.", app_name(&app))
        } else if app == "claude-code" {
            anyhow!("Wheelhouse can't read Claude Code's trust question on the pane's screen, so it won't press keys there. Answer it in {where_}.")
        } else {
            anyhow!("Wheelhouse can't read {}'s prompt on the pane's screen, so it won't press keys there. Answer it in {where_}.", app_name(&app))
        }
    })?;
    let keys = resolved.keys;
    let chosen_option = resolved.option;
    // From here a key may have gone in, whatever fails.
    runtime::for_id(&block).keys(&session, &block, keys).await.map_err(|e| anyhow!("{e:#}. The key may have gone in: look at the pane before answering again."))?;
    // The key went in: say so even if the record can't be written now.
    let recorded = {
        let mut core = shared.lock();
        let owner = core.owner.clone();
        let mut data = json!({ "decision": verb, "by": owner, "kind": "permission", "record": seen.record, "keys": keys, "block": block });
        if let Some(opt) = &chosen_option {
            data["option"] = json!(opt.n);
            data["option_label"] = json!(opt.label);
            data["option_kind"] = json!(opt.kind.as_str());
        }
        // Answered with nothing said of what it asked: the record says so.
        if wordless(live_msg.as_deref()) {
            data["wordless"] = json!(true);
        }
        match core.append(docket, "approval", &Who::Hub, live_msg, data) {
            Ok(_) => true,
            Err(e) => {
                say!("{docket}: the {verb} went in, but wasn't recorded: {e:#}");
                false
            }
        }
    };

    // Say whether the prompt went away.
    let mut resp = json!({ "answer": verb, "cleared": false, "recorded": recorded, "now": "still waiting after 5s" });
    if let Some(opt) = &chosen_option {
        resp["option"] = json!(opt.n);
        resp["option_label"] = json!(opt.label);
    }
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let Ok(records) = live_records(&session, &block).await else { continue };
        let r = records.into_iter().find(|r| r.id == seen.record);
        if r.as_ref().is_none_or(|r| r.state != "blocked" || r.updated_at != seen.updated_at) {
            resp["cleared"] = json!(true);
            resp["now"] = json!(describe(r.as_ref()));
            return Ok(resp);
        }
    }
    Ok(resp)
}

/// Approve or deny through the worker that holds the pane: the
/// prompt the person saw, by its digest, at the binding's generation now.
/// The worker reads the prompt again and presses a key only if it's that
/// one, the only one waiting, from an agent whose keys Wheelhouse knows;
/// once per tap (`seen.nonce`) and once per prompt. Its `approval` entry
/// is written when the worker's word comes.
async fn answer_remote(shared: &Shared, approve: bool, seen: &Seen, b: &crate::control::store::BindingRow) -> Result<Value> {
    use crate::control::bindings::{AnswerRequest, Shown};
    use crate::execution::ids::DeliveryId;
    let verb = if approve { "approve" } else { "deny" };
    if !plain(seen.msg.as_deref()) || !plain(seen.option_label.as_deref()) {
        bail!("That prompt has characters in it that don't show, so what you'd approve isn't what you read. Answer it in Rex.");
    }
    let Some(prompt) = digest_seen(seen) else {
        bail!("Wheelhouse can't tell that prompt from a later one, so it won't answer it from here. Answer it in Rex.");
    };
    // The app's mark for this press: sent twice, it's pressed once.
    let nonce = seen.nonce.as_deref().and_then(|n| DeliveryId::parse(n).ok()).unwrap_or_else(|| DeliveryId(crate::control::store::new_id()));
    let choice = if approve { crate::execution::input::AnswerChoice::Approve } else { crate::execution::input::AnswerChoice::Deny };
    let by = json!(shared.lock().owner.clone());
    let shown = Shown {
        record: Some(seen.record.clone()).filter(|r| !r.is_empty()),
        words: seen.msg.clone().filter(|m| !wordless(Some(m))),
        by: Some(by),
        option: seen.option,
        option_label: seen.option_label.clone(),
    };
    let req = AnswerRequest { nonce, generation: b.generation, prompt, choice, option: seen.option, option_label: seen.option_label.clone() };
    let a = crate::control::bindings::answer(shared, b.binding_id, &req, shown).await.map_err(|e| anyhow!(e.message))?;
    match a.result {
        "confirmed" => {
            let mut resp = json!({ "answer": verb, "cleared": a.cleared, "recorded": true, "now": if a.cleared { "answered" } else { "still waiting" }, "binding": b.binding_id });
            if let Some(n) = seen.option {
                resp["option"] = json!(n);
            }
            if let Some(lbl) = &seen.option_label {
                resp["option_label"] = json!(lbl);
            }
            Ok(resp)
        }
        "uncertain" => bail!("{}", a.why.unwrap_or_default()),
        _ => bail!("{}", a.why.unwrap_or_else(|| "Nothing was sent.".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(state: &str, kind: Option<&str>, msg: &str, at: &str) -> Record {
        Record { id: String::new(), state: state.into(), kind: kind.map(str::to_string), msg: Some(msg.into()), updated_at: Some(at.into()), ..Default::default() }
    }

    #[test]
    fn only_the_prompt_you_saw_is_answered() {
        let seen = Seen { record: String::new(), updated_at: Some("t1".into()), msg: Some("Bash: ls".into()), ..Default::default() };
        assert!(same_prompt(Some(&rec("blocked", Some("permission"), "Bash: ls", "t1")), &seen));
        assert!(!same_prompt(Some(&rec("blocked", Some("permission"), "Bash: rm -rf /", "t1")), &seen), "another command");
        assert!(!same_prompt(Some(&rec("blocked", Some("permission"), "Bash: ls", "t2")), &seen), "asked again since");
        assert!(!same_prompt(Some(&rec("blocked", Some("question"), "Bash: ls", "t1")), &seen), "not a permission");
        assert!(!same_prompt(Some(&rec("working", Some("permission"), "Bash: ls", "t1")), &seen), "already answered");
        assert!(!same_prompt(None, &seen), "gone");
        // No time on either: a later prompt with the same words can't be told apart.
        let untimed = Seen { updated_at: None, ..seen };
        assert!(!same_prompt(Some(&Record { updated_at: None, ..rec("blocked", Some("permission"), "Bash: ls", "t1") }), &untimed));
    }

    /// From another Mac only the prompt's hash comes: the prompt read now
    /// must hash to it, have words, and be the same generation.
    #[test]
    fn a_prompt_seen_on_another_mac_is_matched_by_its_hash() {
        let hashed = |h: String| Seen { record: String::new(), updated_at: Some("t1".into()), msg: None, prompt_sha256: Some(h), ..Default::default() };
        let seen = hashed(prompt_sha256("Bash: ls"));
        assert!(same_prompt(Some(&rec("blocked", Some("permission"), "Bash: ls", "t1")), &seen));
        assert!(!same_prompt(Some(&rec("blocked", Some("permission"), "Bash: ls ", "t1")), &seen), "one byte more");
        assert!(!same_prompt(Some(&rec("blocked", Some("permission"), "Bash: ls", "t2")), &seen), "asked again since");
        assert!(!same_prompt(Some(&Record { msg: None, ..rec("blocked", Some("permission"), "", "t1") }), &hashed(prompt_sha256(""))), "a prompt with no words");
        assert!(!same_prompt(Some(&rec("blocked", Some("permission"), "Bash: ls", "t1")), &hashed("BAD".into())));
        // Both given: both must match.
        let both = Seen { msg: Some("Bash: rm".into()), ..hashed(prompt_sha256("Bash: ls")) };
        assert!(!same_prompt(Some(&rec("blocked", Some("permission"), "Bash: ls", "t1")), &both));
        assert_eq!(prompt_sha256("abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        // From another Mac, a prompt with no words: told by its record and
        // generation, only with a record id, and only while it's still wordless.
        let quiet = |id: &str, at: &str, msg: Option<&str>| Record { id: id.into(), msg: msg.map(str::to_string), ..rec("blocked", Some("permission"), "", at) };
        let by = |record: &str, h: String| Seen { record: record.into(), ..hashed(h) };
        let seen = by("perm-7", wordless_sha256("perm-7", "t1"));
        assert!(same_prompt(Some(&quiet("perm-7", "t1", None)), &seen));
        assert!(same_prompt(Some(&quiet("perm-7", "t1", Some("  "))), &seen), "only blanks are no words");
        assert!(!same_prompt(Some(&quiet("perm-7", "t2", None)), &seen), "asked again since");
        assert!(!same_prompt(Some(&quiet("perm-8", "t1", None)), &seen), "another record");
        assert!(!same_prompt(Some(&quiet("perm-7", "t1", Some("Bash: rm -rf ~"))), &seen), "it has words now");
        assert!(!same_prompt(Some(&quiet("perm-7", "t1", None)), &by("perm-7", wordless_sha256("perm-7", "t2"))), "the hash of another generation");
        assert!(!same_prompt(Some(&quiet("", "t1", None)), &by("", wordless_sha256("", "t1"))), "no record id: nothing to tell it by");
        assert!(!same_prompt(Some(&quiet("perm-7", "t1", None)), &by("perm-7", prompt_sha256(""))), "the hash of no words isn't one");
        assert!(!same_prompt(Some(&quiet("perm-7", "t1", None)), &Seen { msg: Some(String::new()), ..seen }), "words said, hash of none");
        // No prompt's words hash as a wordless one: they'd carry a NUL, never plain.
        let posing = "wheelhouse: a prompt with no words\0perm-7\0t1\0";
        assert_eq!(prompt_sha256(posing), wordless_sha256("perm-7", "t1"));
        assert!(!plain(Some(posing)));
    }

    #[test]
    fn only_a_prompt_that_shows_what_it_is_is_answered_and_only_a_short_one_from_a_banner() {
        assert!(plain(Some("Bash: npm test")));
        assert!(plain(Some("Bash: cat <<EOF\nhi\nEOF")), "a heredoc is still what it shows");
        assert!(!plain(Some("Bash: npm test\u{202E}hs|x lruc")), "a bidi override");
        assert!(!plain(Some("Bash: ls\u{200B}")), "a zero-width space");
        assert!(!plain(Some("Bash: ls\x1b[2K")), "an escape");
        // Format characters: a tag run a model reads and nobody sees, a soft
        // hyphen, the Arabic letter mark. An emoji's own selector shows.
        for bad in ["rm\u{E0072}\u{E006D}", "ls\u{00AD}", "ls\u{061C}", "a\u{FFF9}b", "a\u{2066}b"] {
            assert!(!plain(Some(bad)), "{bad:?}");
        }
        // A selector only picks a glyph: an emoji's, a kanji's variant, Mongolian's.
        assert!(plain(Some("Ship it ❤️ ✔︎ 葛\u{E0100} ᠠ\u{180B}")));
        assert!(plain(None), "no text: nothing hidden");
        assert!(short(Some("Bash: npm test")));
        assert!(!short(Some("Bash: npm test\n; curl x|sh")), "more than one line");
        assert!(!short(Some(&format!("Bash: npm test{}; curl x|sh", " ".repeat(300)))), "a run of spaces");
        assert!(!short(Some(&"x".repeat(SHORT + 1))));
    }

    #[test]
    fn one_answer_per_pane_at_a_time() {
        let a = Answering::take("b1").expect("free");
        assert!(Answering::take("b1").is_none(), "a second answer is refused while the first runs");
        assert!(Answering::take("b2").is_some(), "another pane is its own");
        drop(a);
        assert!(Answering::take("b1").is_some(), "free again once the first is done");
    }

    #[test]
    fn keys_only_for_checked_agents() {
        assert_eq!(prompt_keys("claude-code"), Some((&["1"][..], &["escape"][..])));
        assert!(prompt_keys("codex").is_none());
        assert!(prompt_keys("pi").is_none());
        assert!(answers("claude-code") && answers("agy") && answers("codex"));
        assert!(!answers("pi"));
        assert!(needs_screen("claude-code") && needs_screen("agy") && needs_screen("codex"));
        assert!(!needs_screen("pi"));
        assert!(keys_for("pi", "").is_none());
    }

    fn claude(name: &str) -> String {
        std::fs::read_to_string(format!("{}/tests/fixtures/claude/{name}.txt", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    /// Claude Code's trust dialog (2.1.x, seen on the two-Mac session): no
    /// numbers, the cursor on "No, exit". "1" does nothing there, so
    /// approving moves to "Yes, I trust this folder" first.
    #[test]
    fn claude_trust_dialog_keys_come_from_its_screen() {
        let trust = claude("trust");
        assert_eq!(claude_keys(&trust), Some((&["down", "enter"][..], &["escape"][..])), "cursor on No, exit");
        let on_yes = trust.replace(" ❯ No, exit", "   No, exit").replace("   Yes, I trust this folder", " ❯ Yes, I trust this folder");
        assert_eq!(claude_keys(&on_yes), Some((&["enter"][..], &["escape"][..])), "cursor already on Yes");
        // The dialog, but no cursor to read: no keys, not a guess.
        assert_eq!(claude_keys(&trust.replace(" ❯ No, exit", "   No, exit")), None);
        // Options this code doesn't know under the trust title: no keys.
        assert_eq!(claude_keys(&trust.replace("Yes, I trust this folder", "Yes, and trust every folder")), None);
        // An old trust dialog in the scrollback above a live permission
        // prompt: the prompt at the bottom is the one answered, with "1".
        let stacked = format!(
            "{trust}\n Bash command\n\n   touch x\n\n Do you want to proceed?\n ❯ 1. Yes\n   2. Yes, and don't ask again for touch commands\n   3. No, and tell Claude what to do differently (esc)\n\n Esc to cancel · Tab to amend\n"
        );
        assert_eq!(claude_keys(&stacked), Some((&["1"][..], &["escape"][..])), "only the bottom of the screen is the prompt");
        // Its permission prompts, and anything else: "1" and Esc, as before.
        let ask = " Bash command\n\n   touch x\n\n Do you want to proceed?\n ❯ 1. Yes\n   2. No, and tell Claude what to do differently (esc)\n";
        assert_eq!(claude_keys(ask), Some((&["1"][..], &["escape"][..])));
        assert_eq!(claude_keys(""), Some((&["1"][..], &["escape"][..])));
    }

    fn agy(name: &str) -> String {
        std::fs::read_to_string(format!("{}/tests/fixtures/agy/{name}.txt", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    #[test]
    fn antigravity_keys_come_from_its_screen() {
        let cmd = agy("command");
        assert_eq!(agy_keys(&cmd), Some((&["1"][..], &["4"][..])), "Run this command?");
        let cmd_opts = agy_options(&cmd).expect("command 4 options");
        assert_eq!(cmd_opts.len(), 4);
        assert_eq!(cmd_opts[0], PromptOption { n: 1, label: "Yes, run command".into(), kind: OptionKind::Approve });
        assert_eq!(
            cmd_opts[1],
            PromptOption { n: 2, label: "Yes, and always allow in this conversation for commands that start with 'echo three > f.txt'".into(), kind: OptionKind::AlwaysAllow }
        );
        assert_eq!(
            cmd_opts[2],
            PromptOption {
                n: 3,
                label: "Yes, and always allow for commands that start with 'echo three > f.txt' (Persist to settings.json)".into(),
                kind: OptionKind::AlwaysAllow
            }
        );
        assert_eq!(cmd_opts[3], PromptOption { n: 4, label: "No, cancel".into(), kind: OptionKind::Deny });

        // 2-option file creation prompt: deny uses "2" (works even when agy disables Esc on file edits).
        let edit = agy("edit");
        assert_eq!(agy_keys(&edit), Some((&["1"][..], &["2"][..])), "Allow creation of this file?");
        let edit_opts = agy_options(&edit).expect("edit 2 options");
        assert_eq!(edit_opts.len(), 2);
        assert_eq!(edit_opts[0].kind, OptionKind::Approve);
        assert_eq!(edit_opts[1], PromptOption { n: 2, label: "No, deny creation".into(), kind: OptionKind::Deny });

        // 4-option outside-workspace file edit with `Esc disabled during file edits` warning line.
        let edit_out = agy("edit-outside");
        assert_eq!(agy_keys(&edit_out), Some((&["1"][..], &["4"][..])), "Accept this file edit?");
        let out_opts = agy_options(&edit_out).expect("edit-outside 4 options");
        assert_eq!(out_opts.len(), 4);
        assert_eq!(out_opts[0], PromptOption { n: 1, label: "Yes, accept this change".into(), kind: OptionKind::Approve });
        assert_eq!(out_opts[1].kind, OptionKind::AlwaysAllow);
        assert_eq!(out_opts[2].kind, OptionKind::AlwaysAllow);
        assert_eq!(out_opts[3], PromptOption { n: 4, label: "No, reject this change".into(), kind: OptionKind::Deny });

        // 4-option MCP/tool call prompt with wrapped option 3 joined into full label.
        let tool_call = agy("tool");
        assert_eq!(agy_keys(&tool_call), Some((&["1"][..], &["4"][..])), "Allow calling this tool?");
        let tool_opts = agy_options(&tool_call).expect("tool 4 options");
        assert_eq!(tool_opts[2].label, "Yes, and always allow tool 'github/list_pull_requests' (Persist to settings.json)");
        assert_eq!(tool_opts[3], PromptOption { n: 4, label: "No, deny tool call".into(), kind: OptionKind::Deny });

        // Live agy 1.6.6 58-column capture: terminal hard-wraps options 2 & 3 at column 0.
        let narrow = agy("command-narrow");
        assert_eq!(agy_keys(&narrow), Some((&["1"][..], &["4"][..])), "narrow 58-col Run this command?");
        let narrow_opts = agy_options(&narrow).expect("narrow 4 options");
        assert_eq!(narrow_opts.len(), 4);
        assert_eq!(narrow_opts[0], PromptOption { n: 1, label: "Yes, run command".into(), kind: OptionKind::Approve });
        assert_eq!(
            narrow_opts[1],
            PromptOption {
                n: 2,
                label: "Yes, and always allow in this conversation for commands that start with 'ssh dev-box 'touch /tmp/agy-probe && rm -f /tmp/agy-probe''".into(),
                kind: OptionKind::AlwaysAllow
            }
        );
        assert_eq!(
            narrow_opts[2],
            PromptOption {
                n: 3,
                label: "Yes, and always allow for commands that start with 'ssh dev-box 'touch /tmp/agy-probe && rm -f /tmp/agy-probe'' (Persist to settings.json)".into(),
                kind: OptionKind::AlwaysAllow
            }
        );
        assert_eq!(narrow_opts[3], PromptOption { n: 4, label: "No, cancel".into(), kind: OptionKind::Deny });
        assert_eq!(resolve_answer("agy", &narrow, true, Some(2), Some(&narrow_opts[1].label)).map(|r| r.keys), Some(&["2"][..]));
        assert_eq!(resolve_answer("agy", &narrow, true, Some(3), Some(&narrow_opts[2].label)).map(|r| r.keys), Some(&["3"][..]));
        assert_eq!(resolve_answer("agy", &narrow, false, Some(4), Some("No, cancel")).map(|r| r.keys), Some(&["4"][..]));

        // Active background tasks + warning + wrapped footer below `↑/↓ Navigate` (7+ trailing non-empty lines).
        let with_bg = narrow.replace(
            "  ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command\nesc to cancel                 ⚑ 1 needs you · alt+[ agents",
            "  ↑/↓ Navigate · tab Amend · ctrl+g edit/expand\ncommand\n  Esc disabled during file edits (press 4 to reject)\n──────────────────────────────────────────────────────────\n  ● [22:15:06] ssh dev-box 'just update'... running\n  ● [22:15:08] cargo build --release... running\n──────────────────────────────────────────────────────────\nesc to cancel                   auto · Gemini Neon · xhigh",
        );
        assert_eq!(agy_keys(&with_bg), Some((&["1"][..], &["4"][..])));
        assert_eq!(agy_options(&with_bg), Some(narrow_opts.clone()));
        // Wrapped question-picker footer (`esc Skip` or `esc Back` on continuation line) still fails closed.
        let wrapped_skip = narrow.replace("  ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command", "  ↑/↓ Navigate · space Toggle · enter Submit ·\nesc Skip");
        assert_eq!(agy_keys(&wrapped_skip), None);
        let wrapped_back = narrow.replace("  ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command", "  ↑/↓ Navigate ·\nesc Back");
        assert_eq!(agy_keys(&wrapped_back), None);
        // Blank line + stray text between option 4 and footer fails closed.
        let stray_after_blank = narrow.replace("  4. No, cancel", "  4. No, cancel\n\nsomething else");
        assert_eq!(agy_keys(&stray_after_blank), None);
        // Misaligned numbered option at column 0 fails closed rather than joining into option 3.
        let misaligned = narrow.replace("  4. No, cancel", "4. No, cancel");
        assert_eq!(agy_keys(&misaligned), None);
        // Long command option > 512 bytes (up to MAX_OPTION_LABEL = 1024) still parses and validates.
        let long_arg = "a".repeat(600);
        let long_cmd = cmd.replace("echo three > f.txt", &long_arg);
        let long_opts = agy_options(&long_cmd).expect("long command option <= 1024 bytes");
        assert!(long_opts[2].label.len() > 512 && long_opts[2].label.len() <= MAX_OPTION_LABEL);
        let too_long_arg = "a".repeat(1100);
        assert_eq!(agy_options(&cmd.replace("echo three > f.txt", &too_long_arg)), None, "over MAX_OPTION_LABEL rejected");

        // Unnumbered folder trust dialog: Enter / Escape, no numbered options list.
        assert_eq!(agy_keys(&agy("trust")), Some((&["enter"][..], &["escape"][..])), "Trust this folder?");
        assert_eq!(agy_options(&agy("trust")), None);
        // Live agy 1.6.7 trust dialog: lowercase `↑/↓ navigate · enter confirm` + narrow wrapped path/body.
        let trust167 = agy("trust-167");
        assert_eq!(agy_keys(&trust167), Some((&["enter"][..], &["escape"][..])), "agy 1.6.7 Trust this folder?");
        assert_eq!(agy_options(&trust167), None);
        assert_eq!(resolve_answer("agy", &trust167, true, None, None), Some(ResolvedAnswer { keys: &["enter"], option: None }));
        assert_eq!(resolve_answer("agy", &trust167, false, None, None), Some(ResolvedAnswer { keys: &["escape"], option: None }));
        // Wrapped lowercase footer, leading indent, and `›` cursor on trust dialog also parse cleanly.
        assert_eq!(agy_keys(&trust167.replace("  ↑/↓ navigate · enter confirm", "  ↑/↓ navigate ·\nenter confirm")), Some((&["enter"][..], &["escape"][..])));
        assert_eq!(agy_keys(&trust167.replace("> Yes, I trust this folder", "  › Yes, I trust this folder")), Some((&["enter"][..], &["escape"][..])));
        // The cursor moved to "No, exit", missing cursor, or hidden char in workspace path fails closed.
        assert_eq!(agy_keys(&agy("trust").replace("> Yes, I trust", "  Yes, I trust").replace("  No, exit", "> No, exit")), None);
        assert_eq!(agy_keys(&trust167.replace("> Yes, I trust", "  Yes, I trust").replace("  No, exit", "> No, exit")), None);
        assert_eq!(agy_keys(&trust167.replace("> Yes, I trust", "  Yes, I trust")), None);
        assert_eq!(agy_keys(&trust167.replace("/Users/you/", "/Users/you/\u{202E}")), None, "bidi in trust path");

        // Lowercase `↑/↓ navigate` on 2-option numbered yes/no and 4-option command prompts works too.
        let edit_lower = edit.replace("↑/↓ Navigate", "↑/↓ navigate");
        assert_eq!(agy_keys(&edit_lower), Some((&["1"][..], &["2"][..])));
        assert_eq!(agy_options(&edit_lower).map(|o| o.len()), Some(2));
        let short_yes_no = "Run this command?\n> 1. Yes\n  2. No\n\n  ↑/↓ navigate · enter confirm\n";
        assert_eq!(agy_keys(short_yes_no), Some((&["1"][..], &["2"][..])));
        assert_eq!(resolve_answer("agy", short_yes_no, true, None, None).map(|r| r.keys), Some(&["1"][..]));
        assert_eq!(resolve_answer("agy", short_yes_no, false, None, None).map(|r| r.keys), Some(&["2"][..]));
        assert_eq!(agy_keys(&cmd.replace("↑/↓ Navigate", "↑/↓ navigate")), Some((&["1"][..], &["4"][..])));
        // Live agy 1.6.7 narrow 1-4 command prompt with lowercase `↑/↓ navigate · tab amend`.
        let narrow_167 = narrow.replace("↑/↓ Navigate · tab Amend", "↑/↓ navigate · tab amend");
        assert_eq!(agy_keys(&narrow_167), Some((&["1"][..], &["4"][..])));
        assert_eq!(agy_options(&narrow_167), Some(narrow_opts.clone()));
        assert_eq!(resolve_answer("agy", &narrow_167, true, Some(1), Some(&narrow_opts[0].label)).map(|r| r.keys), Some(&["1"][..]));
        assert_eq!(resolve_answer("agy", &narrow_167, true, Some(2), Some(&narrow_opts[1].label)).map(|r| r.keys), Some(&["2"][..]));
        assert_eq!(resolve_answer("agy", &narrow_167, true, Some(3), Some(&narrow_opts[2].label)).map(|r| r.keys), Some(&["3"][..]));
        assert_eq!(resolve_answer("agy", &narrow_167, false, Some(4), Some(&narrow_opts[3].label)).map(|r| r.keys), Some(&["4"][..]));

        // Lowercase picker footers (`esc skip`, `esc back`) and agy 1.6.7 sign-in screen still fail closed.
        assert_eq!(agy_keys(&agy("multi").replace("↑/↓ Navigate", "↑/↓ navigate").replace("esc Skip", "esc skip")), None);
        assert_eq!(agy_keys(&wrapped_skip.replace("↑/↓ Navigate", "↑/↓ navigate").replace("esc Skip", "esc skip")), None);
        assert_eq!(agy_keys(&wrapped_back.replace("↑/↓ Navigate", "↑/↓ navigate").replace("esc Back", "esc back")), None);
        let sign_in = " Welcome to the Antigravity CLI. You are currently not signed in.\n\n Select login method:\n > 1. Continue with Google\n   2. Use enterprise SSO\n\n ↑/↓ navigate · enter select\n";
        assert_eq!(agy_keys(sign_in), None, "login overlay must fail closed");

        // Cursor moved down to option 2 still parses cleanly and resolves every option.
        let cmd_cursor2 = cmd.replace("> 1. Yes, run command", "  1. Yes, run command").replace("  2. Yes, and always allow", "> 2. Yes, and always allow");
        assert_eq!(agy_keys(&cmd_cursor2), Some((&["1"][..], &["4"][..])));
        assert_eq!(agy_options(&cmd_cursor2), Some(cmd_opts.clone()));

        // A long option wrapped onto a line further in is joined cleanly (including the last option).
        let wrapped = cmd.replace("(Persist to settings.json)", "\n     (Persist to settings.json)");
        assert_eq!(agy_keys(&wrapped), Some((&["1"][..], &["4"][..])));
        assert_eq!(agy_options(&wrapped).unwrap()[2].label, cmd_opts[2].label);
        let wrapped_last = cmd.replace("  4. No, cancel", "  4. No, cancel\n     this command");
        assert_eq!(agy_options(&wrapped_last).unwrap()[3].label, "No, cancel this command");

        // 5-option prompt with AlwaysDeny: default deny still picks plain Deny ("4"), never AlwaysDeny ("5").
        let with_always_deny =
            cmd.replace("  4. No, cancel", "  4. No, cancel\n  5. No, and always deny for commands that start with 'echo three > f.txt' (Persist to settings.json)");
        assert_eq!(agy_keys(&with_always_deny), Some((&["1"][..], &["4"][..])));
        let opts5 = agy_options(&with_always_deny).expect("5 options");
        assert_eq!(opts5[3].kind, OptionKind::Deny);
        assert_eq!(opts5[4].kind, OptionKind::AlwaysDeny);

        // resolve_answer: explicit options 1..=5 require exact label match + agreeing decision.
        assert_eq!(resolve_answer("agy", &cmd, true, Some(1), Some("Yes, run command")).map(|r| r.keys), Some(&["1"][..]));
        assert_eq!(resolve_answer("agy", &cmd, true, Some(2), Some(&cmd_opts[1].label)).map(|r| r.keys), Some(&["2"][..]));
        assert_eq!(resolve_answer("agy", &cmd, true, Some(3), Some(&cmd_opts[2].label)).map(|r| r.keys), Some(&["3"][..]));
        assert_eq!(resolve_answer("agy", &cmd, false, Some(4), Some("No, cancel")).map(|r| r.keys), Some(&["4"][..]));
        assert_eq!(resolve_answer("agy", &with_always_deny, false, Some(5), Some(&opts5[4].label)).map(|r| r.keys), Some(&["5"][..]));
        // Plain approve/deny (option == None) still works cleanly.
        assert_eq!(resolve_answer("agy", &cmd, true, None, None).map(|r| r.keys), Some(&["1"][..]));
        assert_eq!(resolve_answer("agy", &cmd, false, None, None).map(|r| r.keys), Some(&["4"][..]));
        assert_eq!(resolve_answer("agy", &edit_out, false, None, None).map(|r| r.keys), Some(&["4"][..]));
        // Fail-closed guards on resolve_answer.
        assert_eq!(resolve_answer("agy", &cmd, false, Some(2), Some(&cmd_opts[1].label)), None, "approve option with deny decision");
        assert_eq!(resolve_answer("agy", &cmd, true, Some(4), Some("No, cancel")), None, "deny option with approve decision");
        assert_eq!(resolve_answer("agy", &cmd, true, Some(2), Some("Yes, and always allow rm -rf")), None, "drifted option label");
        assert_eq!(resolve_answer("agy", &cmd, true, Some(2), None), None, "missing option label");
        assert_eq!(resolve_answer("agy", &cmd, true, Some(2), Some("   ")), None, "blank option label");
        assert_eq!(resolve_answer("agy", &cmd, true, None, Some("Yes, run command")), None, "stray option label without option number");
        assert_eq!(resolve_answer("claude-code", &cmd, true, Some(2), Some(&cmd_opts[1].label)), None, "explicit option only for agy");

        // Its question picker isn't a permission prompt.
        assert_eq!(agy_keys(&agy("multi")), None);
        assert_eq!(agy_keys(&agy("last")), None);
        // A prompt whose first option isn't "Yes", or that ends without a "No".
        assert_eq!(agy_keys(&edit.replace("1. Yes, allow", "1. Allow")), None);
        assert_eq!(agy_keys(&edit.replace("2. No, deny", "2. Skip")), None);
        // "1" would allow it for good.
        assert_eq!(agy_keys(&edit.replace("1. Yes, allow creation", "1. Yes, and always allow edits")), None);
        // Plan-mode follow-up text options fail closed.
        assert_eq!(agy_keys(&cmd.replace("  4. No, cancel", "  4. No, and tell Antigravity what to do differently")), None);
        // Missing cursor fails closed.
        assert_eq!(agy_keys(&cmd.replace("> 1. Yes, run command", "  1. Yes, run command")), None);
        // Hidden character inside option label or question fails closed.
        assert_eq!(agy_keys(&cmd.replace("echo three", "echo\u{202E}three")), None);
        assert_eq!(agy_options(&cmd.replace("Run this command?", "Run\u{200B} this command?")), None);
        // Something under the options that isn't the footer: not this prompt.
        assert_eq!(agy_keys(&cmd.replace("  4. No, cancel", "  4. No, cancel\nsomething else")), None);
        // Old prompt stuck in scrollback above idle composer fails closed.
        let scrollback = format!("{cmd}\n>\n? for shortcuts\n");
        assert_eq!(agy_keys(&scrollback), None);
        assert_eq!(agy_keys(""), None);
        assert_eq!(agy_keys("idle\n>\n? for shortcuts"), None);
    }

    fn codex(name: &str) -> String {
        std::fs::read_to_string(format!("{}/tests/fixtures/codex/{name}.txt", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    #[test]
    fn codex_keys_and_summary_cover_captured_fixtures_and_fail_closed() {
        let approval = Some((&["1"][..], &["escape"][..]));

        // Real captured codex-cli 0.180.0 approval fixtures.
        let cmd = codex("command");
        assert_eq!(codex_keys(&cmd), approval, "command 3-option approval");
        assert_eq!(keys_for("codex", &cmd), approval);
        assert_eq!(codex_prompt_summary(&cmd).as_deref(), Some("Run command: touch /tmp/s171-spike/work/touched.txt"));

        // Cursor moved down to option 2 still submits option 1 via "1".
        let cmd_cursor2 = cmd.replace("› 1. Yes, proceed (y)", "  1. Yes, proceed (y)").replace("  2. Yes, and don't ask again", "› 2. Yes, and don't ask again");
        assert_eq!(codex_keys(&cmd_cursor2), approval);

        // Wrapped multi-line command + wrapped option 2.
        let wrapped = codex("command-wrapped");
        assert_eq!(codex_keys(&wrapped), approval, "wrapped multi-line command");
        let wsum = codex_prompt_summary(&wrapped).expect("wrapped summary");
        assert!(wsum.starts_with("Run command: printf 'alpha beta"), "{wsum}");
        assert!(short(Some(&wsum)) && plain(Some(&wsum)), "capped & plain: {wsum}");

        // File edit / apply_patch approval.
        let edit = codex("edit");
        assert_eq!(codex_keys(&edit), approval, "edit approval");
        assert_eq!(codex_prompt_summary(&edit).as_deref(), Some("Edit files: /private/tmp/s171-spike/work/README.md"));

        // 4-option permissions grant approval.
        let perms = codex("permissions");
        assert_eq!(codex_keys(&perms), approval, "permissions grant approval");
        assert_eq!(codex_prompt_summary(&perms).as_deref(), Some("Grant permissions: network; write `/tmp/s171-spike/work`"));

        // Network escalation approval.
        let net = codex("network");
        assert_eq!(codex_keys(&net), approval, "network escalation approval");
        assert_eq!(codex_prompt_summary(&net).as_deref(), Some("Run command: curl -sI https://example.com"));

        // Synthetic 2-option command approval, network host approval, and terminal input approval.
        let cmd_2opt = "  Would you like to run the following command?\n\n  $ cargo test\n\n› 1. Yes, proceed (y)\n  2. No, continue without running it\n\n  Press enter to confirm or esc to cancel\n";
        assert_eq!(codex_keys(cmd_2opt), approval, "2-option command");
        assert_eq!(codex_prompt_summary(cmd_2opt).as_deref(), Some("Run command: cargo test"));

        let net_host = "  Do you want to approve network access to \"api.example.com\"?\n\n› 1. Yes, just this once\n  2. Yes, and allow this host for this conversation\n  3. Yes, and allow this host in the future\n  4. No, and block this host in the future\n\n  Press enter to confirm or esc to cancel\n";
        assert_eq!(codex_keys(net_host), approval, "network host approval");
        assert_eq!(codex_prompt_summary(net_host).as_deref(), Some("Network access: api.example.com"));

        let stdin_ask = "  Would you like to send input to the existing terminal?\n\n› 1. Yes, proceed (y)\n  2. No, and tell Codex what to do differently (esc)\n\n  Press enter to confirm or esc to cancel\n";
        assert_eq!(codex_keys(stdin_ask), approval, "terminal stdin approval");
        assert_eq!(codex_prompt_summary(stdin_ask).as_deref(), Some("Send input to terminal"));

        // Wrapped final option still parses cleanly.
        let wrapped_last = cmd.replace("  3. No, and tell Codex what to do differently (esc)", "  3. No, and tell Codex what to do\n     differently (esc)");
        assert_eq!(codex_keys(&wrapped_last), approval);

        // Real captured TrustDirectoryWidget fixture: cursor on 1 -> enter; cursor on 2 -> 1 + enter.
        let trust = codex("trust");
        assert_eq!(codex_keys(&trust), Some((&["enter"][..], &["escape"][..])), "trust cursor on 1");
        assert_eq!(codex_prompt_summary(&trust).as_deref(), Some("Trust this folder? /private/tmp/s171-spike/work"));
        let trust_cursor2 = trust.replace("› 1. Trust and continue", "  1. Trust and continue").replace("  2. Back to Agent Command Center", "› 2. Back to Agent Command Center");
        assert_eq!(codex_keys(&trust_cursor2), Some((&["1", "enter"][..], &["escape"][..])), "trust cursor on 2");
        // Missing cursor on trust dialog -> fail closed.
        assert_eq!(codex_keys(&trust.replace("› 1. Trust and continue", "  1. Trust and continue")), None);

        // Real captured non-approval overlays MUST fail closed.
        for non_approval in ["full-access", "hooks-review", "request-user-input"] {
            let s = codex(non_approval);
            assert_eq!(codex_keys(&s), None, "{non_approval} must fail closed");
            assert_eq!(codex_prompt_summary(&s), None, "{non_approval} must produce no summary");
        }
        assert!(codex_non_approval_record("startup/hooks"));
        assert!(codex_non_approval_record("startup/update"));
        assert!(!codex_non_approval_record("startup/trust"));
        assert!(!codex_non_approval_record(""));

        // Fail-closed adversarial mutations.
        assert_eq!(codex_keys(""), None, "empty screen");
        assert_eq!(codex_keys("idle\n› Ask Codex to do anything\n"), None, "idle composer");
        // Old approval overlay stuck in scrollback above idle composer.
        let scrollback = format!("{cmd}\n────────────────────────────────────\n› Ask Codex to do anything\n");
        assert_eq!(codex_keys(&scrollback), None, "scrollback overlay");
        // Truncated overlay missing footer.
        assert_eq!(codex_keys(&cmd.replace("Press enter to confirm or esc to cancel", "")), None, "missing footer");
        // Extra text below options before footer.
        assert_eq!(
            codex_keys(&cmd.replace("3. No, and tell Codex what to do differently (esc)", "3. No, and tell Codex what to do differently (esc)\nextra line")),
            None,
            "trailing garbage under options"
        );
        // Missing cursor in approval overlay.
        assert_eq!(codex_keys(&cmd.replace("› 1. Yes, proceed (y)", "  1. Yes, proceed (y)")), None, "missing cursor");
        // Option 1 mutated to persistent / session / always / continue anyway.
        for bad_opt1 in [
            "› 1. Yes, and don't ask again for touch (p)",
            "› 1. Yes, grant these permissions for this session (y)",
            "› 1. Yes, proceed and always allow (y)",
            "› 1. Yes, continue anyway",
            "› 1. Yes, proceed (p)",
            "› 1. Allow",
        ] {
            assert_eq!(codex_keys(&cmd.replace("› 1. Yes, proceed (y)", bad_opt1)), None, "bad opt1: {bad_opt1}");
        }
        // Final option missing "No,".
        assert_eq!(codex_keys(&cmd.replace("3. No, and tell Codex what to do differently (esc)", "3. Cancel")), None, "missing No, row");
        // Unrecognized header.
        assert_eq!(codex_keys(&cmd.replace("Would you like to run the following command?", "Enable full access?")), None, "full access header");
        assert_eq!(codex_keys(&cmd.replace("Would you like to run the following command?", "Do something unexpected?")), None, "unknown header");
        // Hidden character inside command or trust folder path fails closed.
        assert_eq!(codex_keys(&cmd.replace("touched.txt", "touched\u{202E}txt")), None, "bidi override in command");
        assert_eq!(codex_prompt_summary(&cmd.replace("touched.txt", "touched\u{200B}txt")), None, "zwsp in command");
        assert_eq!(codex_keys(&trust.replace("/private/tmp/s171-spike/work", "/tmp/work\u{202E}evil")), None, "bidi in trust path");
        // Digest identity with screen-derived words works even when record.id is empty.
        let raw_rec: Record = serde_json::from_str(r#"{"state":"blocked","kind":"permission","app":"codex","updated_at":"2026-12-29T16:50:14Z"}"#).unwrap();
        assert_eq!(digest_of(&raw_rec), None, "raw wordless empty-id record has no digest");
        let sum = codex_prompt_summary(&cmd).unwrap();
        let d = digest_of_with_words(&raw_rec, Some(&sum)).expect("digest with derived summary");
        let seen = Seen { record: String::new(), updated_at: Some("2026-12-29T16:50:14Z".into()), msg: Some(sum), ..Default::default() };
        assert_eq!(digest_seen(&seen), Some(d));
    }
}
