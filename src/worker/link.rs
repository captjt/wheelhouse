//! `ControlLink` (docs/fleet-v2.md §8.1, §10): the one way a worker talks to
//! a control plane. `Embedded` makes direct typed calls into the hub's
//! control plane (M1-B's `control::admit` and the outbox, M1-D's dispatch);
//! `Remote` is HTTPS (M2-A). Same messages, same sequence numbers, same
//! outbox rows: embedded just skips HTTP.
//!
//! [`pump`] drives one link: `Register` with a full inventory and the
//! cursors, then `exchange` in a loop, applying commands in `cmd_seq` order
//! and resending every unacked event until it's acked (§10.5).

use anyhow::Result;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use super::Worker;
use crate::execution::ids::{ControlId, EnrollmentGen};
use crate::execution::journal::ReservationState;
use crate::execution::wire::{
    CapacityNow, Cursors, ExchangeRequest, ExchangeResponse, Header, Inventory, PROTOCOL_MAJOR, PaneSeen, Principal, Register, RuntimeInventory, Verdict, Welcome,
};

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait ControlLink: Send + Sync {
    /// The control plane this link reaches: every journal row it touches names it (S9).
    fn control(&self) -> ControlId;
    fn enrollment(&self) -> EnrollmentGen {
        1
    }
    /// The worker ID this control plane knows the worker by: a remote one
    /// gave it at enrollment (§10.3); the embedded one knows the journal's.
    fn worker(&self) -> Option<crate::execution::ids::WorkerId> {
        None
    }
    /// Over the network (M2-A): events packed to §10.8's limits, the
    /// inventory sent as deltas, the heartbeat jittered.
    fn remote(&self) -> bool {
        false
    }
    fn register(&self, r: Register) -> BoxFut<'_, Result<Welcome>>;
    /// Answers at once with what's there, or waits up to `wait_ms` for a
    /// command. A newer exchange supersedes a waiting one (S4).
    fn exchange(&self, r: ExchangeRequest) -> BoxFut<'_, Result<ExchangeResponse>>;
}

impl Worker {
    /// A full inventory (§10.4): the local Rex's managed panes and its
    /// coverage, the reservations and launches that haven't ended.
    pub fn inventory(&self, control: ControlId) -> Result<Inventory> {
        let (reservations, launches) = self.read(|t| {
            let r: Vec<_> = t
                .reservations()?
                .into_iter()
                .filter(|r| r.control == control && matches!(r.state, ReservationState::Held | ReservationState::Preparing | ReservationState::Launched))
                .map(|r| r.view())
                .collect();
            let l: Vec<_> = super::open_launches(t)?.into_iter().filter(|l| l.control == control).collect();
            Ok((r, l))
        })?;
        let panes = self.observe.panes();
        let mut seen = Vec::new();
        for l in &launches {
            let Some(b) = l.block() else { continue };
            if let Some(p) = panes.iter().find(|p| p.block == b) {
                let state = p.records.iter().find(|r| r.is_root()).map(|r| r.state.clone());
                seen.push(PaneSeen {
                    block: p.block.clone(),
                    session: p.session.clone(),
                    label: p.label.clone(),
                    binding: Some((l.binding, l.generation)),
                    correlation: Some(l.correlation),
                    state,
                    input: None,
                });
            }
        }
        // Capacity is this Mac's, across every control plane (S9): the
        // other link's attempts are charged here too, never "unmanaged".
        let unmanaged = self.unmanaged_agents(&panes)?;
        let held = self.read(|t| t.slots_held())?;
        let free = u64::from(self.settings.slots).saturating_sub(held + u64::from(unmanaged));
        let ids = self.rex.ids();
        let coverage = match self.observe.coverage() {
            crate::mirror::Coverage::Complete => crate::execution::wire::Coverage::Complete,
            crate::mirror::Coverage::Partial => crate::execution::wire::Coverage::Partial { missing: vec![] },
            crate::mirror::Coverage::Failed => crate::execution::wire::Coverage::Failed { why: "Rex isn't read now".into() },
        };
        Ok(Inventory {
            revision: 1,
            base: None,
            runtimes: vec![RuntimeInventory { instance: ids.instance, boot: ids.boot, coverage, panes: seen, unmanaged }],
            reservations,
            launches: launches.iter().map(|l| l.view()).collect(),
            capacity: CapacityNow {
                slots_free: u32::try_from(free).unwrap_or(u32::MAX),
                slots_total: self.settings.slots,
                unmanaged_agents: unmanaged,
                disk_free_mb: 0,
                draining: self.draining_for(control),
            },
        })
    }

