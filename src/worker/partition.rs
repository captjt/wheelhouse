//! `worker::Partition` (docs/fleet-v2.md §8.1, §11, B6): the blocks this
//! worker holds, in memory, each with the control plane and attempt it
//! holds it for. A pane held for a **remote** control plane (the Studio,
//! on the laptop in M2) is the worker's alone: the legacy hub beside it
//! never adopts it, never makes a docket for it, never types into it, and
//! routes its hooks here (§10.7 step 3).
//!
//! - Filled from `Bound` or `Registered`, rebuilt at boot from the
//!   launches that haven't ended (N8), and each sweep from the journal.
//! - An embedded attempt's block leaves at `Settle` or its end. A remote
//!   one's stays until its end is acknowledged by its control plane (S9
//!   note): the sweep lets it go once its launch is over and nothing on
//!   its stream waits for an ack.
//! - Its lock is a leaf: never held while another lock is taken, and read
//!   by `agents::hook` and the pane-keyed legacy routes without a journal
//!   read (B6).

use anyhow::Result;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use super::Worker;
use super::journal::Launch;
use crate::execution::ids::{AttemptRef, ControlId};
use crate::execution::wire::{EventBody, Lane, Stream};

/// Whom the worker holds a block for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Held {
    pub control: ControlId,
    pub attempt: AttemptRef,
    /// For a remote control plane: the block isn't the legacy hub's at all.
    pub remote: bool,
}

/// The blocks this worker holds. A block whose launch isn't read yet (a
/// wrapper's registration, before the sweep places it) is held for no one
/// known: it counts as the worker's, never as a remote control plane's.
#[derive(Clone, Default)]
pub struct Partition {
    held: Arc<RwLock<BTreeMap<String, Option<Held>>>>,
    /// Each remote control plane's name (`Pin::name`), for what the legacy
    /// routes say without reading the journal.
    names: Arc<RwLock<BTreeMap<ControlId, String>>>,
}

impl Partition {
    fn read(&self) -> std::sync::RwLockReadGuard<'_, BTreeMap<String, Option<Held>>> {
        self.held.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, BTreeMap<String, Option<Held>>> {
        self.held.write().unwrap_or_else(|e| e.into_inner())
    }

    /// A remote control plane's name, as its pin gives it.
    pub fn name(&self, control: ControlId) -> Option<String> {
        self.names.read().unwrap_or_else(|e| e.into_inner()).get(&control).cloned()
    }

    fn named(&self, control: ControlId) -> bool {
        self.names.read().unwrap_or_else(|e| e.into_inner()).contains_key(&control)
    }

    pub(super) fn set_name(&self, control: ControlId, name: String) {
        self.names.write().unwrap_or_else(|e| e.into_inner()).insert(control, name);
    }

    /// Whether the worker holds `block`, for any control plane.
    pub fn contains(&self, block: &str) -> bool {
        self.read().contains_key(block)
    }

    /// Hold `block`, for whom it's held not known yet: what's known stays.
    pub fn insert(&self, block: &str) {
        self.write().entry(block.to_string()).or_insert(None);
    }

    /// Hold `block` for `held`.
    pub fn hold(&self, block: &str, held: Held) {
        self.write().insert(block.to_string(), Some(held));
    }

    /// Whom `block` is held for, when it's a remote control plane (B6).
    pub fn remote(&self, block: &str) -> Option<Held> {
        self.read().get(block).copied().flatten().filter(|h| h.remote)
    }

    pub fn remove(&self, block: &str) {
        self.write().remove(block);
    }

    pub fn blocks(&self) -> std::collections::BTreeSet<String> {
        self.read().keys().cloned().collect()
    }

    /// Every block held for a remote control plane, with whom.
    pub fn remotes(&self) -> Vec<(String, Held)> {
        self.read().iter().filter_map(|(b, h)| h.filter(|h| h.remote).map(|h| (b.clone(), h))).collect()
    }
}

impl Worker {
    /// Hold a launch's block for its control plane.
    pub(crate) fn hold_block(&self, control: ControlId, attempt: AttemptRef, block: &str) {
        let remote = self.held_as(control);
        self.partition.hold(block, Held { control, attempt, remote });
    }

