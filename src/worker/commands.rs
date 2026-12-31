//! What the worker does with each command. A
//! command is journaled in `wj_commands` as it's applied, and a command
//! seen before isn't applied again: its first disposition stands.
//! Effects come back as events, journaled before they're sent.

use anyhow::Result;
use std::time::Instant;

use super::journal::{NotReserved, Reservation};
use super::{Worker, open_launches};
use crate::execution::codes::ReasonCode;
use crate::execution::ids::{AttemptRef, ControlId};
use crate::execution::journal::{CreateOutcome, ReservationState};
use crate::execution::spec::WorkspaceSpec;
use crate::execution::transition::MAX_SPAWN;
use crate::execution::wire::{Activate, Bind, Cancel, Command, EventBody, Lane, Offer, Prepare, ReleaseOffer, Settle, Stream, WireCommand, WorkspaceDisposition};

/// What a Prepare's check came to, beyond a refusal.
enum Prepared {
    /// A Prepare for an offer prepared, or being prepared, already.
    Again,
    /// A folder, ready now (with optional inputs to materialize).
    Folder(String, Vec<crate::execution::wire::InputRef>),
    /// A Git workspace (isolated, blind, or writable), made by a task of its own.
    Git(Box<super::workspace::GitPrepareReq>),
}

impl Worker {
    /// Apply one command from `control`'s link, in its `cmd_seq` order.
    pub async fn apply(&self, control: ControlId, cmd: &WireCommand) -> Result<()> {
        if self.read(|t| t.command(control, cmd))?.is_some() {
            return Ok(());
        }
        // A command a rotation moved to the new enrollment that was
        // journaled under the old one: journaled again at its new cmd_seq,
        // never applied twice.
        if self.moved_command(control, cmd)? {
            return Ok(());
        }
        match &cmd.body {
            Command::Offer(o) => self.offer(control, cmd, o)?,
            Command::Prepare(p) => self.prepare(control, cmd, p)?,
            Command::Bind(b) => self.bind(control, cmd, b).await?,
            Command::Activate(a) => self.activate(control, cmd, a)?,
            Command::Cancel(c) => self.cancel(control, cmd, c).await?,
            Command::Settle(s) => self.settle(control, cmd, s)?,
            Command::ReleaseOffer(r) => self.release_offer(control, cmd, r)?,
            Command::Inspect(i) => {
                self.tx(|t| t.put_command(control, cmd, "accepted"))?;
                match i.attempt {
                    Some(a) => {
                        self.reconcile_one(control, a).await;
                    }
                    // Its own control plane's launches only.
                    None => {
                        self.sweep_for(Some(control), super::recover::Pass::One).await;
                    }
                }
            }
            Command::Deliver(d) => {
                self.tx(|t| t.put_command(control, cmd, "accepted"))?;
                let w = self.clone();
                let d = d.clone();
                tokio::spawn(async move { w.deliver(control, &d).await });
            }
            // An answer by binding: re-read and pressed in `deliver.rs`.
            Command::Answer(a) => {
                self.tx(|t| t.put_command(control, cmd, "accepted"))?;
                let w = self.clone();
                let a = a.clone();
                tokio::spawn(async move { w.answer(control, &a).await });
            }
            Command::Drain(_) | Command::Undrain => {
                let drain = matches!(cmd.body, Command::Drain(_));
                // A remote control plane drains its own offers only.
                if self.is_remote(control) {
                    self.remote_drain(control, drain);
                } else {
                    self.mem(|m| m.draining = drain);
                    // Kept in the journal, so a restart is still drained.
                    self.journal(|j| if drain { j.set_meta("draining", "1") } else { j.forget_meta("draining").map(|_| ()) })?;
                }
                // Its own control plane's attempts only.
                let active: Vec<AttemptRef> = self.read(|t| Ok(open_launches(t)?.into_iter().filter(|l| l.control == control).map(|l| l.attempt).collect()))?;
                self.tx(|t| {
                    t.put_command(control, cmd, "accepted")?;
                    t.event(control, &Stream::Principal, Lane::Control, &EventBody::Drained { active })
                })?;
                self.events.notify_waiters();
            }
            Command::Revoke(r) => {
                if self.is_remote(control) {
                    self.remote_revoke(control, &r.reason);
                } else {
                    self.mem(|m| m.revoked = true);
                }
                self.tx(|t| t.put_command(control, cmd, "accepted"))?;
            }
            // Provider commands aren't a worker's.
            Command::ReserveCapacity(_) | Command::Wake(_) | Command::ReleaseSandbox(_) => {
                self.tx(|t| {
                    t.put_command(control, cmd, "rejected")?;
                    t.event(
                        control,
                        &Stream::Principal,
                        Lane::Control,
                        &EventBody::CommandRejected { command: cmd.command, reason: ReasonCode::Other, detail: "a worker takes no provider commands".into() },
                    )
                })?;
                self.events.notify_waiters();
            }
            // M4 minor-1 commands.
            Command::Refresh(r) => self.refresh(control, cmd, r)?,
            Command::RunChecks(rc) => super::checks::run(self, control, cmd, rc)?,
            Command::ReleaseLineage(rl) => self.release_lineage_cmd(control, cmd, rl)?,
            Command::Finish(f) => self.finish_cmd(control, cmd, f).await?,
            // Sprint 4 (`unmanaged.v1`): adopt or release a hand-opened local Rex pane.
            Command::AdoptPane(a) => {
                self.adopt_pane(control, a)?;
                self.tx(|t| t.put_command(control, cmd, "accepted"))?;
            }
            Command::ReleaseAdopted(r) => {
                self.release_adopted(control, r.binding)?;
                self.tx(|t| t.put_command(control, cmd, "accepted"))?;
            }
            // S-173 (`crypto.pq.v1`): dual-signed `exec-control` key rollover.
            Command::RotateControlKey(r) => {
                if self.is_remote(control) {
                    self.apply_control_key_rollover(r)?;
                }
                self.tx(|t| t.put_command(control, cmd, "accepted"))?;
            }
        }
        Ok(())
    }

