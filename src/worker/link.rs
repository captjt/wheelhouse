//! `ControlLink`: the one way a worker talks to
//! a control plane. `Embedded` makes direct typed calls into the hub's
//! control plane (`control::admit` and the outbox, `control::dispatch`);
//! `Remote` is HTTPS. Same messages, same sequence numbers, same
//! outbox rows: embedded just skips HTTP.
//!
//! [`pump`] drives one link: `Register` with a full inventory and the
//! cursors, then `exchange` in a loop, applying commands in `cmd_seq` order
//! and resending every unacked event until it's acked.

use anyhow::Result;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use super::Worker;
use crate::execution::ids::{ControlId, EnrollmentGen};
use crate::execution::journal::ReservationState;
use crate::execution::wire::{
    CapacityNow, Cursors, ExchangeRequest, ExchangeResponse, Header, Inventory, PROTOCOL_MAJOR, PaneSeen, Principal, PromptSeen, Register, RuntimeInventory, UnmanagedPane,
    Verdict, Welcome,
};

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait ControlLink: Send + Sync {
    /// The control plane this link reaches: every journal row it touches names it.
    fn control(&self) -> ControlId;
    fn enrollment(&self) -> EnrollmentGen {
        1
    }
    /// The worker ID this control plane knows the worker by: a remote one
    /// gave it at enrollment; the embedded one knows the journal's.
    fn worker(&self) -> Option<crate::execution::ids::WorkerId> {
        None
    }
    /// Over the network: events packed to the tuning's limits, the
    /// inventory sent as deltas, the heartbeat jittered.
    fn remote(&self) -> bool {
        false
    }
    fn register(&self, r: Register) -> BoxFut<'_, Result<Welcome>>;
    /// Answers at once with what's there, or waits up to `wait_ms` for a
    /// command. A newer exchange supersedes a waiting one.
    fn exchange(&self, r: ExchangeRequest) -> BoxFut<'_, Result<ExchangeResponse>>;
}

/// The repos this Mac can prepare an isolated workspace from:
/// each `owner/name` Build or Review configures (`[repos.<owner/name>]
/// checkout`), whose checkout is a folder here. Build's config takes in
/// Review's; without one, Review's alone.
pub fn configured_repos() -> std::collections::BTreeSet<String> {
    let repos: Vec<(String, std::path::PathBuf)> = match crate::build::config::load() {
        Ok(c) => c.repos.into_iter().map(|(slug, r)| (slug, r.checkout)).collect(),
        Err(_) => crate::review::config::load().map(|c| c.repos.into_iter().map(|(slug, r)| (slug, r.checkout)).collect()).unwrap_or_default(),
    };
    repos.into_iter().filter(|(slug, checkout)| slug.split_once('/').is_some_and(|(o, n)| !o.is_empty() && !n.is_empty()) && checkout.is_dir()).map(|(slug, _)| slug).collect()
}

/// What `refresh_disk` read last, by folder: when, and the free MiB.
static DISK: std::sync::Mutex<Option<std::collections::HashMap<std::path::PathBuf, (std::time::Instant, u64)>>> = std::sync::Mutex::new(None);

/// The free space, in MiB, of the volume that holds `dir`, as
/// `refresh_disk` read it last. 0, unknown, before it has.
/// Never runs anything: capabilities and inventories are built on the
/// async threads.
pub fn disk_free_mb(dir: &std::path::Path) -> u64 {
    DISK.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(dir)).map_or(0, |(_, mb)| *mb)
}

/// Read `dir`'s free disk again with `df`, off the async threads
/// (`spawn_blocking`), unless it was read in the last minute.
pub async fn refresh_disk(dir: std::path::PathBuf) {
    let fresh = DISK.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&dir)).is_some_and(|(at, _)| at.elapsed() < std::time::Duration::from_secs(60));
    if fresh {
        return;
    }
    let from = dir.clone();
    let mb = tokio::task::spawn_blocking(move || read_disk(&from)).await.unwrap_or(0);
    DISK.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(dir, (std::time::Instant::now(), mb));
}

/// `df -Pk` on the nearest folder that exists (WH_STATE may not be made
/// yet), in MiB; 0 when it can't be read.
fn read_disk(dir: &std::path::Path) -> u64 {
    let mut at = dir;
    while !at.exists() {
        match at.parent() {
            Some(p) => at = p,
            None => return 0,
        }
    }
    let out = std::process::Command::new("df").arg("-Pk").arg(at).stderr(std::process::Stdio::null()).output();
    out.ok().filter(|o| o.status.success()).and_then(|o| df_available_kib(&String::from_utf8_lossy(&o.stdout))).map_or(0, |kib| kib / 1024)
}

/// Free disk as `Limits` says it: whole GiB, rounded down (0 is unknown), so
/// the capabilities a Register stores change only when the disk does by a
/// GiB, not with every write.
pub fn limits_disk_mb(mb: u64) -> u64 {
    mb / 1024 * 1024
}

/// Free disk as `CapacityNow` says it: 256 MiB steps, rounded down. The
/// scheduler's row 12 reads it; the inventory's key leaves capacity out, so
/// it travels with an inventory something else changed, or a Register.
pub fn capacity_disk_mb(mb: u64) -> u64 {
    mb / 256 * 256
}