    /// Whether a block held for `control` is a remote control plane's, with
    /// its name kept for the legacy routes. Reads the journal: never under
    /// its lock.
    fn held_as(&self, control: ControlId) -> bool {
        let remote = self.is_remote(control);
        if remote
            && !self.partition.named(control)
            && let Some(p) = self.pins().ok().and_then(|ps| ps.into_iter().find(|p| p.control == control))
        {
            self.partition.set_name(control, p.name());
        }
        remote
    }

    /// A launch's end let go of its block: an embedded one's at once; a
    /// remote one's stays until its end is acknowledged (S9 note), which
    /// [`Worker::refresh_partition`] sees.
    pub(crate) fn release_block(&self, control: ControlId, block: &str) {
        if !self.is_remote(control) {
            self.partition.remove(block);
        }
    }

    /// Each sweep: every open launch's block is held for its control plane
    /// (a registration may have come before its create's reply), and a
    /// remote block whose launch is over and whose stream has nothing left
    /// to acknowledge is let go.
    pub(crate) fn refresh_partition(&self, open: &[Launch]) {
        for l in open {
            let Some(b) = l.block() else { continue };
            let remote = self.held_as(l.control);
            // Held only while it's still open, as read under the journal's
            // lock: an end or a Settle that let go of it since `open` was
            // read isn't undone (M2-B r1, N4). The partition's lock is a
            // leaf, so taking it here takes nothing else.
            let _ = self.read(|t| {
                if still_open(t, l)? {
                    self.partition.hold(b, Held { control: l.control, attempt: l.attempt, remote });
                }
                Ok(())
            });
        }
        for (block, h) in self.partition.remotes() {
            if open.iter().any(|l| l.block() == Some(block.as_str())) {
                continue;
            }
            let waiting = self.read(|t| t.unacked_on(h.control, &Stream::Attempt { attempt: h.attempt })).unwrap_or(1);
            if waiting == 0 {
                self.partition.remove(&block);
            }
        }
    }

    /// A hook from a pane held for a remote control plane that reached the
    /// legacy hub's socket (its pane lost `WH_SOCKET`, say after a Rex
    /// restore): a `Hook` event on its attempt's stream, never a docket
    /// here (§10.7 step 3, B6). Called with no hub lock held.
    pub fn hook_remote(&self, h: Held, event: &str, agent: &str, payload: &Value) -> Result<Value> {
        self.emit(h.control, h.attempt, Lane::Run, hook_event(event, agent, payload))?;
        Ok(json!({ "worker": true, "control": h.control, "run": h.attempt.run, "attempt": h.attempt.n }))
    }
}

/// Whether `l` is still open as `t` reads it: its binding's newest spawn,
/// not void, its reservation still held (as `open_launches` keeps it).
fn still_open(t: &super::journal::Tx<'_>, l: &Launch) -> Result<bool> {
    use crate::execution::journal::ReservationState::{Held as Kept, Launched, Preparing};
    let newest = t.latest_launch(l.binding)?.is_some_and(|x| x.spawn == l.spawn && x.void.is_none());
    let held = t.reservation_of(l.control, l.attempt)?.is_none_or(|r| matches!(r.state, Kept | Preparing | Launched));
    Ok(newest && held)
}

/// The most a hook's payload takes of an event (§10.8's 64 KiB, with room
/// for the rest of it).
const HOOK_DATA_MAX: usize = 48 << 10;

/// A hook as an attempt's `Hook` event: its event name, the agent's
/// session, and `data: {agent, payload}`, the payload as `wh hook` sent it.
/// A payload too large for an event keeps its short fields, and its long
/// strings cut, so the stream never waits on an event it can't send.
pub fn hook_event(event: &str, agent: &str, payload: &Value) -> EventBody {
    let session = payload["session_id"].as_str().or_else(|| payload["conversationId"].as_str()).filter(|s| !s.is_empty()).map(str::to_string);
    let mut p = payload.clone();
    if serde_json::to_vec(&p).map_or(0, |v| v.len()) > HOOK_DATA_MAX {
        cut(&mut p, 4 << 10);
        if serde_json::to_vec(&p).map_or(0, |v| v.len()) > HOOK_DATA_MAX {
            p = json!({ "session_id": session, "cwd": payload["cwd"], "cut": true });
        }
    }
    EventBody::Hook { event: event.to_string(), session, data: json!({ "agent": agent, "payload": p }) }
}