    /// Decide locally and atomically. A fence from an earlier
    /// Cancel declines it; so does a draining worker; the workspace
    /// lock is `wj_lock`. Slots are counted in the same transaction across
    /// every control plane this worker takes offers from, so two links
    /// offering the last slot at once get one reservation between them;
    /// unmanaged agents count too. No limit in M1 and M2.
    fn offer(&self, control: ControlId, cmd: &WireCommand, o: &Offer) -> Result<()> {
        // Drained or revoked per link: this hub's own
        // control plane's drain never refuses another's offers.
        let stopped = if self.is_remote(control) { self.remote_stopped(control) } else { self.mem(|m| m.draining || m.revoked) };
        // A full outbox takes no new work; control and terminal events go on.
        let full = self.outbox_full(control);
        let eff_slots = self.effective_slots();
        // Read before the journal's lock: the mirror is the hub's.
        let unmanaged = if eff_slots == u32::MAX { 0 } else { self.unmanaged_agents(&self.observe.panes())? };
        let stream = Stream::Attempt { attempt: o.attempt };
        // The key the reservation keeps is checked against the workspace
        // offered, so what the key says is the spec's.
        let misfit = super::workspace::key_fits(&o.workspace, &o.workspace_key.0, o.attempt).err();
        if let Some(why) = &misfit {
            say!("worker: {}'s Offer is declined: {why}", o.attempt);
        }
        // Judged by the grant this control plane last sent, applied
        // before this reply's commands; a grant reason is never permanent.
        let by_grant = self.grant_refuses(control, o);
        let reserved = self.tx(|t| {
            t.put_command(control, cmd, "accepted")?;
            let decline = |reason, permanent| t.event(control, &stream, Lane::Run, &EventBody::Declined { offer: o.offer, reason, permanent }).map(|_| false);
            if t.fenced(control, o.attempt)? {
                return decline(ReasonCode::CanceledByOwner, true);
            }
            if misfit.is_some() {
                return decline(ReasonCode::UnsupportedMode, true);
            }
            if stopped {
                return decline(ReasonCode::Declined, false);
            }
            if full {
                return decline(ReasonCode::DiskLow, false);
            }
            if let Some(reason) = by_grant {
                return decline(reason, false);
            }
            if t.slots_held()? + u64::from(unmanaged) + u64::from(o.resources.slots) > u64::from(eff_slots) {
                return decline(ReasonCode::NoCapacity, false);
            }
            let r = Reservation {
                offer: o.offer,
                control,
                attempt: o.attempt,
                slots: o.resources.slots,
                workspace: Some(o.workspace_key.clone()),
                boot: self.boot,
                lease_until_mono_ms: self.mono_ms() + u64::from(o.ttl_ms),
                state: ReservationState::Held,
            };
            match t.reserve(&r)? {
                Ok(()) => t.event(control, &stream, Lane::Run, &EventBody::Reserved { offer: o.offer, workspace: Some(o.workspace_key.clone()) }).map(|_| true),
                Err(NotReserved::Locked) => decline(ReasonCode::WorkspaceLocked, false),
                Err(NotReserved::Exists) => decline(ReasonCode::Declined, true),
            }
        })?;
        if reserved {
            crate::fault::point("reserve.journal");
            self.mem(|m| {
                m.spaces.insert(o.offer, (o.workspace.clone(), None));
                m.dockets.insert(o.offer, o.docket.clone());
                m.attempt_apps.insert((control, o.attempt), crate::control::store::word(&o.agent.app));
            });
        }
        self.events.notify_waiters();
        Ok(())
    }