/// `df -P`'s Available column for the one volume it lists, in KiB: the
/// number before the capacity's `%`, read from the right so a filesystem
/// name with spaces doesn't move it.
fn df_available_kib(out: &str) -> Option<u64> {
    let line = out.lines().skip(1).find(|l| !l.trim().is_empty())?;
    let words: Vec<&str> = line.split_whitespace().collect();
    let pct = words.iter().rposition(|w| w.ends_with('%') && w[..w.len() - 1].bytes().all(|b| b.is_ascii_digit()))?;
    words.get(pct.checked_sub(1)?)?.parse().ok()
}

/// The most urgent non-wrapper status record's state on a pane (matching `Pane::headline`).
pub(super) fn pane_state(records: &[crate::mirror::Record]) -> Option<String> {
    records.iter().filter(|r| !r.is_wrapper()).max_by_key(|r| (crate::mirror::urgency(&r.state), r.is_root())).map(|r| r.state.clone())
}

/// The single waiting permission prompt on a pane, with `approve::digest_of_with_words`
/// so the control plane's answer route checks against the exact Rex record (plus
/// screen-derived summary words for Codex's wordless OSC 7501 records and
/// screen-derived numbered options for Antigravity).
/// Surfaced only for apps Wheelhouse answers; others take the no-action
/// attention item.
pub(super) fn pane_prompt_with(
    records: &[crate::mirror::Record],
    fallback_app: Option<&str>,
    derived_words: Option<&str>,
    options: Vec<crate::approve::PromptOption>,
) -> Option<PromptSeen> {
    let waiting: Vec<&crate::mirror::Record> = records.iter().filter(|r| !r.is_wrapper() && r.state == "blocked").collect();
    if waiting.len() != 1 {
        return None;
    }
    let r = waiting[0];
    if r.kind.as_deref() != Some("permission") || !crate::approve::plain(r.msg.as_deref()) {
        return None;
    }
    let app = r
        .effective_app
        .as_deref()
        .or(r.app.as_deref())
        .or_else(|| records.iter().filter(|x| !x.is_wrapper()).find_map(|x| x.effective_app.as_deref().or(x.app.as_deref())))
        .or(fallback_app)
        .map(crate::mirror::canonical_app);
    if !app.is_some_and(crate::approve::answers) {
        return None;
    }
    if app == Some("codex") && crate::approve::codex_non_approval_record(&r.id) {
        return None;
    }
    let words = if !crate::approve::wordless(r.msg.as_deref()) {
        r.msg.clone()
    } else if app == Some("codex") {
        // Wordless Codex prompts stay hidden/unanswerable until screen capture
        // positively verifies a Codex approval or trust overlay and derives
        // plain, short summary words.
        let s = derived_words.filter(|m| !crate::approve::wordless(Some(m)) && crate::approve::plain(Some(m)))?;
        Some(s.to_string())
    } else {
        None
    };
    let digest = crate::approve::digest_of_with_words(r, words.as_deref())?;
    let updated_at = r.updated_at.clone()?;
    let options = if app == Some("agy") && crate::approve::valid_prompt_options(&options) { options } else { Vec::new() };
    Some(PromptSeen { record: r.id.clone(), updated_at, kind: "permission".into(), words, digest, options })
}

#[cfg(test)]
#[allow(dead_code)]
pub(super) fn pane_prompt(records: &[crate::mirror::Record]) -> Option<PromptSeen> {
    pane_prompt_with(records, None, None, Vec::new())
}

/// Cache key `(app, (block, record_id, updated_at))` when `p` is a Codex pane
/// waiting on a single wordless permission prompt or an Antigravity pane waiting
/// on a permission prompt that benefits from screen capture.
pub(super) fn prompt_screen_key(p: &super::observe::PaneView) -> Option<(String, (String, String, String))> {
    let waiting: Vec<&crate::mirror::Record> = p.records.iter().filter(|r| !r.is_wrapper() && r.state == "blocked").collect();
    if waiting.len() != 1 {
        return None;
    }
    let r = waiting[0];
    if r.kind.as_deref() != Some("permission") || !crate::approve::plain(r.msg.as_deref()) {
        return None;
    }
    let app = r
        .effective_app
        .as_deref()
        .or(r.app.as_deref())
        .or_else(|| p.records.iter().filter(|x| !x.is_wrapper()).find_map(|x| x.effective_app.as_deref().or(x.app.as_deref())))
        .map(crate::mirror::canonical_app)
        .map(str::to_string)
        .or_else(|| pane_app(p))?;
    let wanted = match app.as_str() {
        "codex" => crate::approve::wordless(r.msg.as_deref()) && !crate::approve::codex_non_approval_record(&r.id),
        "agy" => true,
        _ => false,
    };
    if !wanted {
        return None;
    }
    let updated_at = r.updated_at.as_deref()?;
    Some((app, (p.block.clone(), r.id.clone(), updated_at.to_string())))
}

/// Extract the canonical agent app name (`claude-code`, `codex`, `agy`, `pi`)
/// from a local Rex pane's status records or foreground process name.
pub(super) fn pane_app(p: &super::observe::PaneView) -> Option<String> {
    let from_rec = p.records.iter().filter(|r| !r.is_wrapper()).find_map(|r| r.effective_app.as_deref().or(r.app.as_deref())).map(|a| crate::mirror::canonical_app(a).to_string());
    from_rec.or_else(|| match p.process.as_deref() {
        Some("claude") => Some("claude-code".into()),
        Some("codex") => Some("codex".into()),
        Some("agy") => Some("agy".into()),
        Some("pi") => Some("pi".into()),
        _ => None,
    })
}

