//! Safe input (docs/fleet-v2.md §8.5) [Yard 8], deckhand's rules: type only
//! into an agent that's ready for it, journal the intent first, never type
//! one delivery twice, and refuse a stale one.
//!
//! And §9.2's answer by binding (M2-D): a permission prompt in a pane this
//! worker holds is answered only if, read again now, it's the prompt the
//! person saw (its digest, `approve::prompt_digest`), at the binding's
//! current generation, the only prompt waiting, from an agent whose keys
//! Wheelhouse knows. Once per nonce and once per prompt: a duplicate tap,
//! a changed prompt or a late command never presses a second key.

use std::time::Duration;

use super::Worker;
use super::journal::Launch;
use crate::execution::ids::{BindingGen, BindingId, ControlId, DeliveryId};
use crate::execution::input::{Answer, AnswerChoice, Delivery, DeliveryDisposition, InputReadiness};
use crate::execution::spec::AgentApp;
use crate::execution::wire::{EventBody, Lane, Stream};
use crate::mirror::Record;

/// How long an initial prompt waits for Ready when the caller gave no wait (§10.8).
pub const INITIAL_WAIT: Duration = Duration::from_secs(90);

/// How long an answer waits for another answer to the same pane to finish.
const PANE_WAIT: Duration = Duration::from_secs(10);

/// The screen's last 12 lines that have something on them, for a refusal.
fn tail(lines: &[String]) -> Vec<String> {
    let shown: Vec<&String> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
    shown[shown.len().saturating_sub(12)..].iter().map(|s| s.to_string()).collect()
}

/// A refusal that pressed and typed nothing, with why in words.
fn refused(why: impl Into<String>) -> DeliveryDisposition {
    DeliveryDisposition::Refused { readiness: InputReadiness::Unknown, screen: vec![why.into()] }
}

/// What a journaled ID with no disposition yet says: it was being typed
/// (or its key pressed) when this was asked again.
fn in_flight() -> DeliveryDisposition {
    DeliveryDisposition::Uncertain { why: "it was being typed".into() }
}

/// The journal's row for "this prompt was answered": one per binding and
/// prompt digest, so a second nonce for the same prompt presses nothing.
pub fn answered_id(binding: BindingId, prompt: &crate::execution::ids::Digest) -> DeliveryId {
    use sha2::Digest as _;
    let h = sha2::Sha256::digest(format!("wh-answered/v1\n{}\n{}", binding.hex(), prompt.as_str()).as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&h[..16]);
    DeliveryId(crate::execution::ids::Id128::from_bytes(b))
}

impl Worker {
    /// Deliver once, by its rules; journal and send its disposition.
    pub async fn deliver(&self, control: ControlId, d: &Delivery) -> DeliveryDisposition {
        let disp = self.deliver_inner(control, d).await;
        self.tell(control, d.binding, d.delivery, &disp);
        disp
    }

    /// Send a disposition as `Delivered`: on its attempt's stream when the
    /// binding is one of `control`'s launches here, else on the principal
    /// stream, so a delivery or answer naming a binding this worker doesn't
    /// hold still comes back settled (M2-D).
    fn tell(&self, control: ControlId, binding: BindingId, delivery: DeliveryId, disp: &DeliveryDisposition) {
        let body = EventBody::Delivered { delivery, disposition: disp.clone() };
        let r = match self.launch_of(control, binding) {
            Some(l) => self.emit(control, l.attempt, Lane::Input, body),
            None => self.tx(|t| t.event(control, &Stream::Principal, Lane::Input, &body).map(|_| ())).map(|()| self.events.notify_waiters()),
        };
        if let Err(e) = r {
            say!("worker: {delivery}'s disposition wasn't journaled: {e:#}");
        }
    }

    /// `control`'s latest launch for `binding`: never another control
    /// plane's, whose binding IDs aren't this one's to name.
    fn launch_of(&self, control: ControlId, binding: BindingId) -> Option<Launch> {
        self.read(|t| t.latest_launch(binding)).ok().flatten().filter(|l| l.control == control)
    }

    /// The launch, live for input at `generation`: its agent ran, it isn't
    /// void or canceled, and it's at that generation. Its session and pane.
    fn live_at(&self, control: ControlId, binding: BindingId, generation: BindingGen) -> Option<(Launch, String, String)> {
        let l = self.launch_of(control, binding).filter(|l| l.void.is_none() && !l.fenced && l.ran() && l.generation == generation)?;
        let block = l.block()?.to_string();
        let session = match l.session() {
            Some(s) => s.to_string(),
            // A wrapper that registered with no create reply: the pane's session as the mirror shows it.
            None => match self.observe.pane(&block) {
                super::observe::Seen::Here(p) => p.session,
                _ => return None,
            },
        };
        Some((l, session, block))
    }