    /// A Folder's Prepare is a path check: `Prepared` with no `Preparing`
    /// (A5). An isolated Git workspace is checked from the command first
    /// (A6r's refusals), then made from this Mac's own clone by a task of its
    /// own (`workspace`): `Preparing`, then `Prepared` or
    /// `PrepareFailed`. M4 adds the other Git modes.
    fn prepare(&self, control: ControlId, cmd: &WireCommand, p: &Prepare) -> Result<()> {
        let now = self.mono_ms();
        let (mut space, ready, mut docket) = self.mem(|m| {
            let (sp, rd) = m.spaces.get(&p.offer).map(|s| (Some(s.0.clone()), s.1.is_some())).unwrap_or_default();
            let d = m.dockets.get(&p.offer).cloned().unwrap_or_default();
            (sp, rd, d)
        });
        let making = self.making_now(p.attempt);
        let stream = Stream::Attempt { attempt: p.attempt };
        let mut seeded_offer: Option<crate::execution::wire::PrepareOffer> = None;
        let prepared = self.tx(|t| {
            t.put_command(control, cmd, "accepted")?;
            // Another control plane's offer is never touched: this one
            // holds no such reservation here.
            if t.reservation(p.offer)?.is_some_and(|r| r.control != control) {
                let detail = "this worker holds no such offer for this control plane".to_string();
                return t.event(control, &stream, Lane::Run, &EventBody::PrepareFailed { reason: ReasonCode::OfferExpired, permanent: false, detail }).map(|_| None);
            }
            // A second Prepare for what's being prepared, prepared already,
            // or bound, is ignored: what the first made stands, and its
            // reservation with it.
            let state = t.reservation(p.offer)?.map(|r| r.state);
            if matches!(state, Some(ReservationState::Preparing | ReservationState::Launched)) || (state == Some(ReservationState::Held) && (ready || making)) {
                return Ok(Some(Prepared::Again));
            }
            let failed = |reason, permanent, detail: String| {
                t.set_reservation(p.offer, ReservationState::Released)?;
                t.event(control, &stream, Lane::Run, &EventBody::PrepareFailed { reason, permanent, detail }).map(|_| None)
            };
            // Provider-reserved sandbox attempts arrive at `Prepare` directly
            // (after `CapacityReserved`, without a prior `Command::Offer`).
            // Seed the local reservation and workspace spec from `offer_context`.
            if self.is_sandbox()
                && state.is_none()
                && let Some(ctx) = &p.offer_context
            {
                if t.fenced(control, p.attempt)? {
                    return failed(ReasonCode::CanceledByOwner, true, "the run was canceled".into());
                }
                if matches!(ctx.workspace, WorkspaceSpec::Folder { .. }) {
                    return failed(ReasonCode::UnsupportedMode, true, "sandboxes do not accept folder workspaces".into());
                }
                if let Err(why) = super::workspace::key_fits(&ctx.workspace, &ctx.workspace_key.0, p.attempt) {
                    return failed(ReasonCode::UnsupportedMode, true, why);
                }
                if matches!(p.source, Some(crate::execution::workspace::CodeSource::LocalClone { .. })) {
                    return failed(ReasonCode::UnsupportedMode, true, "sandboxes require bundle sources, not local clones".into());
                }
                let r = Reservation {
                    offer: p.offer,
                    control,
                    attempt: p.attempt,
                    slots: ctx.resources.slots,
                    workspace: Some(ctx.workspace_key.clone()),
                    boot: self.boot,
                    lease_until_mono_ms: now + u64::from(p.lease_ms),
                    state: ReservationState::Held,
                };
                match t.reserve(&r)? {
                    Ok(()) => {
                        space = Some(ctx.workspace.clone());
                        docket = ctx.docket.clone();
                        seeded_offer = Some(ctx.clone());
                    }
                    Err(NotReserved::Locked) => return failed(ReasonCode::WorkspaceLocked, false, "workspace is locked by another attempt".into()),
                    Err(NotReserved::Exists) => {}
                }
            }
            let held = t.reservation(p.offer)?.filter(|r| r.boot == self.boot && r.state == ReservationState::Held && r.lease_until_mono_ms >= now);
            if held.is_none() {
                return failed(ReasonCode::OfferExpired, false, "the reservation for this offer isn't held now".into());
            }
            match space {
                Some(WorkspaceSpec::Folder { path }) if std::path::Path::new(&path).is_dir() => {
                    if let Err(why) = self.folder_allowed(std::path::Path::new(&path)) {
                        return failed(ReasonCode::PrepareFailed, true, why);
                    }
                    if let Err(r) = super::workspace::validate_inputs(&p.inputs) {
                        return failed(r.reason, r.permanent, r.detail);
                    }
                    if p.inputs.is_empty() {
                        t.event(control, &stream, Lane::Run, &EventBody::Prepared { cwd: path.clone(), head: None, tree: None })?;
                    } else {
                        t.set_reservation(p.offer, ReservationState::Preparing)?;
                        t.event(control, &stream, Lane::Run, &EventBody::Preparing { lease_ms: p.lease_ms })?;
                    }
                    Ok(Some(Prepared::Folder(path, p.inputs.clone())))
                }
                Some(WorkspaceSpec::Folder { path }) => failed(ReasonCode::PrepareFailed, true, format!("{path} isn't a folder on this Mac")),
                Some(WorkspaceSpec::Git { repo, base, head, mode, lineage }) => match super::workspace::check(p.source.as_ref(), &repo, mode, &p.inputs, p.checkpoint.as_ref()) {
                    Ok(()) => Ok(Some(Prepared::Git(Box::new(super::workspace::GitPrepareReq {
                        control,
                        offer: p.offer,
                        attempt: p.attempt,
                        repo,
                        base,
                        head,
                        mode,
                        lineage,
                        source: p.source.clone(),
                        inputs: p.inputs.clone(),
                        checkpoint: p.checkpoint.clone(),
                        lineage_generation: p.lineage_generation,
                        lease_ms: p.lease_ms,
                        docket,
                    })))),
                    Err(r) => failed(r.reason, r.permanent, r.detail),
                },
                None => failed(ReasonCode::OfferExpired, false, "this worker restarted since the offer".into()),
            }
        })?;
        if let Some(ctx) = seeded_offer {
            self.mem(|m| {
                m.spaces.entry(p.offer).or_insert_with(|| (ctx.workspace, None));
                m.dockets.entry(p.offer).or_insert_with(|| ctx.docket);
                m.attempt_apps.insert((control, p.attempt), crate::control::store::word(&ctx.agent));
            });
        }
        match prepared {
            Some(Prepared::Again) => say!("worker: a second Prepare for {} is ignored: it's prepared, or being prepared, already", p.attempt),
            Some(Prepared::Folder(cwd, inputs)) if inputs.is_empty() => {
                let _ = self.results.pin_root(p.attempt, std::path::Path::new(&cwd));
                self.mem(|m| {
                    if let Some(s) = m.spaces.get_mut(&p.offer) {
                        s.1 = Some(cwd);
                    }
                });
            }
            Some(Prepared::Folder(cwd, inputs)) => {
                let w = self.clone();
                let offer = p.offer;
                let attempt = p.attempt;
                tokio::spawn(async move {
                    let res = w.materialize_inputs(control, attempt, std::path::Path::new(&cwd), &inputs).await;
                    if res.is_ok() {
                        let _ = w.results.pin_root(attempt, std::path::Path::new(&cwd));
                    }
                    let _ = w.tx(|t| {
                        let ours = t.reservation(offer)?.filter(|r| r.control == control && r.boot == w.boot && r.state == ReservationState::Preparing);
                        if ours.is_none() {
                            return Ok(());
                        }
                        match &res {
                            Ok(()) => {
                                t.set_reservation(offer, ReservationState::Held)?;
                                t.event(control, &Stream::Attempt { attempt }, Lane::Run, &EventBody::Prepared { cwd: cwd.clone(), head: None, tree: None })?;
                            }
                            Err(r) => {
                                t.set_reservation(offer, ReservationState::Released)?;
                                t.event(
                                    control,
                                    &Stream::Attempt { attempt },
                                    Lane::Run,
                                    &EventBody::PrepareFailed { reason: r.reason, permanent: r.permanent, detail: r.detail.clone() },
                                )?;
                            }
                        }
                        Ok(())
                    });
                    if res.is_ok() {
                        w.mem(|m| {
                            if let Some(s) = m.spaces.get_mut(&offer) {
                                s.1 = Some(cwd);
                            }
                        });
                    }
                    w.events.notify_waiters();
                });
            }
            Some(Prepared::Git(req)) => self.start_prepare(*req),
            None => {}
        }
        self.events.notify_waiters();
        Ok(())
    }