impl Worker {
    /// Read `p`'s waiting permission prompt using the worker's cached
    /// screen-derived summary (Codex) or options (Antigravity) (lock-free, no I/O).
    pub(super) fn pane_prompt_for(&self, p: &super::observe::PaneView) -> Option<PromptSeen> {
        let cached = prompt_screen_key(p).and_then(|(_, k)| self.mem(|m| m.prompt_screens.get(&k).cloned()));
        let (derived, options) = match cached {
            Some(c) => (c.summary, c.options),
            None => (None, Vec::new()),
        };
        pane_prompt_with(&p.records, pane_app(p).as_deref(), derived.as_deref(), options)
    }

    /// Asynchronously capture & parse screens for local Codex (wordless) and
    /// Antigravity permission prompts, updating `Memory.prompt_screens` and
    /// pruning stale entries. Never holds a lock across Rex I/O.
    pub(super) async fn refresh_prompt_screens(&self) {
        let panes = self.observe.panes();
        self.refresh_prompt_screens_for(&panes).await;
    }

    pub(super) async fn refresh_prompt_screens_for(&self, panes: &[super::observe::PaneView]) {
        let mut active: std::collections::HashSet<(String, String, String)> = std::collections::HashSet::new();
        let mut todo: Vec<(String, String, (String, String, String))> = Vec::new();
        for p in panes {
            if let Some((app, key)) = prompt_screen_key(p) {
                active.insert(key.clone());
                todo.push((app, p.session.clone(), key));
            }
        }
        let fetch: Vec<(String, String, (String, String, String))> = self.mem(|m| {
            m.prompt_screens.retain(|k, _| active.contains(k));
            todo.into_iter()
                .filter(|(app, _, k)| match m.prompt_screens.get(k) {
                    None => true,
                    Some(c) => {
                        let missing = if app == "codex" { c.summary.is_none() } else { !c.verified };
                        missing && c.attempts < 3
                    }
                })
                .collect()
        });
        if fetch.is_empty() {
            return;
        }
        let mut changed = false;
        for (app, session, key) in fetch {
            let screen = self.rex.capture(&session, &key.0, 80).await.ok();
            let (summary, options, verified) = match (app.as_str(), screen.as_deref()) {
                ("codex", Some(s)) => {
                    let sum = crate::approve::codex_prompt_summary(s);
                    let ok = sum.is_some();
                    (sum, Vec::new(), ok)
                }
                ("agy", Some(s)) => {
                    let opts = crate::approve::agy_options(s).unwrap_or_default();
                    let ok = !opts.is_empty() || crate::approve::agy_keys(s).is_some();
                    (None, opts, ok)
                }
                _ => (None, Vec::new(), false),
            };
            let moved = self.mem(|m| {
                let entry = m.prompt_screens.entry(key).or_default();
                entry.attempts = entry.attempts.saturating_add(1);
                entry.verified |= verified;
                if entry.summary != summary || entry.options != options {
                    entry.summary = summary;
                    entry.options = options;
                    true
                } else {
                    false
                }
            });
            changed |= moved;
        }
        if changed {
            self.events.notify_waiters();
        }
    }

    /// Collect hand-opened local Rex agent panes eligible for `unmanaged.v1`
    /// reporting to `control`.
    pub(super) fn unmanaged_panes_for(&self, control: ControlId, panes: &[super::observe::PaneView]) -> Result<Vec<UnmanagedPane>> {
        if !self.is_remote(control) || !self.effective_report_unmanaged() || !self.control_supports(control, crate::execution::wire::UNMANAGED_FEATURE) {
            return Ok(Vec::new());
        }
        let managed: std::collections::BTreeSet<String> = self.read(|t| Ok(super::open_launches(t)?.into_iter().filter_map(|l| l.block().map(str::to_string)).collect()))?;
        let mut out: Vec<UnmanagedPane> = panes
            .iter()
            .filter(|p| p.is_agent() && !managed.contains(&p.block) && !self.partition.contains(&p.block))
            .map(|p| UnmanagedPane {
                block: p.block.clone(),
                session: p.session.clone(),
                session_label: p.session_label.clone(),
                label: p.label.clone(),
                app: pane_app(p),
                cwd: p.cwd.clone(),
                state: pane_state(&p.records),
                prompt: self.pane_prompt_for(p),
                session_id: None,
            })
            .collect();
        out.sort_by(|a, b| a.block.cmp(&b.block));
        Ok(out)
    }