    /// Journal `disp` for `id` if `id` is new; a seen ID keeps its first
    /// disposition, and the answer is that one, as a duplicate.
    fn settle_once(&self, control: ControlId, id: DeliveryId, binding: BindingId, generation: BindingGen, disp: DeliveryDisposition) -> DeliveryDisposition {
        let r = self.tx(|t| {
            if !t.put_delivery(control, id, binding, generation)? {
                return Ok(Err(t.delivery(id)?.flatten()));
            }
            t.set_delivery(id, &disp)?;
            Ok(Ok(()))
        });
        match r {
            Ok(Ok(())) => disp,
            Ok(Err(first)) => DeliveryDisposition::Duplicate { first: Box::new(first.unwrap_or_else(in_flight)) },
            Err(e) => DeliveryDisposition::Uncertain { why: format!("{e:#}") },
        }
    }

    /// A seen ID's first disposition, as a duplicate.
    fn seen(&self, id: DeliveryId) -> Option<DeliveryDisposition> {
        match self.read(|t| t.delivery(id)) {
            Ok(Some(first)) => Some(DeliveryDisposition::Duplicate { first: Box::new(first.unwrap_or_else(in_flight)) }),
            Ok(None) => None,
            Err(e) => Some(DeliveryDisposition::Uncertain { why: format!("{e:#}") }),
        }
    }