    /// The pane's name: `Bind.label`, or the first free
    /// `D-12-2`, `D-12-3`, … in that session of its own Rex, counting the
    /// panes this worker is launching that the mirror hasn't shown yet.
    fn pane_name(&self, session_label: &str, base: &str) -> String {
        let mut taken: std::collections::BTreeSet<String> = self.observe.panes().into_iter().filter(|p| p.session_label == session_label).map(|p| p.label).collect();
        if let Ok(names) = self.pending_names() {
            taken.extend(names);
        }
        // An open launch's name is taken, a fenced one with no pane
        // known included: it may still find its pane by that name.
        if let Ok(open) = self.read(super::open_launches) {
            taken.extend(open.into_iter().filter_map(|l| l.label).filter_map(|n| n.split_once('/').filter(|(s, _)| *s == session_label).map(|(_, l)| l.to_string())));
        }
        if !taken.contains(base) {
            return base.to_string();
        }
        (2..).map(|i| format!("{base}-{i}")).find(|n| !taken.contains(n)).unwrap_or_else(|| base.to_string())
    }

    /// After a restart, the folder of a reservation a spawn was launched
    /// from: its workspace key, `folder:<this worker>:<path>`,
    /// checked again as Prepare checks it (still a folder on this Mac).
    /// Never a held one's (the new boot declines it, A3), nor another
    /// worker's key.
    pub(super) fn launched_folder(&self, r: &Reservation) -> Option<String> {
        if r.state != ReservationState::Launched {
            return None;
        }
        let key = r.workspace.as_ref()?;
        let path = key.0.strip_prefix(&format!("folder:{}:", self.worker))?;
        let p = std::path::Path::new(path);
        (p.is_absolute() && p.is_dir()).then(|| path.to_string())
    }

    fn pending_names(&self) -> Result<Vec<String>> {
        Ok(self.mem(|m| m.names.values().cloned().collect()))
    }

    /// Journal the launch, then create the wrapper's pane,
    /// then journal what Rex said (M0's three outcomes) and say it.
    async fn bind(&self, control: ControlId, cmd: &WireCommand, b: &Bind) -> Result<()> {
        let stream = Stream::Attempt { attempt: b.attempt };
        // A binding another control plane's launch has here isn't this
        // one's to replace or void: the command is rejected.
        if let Some(other) = self.read(|t| t.latest_launch(b.binding))?.filter(|l| l.control != control) {
            anyhow::bail!("binding {} is another control plane's here ({})", b.binding.short(), other.control.short());
        }
        // The folder or worktree Prepare made ready, kept in memory. After a
        // restart, a launched folder reservation's own key names it. With
        // neither, nothing is created, which is definite (A8a, then A8).
        let cwd =
            self.read(|t| t.reservation_of(control, b.attempt))?.and_then(|r| self.mem(|m| m.spaces.get(&r.offer).and_then(|s| s.1.clone())).or_else(|| self.launched_folder(&r)));
        let fenced = self.read(|t| t.fenced(control, b.attempt))?;
        let label = self.pane_name(&b.session_label, &b.label);
        // The create's key, journaled with its intent.
        let key = self.rex.create_key(b.binding, b.spawn);
        let wrong = self.tx(|t| {
            t.put_command(control, cmd, "accepted")?;
            if let Some(old) = t.latest_launch(b.binding)?.filter(|l| l.spawn < b.spawn) {
                // A8a: the spawn this one replaces is void.
                t.void_launch(b.binding, old.spawn, ReasonCode::NotCreated)?;
            }
            if fenced {
                return Ok(Some("the run was canceled".to_string()));
            }
            if cwd.is_none() {
                return Ok(Some("this worker has no prepared workspace for the attempt (it restarted since)".to_string()));
            }
            t.put_launch(control, b.attempt, b.binding, b.generation, b.spawn, b.correlation, key.as_deref())?;
            t.set_launch_label(b.binding, b.spawn, &format!("{}/{label}", b.session_label))?;
            if let Some(r) = t.reservation_of(control, b.attempt)? {
                t.set_reservation(r.offer, ReservationState::Launched)?;
            }
            Ok(None)
        })?;
        if let Some(why) = wrong {
            self.tx(|t| {
                if b.spawn >= MAX_SPAWN
                    && let Some(r) = t.reservation_of(control, b.attempt)?
                {
                    t.set_reservation(r.offer, ReservationState::Released)?;
                }
                t.event(control, &stream, Lane::Run, &EventBody::NotCreated { binding: b.binding, why })
            })?;
            self.events.notify_waiters();
            return Ok(());
        }
        self.mem(|m| m.names.insert((b.binding, b.spawn), label.clone()));
        crate::fault::point("launch.intent");
        let cwd = cwd.unwrap_or_default();
        let argv = self.wrapper_argv(b.correlation);
        let anchor = match &b.place {
            // Beside one of its own control plane's panes only.
            crate::execution::wire::Place::Beside { anchor, .. } => {
                self.read(|t| Ok(t.latest_launch(*anchor)?.filter(|l| l.control == control).and_then(|l| l.block().map(str::to_string))))?
            }
            crate::execution::wire::Place::Tab => None,
        };
        // The create is a task of its own: its
        // intent is journaled and the command accepted already, its outcome
        // is journaled and said as events when Rex answers, and the commands
        // after it (another start's Bind) don't wait on this one's Rex.
        let session = self.observe.session_id(&b.session_label);
        let w = self.clone();
        let b = b.clone();
        self.creating(true);
        tokio::spawn(async move {
            let req = super::rex::CreateReq {
                session_label: &b.session_label,
                session: session.as_deref(),
                label: &label,
                cwd: &cwd,
                argv: &argv,
                place: &b.place,
                anchor: anchor.as_deref(),
                idempotency_key: key.as_deref(),
            };
            let outcome = w.rex.create(&req).await;
            if matches!(outcome, CreateOutcome::Created { .. }) {
                crate::fault::point("launch.created");
            }
            if let Err(e) = w.created(control, &b, &label, outcome) {
                say!("worker: {}'s create: {e:#}", b.attempt);
            }
            w.mem(|m| m.names.remove(&(b.binding, b.spawn)));
            // A Cancel that came while Rex made the pane left its end to
            // this task (`stop`): the pane it made is closed with proof now,
            // or, refused, it ends. An outcome that isn't known proves
            // nothing: the sweep's rule settles it (a record, or its pane by
            // its name, or its absence under complete coverage).
            if let Ok(Some(l)) = w.read(|t| t.launch(b.binding, b.spawn))
                && l.fenced
                && !l.ran()
                && matches!(l.create, CreateOutcome::Created { .. } | CreateOutcome::NotCreated { .. })
                && let Err(e) = w.end_unstarted(&l, true).await
            {
                say!("worker: {} was canceled as its pane opened, and it couldn't be closed: {e:#}", b.attempt);
            }
            w.creating(false);
        });
        Ok(())
    }