    /// A full inventory: the local Rex's managed and adopted panes and its
    /// coverage, unmanaged agent panes (`unmanaged.v1`), and open reservations
    /// and launches.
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
                let state = pane_state(&p.records);
                let prompt = self.pane_prompt_for(p);
                seen.push(PaneSeen {
                    block: p.block.clone(),
                    session: p.session.clone(),
                    label: p.label.clone(),
                    binding: Some((l.binding, l.generation)),
                    correlation: Some(l.correlation),
                    state,
                    input: None,
                    prompt,
                });
            }
        }
        // Adopted hand-opened panes held for `control` (`unmanaged.v1`).
        for a in self.adopted_for(control) {
            if seen.iter().any(|p| p.block == a.block) {
                continue;
            }
            if let Some(p) = panes.iter().find(|p| p.block == a.block) {
                let state = pane_state(&p.records);
                let prompt = self.pane_prompt_for(p);
                seen.push(PaneSeen {
                    block: p.block.clone(),
                    session: p.session.clone(),
                    label: p.label.clone(),
                    binding: Some((a.binding, a.generation)),
                    correlation: None,
                    state,
                    input: None,
                    prompt,
                });
            }
        }
        // Capacity is this Mac's, across every control plane: the
        // other link's attempts are charged here too, never "unmanaged".
        let unmanaged = self.unmanaged_agents(&panes)?;
        let unmanaged_panes = self.unmanaged_panes_for(control, &panes)?;
        let held = self.read(|t| t.slots_held())?;
        let slots = self.effective_slots();
        let free = u64::from(slots).saturating_sub(held + u64::from(unmanaged));
        let ids = self.rex.ids();
        let coverage = match self.observe.coverage() {
            crate::mirror::Coverage::Complete => crate::execution::wire::Coverage::Complete,
            crate::mirror::Coverage::Partial => crate::execution::wire::Coverage::Partial { missing: vec![] },
            crate::mirror::Coverage::Failed => crate::execution::wire::Coverage::Failed { why: "Rex isn't read now".into() },
        };
        Ok(Inventory {
            revision: 1,
            base: None,
            runtimes: vec![RuntimeInventory { instance: ids.instance, boot: ids.boot, coverage, panes: seen, unmanaged, unmanaged_panes }],
            reservations,
            launches: launches.iter().map(|l| l.view()).collect(),
            capacity: CapacityNow {
                slots_free: u32::try_from(free).unwrap_or(u32::MAX),
                slots_total: self.slots(),
                unmanaged_agents: unmanaged,
                disk_free_mb: capacity_disk_mb(disk_free_mb(&crate::paths::state_dir())),
                draining: self.draining_for(control),
            },
            subagents: self.cached_inventory_subagents(control),
        })
    }

    /// Its slots as it reports them (`Limits.slots`): effective worker slots
    /// (`worker.json` / `settings.json` / control plane, clamped by local `slots_ceiling`),
    /// where `u32::MAX` (and 0) is no limit.
    pub fn slots(&self) -> u32 {
        self.effective_slots()
    }

    /// Agents in this Mac's Rex that no launch of any control plane holds:
    /// what a person started by hand. They take slots too, as an Offer counts them.
    pub fn unmanaged_agents(&self, panes: &[super::observe::PaneView]) -> Result<u32> {
        let managed: std::collections::BTreeSet<String> = self.read(|t| Ok(super::open_launches(t)?.into_iter().filter_map(|l| l.block().map(str::to_string)).collect()))?;
        Ok(panes.iter().filter(|p| !managed.contains(&p.block) && !self.partition.contains(&p.block) && p.is_agent()).count() as u32)
    }

    /// What this worker can do: its Rex, the exec-gated activation,
    /// registered folders, isolated Git workspaces from configured clones and
    /// decoupled worker checkouts, real probed agents/hooks/tools, its effective
    /// slots, and the free disk of the volume holding `WH_STATE`.
    pub fn capabilities(&self) -> crate::execution::worker::Capabilities {
        use crate::execution::spec::IsolationMode;
        use crate::execution::worker::{Capabilities, Limits, ProtocolRange, WorkspaceCaps};
        if let Some(sb) = self.sandbox() {
            let agents = sb.bootstrap.effective_agents().into_iter().map(|app| crate::execution::worker::AgentCap { app, version: None, hooks: true, models: vec![] }).collect();
            let tools = sb.bootstrap.effective_tools().into_iter().collect();
            let disk_dir = self.settings.workspace_root.as_deref().unwrap_or_else(|| std::path::Path::new("/tmp"));
            return Capabilities {
                protocol: ProtocolRange { major: PROTOCOL_MAJOR, minor_min: 0, minor_max: crate::execution::wire::PROTOCOL_MINOR },
                features: [
                    "activation.exec_gate",
                    "activation.delivery_gate",
                    "inputs.v1",
                    "results.v1",
                    "checkpoints.v1",
                    "refresh.v1",
                    super::checks::FEATURE,
                    "lineages.v1",
                    "finish.v1",
                    "subagents.v1",
                    crate::execution::wire::TELEMETRY_FEATURE,
                    crate::execution::wire::INTERACTIVE_FEATURE,
                    crate::execution::wire::PQ_CRYPTO_FEATURE,
                    crate::execution::wire::TERMINAL_FEATURE,
                ]
                .into_iter()
                .map(String::from)
                .collect(),
                os: if std::env::consts::OS == "macos" { "macos".into() } else { std::env::consts::OS.into() },
                arch: std::env::consts::ARCH.into(),
                runtimes: vec![self.rex.capability()],
                agents,
                tools,
                workspace: WorkspaceCaps {
                    folder: false,
                    modes: [IsolationMode::Isolated, IsolationMode::Blind, IsolationMode::Writable].into(),
                    local_clone: false,
                    bundles: true,
                    repos: Default::default(),
                },
                limits: Limits { slots: self.slots(), disk_free_mb: limits_disk_mb(disk_free_mb(disk_dir)), max_bundle_mb: sb.bootstrap.max_bundle_mb.unwrap_or(256) },
                ephemeral: true,
            };
        }
        let (mut agents, tools) = if self.settings.probe {
            let p = super::probe::probe_cached(&self.effective_path_sync());
            (p.agents, p.tools)
        } else {
            (super::probe::default_agents(), Default::default())
        };
        if std::env::var_os("WH_REX").is_some_and(|v| !v.is_empty()) {
            use crate::execution::spec::AgentApp;
            for app in [AgentApp::ClaudeCode, AgentApp::Codex, AgentApp::Agy, AgentApp::Pi] {
                if !agents.iter().any(|a| a.app == app) {
                    agents.push(crate::execution::worker::AgentCap { app, version: None, hooks: true, models: vec![] });
                }
            }
        }
        Capabilities {
            protocol: ProtocolRange { major: PROTOCOL_MAJOR, minor_min: 0, minor_max: crate::execution::wire::PROTOCOL_MINOR },
            features: [
                "activation.exec_gate",
                "inputs.v1",
                "results.v1",
                "checkpoints.v1",
                "refresh.v1",
                super::checks::FEATURE,
                "lineages.v1",
                "finish.v1",
                "subagents.v1",
                crate::execution::wire::TELEMETRY_FEATURE,
                crate::execution::wire::INTERACTIVE_FEATURE,
                crate::execution::wire::CONFIG_FEATURE,
                crate::execution::wire::UNMANAGED_FEATURE,
                crate::execution::wire::PQ_CRYPTO_FEATURE,
                crate::execution::wire::TERMINAL_FEATURE,
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            os: if std::env::consts::OS == "macos" { "macos".into() } else { std::env::consts::OS.into() },
            arch: std::env::consts::ARCH.into(),
            runtimes: vec![self.rex.capability()],
            agents,
            tools,
            workspace: {
                let mut repos = self.settings.repos.map(|list| list()).unwrap_or_default();
                repos.extend(self.effective_config_repos());
                let clones = !repos.is_empty();
                WorkspaceCaps { folder: true, modes: [IsolationMode::Isolated, IsolationMode::Blind, IsolationMode::Writable].into(), local_clone: clones, bundles: true, repos }
            },
            limits: Limits { slots: self.slots(), disk_free_mb: limits_disk_mb(disk_free_mb(&crate::paths::state_dir())), max_bundle_mb: 1024 },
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
            config_report: Some(self.config_report(control)),
        })
    }

    /// Whether `control`'s last `Welcome` negotiated `feature`.
    pub fn control_supports(&self, control: ControlId, feature: &str) -> bool {
        self.mem(|m| m.features.get(&control).is_some_and(|f| f.contains(feature)))
    }

    /// Act on Welcome's verdicts: `Void` releases a reservation the
    /// control plane no longer holds; `Stop` stops it as a Cancel would;
    /// `Inspect` reconciles it; `Continue` goes on.
    async fn welcome(&self, control: ControlId, w: &Welcome) -> Result<()> {
        self.mem(|m| m.features.insert(control, w.features.clone()));
        if let Some(cfg) = &w.config {
            self.apply_remote_config(control, cfg.clone());
        }
        self.journal(|j| j.ack(control, &w.acks))?;
        self.results.on_acks(control, &w.acks);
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
                    // isn't touched by it, and that's said.
                    if launched {
                        say!("worker: {} said void for {}, which launched here: kept until a stop or its end", control.short(), v.attempt);
                    }
                }
                Verdict::Stop => {
                    let launches = self.tx(|t| {
                        t.fence_with(control, v.attempt, true)?;
                        t.launches_of(control, v.attempt)
                    })?;
                    // As a Cancel with its pane closed.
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
    /// goes on past it rather than meeting it again after every Register.
    /// Only a journal that can't take even that stops the link.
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
        // Reconciliation, then offers. No Register, so no offers,
        // until the boot's pass has run.
        self.until_booted().await;
        if self.settings.probe {
            let _ = self.path_env().await;
        }
        refresh_disk(crate::paths::state_dir()).await;
        self.refresh_prompt_screens().await;
        let reg = self.register_message(link.as_ref())?;
        let reg_caps_json = reg.capabilities.as_ref().and_then(|c| serde_json::to_string(c).ok());
        let reg_report_json = reg.config_report.as_ref().and_then(|r| serde_json::to_string(r).ok());
        let welcome = link.register(reg).await?;
        self.welcome(control, &welcome).await?;
        let header: Header = welcome.header.clone();
        let config_v1 = welcome.features.contains(crate::execution::wire::CONFIG_FEATURE);
        let mut out = Outgoing { last_caps_json: reg_caps_json, last_report_json: reg_report_json, ..Outgoing::default() };
        loop {
            // A new event supersedes a waiting exchange. Listened for
            // before the journal is read, so an event another task journals
            // in between wakes it, rather than waiting out the exchange.
            let (notified, events) = self.unacked_and_listening(control)?;
            let rpc_replies = self.take_rpc_replies(control);
            let (config_report, capabilities) = if config_v1 {
                let rep = self.config_report(control);
                let rep_json = serde_json::to_string(&rep).ok();
                let send_rep = (rep_json != out.last_report_json).then_some(rep);
                let caps = self.capabilities();
                let caps_json = serde_json::to_string(&caps).ok();
                let send_caps = (caps_json != out.last_caps_json).then_some(caps);
                (send_rep.map(|r| (r, rep_json)), send_caps.map(|c| (c, caps_json)))
            } else {
                (None, None)
            };
            // A minor-1 event isn't journaled unless `control_supports`
            // holds, but one already journaled before a control-plane rollback
            // is sent as-is (never held, so no stream blocks); log once per stream.
            note_unsupported_events(control, &events, &welcome.features, &mut out.unsupported_logged);
            let ack_commands = self.journal(|j| j.commands_acked(control))?;
            let (events, inventory, wait_ms) =
                if link.remote() { self.outgoing(control, events, &welcome.tuning, &mut out).await? } else { (events, None, welcome.tuning.max_wait_ms) };
            let idle = events.is_empty() && inventory.is_none() && rpc_replies.is_empty() && config_report.is_none() && capabilities.is_none();
            let sent = events.len();
            let first = events.first().map(|e| e.stream.clone());
            let next_report_json = config_report.as_ref().and_then(|(_, j)| j.clone());
            let next_caps_json = capabilities.as_ref().and_then(|(_, j)| j.clone());
            let req = ExchangeRequest {
                header: header.clone(),
                ack_commands,
                events,
                inventory,
                wait_ms: if idle { wait_ms } else { 0 },
                rpc_replies,
                config_report: config_report.map(|(r, _)| r),
                capabilities: capabilities.map(|(c, _)| c),
                provider_health: None,
            };
            let reply = tokio::select! {
                r = link.exchange(req) => Some(r),
                _ = notified, if idle => None,
            };
            let Some(reply) = reply else { continue };
            // A body the control plane takes as too large (413): half as
            // many events next time; one alone is refused here, and its
            // stream reported, never sent again.
            // Only a signed 413; one with no events in it backs off
            // as any failure does, never retried at once.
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
            if let Some(j) = next_report_json {
                out.last_report_json = Some(j);
            }
            if let Some(j) = next_caps_json {
                out.last_caps_json = Some(j);
            }
            if let Some(cfg) = reply.config {
                self.apply_remote_config(control, cfg);
            }
            out.limit = None;
            out.snapshot |= reply.snapshot_wanted;
            self.journal(|j| j.ack(control, &reply.acks))?;
            self.results.on_acks(control, &reply.acks);
            let mut commands = reply.commands;
            commands.sort_by_key(|c| c.cmd_seq);
            for c in &commands {
                if let Err(e) = self.apply(control, c).await {
                    self.reject(control, c, &e)?;
                }
            }
            for rpc in reply.rpcs {
                let w = self.clone();
                tokio::spawn(async move {
                    let rep = super::rpc::execute(&w, control, rpc).await;
                    w.push_rpc_reply(control, rep);
                });
            }
        }
    }
}

