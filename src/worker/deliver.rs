//! Safe input (docs/fleet-v2.md §8.5) [Yard 8], deckhand's rules: type only
//! into an agent that's ready for it, journal the intent first, never type
//! one delivery twice, and refuse a stale one.

use std::time::Duration;

use super::Worker;
use crate::execution::ids::ControlId;
use crate::execution::input::{Delivery, DeliveryDisposition, InputReadiness};
use crate::execution::journal::ExecReport;
use crate::execution::spec::AgentApp;
use crate::execution::wire::{EventBody, Lane};

/// How long an initial prompt waits for Ready when the caller gave no wait (§10.8).
pub const INITIAL_WAIT: Duration = Duration::from_secs(90);

/// The screen's last 12 lines that have something on them, for a refusal.
fn tail(lines: &[String]) -> Vec<String> {
    let shown: Vec<&String> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
    shown[shown.len().saturating_sub(12)..].iter().map(|s| s.to_string()).collect()
}

impl Worker {
    /// Deliver once, by its rules; journal and send its disposition.
    pub async fn deliver(&self, control: ControlId, d: &Delivery) -> DeliveryDisposition {
        let disp = self.deliver_inner(control, d).await;
        if let Ok(Some(l)) = self.read(|t| t.latest_launch(d.binding)) {
            let _ = self.emit(control, l.attempt, Lane::Input, EventBody::Delivered { delivery: d.delivery, disposition: disp.clone() });
        }
        disp
    }

    async fn deliver_inner(&self, control: ControlId, d: &Delivery) -> DeliveryDisposition {
        // Rule 4: one delivery ID, delivered at most once; a repeat gets its first disposition.
        match self.read(|t| t.delivery(d.delivery)) {
            Ok(Some(first)) => {
                let first = first.unwrap_or(DeliveryDisposition::Uncertain { why: "it was being typed".into() });
                return DeliveryDisposition::Duplicate { first: Box::new(first) };
            }
            Ok(None) => {}
            Err(e) => return DeliveryDisposition::Uncertain { why: format!("{e:#}") },
        }
        let launch = self.read(|t| t.latest_launch(d.binding)).ok().flatten();
        let record = |disp: DeliveryDisposition| {
            let _ = self.tx(|t| {
                t.put_delivery(control, d.delivery, d.binding, d.generation)?;
                t.set_delivery(d.delivery, &disp)
            });
            disp
        };
        // Rule 5: an older generation, or a binding that isn't live, is stale.
        let live = launch.as_ref().filter(|l| l.void.is_none() && matches!(l.activation.as_ref().and_then(|a| a.exec.as_ref()), Some(ExecReport::Started)));
        let Some(l) = live.filter(|l| l.generation == d.generation) else { return record(DeliveryDisposition::Stale) };
        let (Some(session), Some(block)) = (l.session().map(str::to_string), l.block().map(str::to_string)) else { return record(DeliveryDisposition::Stale) };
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
                other => return record(DeliveryDisposition::Refused { readiness: other, screen: tail(&lines) }),
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        // Rule 3: the intent before typing; a failure after the text may
        // have reached the pane is uncertain, and never retyped.
        if !matches!(self.tx(|t| t.put_delivery(control, d.delivery, d.binding, d.generation)), Ok(true)) {
            return DeliveryDisposition::Duplicate { first: Box::new(DeliveryDisposition::Uncertain { why: "it was being typed".into() }) };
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

    /// The agent a pane runs, by what the mirror shows; Claude Code when it
    /// can't tell (its classifier reads the screen, the strictest).
    fn app_of(&self, block: &str) -> AgentApp {
        let app = match self.observe.pane(block) {
            super::observe::Seen::Here(p) => p.records.iter().filter(|r| !r.is_wrapper()).find_map(|r| r.effective_app.clone().or(r.app.clone())),
            _ => None,
        };
        match app.as_deref().map(crate::mirror::canonical_app) {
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