    /// Journal and say a create's outcome. A wrapper that registered first
    /// proved the creation: its identity stands, and an Unknown or a
    /// NotCreated after it changes nothing.
    pub(super) fn created(&self, control: ControlId, b: &Bind, label: &str, outcome: CreateOutcome) -> Result<()> {
        let stream = Stream::Attempt { attempt: b.attempt };
        let ins = self.capability_instance();
        let worker = self.worker;
        let block = self.tx(|t| {
            let Some(l) = t.launch(b.binding, b.spawn)? else { return Ok(None) };
            let registered = l.registered.is_some();
            // Once the journal says Created (a registration, or the
            // sweep's find of the wrapper's record), a create reply never
            // downgrades it. The same pane's reply only fills in the session
            // a registration couldn't know, and says Bound then.
            let known = match &l.create {
                CreateOutcome::Created { session, block, .. } => Some((session.clone(), block.clone())),
                _ => None,
            };
            match &outcome {
                CreateOutcome::Created { block, .. } if known.as_ref().is_some_and(|(s, b)| !s.is_empty() || b != block) => Ok(None),
                CreateOutcome::Created { session, window, block } => {
                    t.set_create(b.binding, b.spawn, &outcome)?;
                    let binding = crate::execution::binding::Binding {
                        binding: b.binding,
                        attempt: b.attempt,
                        generation: b.generation,
                        worker,
                        runtime: crate::execution::worker::RuntimeKind::Rex,
                        instance: ins.clone(),
                        session: session.clone(),
                        window: window.clone(),
                        block: block.clone(),
                        label: label.to_string(),
                        agent_session: None,
                        correlation: Some(b.correlation),
                        state: crate::execution::binding::BindingState::Pending,
                    };
                    t.event(control, &stream, Lane::Run, &EventBody::Bound { binding })?;
                    Ok(Some(block.clone()))
                }
                _ if registered || known.is_some() => Ok(None),
                CreateOutcome::NotCreated { why } => {
                    t.set_create(b.binding, b.spawn, &outcome)?;
                    // A fenced launch keeps its reservation: its `Stopped`
                    // ends it, the only event that ends a Stopping attempt
                    // (R2-3).
                    if b.spawn >= MAX_SPAWN
                        && !l.fenced
                        && let Some(r) = t.reservation_of(control, b.attempt)?
                    {
                        t.set_reservation(r.offer, ReservationState::Released)?;
                    }
                    t.event(control, &stream, Lane::Run, &EventBody::NotCreated { binding: b.binding, why: why.clone() })?;
                    Ok(None)
                }
                CreateOutcome::Unknown { why } => {
                    t.set_create(b.binding, b.spawn, &outcome)?;
                    t.event(control, &stream, Lane::Run, &EventBody::CreateUncertain { binding: b.binding, why: why.clone() })?;
                    Ok(None)
                }
                CreateOutcome::Pending => Ok(None),
            }
        })?;
        if let Some(block) = block {
            self.hold_block(control, b.attempt, &block);
            self.made(&block);
            self.mem(|m| m.created_at.insert((b.binding, b.spawn), Instant::now()));
        }
        self.events.notify_waiters();
        Ok(())
    }

    /// The Rex installation's id for a binding (`RuntimeCap::instance`).
    pub fn capability_instance(&self) -> String {
        self.rex.ids().instance
    }