/// What a remote link sends next, beyond the journal's events: the inventory's revision and what it last sent, and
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
    /// Streams already logged for sending a minor-1 event to a control plane
    /// without its feature (logged once per stream).
    unsupported_logged: std::collections::BTreeSet<String>,
    /// Last `Capabilities` JSON reported to this control plane (`config.v1`).
    last_caps_json: Option<String>,
    /// Last `WorkerConfigReport` JSON reported to this control plane (`config.v1`).
    last_report_json: Option<String>,
}

impl Worker {
    /// A remote exchange's events, inventory and wait: events to the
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
        refresh_disk(crate::paths::state_dir()).await;
        self.refresh_prompt_screens().await;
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

    /// What an inventory says, without its revision or its capacity:
    /// whether something real changed. Free disk and
    /// slots move with every write and reservation; they travel with the
    /// next inventory that changed otherwise, or the next Register.
    fn inventory_key(i: &Inventory) -> String {
        let mut v = serde_json::to_value(i).unwrap_or_default();
        v["revision"] = serde_json::Value::Null;
        v["base"] = serde_json::Value::Null;
        v["capacity"] = serde_json::Value::Null;
        v.to_string()
    }
}

/// Log once per stream when an already-journaled minor-1 event is sent to a
/// control plane whose negotiated features do not include it.
/// Never drops or holds events: the minor-0 control plane stores an undecodable
/// body `refused` and moves the stream cursor on. Returns how many streams were
/// logged on this call.
pub fn note_unsupported_events(
    control: ControlId,
    events: &[crate::execution::wire::WireEvent],
    features: &std::collections::BTreeSet<String>,
    logged: &mut std::collections::BTreeSet<String>,
) -> usize {
    let mut newly = 0;
    for e in events {
        let unsupported = serde_json::from_str::<crate::execution::wire::EventBody>(&e.bytes).ok().and_then(|b| b.feature()).filter(|f| !features.contains(*f));
        if let Some(feat) = unsupported {
            let name = super::journal::stream_name(&e.stream);
            if logged.insert(name.clone()) {
                say!("worker: {} didn't negotiate {feat}: sending already-journaled event on {name} so the stream moves on", control.short());
                newly += 1;
            }
        }
    }
    newly
}