/// Every string in `v` longer than `max` bytes, cut to it (at a character).
fn cut(v: &mut Value, max: usize) {
    match v {
        Value::String(s) if s.len() > max => {
            let mut end = max;
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            s.truncate(end);
            s.push('…');
        }
        Value::Array(a) => a.iter_mut().for_each(|x| cut(x, max)),
        Value::Object(o) => o.values_mut().for_each(|x| cut(x, max)),
        _ => {}
    }
}

/// A run another control plane placed on this Mac, as the worker's journal
/// has it (S9): what the laptop's clients show, labeled with that control
/// plane's name.
#[derive(Clone, Debug, Serialize)]
pub struct Elsewhere {
    pub control: ControlId,
    /// The control plane's name, from its endpoint (`studio`).
    pub name: String,
    pub endpoint: String,
    pub run: crate::execution::ids::RunId,
    pub attempt: u32,
    /// Its pane, `session/label`, and its block once known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block: Option<String>,
    /// `starting` until its agent runs, then `running`; `stopping` once
    /// canceled.
    pub state: &'static str,
    pub since: String,
}

impl Worker {
    /// The runs remote control planes have on this Mac now: each launch that
    /// hasn't ended, of a pinned control plane (S9).
    pub fn elsewhere(&self) -> Result<Vec<Elsewhere>> {
        let pins = self.pins()?;
        let open = self.read(super::open_launches)?;
        Ok(open
            .into_iter()
            .filter_map(|l| {
                let p = pins.iter().find(|p| p.control == l.control)?;
                let state = if l.fenced {
                    "stopping"
                } else if l.ran() {
                    "running"
                } else {
                    "starting"
                };
                Some(Elsewhere {
                    control: l.control,
                    name: p.name(),
                    endpoint: p.endpoint.clone(),
                    run: l.attempt.run,
                    attempt: l.attempt.n,
                    pane: l.label.clone(),
                    block: l.block().map(str::to_string),
                    state,
                    since: l.intent_at.clone(),
                })
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::ids::RunId;
    use crate::worker::journal::random_id;

    /// A remote hold is what `remote` answers; an embedded one, or one not
    /// placed yet, isn't; what's known isn't forgotten by a later insert.
    #[test]
    fn only_a_remote_hold_is_remote() {
        let p = Partition::default();
        let attempt = AttemptRef { run: RunId(random_id()), n: 1 };
        let (here, there) = (ControlId(random_id()), ControlId(random_id()));
        p.insert("block:1");
        assert!(p.contains("block:1") && p.remote("block:1").is_none(), "not placed yet: the worker's, not a remote's");
        p.hold("block:1", Held { control: there, attempt, remote: true });
        p.insert("block:1");
        assert_eq!(p.remote("block:1").map(|h| h.control), Some(there), "a later insert keeps what's known");
        p.hold("block:2", Held { control: here, attempt, remote: false });
        assert!(p.contains("block:2") && p.remote("block:2").is_none(), "an embedded hold is the tracker's");
        assert_eq!(p.remotes().len(), 1);
        p.remove("block:1");
        assert!(p.remote("block:1").is_none());
    }

    /// A hook's event keeps what it said; one too large for an event is cut
    /// to fit, its session kept.
    #[test]
    fn a_hook_event_fits_an_event() {
        let small = json!({ "session_id": "s-1", "prompt": "Fix it", "cwd": "/w" });
        match hook_event("UserPromptSubmit", "claude-code", &small) {
            EventBody::Hook { event, session, data } => {
                assert_eq!((event.as_str(), session.as_deref()), ("UserPromptSubmit", Some("s-1")));
                assert_eq!(data, json!({ "agent": "claude-code", "payload": small }));
            }
            other => panic!("{other:?}"),
        }
        let big = json!({ "session_id": "s-2", "prompt": "x".repeat(200_000), "cwd": "/w" });
        let ev = hook_event("UserPromptSubmit", "claude-code", &big);
        let bytes = serde_json::to_vec(&ev).unwrap();
        assert!(bytes.len() < 64 << 10, "{} bytes", bytes.len());
        let EventBody::Hook { session, data, .. } = ev else { panic!() };
        assert_eq!(session.as_deref(), Some("s-2"));
        assert!(data["payload"]["prompt"].as_str().unwrap().len() < 5000);
        let many = json!({ "session_id": "s-3", "list": vec!["y".repeat(4000); 40] });
        let EventBody::Hook { data, .. } = hook_event("Stop", "codex", &many) else { panic!() };
        assert_eq!(data["payload"], json!({ "session_id": "s-3", "cwd": null, "cut": true }));
    }
}