    /// Journal the Activate, then wake the
    /// wrapper's poll, which consumes it. Delayed past its TTL, for an older
    /// generation, after a Cancel, or for a void launch: refused. An
    /// isolated Git attempt's agent runs in this worker's own worktree:
    /// the Launch's `cwd` is set to it, and one naming any other
    /// path is refused.
    fn activate(&self, control: ControlId, cmd: &WireCommand, a: &Activate) -> Result<()> {
        let stream = Stream::Attempt { attempt: a.attempt };
        let deadline = self.mono_ms() + u64::from(a.ttl_ms);
        let cwd = self.launch_cwd(control, a.attempt, &a.launch.cwd);
        let mut a = a.clone();
        if let Some(cwd) = &cwd {
            a.launch.cwd.clone_from(cwd);
        }
        let a = &a;
        let refused = self.tx(|t| {
            t.put_command(control, cmd, "accepted")?;
            let refuse = |reason| t.event(control, &stream, Lane::Control, &EventBody::ActivationRefused { activation: a.activation, reason }).map(|_| true);
            let launch = t.latest_launch(a.binding)?;
            match launch {
                _ if t.fenced(control, a.attempt)? => refuse(ReasonCode::CanceledByOwner),
                _ if cwd.is_none() => {
                    say!("worker: {}'s Activate names {}, not its own worktree: refused", a.attempt, a.launch.cwd);
                    refuse(ReasonCode::ActivationRefused)
                }
                None => refuse(ReasonCode::ActivationRefused),
                Some(l) if l.control != control || l.void.is_some() || l.generation != a.generation || l.attempt != a.attempt => refuse(ReasonCode::ActivationRefused),
                Some(l) if l.activation.is_some() => refuse(ReasonCode::ActivationRefused),
                Some(_) => {
                    t.put_activation(control, a, self.boot, deadline)?;
                    Ok(false)
                }
            }
        })?;
        if refused {
            self.events.notify_waiters();
        } else {
            // Save minor-1 result watches and lineage metadata only after the
            // activation passed all refusal checks.
            if !a.results.is_empty()
                && let Some(ws_cwd) = &cwd
            {
                let meta = self.workspace_meta(control, a.attempt);
                let watch = super::results::WatchSpec {
                    control,
                    attempt: a.attempt,
                    cwd: ws_cwd.clone(),
                    docket: a.docket.clone().or_else(|| meta.as_ref().map(|m| m.docket.clone())).unwrap_or_default(),
                    base: meta.as_ref().and_then(|m| m.base.clone()),
                    specs: a.results.clone(),
                };
                let _ = super::results::save_watch(self, &watch);
            }
            if (a.lineage_generation.is_some() || a.docket.is_some())
                && let Some(mut meta) = self.workspace_meta(control, a.attempt)
            {
                if let Some(g) = a.lineage_generation {
                    meta.generation = Some(g);
                }
                if let Some(d) = &a.docket
                    && meta.docket.is_empty()
                {
                    meta.docket = d.clone();
                }
                let _ = self.save_workspace_meta(control, a.attempt, &meta);
            }
            self.activations.notify_waiters();
        }
        Ok(())
    }

    /// The fence first: an unconsumed activation of this attempt is
    /// refused from now on, and an Offer not seen yet is declined. Then
    /// stop it. An embedded attempt whose agent ran is the tracker's:
    /// with `close_pane` its pane closes, and the tracker ends it; without,
    /// the worker interrupts it. One that never started is closed with
    /// proof, and `Stopped {never_started}` ends it (A21).
    async fn cancel(&self, control: ControlId, cmd: &WireCommand, c: &Cancel) -> Result<()> {
        let launches = self.tx(|t| {
            t.put_command(control, cmd, "accepted")?;
            t.fence_with(control, c.attempt, c.close_pane)?;
            t.launches_of(control, c.attempt)
        })?;
        let stream = Stream::Attempt { attempt: c.attempt };
        let Some(l) = launches.into_iter().filter(|l| l.void.is_none()).max_by_key(|l| l.spawn) else {
            // Nothing launched: an unused reservation goes, and nothing ran.
            self.tx(|t| {
                if let Some(r) = t.reservation_of(control, c.attempt)?
                    && matches!(r.state, ReservationState::Held | ReservationState::Preparing)
                {
                    t.set_reservation(r.offer, ReservationState::Released)?;
                    t.event(control, &stream, Lane::Control, &EventBody::Stopped { never_started: true, process_gone: false, workspace: WorkspaceDisposition::Released })?;
                }
                Ok(())
            })?;
            self.events.notify_waiters();
            return Ok(());
        };
        self.stop(&l, c.close_pane).await
    }

    /// Stop a launch its control plane canceled (a Cancel, or Welcome's
    /// `Stop`), its fence already journaled. "Ran" means its exec was
    /// admitted: only then is the agent there, and the tracker owns its
    /// end: the worker closes its pane, or interrupts it. Anything
    /// short of that, a consumed activation whose admission hasn't come
    /// included, is closed with proof and ends `Stopped {never_started}`
    /// (A21); without proof yet, the sweep tries again.
    pub(super) async fn stop(&self, l: &super::journal::Launch, close_pane: bool) -> Result<()> {
        // A remote attempt that ran proves its own stop (A21).
        if self.stop_remote(l, close_pane).await? {
            return Ok(());
        }
        if l.ran() {
            if let (Some(block), Some(session)) = (l.block(), l.session()) {
                if close_pane {
                    let _ = self.rex.close(session, block).await;
                } else {
                    let _ = self.rex.keys(session, block, &["escape"]).await;
                }
            }
            return Ok(());
        }
        // Rex is still making its pane (a create runs beside the worker's
        // other commands): nothing proves no pane is coming, so the create's
        // own task closes the pane it makes, and ends it then.
        if self.mem(|m| m.names.contains_key(&(l.binding, l.spawn))) {
            return Ok(());
        }
        // Read again: the create's task may have committed its outcome
        // since the caller read it (R2-5).
        let l = self.read(|t| t.launch(l.binding, l.spawn))?.unwrap_or_else(|| l.clone());
        // No pane known, and Rex may have made one (no reply, or an earlier
        // boot's create): nothing proves it isn't there. The sweep's rule
        // settles it.
        if l.block().is_none() && matches!(l.create, CreateOutcome::Pending | CreateOutcome::Unknown { .. }) {
            return Ok(());
        }
        self.end_unstarted(&l, true).await.map(|_| ())
    }