/// Events to the tuning's limits: at most `max_events`, each at most
/// `max_event_bytes`, the body under `max_body_bytes`. A stream stops at
/// the first event that doesn't fit, so nothing after a hole is sent.
pub fn pack(events: Vec<crate::execution::wire::WireEvent>, t: &crate::execution::wire::Tuning) -> Vec<crate::execution::wire::WireEvent> {
    pack_within(events, t, 4096)
}

/// `pack`, leaving `room` bytes of the body for the rest of the request.
/// Each event is measured as it's sent: its JSON, escapes and all. One over `max_event_bytes` isn't packed, and stops its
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

    /// An event another task journals just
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

#[cfg(test)]
mod caps_tests {
    use super::*;

    /// Free disk moving by 100 MB between two registers
    /// a minute apart changes nothing the control plane keeps: no
    /// `worker:` change row, no revision. `Limits` says whole GiB, the
    /// capacity 256 MiB steps, and the inventory's key leaves capacity out.
    #[tokio::test]
    async fn disk_moving_a_little_writes_no_change() {
        use crate::control::worker_api::tests::{Caller, hub, laptop_key};
        let shared = hub();
        let c = Caller::new(&shared, "mbp", laptop_key());
        let (before_mb, after_mb) = (30_000, 29_900);
        let register = |mb: u64| {
            let mut body = c.register_body(crate::execution::ids::BootId(crate::control::store::new_id()), "host-mbp");
            body.capabilities.as_mut().unwrap().limits.disk_free_mb = limits_disk_mb(mb);
            body.inventory.capacity.disk_free_mb = capacity_disk_mb(mb);
            body
        };
        let send = |r: crate::execution::wire::Register| {
            let body = serde_json::to_vec(&r).unwrap();
            let req = c.request("POST", "/worker/v1/register", &body);
            let shared = shared.clone();
            async move { crate::control::worker_api::tests::send(&shared, req).await }
        };
        let (st, _, _) = send(register(before_mb)).await;
        assert_eq!(st, axum::http::StatusCode::OK);
        let read = || {
            let core = shared.lock();
            let c = core.store.conn();
            let rev: i64 = c.query_row("SELECT revision FROM exec_workers WHERE label = 'mbp'", [], |r| r.get(0)).unwrap();
            let rows: i64 = c.query_row("SELECT COUNT(*) FROM exec_changes WHERE subject LIKE 'worker:%'", [], |r| r.get(0)).unwrap();
            (rev, rows)
        };
        let first = read();
        let (st, _, _) = send(register(after_mb)).await;
        assert_eq!(st, axum::http::StatusCode::OK);
        assert_eq!(read(), first, "100 MB less free writes no worker row and raises no revision");
        // The rounding: whole GiB in Limits, 256 MiB steps in capacity, 0 unknown.
        assert_eq!((limits_disk_mb(30_000), limits_disk_mb(29_900), limits_disk_mb(1000), limits_disk_mb(0)), (29_696, 29_696, 0, 0));
        assert_eq!((capacity_disk_mb(30_000), capacity_disk_mb(29_900), capacity_disk_mb(200)), (29_952, 29_696, 0));
    }