    async fn deliver_inner(&self, control: ControlId, d: &Delivery) -> DeliveryDisposition {
        // Rule 4: one delivery ID, delivered at most once; a repeat gets its first disposition.
        if let Some(dup) = self.seen(d.delivery) {
            return dup;
        }
        let settle = |disp| self.settle_once(control, d.delivery, d.binding, d.generation, disp);
        // Rule 5: an older generation, or a binding that isn't live (or is
        // another control plane's), is stale at once: never kept for later.
        let Some((_, session, block)) = self.live_at(control, d.binding, d.generation) else { return settle(DeliveryDisposition::Stale) };
        let app = self.app_of(&block);
        // Rules 1 and 2: read, classify, type only at Ready.
        let wait = if d.wait_ms == 0 && d.kind == crate::execution::input::DeliveryKind::InitialPrompt { INITIAL_WAIT } else { Duration::from_millis(d.wait_ms) };
        let until = tokio::time::Instant::now() + wait;
        loop {
            let (readiness, lines) = self.rex.readiness(&session, &block, app).await;
            match readiness {
                InputReadiness::Ready => break,
                InputReadiness::Dialog { dismissable: true, .. } if d.dismiss_safe_dialogs => {
                    let _ = self.rex.keys(&session, &block, &["escape"]).await;
                }
                InputReadiness::Busy | InputReadiness::Unknown if tokio::time::Instant::now() < until => {}
                other => return settle(DeliveryDisposition::Refused { readiness: other, screen: tail(&lines) }),
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        // Rule 3: the intent before typing; a failure after the text may
        // have reached the pane is uncertain, and never retyped.
        if !matches!(self.tx(|t| t.put_delivery(control, d.delivery, d.binding, d.generation)), Ok(true)) {
            return self.seen(d.delivery).unwrap_or_else(|| DeliveryDisposition::Duplicate { first: Box::new(in_flight()) });
        }
        let disp = match self.rex.type_text(&session, &block, &d.text).await {
            super::rex::Typed::Sent => {
                let started = self.turn_started(&session, &block, app).await;
                DeliveryDisposition::Delivered { started }
            }
            super::rex::Typed::Maybe(why) => DeliveryDisposition::Uncertain { why },
            super::rex::Typed::NotSent(why) => DeliveryDisposition::Refused { readiness: InputReadiness::Unknown, screen: vec![why] },
        };
        let _ = self.tx(|t| t.set_delivery(d.delivery, &disp));
        disp
    }

    /// §9.2's answer, by binding: journaled and sent as `Delivered` under
    /// its nonce.
    pub async fn answer(&self, control: ControlId, a: &Answer) -> DeliveryDisposition {
        let disp = self.answer_inner(control, a).await;
        self.tell(control, a.binding, a.nonce, &disp);
        disp
    }

    async fn answer_inner(&self, control: ControlId, a: &Answer) -> DeliveryDisposition {
        if let Some(dup) = self.seen(a.nonce) {
            return dup;
        }
        let settle = |disp| self.settle_once(control, a.nonce, a.binding, a.generation, disp);
        // Late: the person was told by now that it may not have gone in. An
        // answer never waits somewhere to be pressed later.
        let age = (crate::fleet::link::now_ms() as u64).saturating_sub(a.issued_at_ms);
        if age > u64::from(a.ttl_ms) {
            return settle(DeliveryDisposition::Stale);
        }
        let Some((_, session, block)) = self.live_at(control, a.binding, a.generation) else { return settle(DeliveryDisposition::Stale) };
        // One answer per pane at a time (here and the hub's own approve):
        // a second waits for the first, then reads the pane again.
        let until = tokio::time::Instant::now() + PANE_WAIT;
        let _answering = loop {
            if let Some(h) = crate::approve::Answering::take(&block) {
                break h;
            }
            if tokio::time::Instant::now() >= until {
                return settle(refused("That prompt is being answered already. Nothing was sent."));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        // Taken while the lock was waited for: its disposition stands.
        if let Some(dup) = self.seen(a.nonce) {
            return dup;
        }
        // The guard: the prompt read from Rex now, never from a mirror.
        let records = match self.rex.records(&session, &block).await {
            Ok(r) => r,
            Err(e) => return settle(refused(format!("Wheelhouse can't read that pane's prompt now ({e:#}). Nothing was sent."))),
        };
        let waiting: Vec<&Record> = records.iter().filter(|r| r.state == "blocked").collect();
        let Some(now) = waiting.iter().find(|r| crate::approve::digest_of(r).as_ref() == Some(&a.prompt)) else {
            // Answered meanwhile, gone, or replaced by another: not the one seen.
            return settle(DeliveryDisposition::Stale);
        };
        if waiting.len() > 1 {
            return settle(refused(format!("{} prompts are waiting in that pane, so a key could answer the wrong one. Answer it in Rex.", waiting.len())));
        }
        if now.kind.as_deref() != Some("permission") {
            return settle(refused("That isn't a permission prompt. Answer it in Rex."));
        }
        if !crate::approve::plain(now.msg.as_deref()) {
            return settle(refused("That prompt has characters in it that don't show, so what you'd approve isn't what you read. Answer it in Rex."));
        }
        // Only an agent whose prompt keys Wheelhouse knows: never a guess.
        let Some(app) = self.app_named(&block) else { return settle(refused("Wheelhouse can't tell which agent runs in that pane. Answer it in Rex.")) };
        if !crate::approve::answers(&app) {
            return settle(refused(format!("Wheelhouse doesn't answer {}'s prompts yet. Answer it in Rex.", crate::mirror::app_name(&app))));
        }
        let (yes, no) = match crate::approve::prompt_keys(&app) {
            Some(k) => k,
            None => {
                let screen = self.rex.capture(&session, &block, 60).await.unwrap_or_default();
                let Some(k) = crate::approve::agy_keys(&screen) else {
                    return settle(refused(format!(
                        "Wheelhouse can't read {}'s prompt on the pane's screen, so it won't press keys there. Answer it in Rex.",
                        crate::mirror::app_name(&app)
                    )));
                };
                k
            }
        };
        let keys = if a.choice == AnswerChoice::Approve { yes } else { no };
        // Once per nonce and once per prompt, journaled before the key: a
        // second tap with another nonce finds the prompt answered.
        let once = answered_id(a.binding, &a.prompt);
        let first = self.tx(|t| {
            if !t.put_delivery(control, a.nonce, a.binding, a.generation)? {
                return Ok(Some(None));
            }
            if !t.put_delivery(control, once, a.binding, a.generation)? {
                t.set_delivery(a.nonce, &DeliveryDisposition::Stale)?;
                return Ok(Some(Some(DeliveryDisposition::Stale)));
            }
            Ok(None)
        });
        match first {
            Ok(None) => {}
            Ok(Some(Some(d))) => return d,
            Ok(Some(None)) => return self.seen(a.nonce).unwrap_or_else(in_flight),
            Err(e) => return DeliveryDisposition::Uncertain { why: format!("{e:#}") },
        }
        // From here a key may have gone in, whatever fails.
        let disp = match self.rex.keys(&session, &block, keys).await {
            Ok(()) => DeliveryDisposition::Delivered { started: self.cleared(&session, &block, now).await },
            Err(e) => DeliveryDisposition::Uncertain { why: format!("{e:#}. The key may have gone in: look at the pane before answering again.") },
        };
        let _ = self.tx(|t| {
            t.set_delivery(a.nonce, &disp)?;
            t.set_delivery(once, &disp)
        });
        disp
    }

    /// Whether the prompt went away after its key: gone, no longer
    /// blocked, or asked again since.
    async fn cleared(&self, session: &str, block: &str, was: &Record) -> bool {
        for _ in 0..12 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let Ok(records) = self.rex.records(session, block).await else { continue };
            let r = records.into_iter().find(|r| r.id == was.id);
            if r.is_none_or(|r| r.state != "blocked" || r.updated_at != was.updated_at) {
                return true;
            }
        }
        false
    }

    /// The agent a pane runs, by its name (`claude-code`, `agy`), as the
    /// mirror shows it: none when it can't tell.
    fn app_named(&self, block: &str) -> Option<String> {
        match self.observe.pane(block) {
            super::observe::Seen::Here(p) => {
                p.records.iter().filter(|r| !r.is_wrapper()).find_map(|r| r.effective_app.clone().or(r.app.clone())).map(|a| crate::mirror::canonical_app(&a).to_string())
            }
            _ => None,
        }
    }

    /// The agent a pane runs, by what the mirror shows; Claude Code when it
    /// can't tell (its classifier reads the screen, the strictest).
    fn app_of(&self, block: &str) -> AgentApp {
        match self.app_named(block).as_deref() {
            Some("codex") => AgentApp::Codex,
            Some("agy") => AgentApp::Agy,
            Some("pi") => AgentApp::Pi,
            _ => AgentApp::ClaudeCode,
        }
    }

    /// Whether a turn began after typing: busy within a few seconds.
    async fn turn_started(&self, session: &str, block: &str, app: AgentApp) -> bool {
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(300)).await;
            if self.rex.readiness(session, block, app).await.0 == InputReadiness::Busy {
                return true;
            }
        }
        false
    }
}