    /// Agents in this Mac's Rex that no launch of any control plane holds:
    /// what a person started by hand. They take slots too (§10.6's Offer).
    pub fn unmanaged_agents(&self, panes: &[super::observe::PaneView]) -> Result<u32> {
        let managed: std::collections::BTreeSet<String> = self.read(|t| Ok(super::open_launches(t)?.into_iter().filter_map(|l| l.block().map(str::to_string)).collect()))?;
        Ok(panes.iter().filter(|p| !managed.contains(&p.block) && !self.partition.contains(&p.block) && p.records.iter().any(|r| !r.is_wrapper())).count() as u32)
    }

    /// What this worker can do (§3.6): its Rex, the exec-gated activation
    /// (§8.3), registered folders only (M1), and no slot limit (§8.2).
    pub fn capabilities(&self) -> crate::execution::worker::Capabilities {
        use crate::execution::spec::AgentApp;
        use crate::execution::worker::{AgentCap, Capabilities, Limits, ProtocolRange, WorkspaceCaps};
        let agent = |app| AgentCap { app, version: None, hooks: true, models: vec![] };
        Capabilities {
            protocol: ProtocolRange { major: PROTOCOL_MAJOR, minor_min: 0, minor_max: crate::execution::wire::PROTOCOL_MINOR },
            features: ["activation.exec_gate".to_string()].into(),
            os: if std::env::consts::OS == "macos" { "macos".into() } else { std::env::consts::OS.into() },
            arch: std::env::consts::ARCH.into(),
            runtimes: vec![self.rex.capability()],
            agents: vec![agent(AgentApp::ClaudeCode), agent(AgentApp::Codex), agent(AgentApp::Agy), agent(AgentApp::Pi)],
            tools: Default::default(),
            workspace: WorkspaceCaps { folder: true, modes: Default::default(), local_clone: false, bundles: false },
            limits: Limits { slots: self.settings.slots, disk_free_mb: 0, max_bundle_mb: 0 },
            ephemeral: false,
        }
    }

    fn register_message(&self, link: &dyn ControlLink) -> Result<Register> {
        let control = link.control();
        let (acked, written) = self.journal(|j| Ok((j.commands_acked(control)?, j.written(control)?)))?;
        Ok(Register {
            v: PROTOCOL_MAJOR,
            minor_min: 0,
            minor_max: crate::execution::wire::PROTOCOL_MINOR,
            control,
            principal: Principal::Worker { worker: link.worker().unwrap_or(self.worker), enrollment: link.enrollment() },
            boot: self.boot,
            capabilities: Some(self.capabilities()),
            pools: vec![],
            inventory: self.inventory(control)?,
            cursors: Cursors { commands_acked: acked, written },
        })
    }