    #[test]
    fn the_inventory_key_leaves_capacity_out() {
        let mut i = crate::control::worker_api::tests::inventory(1, None, "host-mbp");
        let key = Worker::inventory_key(&i);
        i.capacity.disk_free_mb -= 256;
        i.capacity.slots_free -= 1;
        assert_eq!(Worker::inventory_key(&i), key, "capacity alone isn't a change");
        i.runtimes[0].unmanaged += 1;
        assert_ne!(Worker::inventory_key(&i), key, "an unmanaged agent is");
    }

    #[test]
    fn df_says_whats_available() {
        let mac = "Filesystem     1024-blocks      Used Available Capacity  Mounted on\n/dev/disk3s5    971350180 612345678 351234567    64%    /System/Volumes/Data\n";
        assert_eq!(df_available_kib(mac), Some(351_234_567));
        let linux = "Filesystem     1024-blocks    Used Available Capacity Mounted on\noverlay           61255492 9182736  48931420      16% /\n";
        assert_eq!(df_available_kib(linux), Some(48_931_420));
        let spaces = "Filesystem 1024-blocks Used Available Capacity Mounted on\nmy disk name 100 40 60 40% /Volumes/My Disk\n";
        assert_eq!(df_available_kib(spaces), Some(60));
        assert_eq!(df_available_kib(""), None);
        assert_eq!(df_available_kib("Filesystem\nnothing here\n"), None);
    }

    /// The repos Build and Review configure, whose checkout is a
    /// folder here; a configured clone that isn't there isn't offered.
    #[tokio::test]
    async fn configured_repos_are_the_checkouts_that_exist() {
        let _lock = crate::settings::ENV_LOCK.lock().await;
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-caps-repos-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        std::fs::create_dir_all(dir.0.join("api")).unwrap();
        let review = dir.0.join("review.lua");
        std::fs::write(
            &review,
            format!(
                "return {{ repos = {{ [\"acme/api\"] = {{ checkout = {:?} }}, [\"acme/gone\"] = {{ checkout = {:?} }} }} }}\n",
                dir.0.join("api").display().to_string(),
                dir.0.join("gone").display().to_string()
            ),
        )
        .unwrap();
        let _env = crate::settings::EnvGuard::set(&[
            ("WH_CONFIG", Some(&dir.0)),
            ("WH_SETTINGS", Some(&dir.0.join("settings.json"))),
            ("WH_REVIEW_CONFIG", Some(&review)),
            ("WH_BUILD_CONFIG", Some(&dir.0.join("build.lua"))),
        ]);
        assert_eq!(configured_repos(), ["acme/api".to_string()].into());
    }