    /// The worker ends a launch itself: the event, and its reservation
    /// released, in one journal transaction. (A cancel's fence is
    /// `wj_fences`; a launch is void only for the journal's own reasons.)
    pub(super) fn end_launch(&self, l: &super::journal::Launch, event: EventBody) -> Result<()> {
        let ended = self.tx(|t| {
            // Once only: a launch whose reservation is already released has
            // had its end (the endpoint and a sweep can race to it).
            if let Some(r) = t.reservation_of(l.control, l.attempt)? {
                if !matches!(r.state, ReservationState::Held | ReservationState::Preparing | ReservationState::Launched) {
                    return Ok(false);
                }
                t.set_reservation(r.offer, ReservationState::Released)?;
            }
            t.event(l.control, &Stream::Attempt { attempt: l.attempt }, Lane::Control, &event)?;
            Ok(true)
        })?;
        if !ended {
            return Ok(());
        }
        if let Some(b) = l.block() {
            self.release_block(l.control, b);
        }
        self.results.forget(l.attempt);
        self.forget_subagents(l.control, l.attempt);
        self.events.notify_waiters();
        Ok(())
    }

    /// The control plane ended the attempt itself. Free its reservation
    /// and lock, and send nothing more for it. Its workspace goes as
    /// `Settle.workspace` says (none: `released`): an isolated
    /// worktree is removed, unless the end retains or keeps it; a folder is
    /// never touched.
    fn settle(&self, control: ControlId, cmd: &WireCommand, s: &Settle) -> Result<()> {
        // Noted before the reservation ends, so no look sees the end without
        // it; only for this control plane's own isolated attempt. Whatever
        // it says, a worktree whose pane is still open stays until it closes.
        self.keep_workspace(control, s.attempt, s.workspace, &crate::time::now_ms())?;
        let blocks = self.tx(|t| {
            t.put_command(control, cmd, "accepted")?;
            if let Some(r) = t.reservation_of(control, s.attempt)? {
                t.set_reservation(r.offer, ReservationState::Released)?;
            }
            Ok(t.launches_of(control, s.attempt)?.into_iter().filter_map(|l| l.block().map(str::to_string)).collect::<Vec<_>>())
        })?;
        for b in blocks {
            self.release_block(control, &b);
        }
        self.results.forget(s.attempt);
        self.forget_subagents(control, s.attempt);
        // Settle journals no event: wake the look itself.
        self.release_soon();
        Ok(())
    }

    /// Only unused capacity: a launched attempt ignores it.
    fn release_offer(&self, control: ControlId, cmd: &WireCommand, r: &ReleaseOffer) -> Result<()> {
        self.tx(|t| {
            t.put_command(control, cmd, "accepted")?;
            if let Some(res) = t.reservation(r.offer)?
                && res.control == control
                && matches!(res.state, ReservationState::Held | ReservationState::Preparing)
            {
                t.set_reservation(r.offer, ReservationState::Released)?;
                t.event(control, &Stream::Attempt { attempt: r.attempt }, Lane::Run, &EventBody::Declined { offer: r.offer, reason: ReasonCode::OfferExpired, permanent: false })?;
            }
            Ok(())
        })?;
        self.events.notify_waiters();
        Ok(())
    }

    /// `Command::Refresh` fetches new commits into `r.git_ref`
    /// without touching the working tree, then journals `EventBody::Refreshed`.
    fn refresh(&self, control: ControlId, cmd: &WireCommand, r: &crate::execution::wire::Refresh) -> Result<()> {
        self.tx(|t| t.put_command(control, cmd, "accepted"))?;
        let w = self.clone();
        let r = r.clone();
        tokio::spawn(async move {
            if let Err(e) = w.refresh_workspace(control, &r).await {
                say!("worker: refresh for {} failed: {e:#}", r.attempt);
            }
        });
        Ok(())
    }

    /// `Command::ReleaseLineage` releases exactly one generation's
    /// worktree of a lineage; newer generations are never touched.
    fn release_lineage_cmd(&self, control: ControlId, cmd: &WireCommand, rl: &crate::execution::wire::ReleaseLineage) -> Result<()> {
        self.tx(|t| t.put_command(control, cmd, "accepted"))?;
        let w = self.clone();
        let lineage = rl.lineage.clone();
        let generation = rl.generation;
        tokio::spawn(async move {
            if let Err(e) = w.release_lineage(&lineage, generation).await {
                say!("worker: release lineage {lineage} gen {generation} failed: {e:#}");
            }
        });
        Ok(())
    }

    /// `Command::Finish` closes the attempt's
    /// pane and ends a remote attempt with `Outcome::Exited, ReasonCode::Finished`
    /// (after final result check and optional checkpoint cut). Runs off `apply`'s
    /// command loop; refuses (`CommandRejected`) if no launch exists for
    /// `f.generation`; never ends an attempt whose pane failed to close.
    async fn finish_cmd(&self, control: ControlId, cmd: &WireCommand, f: &crate::execution::wire::Finish) -> Result<()> {
        let launch = self.tx(|t| {
            let launches = t.launches_of(control, f.attempt)?;
            let found = launches.into_iter().filter(|l| l.void.is_none() && l.generation == f.generation).max_by_key(|l| l.spawn);
            if found.is_none() {
                t.put_command(control, cmd, "rejected")?;
                t.event(
                    control,
                    &Stream::Principal,
                    Lane::Control,
                    &EventBody::CommandRejected {
                        command: cmd.command,
                        reason: ReasonCode::InvalidInput,
                        detail: format!("no launch for {} generation {}", f.attempt, f.generation),
                    },
                )?;
                return Ok(None);
            }
            t.put_command(control, cmd, "accepted")?;
            Ok(found)
        })?;
        let Some(l) = launch else {
            self.events.notify_waiters();
            return Ok(());
        };
        let w = self.clone();
        let attempt = f.attempt;
        tokio::spawn(async move {
            if let Some(block) = l.block()
                && !w.close_with_proof(l.session(), block).await
            {
                say!("worker: Finish for {attempt} did not close pane {block}; keeping attempt alive");
                return;
            }
            let outputs = w.before_attempt_end(control, attempt).await;
            if w.is_remote(control)
                && let Err(e) = w.end_remote_with_outputs(&l, crate::execution::codes::Outcome::Exited, ReasonCode::Finished, outputs)
            {
                say!("worker: Finish ending {attempt}: {e:#}");
            }
        });
        Ok(())
    }

