//! Input readiness (docs/fleet-v2.md §3.9, §8.5) [Yard 8]: what a pane
//! would do with text typed now. Claude Code's screen is read with
//! deckhand's `classify`, ported as it is (Yard's POC, `deckhand/src/main.rs`);
//! other agents by their program status only.
//!
//! §8.5 names it `runtime::readiness`. It lives here, in the worker, since
//! `src/runtime/` isn't M1-C's; a re-export there is one line for its owner.

use crate::execution::input::InputReadiness;
use crate::execution::spec::AgentApp;

/// Dialogs that are safe to close with Esc: notices and upsells, never a
/// permission or trust prompt.
const DISMISSABLE: &[&str] = &["Flicker-free output"];

/// What the pane would do with text typed now. `lines` is the bottom of the
/// screen (Claude Code only), `state` the root record's program status.
pub fn readiness(app: AgentApp, lines: &[String], state: Option<&str>) -> InputReadiness {
    match app {
        AgentApp::ClaudeCode => classify(lines, state),
        _ => match state {
            Some("idle" | "done") => InputReadiness::Ready,
            Some("working") => InputReadiness::Busy,
            Some("blocked") => InputReadiness::Dialog { title: "waiting on a person".into(), dismissable: false },
            _ => InputReadiness::Unknown,
        },
    }
}

/// deckhand's `classify`: Claude Code's screen and its program status.
fn classify(lines: &[String], state: Option<&str>) -> InputReadiness {
    let text = lines.join("\n");
    let has = |s: &str| text.contains(s);
    if has("Select login method") || has("Paste code here") || has("Not logged in") || has("Please run /login") {
        return InputReadiness::SignIn;
    }
    let dialog_marks = ["enter to confirm", "Enter to confirm", "esc to cancel", "Esc to cancel", "Esc to exit", "Press Enter to continue"];
    if dialog_marks.iter().any(|m| has(m)) || state == Some("blocked") {
        let title = lines
            .iter()
            .map(|l| l.trim())
            .find(|l| !l.is_empty() && !is_rule(l) && !l.starts_with('❯') && !l.starts_with(|c: char| c.is_ascii_digit()))
            .unwrap_or("dialog")
            .to_string();
        let dismissable = DISMISSABLE.iter().any(|d| has(d));
        return InputReadiness::Dialog { title, dismissable };
    }
    if state == Some("working") || has("esc to interrupt") {
        return InputReadiness::Busy;
    }
    // The input box near the bottom: a rule, then "❯" and what's in the box.
    // Empty, or Claude Code's own placeholder (`Try "…"`), means ready.
    // Anything else is a draft someone typed, and typing more would mix the two.
    let n = lines.len();
    for i in n.saturating_sub(8)..n {
        let l = lines[i].trim();
        if let Some(rest) = l.strip_prefix('❯')
            && i > 0
            && is_rule(lines[i - 1].trim())
        {
            let rest = rest.trim();
            return if rest.is_empty() || rest.starts_with("Try \"") { InputReadiness::Ready } else { InputReadiness::Draft };
        }
    }
    InputReadiness::Unknown
}

fn is_rule(l: &str) -> bool {
    l.chars().count() >= 8 && l.chars().all(|c| c == '─' || c == '╌')
}

#[cfg(test)]
mod tests {
    //! deckhand's own cases, ported as they are.
    use super::*;

    fn lines(s: &str) -> Vec<String> {
        s.lines().map(str::to_string).collect()
    }

    fn classify(lines: &[String], state: Option<&str>) -> InputReadiness {
        readiness(AgentApp::ClaudeCode, lines, state)
    }

    #[test]
    fn ready_prompt() {
        let s = "● noted\n\n────────────────\n❯\n────────────────\n  ⏵⏵ auto mode on (shift+tab to cycle)";
        assert_eq!(classify(&lines(s), Some("done")), InputReadiness::Ready);
    }

    #[test]
    fn placeholder_is_ready_draft_is_not() {
        let fresh = " ▝▝   ▝▝   ~/work/demo\n────────────────\n❯ Try \"how do I log an error?\"\n────────────────\n  ⏵⏵ auto mode on";
        assert_eq!(classify(&lines(fresh), None), InputReadiness::Ready);
        let draft = "────────────────\n❯ half a thought\n────────────────\n  ⏵⏵ auto mode on";
        assert_eq!(classify(&lines(draft), Some("idle")), InputReadiness::Draft);
    }

    #[test]
    fn upsell_dialog_is_dismissable() {
        let s = "  · Flicker-free output: no more flashing\n\n  ❯ 1. Yes, try it\n    2. Not now\n\n  enter to confirm · esc to cancel";
        assert!(matches!(classify(&lines(s), None), InputReadiness::Dialog { dismissable: true, .. }));
    }

    #[test]
    fn trust_dialog_is_not() {
        let s = " Accessing workspace:\n\n /home/agent/work\n\n ❯ No, exit\n   Yes, I trust this folder\n\n enter to confirm · esc to cancel";
        assert_eq!(classify(&lines(s), None), InputReadiness::Dialog { title: "Accessing workspace:".into(), dismissable: false });
    }

    #[test]
    fn sign_in_and_busy() {
        assert_eq!(classify(&lines(" Select login method:\n ❯ 1. Claude account"), None), InputReadiness::SignIn);
        assert_eq!(classify(&lines("✻ Working… (esc to interrupt)"), Some("working")), InputReadiness::Busy);
    }

    /// Other agents: their program status alone; none is unknown.
    #[test]
    fn other_agents_by_status_only() {
        assert_eq!(readiness(AgentApp::Codex, &[], Some("idle")), InputReadiness::Ready);
        assert_eq!(readiness(AgentApp::Pi, &[], Some("working")), InputReadiness::Busy);
        assert!(matches!(readiness(AgentApp::Agy, &[], Some("blocked")), InputReadiness::Dialog { dismissable: false, .. }));
        assert_eq!(readiness(AgentApp::Codex, &[], None), InputReadiness::Unknown);
    }
}
