//! Input readiness and delivery. These are
//! deckhand's proven rules, and its serde form (`tag = "input"`, snake case).

use serde::{Deserialize, Serialize};

use super::ids::{BindingGen, BindingId, DeliveryId, Digest};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "input", rename_all = "snake_case")]
pub enum InputReadiness {
    Ready,                                       // the prompt is empty and waiting
    Busy,                                        // in a turn
    Dialog { title: String, dismissable: bool }, // a permission prompt, picker or notice
    SignIn,                                      // wants a person to sign in
    Draft,                                       // someone typed and didn't send
    Unknown,                                     // starting, or an unrecognized screen
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Delivery {
    pub delivery: DeliveryId, // at most once per id, ever
    pub binding: BindingId,
    pub generation: BindingGen, // refused unless it's the binding's current one
    pub kind: DeliveryKind,
    pub text: String, // exact text; never a key sequence
    /// How long the worker may wait for Ready (a turn ending, startup).
    pub wait_ms: u64,
    pub dismiss_safe_dialogs: bool,
    /// Type mid-turn into a working agent (Claude Code, Codex, Antigravity)
    /// rather than waiting for Ready between turns.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub steer: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryKind {
    InitialPrompt,
    Message,
    Instruction,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "disposition", rename_all = "snake_case")]
pub enum DeliveryDisposition {
    Delivered { started: bool },                                // pasted and submitted; `started`: a turn began
    Refused { readiness: InputReadiness, screen: Vec<String> }, // nothing typed; last 12 lines
    Uncertain { why: String },                                  // may be in the pane (runtime::MaybeTyped): never retyped
    Stale,                                                      // the binding or generation moved on
    Duplicate { first: Box<DeliveryDisposition> },              // the id was seen: its first disposition
}

/// The owner's answer to a permission prompt, by binding. The worker reads
/// the prompt again and presses its key only if it's the one the person
/// saw. Its disposition comes back as `Delivered` under `nonce`:
/// `Delivered` is confirmed, `Stale` and `Refused` press nothing.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Answer {
    pub nonce: DeliveryId, // the tap's: at most once per nonce, ever; a delivery ID
    pub binding: BindingId,
    pub generation: BindingGen, // refused unless it's the binding's current one
    pub prompt: Digest,         // the prompt the person saw: `approve::prompt_digest`
    pub choice: AnswerChoice,
    pub issued_at_ms: u64, // the control plane's clock
    pub ttl_ms: u32,       // refused once this long has passed, by the worker's clock
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerChoice {
    Approve,
    Deny,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn readiness_matches_deckhands_409_body() {
        assert_eq!(serde_json::to_value(InputReadiness::Ready).unwrap(), json!({"input": "ready"}));
        let d = InputReadiness::Dialog { title: "Trust this folder?".into(), dismissable: false };
        assert_eq!(serde_json::to_value(&d).unwrap(), json!({"input": "dialog", "title": "Trust this folder?", "dismissable": false}));
        assert_eq!(serde_json::from_value::<InputReadiness>(json!({"input": "sign_in"})).unwrap(), InputReadiness::SignIn);
    }

    #[test]
    fn a_duplicate_carries_its_first_disposition() {
        let first = DeliveryDisposition::Refused { readiness: InputReadiness::Draft, screen: vec!["> half a thought".into()] };
        let dup = DeliveryDisposition::Duplicate { first: Box::new(first) };
        let v = serde_json::to_value(&dup).unwrap();
        assert_eq!(v, json!({"disposition": "duplicate", "first": {"disposition": "refused", "readiness": {"input": "draft"}, "screen": ["> half a thought"]}}));
        let back: DeliveryDisposition = serde_json::from_value(v).unwrap();
        assert!(matches!(back, DeliveryDisposition::Duplicate { first } if matches!(*first, DeliveryDisposition::Refused { .. })));
    }
}