    /// Act on Welcome's verdicts (§10.4): `Void` releases a reservation the
    /// control plane no longer holds; `Stop` stops it as a Cancel would;
    /// `Inspect` reconciles it; `Continue` goes on.
    async fn welcome(&self, control: ControlId, w: &Welcome) -> Result<()> {
        self.journal(|j| j.ack(control, &w.acks))?;
        for v in &w.resume {
            match v.verdict {
                Verdict::Continue => {}
                Verdict::Inspect => {
                    self.reconcile_one(control, v.attempt).await;
                }
                Verdict::Void => {
                    let launched = self.tx(|t| match t.reservation_of(control, v.attempt)? {
                        Some(r) if matches!(r.state, ReservationState::Held | ReservationState::Preparing) => {
                            t.set_reservation(r.offer, ReservationState::Void)?;
                            Ok(false)
                        }
                        Some(r) => Ok(r.state == ReservationState::Launched),
                        None => Ok(false),
                    })?;
                    // Void lets go of what never launched; a launched one
                    // isn't touched by it, and that's said (M2-A r1, Proto-S1).
                    if launched {
                        say!("worker: {} said void for {}, which launched here: kept until a stop or its end", control.short(), v.attempt);
                    }
                }
                Verdict::Stop => {
                    let launches = self.tx(|t| {
                        t.fence_with(control, v.attempt, true)?;
                        t.launches_of(control, v.attempt)
                    })?;
                    // As a Cancel with its pane closed (C1).
                    if let Some(l) = launches.into_iter().filter(|l| l.void.is_none()).max_by_key(|l| l.spawn) {
                        self.stop(&l, true).await?;
                    }
                }
            }
        }
        Ok(())
    }

    /// A command that couldn't be applied is journaled `rejected`, and
    /// `CommandRejected` says so (the control plane voids it), so the link
    /// goes on past it rather than meeting it again after every Register
    /// (C12). Only a journal that can't take even that stops the link.
    fn reject(&self, control: ControlId, c: &crate::execution::wire::WireCommand, e: &anyhow::Error) -> Result<()> {
        say!("worker: command {} ({}) wasn't applied: {e:#}", c.cmd_seq, c.command);
        self.tx(|t| {
            if t.command(control, c)?.is_none() {
                t.put_command(control, c, "rejected")?;
            }
            let detail = crate::runtime::redact_secrets(&format!("{e:#}"));
            t.event(
                control,
                &crate::execution::wire::Stream::Principal,
                crate::execution::wire::Lane::Control,
                &crate::execution::wire::EventBody::CommandRejected { command: c.command, reason: crate::execution::codes::ReasonCode::Other, detail },
            )
        })?;
        self.events.notify_waiters();
        Ok(())
    }

    /// The events not acknowledged yet, and a listener for the next one,
    /// made before they're read: nothing journaled after the read is missed.
    fn unacked_and_listening(&self, control: ControlId) -> Result<(tokio::sync::futures::Notified<'_>, Vec<crate::execution::wire::WireEvent>)> {
        let notified = self.events.notified();
        let events = self.journal(|j| j.unacked(control))?;
        #[cfg(test)]
        if let Some(between) = AFTER_READ.with(|h| h.borrow_mut().take()) {
            between();
        }
        Ok((notified, events))
    }

    /// Drive one link until it fails: register, then exchange. The caller
    /// supervises it and calls again after a failure.
    pub async fn pump(&self, link: Arc<dyn ControlLink>) -> Result<()> {
        let control = link.control();
        // §8.1: reconciliation, then offers. No Register, so no offers,
        // until the boot's pass has run (C5).
        self.until_booted().await;
        let welcome = link.register(self.register_message(link.as_ref())?).await?;
        self.welcome(control, &welcome).await?;
        let header: Header = welcome.header.clone();
        let mut out = Outgoing::default();
        loop {
            // A new event supersedes a waiting exchange (S4). Listened for
            // before the journal is read, so an event another task journals
            // in between wakes it, rather than waiting out the exchange.
            let (notified, events) = self.unacked_and_listening(control)?;
            let ack_commands = self.journal(|j| j.commands_acked(control))?;
            let (events, inventory, wait_ms) =
                if link.remote() { self.outgoing(control, events, &welcome.tuning, &mut out).await? } else { (events, None, welcome.tuning.max_wait_ms) };
            let idle = events.is_empty();
            let sent = events.len();
            let first = events.first().map(|e| e.stream.clone());
            let req = ExchangeRequest { header: header.clone(), ack_commands, events, inventory, wait_ms: if idle { wait_ms } else { 0 } };
            let reply = tokio::select! {
                r = link.exchange(req) => Some(r),
                _ = notified, if idle => None,
            };
            let Some(reply) = reply else { continue };
            // A body the control plane takes as too large (413): half as
            // many events next time; one alone is refused here, and its
            // stream reported, never sent again (M2-A r1, Proto-S5).
            // Only a signed 413 (V14e); one with no events in it backs off
            // as any failure does, never retried at once (M2-A r2).
            let reply = match reply {
                Err(e) if link.remote() && sent > 0 && e.downcast_ref::<super::remote::Refused>().is_some_and(|r| r.too_large()) => {
                    match (sent, first) {
                        (1, Some(stream)) => self.refuse_stream(control, &stream, &mut out),
                        _ => out.limit = Some((sent / 2).max(1)),
                    }
                    continue;
                }
                r => r?,
            };
            out.limit = None;
            out.snapshot |= reply.snapshot_wanted;
            self.journal(|j| j.ack(control, &reply.acks))?;
            let mut commands = reply.commands;
            commands.sort_by_key(|c| c.cmd_seq);
            for c in &commands {
                if let Err(e) = self.apply(control, c).await {
                    self.reject(control, c, &e)?;
                }
            }
        }
    }
}