    #[tokio::test]
    async fn disk_free_reads_the_volume_of_the_nearest_folder() {
        let tmp = std::env::temp_dir().join(format!("wh-disk-{}", std::process::id()));
        assert_eq!(disk_free_mb(&tmp), 0, "unknown until it's read");
        refresh_disk(tmp.clone()).await;
        assert!(disk_free_mb(&tmp) > 0, "{}", tmp.display());
        // A folder not made yet: its volume is its nearest existing parent's.
        let unmade = tmp.join("state");
        refresh_disk(unmade.clone()).await;
        assert!(disk_free_mb(&unmade) > 0);
    }

    /// Already-journaled minor-1 events are sent
    /// as-is to a control plane without their feature (never held, so Principal
    /// never blocks), logged once per stream, and an undecodable event on a
    /// control plane is stored `refused` while the stream's cursor moves on.
    #[tokio::test]
    async fn r2_sf2_already_journaled_minor_1_events_are_sent_not_held_and_stream_moves_on() {
        use crate::control::worker_api::tests::{Caller, hub, laptop_key, send};
        use crate::execution::ids::{BootId, CommandId, Digest, EventId, GitOid};
        use crate::execution::wire::{EventBody, ExchangeRequest, ExchangeResponse, Lane, Stream, Welcome, WireEvent};
        use crate::worker::journal::random_id;
        let mk_raw = |seq: u64, bytes: String| {
            let digest = Digest::of(bytes.as_bytes());
            WireEvent { stream: Stream::Principal, seq, event: EventId(random_id()), lane: Lane::Control, digest, bytes }
        };
        let mk = |seq: u64, body: &EventBody| mk_raw(seq, serde_json::to_string(body).unwrap());
        let chk = EventBody::ChecksReported {
            lineage: "build:D-40".into(),
            generation: 1,
            head: GitOid::parse("1111111111111111111111111111111111111111").unwrap(),
            dirty: false,
            reports: vec![],
            refused: None,
        };
        let drained = EventBody::Drained { active: vec![] };
        let rej = EventBody::CommandRejected { command: CommandId(random_id()), reason: crate::execution::codes::ReasonCode::Other, detail: "x".into() };
        let events = vec![mk(1, &chk), mk(2, &drained), mk(3, &rej)];
        let m0: std::collections::BTreeSet<String> = ["activation.exec_gate".to_string()].into();

        // note_unsupported_events logs once per stream and holds back nothing.
        let mut logged = std::collections::BTreeSet::new();
        let control = ControlId(random_id());
        assert_eq!(note_unsupported_events(control, &events, &m0, &mut logged), 1, "logs once for principal stream");
        assert_eq!(note_unsupported_events(control, &events, &m0, &mut logged), 0, "does not repeat log for same stream");
        assert_eq!(events.len(), 3, "all three events remain to be sent");

        // Control plane side: a minor-0 decoder sees an unknown variant body as undecodable,
        // stores seq 1 as `refused`, admits seq 2 and 3, and moves the stream cursor to 3.
        let shared = hub();
        let c = Caller::new(&shared, "mbp", laptop_key());
        let mut r = c.register_body(BootId(random_id()), "host-mbp");
        r.minor_max = 0;
        let (st, _, b) = send(&shared, c.request("POST", "/worker/v1/register", &serde_json::to_vec(&r).unwrap())).await;
        assert_eq!(st, axum::http::StatusCode::OK);
        let w: Welcome = serde_json::from_slice(&b).unwrap();
        let wire_events = vec![mk_raw(1, r#"{"type":"unknown_minor_event","x":1}"#.into()), mk(2, &drained), mk(3, &rej)];
        let ex = ExchangeRequest {
            header: w.header.clone(),
            ack_commands: 0,
            events: wire_events,
            inventory: None,
            wait_ms: 0,
            rpc_replies: vec![],
            config_report: None,
            capabilities: None,
            provider_health: None,
        };
        let (st, _, b) = send(&shared, c.request("POST", "/worker/v1/exchange", &serde_json::to_vec(&ex).unwrap())).await;
        assert_eq!(st, axum::http::StatusCode::OK);
        let resp: ExchangeResponse = serde_json::from_slice(&b).unwrap();
        assert!(resp.acks.iter().any(|a| a.stream == Stream::Principal && a.seq == 3), "principal cursor moves to 3: {:?}", resp.acks);
        let core = shared.lock();
        let conn = core.store.conn();
        let mut st = conn.prepare("SELECT seq, disposition FROM exec_events WHERE stream = 'principal' ORDER BY seq").unwrap();
        let rows: Vec<(i64, String)> = st.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap().map(Result::unwrap).collect();
        assert_eq!(rows, [(1, "refused".into()), (2, "admitted".into()), (3, "admitted".into())]);
    }
}