    /// Cut a checkpoint for a writable lineage attempt once (idempotent per
    /// `(control, attempt)`), returning its manifest digest if cut.
    pub(super) async fn cut_attempt_checkpoint(&self, control: ControlId, attempt: AttemptRef) -> Option<crate::execution::ids::Digest> {
        let done_key = format!("cp.cut.{control}.{attempt}");
        if let Ok(Some(raw)) = self.journal(|j| j.meta(&done_key))
            && let Ok(d) = crate::execution::ids::Digest::parse(&raw)
        {
            return Some(d);
        }
        let meta = self.workspace_meta(control, attempt)?;
        if meta.mode != crate::execution::spec::IsolationMode::Writable {
            return None;
        }
        let (Some(lineage), Some(base)) = (meta.lineage, meta.base) else {
            return None;
        };
        let pending = super::checkpoint::PendingCut { control, attempt, lineage, generation: meta.generation.unwrap_or(1), repo: meta.repo, base, worktree: meta.cwd };
        match super::checkpoint::cut(self, &pending).await {
            Ok(d) => {
                let _ = self.journal(|j| j.set_meta(&done_key, d.as_str()));
                Some(d)
            }
            Err(e) => {
                say!("worker: cutting checkpoint for {attempt}: {e:#}");
                None
            }
        }
    }

    /// Final result check, finished subagent emission, and (for a writable
    /// lineage) checkpoint cut before an attempt ends. Returns any checkpoint
    /// manifest digests to include in the receipt's `outputs`.
    pub(super) async fn before_attempt_end(&self, control: ControlId, attempt: AttemptRef) -> Vec<crate::execution::ids::Digest> {
        let _ = super::results::final_check(self, control, attempt, std::time::Duration::ZERO).await;
        let _ = super::results::forget_watch(self, control, attempt);
        self.emit_finished_subagents(control, attempt, false).await;
        if self.is_remote(control) {
            super::telemetry::flush_attempt(self, control, attempt).await;
            super::telemetry::forget(self, control, attempt);
        }
        let mut outputs = Vec::new();
        if let Some(d) = self.cut_attempt_checkpoint(control, attempt).await {
            outputs.push(d);
        }
        super::results::finish_when_acked(self, control, attempt);
        outputs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::ids::{AttemptRef, BindingId, CorrelationId, RunId};
    use crate::execution::wire::Place;
    use crate::worker::journal::random_id;

    /// Once the journal says Created, a create reply never downgrades
    /// it; the same pane's reply fills in the session a registration
    /// couldn't know, and says Bound once.
    #[test]
    fn a_create_reply_never_downgrades_created() {
        let dir = crate::worker::journal::temp_dir("created");
        let settings = crate::worker::Settings::new("/bin/wh".into(), dir.0.join("w.sock"));
        let w =
            Worker::open(&dir.0.join("worker"), settings, std::sync::Arc::new(crate::worker::observe::Later::default()), crate::worker::rex::RexAdapter::open(Default::default()))
                .unwrap();
        let control = ControlId(random_id());
        let b = Bind {
            attempt: AttemptRef { run: RunId(random_id()), n: 1 },
            binding: BindingId(random_id()),
            generation: 1,
            spawn: 1,
            correlation: CorrelationId(random_id()),
            session_label: "wheelhouse".into(),
            label: "D-50".into(),
            place: Place::Tab,
        };
        w.tx(|t| t.put_launch(control, b.attempt, b.binding, 1, 1, b.correlation, None)).unwrap();
        // A registration first: Created, its block, no session.
        w.tx(|t| t.set_create(b.binding, 1, &CreateOutcome::Created { session: String::new(), window: None, block: "block:91".into() })).unwrap();
        let kinds = |w: &Worker| -> Vec<String> {
            w.journal(|j| j.unacked(control)).unwrap().iter().map(|e| serde_json::from_str::<serde_json::Value>(&e.bytes).unwrap()["type"].as_str().unwrap().to_string()).collect()
        };
        for late in [CreateOutcome::Unknown { why: "lost".into() }, CreateOutcome::NotCreated { why: "refused".into() }] {
            w.created(control, &b, "D-50", late).unwrap();
            assert!(matches!(w.read(|t| t.launch(b.binding, 1)).unwrap().unwrap().create, CreateOutcome::Created { .. }));
        }
        assert!(kinds(&w).is_empty(), "nothing said for a late reply: {:?}", kinds(&w));
        // The same pane's reply: the session filled, Bound said once.
        let reply = CreateOutcome::Created { session: "session:wh".into(), window: Some("window:7".into()), block: "block:91".into() };
        w.created(control, &b, "D-50", reply.clone()).unwrap();
        w.created(control, &b, "D-50", reply).unwrap();
        assert_eq!(kinds(&w), ["bound"]);
        assert_eq!(w.read(|t| t.launch(b.binding, 1)).unwrap().unwrap().session(), Some("session:wh"));
        // Another pane's reply never replaces the first.
        w.created(control, &b, "D-50", CreateOutcome::Created { session: "session:wh".into(), window: None, block: "block:99".into() }).unwrap();
        assert_eq!(w.read(|t| t.launch(b.binding, 1)).unwrap().unwrap().block(), Some("block:91"));
        assert_eq!(kinds(&w), ["bound"]);
    }
}