/// What a remote link sends next, beyond the journal's events (§10.4
/// step 4, §10.8): the inventory's revision and what it last sent, and
/// the events it sent last time.
#[derive(Default)]
struct Outgoing {
    revision: u64,
    last: Option<String>,
    /// The control plane asked for a snapshot (`snapshot_wanted`).
    snapshot: bool,
    sent: Vec<(String, u64)>,
    /// After a 413: at most this many events next time.
    limit: Option<usize>,
    /// Streams with an event too large to ever send (refused here).
    refused: std::collections::BTreeSet<String>,
}

impl Worker {
    /// A remote exchange's events, inventory and wait (§10.8): events to the
    /// limits, in the journal's lane order (an event over the size limit is
    /// never sent: it's said once, and its stream waits); the inventory as
    /// a delta on the revision sent last when it changed, or a snapshot
    /// when one was asked for; the wait jittered by up to 2 s. The same
    /// events sent again with no ack between wait half a second first.
    async fn outgoing(
        &self,
        control: ControlId,
        events: Vec<crate::execution::wire::WireEvent>,
        t: &crate::execution::wire::Tuning,
        o: &mut Outgoing,
    ) -> Result<(Vec<crate::execution::wire::WireEvent>, Option<Inventory>, u32)> {
        if o.revision == 0 {
            // Register sent revision 1, in full.
            o.revision = 1;
            o.last = Some(Self::inventory_key(&self.inventory(control)?));
        }
        let now = self.inventory(control)?;
        let key = Self::inventory_key(&now);
        let inventory = if o.snapshot || o.last.as_deref() != Some(key.as_str()) {
            let base = if o.snapshot { None } else { Some(o.revision) };
            o.revision += 1;
            o.snapshot = false;
            o.last = Some(key);
            Some(Inventory { revision: o.revision, base, ..now })
        } else {
            None
        };
        // The inventory's own bytes come out of the body's room.
        let room = serde_json::to_vec(&inventory).map(|v| v.len()).unwrap_or(0) + 4096;
        let events: Vec<_> = events.into_iter().filter(|e| !o.refused.contains(&super::journal::stream_name(&e.stream))).collect();
        for e in events.iter().filter(|e| e.bytes.len() > t.max_event_bytes as usize) {
            let name = super::journal::stream_name(&e.stream);
            if o.refused.insert(name.clone()) {
                say!("worker: event {} of {name} is {} bytes, over the limit: it isn't sent, and its stream waits", e.seq, e.bytes.len());
                self.refused_stream(control, &name);
            }
        }
        let mut events = pack_within(events, t, room);
        if let Some(n) = o.limit {
            events.truncate(n);
        }
        let sent: Vec<(String, u64)> = events.iter().map(|e| (super::journal::stream_name(&e.stream), e.seq)).collect();
        if !sent.is_empty() && sent == o.sent {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        o.sent = sent;
        let jitter = (crate::record::keys::random32()[0] as u32 * 2000 / 255).min(t.max_wait_ms);
        Ok((events, inventory, t.max_wait_ms - jitter))
    }

    /// An event the control plane won't take even alone (413): its stream
    /// is refused here and reported in `wh worker status`, never resent.
    fn refuse_stream(&self, control: ControlId, stream: &crate::execution::wire::Stream, o: &mut Outgoing) {
        let name = super::journal::stream_name(stream);
        say!("worker: {} refused an event of {name} as too large even alone: the stream isn't sent again", control.short());
        o.refused.insert(name.clone());
        self.refused_stream(control, &name);
    }

    /// What an inventory says, without its revision: whether it changed.
    fn inventory_key(i: &Inventory) -> String {
        let mut v = serde_json::to_value(i).unwrap_or_default();
        v["revision"] = serde_json::Value::Null;
        v["base"] = serde_json::Value::Null;
        v.to_string()
    }
}

/// Events to §10.8's limits: at most `max_events`, each at most
/// `max_event_bytes`, the body under `max_body_bytes`. A stream stops at
/// the first event that doesn't fit, so nothing after a hole is sent.
pub fn pack(events: Vec<crate::execution::wire::WireEvent>, t: &crate::execution::wire::Tuning) -> Vec<crate::execution::wire::WireEvent> {
    pack_within(events, t, 4096)
}

/// `pack`, leaving `room` bytes of the body for the rest of the request.
/// Each event is measured as it's sent: its JSON, escapes and all (M2-A
/// r1, Proto-S5). One over `max_event_bytes` isn't packed, and stops its
/// stream; the caller says so.
pub fn pack_within(events: Vec<crate::execution::wire::WireEvent>, t: &crate::execution::wire::Tuning, room: usize) -> Vec<crate::execution::wire::WireEvent> {
    let budget = (t.max_body_bytes as usize).saturating_sub(room);
    let mut used = 0usize;
    let mut stopped: Vec<crate::execution::wire::Stream> = Vec::new();
    let mut out = Vec::new();
    for e in events {
        if stopped.contains(&e.stream) {
            continue;
        }
        if e.bytes.len() > t.max_event_bytes as usize {
            stopped.push(e.stream.clone());
            continue;
        }
        let size = serde_json::to_vec(&e).map(|v| v.len()).unwrap_or(usize::MAX) + 1;
        if out.len() >= t.max_events as usize || used.saturating_add(size) > budget {
            stopped.push(e.stream.clone());
            continue;
        }
        used += size;
        out.push(e);
    }
    out
}

#[cfg(test)]
thread_local! {
    /// For a test: what happens right after the pump reads its unacked
    /// events (another task journaling one then).
    pub(super) static AFTER_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::ids::{AttemptRef, RunId};
    use crate::execution::wire::{EventBody, Lane};
    use crate::worker::journal::random_id;

    /// Finding 3 (review m1-d1 r1): an event another task journals just
    /// after the pump read its unacked events wakes the pump, instead of
    /// waiting out an idle exchange (up to 10 s): the listener is made
    /// before the read.
    #[tokio::test]
    async fn an_event_journaled_right_after_the_read_wakes_the_pump() {
        let dir = crate::worker::journal::temp_dir("wake");
        let settings = crate::worker::Settings::new("/bin/wh".into(), dir.0.join("w.sock"));
        let w =
            Worker::open(&dir.0.join("worker"), settings, Arc::new(crate::worker::observe::Later::default()), crate::worker::rex::RexAdapter::open(Default::default())).unwrap();
        let control = ControlId(random_id());
        let attempt = AttemptRef { run: RunId(random_id()), n: 1 };
        let other = w.clone();
        AFTER_READ.with(|h| *h.borrow_mut() = Some(Box::new(move || other.emit(control, attempt, Lane::Run, EventBody::Resumed).unwrap())));
        let (notified, events) = w.unacked_and_listening(control).unwrap();
        assert!(events.is_empty(), "read before the event");
        tokio::time::timeout(std::time::Duration::from_millis(200), notified).await.expect("the event journaled after the read wakes the pump");
    }
}
