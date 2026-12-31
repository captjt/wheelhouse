//! Safe input, deckhand's rules: type only
//! into an agent that's ready for it, journal the intent first, never type
//! one delivery twice, and refuse a stale one.
//!
//! And an answer by binding: a permission prompt in a pane this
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

/// How long an initial prompt waits for Ready when the caller gave no wait.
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

/// What a second tap on a prompt whose first answer may not have gone in is told.
pub const ANSWERED_UNSURE: &str = "That prompt was answered from Wheelhouse already, and the key may not have gone in. Answer it in Rex.";

/// Whether an answer reached the worker past its ttl, by this clock.
fn late(a: &Answer) -> bool {
    (crate::time::unix_ms().max(0) as u64).saturating_sub(a.issued_at_ms) > u64::from(a.ttl_ms)
}

/// At boot, a delivery or answer journaled with no disposition
/// (the worker stopped while typing it or pressing its key) is uncertain
/// now, and said so as `Delivered`, so its control plane's row settles
/// On its attempt's stream when the binding is that control
/// plane's launch here, else on the principal stream, as [`Worker::tell`].
pub fn settle_at_boot(t: &super::journal::Tx<'_>) -> anyhow::Result<()> {
    for (control, delivery, binding, disposition) in t.settle_deliveries()? {
        let stream = match t.latest_launch(binding)?.filter(|l| l.control == control) {
            Some(l) => Stream::Attempt { attempt: l.attempt },
            None => Stream::Principal,
        };
        t.event(control, &stream, Lane::Input, &EventBody::Delivered { delivery, disposition })?;
    }
    Ok(())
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
    /// hold still comes back settled.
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
    pub(super) fn launch_of(&self, control: ControlId, binding: BindingId) -> Option<Launch> {
        self.read(|t| t.latest_launch(binding)).ok().flatten().filter(|l| l.control == control)
    }

    /// Resolve `(session, block)` for a live managed launch OR an adopted
    /// hand-opened pane at `generation` (for `Deliver` and `Answer`).
    pub(super) fn live_pane_at(&self, control: ControlId, binding: BindingId, generation: BindingGen) -> Option<(String, String)> {
        if let Some((_, session, block)) = self.live_at(control, binding, generation) {
            return Some((session, block));
        }
        let adopted = self.adopted_of(control, binding).filter(|a| a.generation == generation)?;
        match self.observe.pane(&adopted.block) {
            super::observe::Seen::Here(p) => Some((p.session, adopted.block)),
            _ => None,
        }
    }

    /// Resolve `(session, block)` for a live managed launch OR an adopted
    /// hand-opened pane at its current generation (for interactive RPCs).
    pub(super) fn live_pane_any(&self, control: ControlId, binding: BindingId) -> Option<(String, String)> {
        if let Some((_, session, block)) = self.live_any(control, binding) {
            return Some((session, block));
        }
        let adopted = self.adopted_of(control, binding)?;
        match self.observe.pane(&adopted.block) {
            super::observe::Seen::Here(p) => Some((p.session, adopted.block)),
            _ => None,
        }
    }

    /// The launch, live for input at `generation`: its agent ran, it isn't
    /// void or canceled, and it's at that generation. Its session and pane.
    pub(super) fn live_at(&self, control: ControlId, binding: BindingId, generation: BindingGen) -> Option<(Launch, String, String)> {
        let l = self.launch_of(control, binding).filter(|l| l.void.is_none() && !l.fenced && l.ran() && l.generation == generation)?;
        self.live_session_block(l)
    }

    /// The launch, live at its current generation (for ephemeral RPC reads/focus/pick).
    pub(super) fn live_any(&self, control: ControlId, binding: BindingId) -> Option<(Launch, String, String)> {
        let l = self.launch_of(control, binding).filter(|l| l.void.is_none() && !l.fenced && l.ran())?;
        self.live_session_block(l)
    }

    fn live_session_block(&self, l: Launch) -> Option<(Launch, String, String)> {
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
                return Ok(Err(t.delivery(control, id)?.flatten()));
            }
            t.set_delivery(control, id, &disp)?;
            Ok(Ok(()))
        });
        match r {
            Ok(Ok(())) => disp,
            Ok(Err(first)) => DeliveryDisposition::Duplicate { first: Box::new(first.unwrap_or_else(in_flight)) },
            Err(e) => DeliveryDisposition::Uncertain { why: format!("{e:#}") },
        }
    }

    /// An ID `control` used before: its first disposition, as a duplicate.
    /// Another control plane's IDs are its own.
    fn seen(&self, control: ControlId, id: DeliveryId) -> Option<DeliveryDisposition> {
        match self.read(|t| t.delivery(control, id)) {
            Ok(Some(first)) => Some(DeliveryDisposition::Duplicate { first: Box::new(first.unwrap_or_else(in_flight)) }),
            Ok(None) => None,
            Err(e) => Some(DeliveryDisposition::Uncertain { why: format!("{e:#}") }),
        }
    }

    async fn deliver_inner(&self, control: ControlId, d: &Delivery) -> DeliveryDisposition {
        // Rule 4: one delivery ID, delivered at most once; a repeat gets its first disposition.
        if let Some(dup) = self.seen(control, d.delivery) {
            return dup;
        }
        let settle = |disp| self.settle_once(control, d.delivery, d.binding, d.generation, disp);
        // Rule 5: an older generation, or a binding that isn't live (or is
        // another control plane's), is stale at once: never kept for later.
        let Some((session, block)) = self.live_pane_at(control, d.binding, d.generation) else { return settle(DeliveryDisposition::Stale) };
        if d.steer {
            // Mid-turn steer: verify the agent supports steering and is not
            // waiting on a prompt, journal intent before typing, and paste+enter.
            let records = match self.rex.records(&session, &block).await {
                Ok(r) => r,
                Err(e) => return settle(refused(format!("Wheelhouse can't read that pane's status now ({e:#}). Nothing was typed."))),
            };
            if let Err(e) = crate::runtime::can_steer(&records) {
                return settle(refused(format!("{e:#}")));
            }
            if !matches!(self.tx(|t| t.put_delivery(control, d.delivery, d.binding, d.generation)), Ok(true)) {
                return self.seen(control, d.delivery).unwrap_or_else(|| DeliveryDisposition::Duplicate { first: Box::new(in_flight()) });
            }
            let disp = match self.rex.steer_text(&session, &block, &d.text).await {
                super::rex::Typed::Sent => DeliveryDisposition::Delivered { started: true },
                super::rex::Typed::Maybe(why) => DeliveryDisposition::Uncertain { why },
                super::rex::Typed::NotSent(why) => DeliveryDisposition::Refused { readiness: InputReadiness::Unknown, screen: vec![why] },
            };
            let _ = self.tx(|t| t.set_delivery(control, d.delivery, &disp));
            return disp;
        }
        let mut app;
        // Rules 1 and 2: read, classify, type only at Ready.
        let wait = if d.wait_ms == 0 && d.kind == crate::execution::input::DeliveryKind::InitialPrompt { INITIAL_WAIT } else { Duration::from_millis(d.wait_ms) };
        let until = tokio::time::Instant::now() + wait;
        loop {
            app = self.app_of(&block);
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
            return self.seen(control, d.delivery).unwrap_or_else(|| DeliveryDisposition::Duplicate { first: Box::new(in_flight()) });
        }
        let disp = match self.rex.type_text(&session, &block, &d.text).await {
            super::rex::Typed::Sent => {
                let started = self.turn_started(&session, &block, app).await;
                DeliveryDisposition::Delivered { started }
            }
            super::rex::Typed::Maybe(why) => DeliveryDisposition::Uncertain { why },
            super::rex::Typed::NotSent(why) => DeliveryDisposition::Refused { readiness: InputReadiness::Unknown, screen: vec![why] },
        };
        let _ = self.tx(|t| t.set_delivery(control, d.delivery, &disp));
        disp
    }

    /// An answer, by binding: journaled and sent as `Delivered` under
    /// its nonce.
    pub async fn answer(&self, control: ControlId, a: &Answer) -> DeliveryDisposition {
        let disp = self.answer_inner(control, a).await;
        self.tell(control, a.binding, a.nonce, &disp);
        disp
    }

    async fn answer_inner(&self, control: ControlId, a: &Answer) -> DeliveryDisposition {
        if let Some(dup) = self.seen(control, a.nonce) {
            return dup;
        }
        let settle = |disp| self.settle_once(control, a.nonce, a.binding, a.generation, disp);
        // Late: the person was told by now that it may not have gone in. An
        // answer never waits somewhere to be pressed later.
        if late(a) {
            return settle(DeliveryDisposition::Stale);
        }
        let Some((session, block)) = self.live_pane_at(control, a.binding, a.generation) else { return settle(DeliveryDisposition::Stale) };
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
        if let Some(dup) = self.seen(control, a.nonce) {
            return dup;
        }
        // The guard: the prompt read from Rex now, never from a mirror.
        let records = match self.rex.records(&session, &block).await {
            Ok(r) => r,
            Err(e) => return settle(refused(format!("Wheelhouse can't read that pane's prompt now ({e:#}). Nothing was sent."))),
        };
        let waiting: Vec<&Record> = records.iter().filter(|r| r.state == "blocked").collect();
        let pane_app = self.app_named(&block);
        let app_of_rec = |r: &Record| r.effective_app.as_deref().or(r.app.as_deref()).map(crate::mirror::canonical_app).map(str::to_string).or_else(|| pane_app.clone());
        let mut captured_screen: Option<String> = None;
        let matched = match waiting.iter().find(|r| crate::approve::digest_of(r).as_ref() == Some(&a.prompt)) {
            Some(r) => Some((*r, None)),
            None => {
                // Wordless Codex permission prompts carry a digest over the
                // screen-derived summary: capture live now and re-derive so
                // any drift or unrecognized overlay fails closed as Stale.
                let has_wordless_codex = waiting.iter().any(|r| {
                    r.kind.as_deref() == Some("permission")
                        && crate::approve::wordless(r.msg.as_deref())
                        && !crate::approve::codex_non_approval_record(&r.id)
                        && app_of_rec(r).as_deref() == Some("codex")
                });
                if has_wordless_codex {
                    let screen = self.rex.capture(&session, &block, 60).await.unwrap_or_default();
                    let summary = crate::approve::codex_prompt_summary(&screen);
                    captured_screen = Some(screen);
                    summary.and_then(|sum| {
                        waiting
                            .iter()
                            .find(|r| {
                                app_of_rec(r).as_deref() == Some("codex")
                                    && !crate::approve::codex_non_approval_record(&r.id)
                                    && crate::approve::digest_of_with_words(r, Some(&sum)).as_ref() == Some(&a.prompt)
                            })
                            .map(|r| (*r, Some(sum)))
                    })
                } else {
                    None
                }
            }
        };
        let Some((now, derived_msg)) = matched else {
            // Answered meanwhile, gone, or replaced by another: not the one seen.
            return settle(DeliveryDisposition::Stale);
        };
        if waiting.len() > 1 {
            return settle(refused(format!("{} prompts are waiting in that pane, so a key could answer the wrong one. Answer it in Rex.", waiting.len())));
        }
        if now.kind.as_deref() != Some("permission") {
            return settle(refused("That isn't a permission prompt. Answer it in Rex."));
        }
        if !crate::approve::plain(now.msg.as_deref()) || !crate::approve::plain(derived_msg.as_deref()) {
            return settle(refused("That prompt has characters in it that don't show, so what you'd approve isn't what you read. Answer it in Rex."));
        }
        // Only an agent whose prompt keys Wheelhouse knows: never a guess.
        // The prompt's own agent, as its record says; the pane's when it
        // says none.
        let Some(app) = app_of_rec(now) else {
            return settle(refused("Wheelhouse can't tell which agent runs in that pane. Answer it in Rex."));
        };
        if !crate::approve::answers(&app) {
            return settle(refused(format!("Wheelhouse doesn't answer {}'s prompts yet. Answer it in Rex.", crate::mirror::app_name(&app))));
        }
        if app == "codex" && crate::approve::codex_non_approval_record(&now.id) {
            return settle(refused("Wheelhouse can't read Codex's prompt on the pane's screen, so it won't press keys there. Answer it in Rex."));
        }
        if !crate::approve::plain(a.option_label.as_deref()) {
            return settle(refused("That option has characters in it that don't show, so nothing was sent. Answer it in Rex."));
        }
        let screen = match captured_screen {
            Some(s) => s,
            None if crate::approve::needs_screen(&app) => self.rex.capture(&session, &block, 60).await.unwrap_or_default(),
            None => String::new(),
        };
        let approve = a.choice == AnswerChoice::Approve;
        let Some(resolved) = crate::approve::resolve_answer(&app, &screen, approve, a.option, a.option_label.as_deref()) else {
            let why = if a.option.is_some() {
                format!("That option changed on {}'s screen since you saw it, so nothing was sent. Answer it in Rex.", crate::mirror::app_name(&app))
            } else if app == "claude-code" {
                "Wheelhouse can't read Claude Code's trust question on the pane's screen, so it won't press keys there. Answer it in Rex.".to_string()
            } else {
                format!("Wheelhouse can't read {}'s prompt on the pane's screen, so it won't press keys there. Answer it in Rex.", crate::mirror::app_name(&app))
            };
            return settle(refused(why));
        };
        let keys = resolved.keys;
        // Once per nonce and once per prompt, journaled before the key: a
        // second tap with another nonce finds the prompt answered.
        // The ttl again, right before the key: the wait for the pane and the
        // reads took time.
        if late(a) {
            return settle(DeliveryDisposition::Stale);
        }
        let once = answered_id(a.binding, &a.prompt);
        let first = self.tx(|t| {
            if !t.put_delivery(control, a.nonce, a.binding, a.generation)? {
                return Ok(Some(None));
            }
            if !t.put_delivery(control, once, a.binding, a.generation)? {
                // Answered from Wheelhouse before. Confirmed: this one is
                // stale. Otherwise its key may not have gone in, and only
                // the pane can say: never a second key, and never a word
                // that it's answered.
                let d = match t.delivery(control, once)?.flatten() {
                    Some(DeliveryDisposition::Delivered { .. }) => DeliveryDisposition::Stale,
                    _ => refused(ANSWERED_UNSURE),
                };
                t.set_delivery(control, a.nonce, &d)?;
                return Ok(Some(Some(d)));
            }
            Ok(None)
        });
        match first {
            Ok(None) => {}
            Ok(Some(Some(d))) => return d,
            Ok(Some(None)) => return self.seen(control, a.nonce).unwrap_or_else(in_flight),
            Err(e) => return DeliveryDisposition::Uncertain { why: format!("{e:#}") },
        }
        // From here a key may have gone in, whatever fails.
        let disp = match self.rex.keys(&session, &block, keys).await {
            Ok(()) => DeliveryDisposition::Delivered { started: self.cleared(&session, &block, now).await },
            Err(e) => DeliveryDisposition::Uncertain { why: format!("{e:#}. The key may have gone in: look at the pane before answering again.") },
        };
        let _ = self.tx(|t| {
            t.set_delivery(control, a.nonce, &disp)?;
            t.set_delivery(control, once, &disp)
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
    pub(super) fn app_named(&self, block: &str) -> Option<String> {
        match self.observe.pane(block) {
            super::observe::Seen::Here(p) => super::link::pane_app(&p),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::ids::Id128;
    use crate::worker::journal::{Journal, temp_dir};

    /// A journal from before deliveries were keyed by
    /// their control plane keeps its rows, now keyed by both; and one ID
    /// from two control planes is two deliveries.
    #[test]
    fn deliveries_are_keyed_by_their_control_plane_and_an_old_journal_moves() {
        let dir = temp_dir("deliveries-key");
        std::fs::create_dir_all(&dir.0).unwrap();
        let (a, b) = (ControlId(Id128::from_bytes([1; 16])), ControlId(Id128::from_bytes([2; 16])));
        let (id, binding) = (DeliveryId(Id128::from_bytes([3; 16])), BindingId(Id128::from_bytes([4; 16])));
        {
            let c = rusqlite::Connection::open(dir.0.join("journal.db")).unwrap();
            c.execute_batch(
                "CREATE TABLE wj_deliveries (control TEXT NOT NULL, delivery_id TEXT PRIMARY KEY, binding_id TEXT NOT NULL, generation INTEGER NOT NULL, intent_at TEXT NOT NULL, disposition TEXT);",
            )
            .unwrap();
            c.execute(
                "INSERT INTO wj_deliveries VALUES (?1, ?2, ?3, 1, 'then', ?4)",
                rusqlite::params![a.hex(), id.hex(), binding.hex(), serde_json::to_string(&DeliveryDisposition::Stale).unwrap()],
            )
            .unwrap();
        }
        let (mut j, _) = Journal::open(&dir.0).unwrap();
        let kept = j.read(|t| t.delivery(a, id)).unwrap();
        assert!(matches!(kept, Some(Some(DeliveryDisposition::Stale))), "the old row is kept: {kept:?}");
        assert_eq!(j.read(|t| t.delivery(b, id)).unwrap().map(|_| ()), None, "another control plane never saw it");
        assert!(j.tx(|t| t.put_delivery(b, id, binding, 1)).unwrap(), "the same ID from another control plane is its own");
        assert!(!j.tx(|t| t.put_delivery(a, id, binding, 1)).unwrap(), "its own control plane's ID is seen");
        drop(j);
        // Opened again: nothing to move.
        let (mut j, _) = Journal::open(&dir.0).unwrap();
        assert!(matches!(j.read(|t| t.delivery(b, id)).unwrap(), Some(None)));
    }
}
