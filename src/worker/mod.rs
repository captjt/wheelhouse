//! Fleet v2's worker: execution capacity that takes
//! attempts and drives its own local Rex. In M1 it's embedded in `wh serve`
//! (a fleet of one); in M2 a laptop's worker serves the Studio too.
//!
//! - [`journal`]: its own database, its key and ID.
//! - [`commands`]: what it does with each command: offers,
//!   preparation, the launch, activation, cancel, settle.
//! - [`local`]: the wrapper's endpoint, `/worker/local/v1/*`.
//! - [`wrapper`]: the wrapper itself, `wh __activate`.
//! - [`recover`]: recovery at boot and on a Rex restart, the register
//!   deadline, the wrapper's liveness, the launch fence, and
//!   `reconcile_one` for the stall pass.
//! - [`deliver`] and [`readiness`]: safe input.
//! - [`link`]: `ControlLink`, the one way it talks to a control plane.
//! - [`remote`]: `ControlLink::Remote`, enrollment and the pins (M2).
//! - [`rex`] and [`observe`]: its Rex and the mirror it reads.
//! - [`workspace`]: isolated Git workspaces from its own clones, released
//!   on every end, and their sweeper (M3).
//!
//! Locks: the journal's lock is never held while the hub's is
//! taken; the partition's lock is a leaf; the receipt signer has none.

pub mod checkpoint;
pub mod checks;
pub mod commands;
pub mod config;
pub mod deliver;
pub mod journal;
#[cfg(test)]
mod laptop;
pub mod link;
pub mod local;
pub mod observe;
pub mod partition;
pub mod probe;
pub mod readiness;
pub mod recover;
pub mod remote;
pub mod results;
pub mod rex;
pub mod rotate;
pub mod rpc;
pub mod safe_fs;
pub mod sandbox;
pub mod serve;
pub mod signer;
pub mod status;
pub mod subagents;
pub mod telemetry;
pub mod terminal;
#[cfg(test)]
mod tests;
pub mod workspace;
pub mod wrapper;

use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use crate::execution::codes::ReasonCode;
use crate::execution::ids::{ActivationId, AttemptRef, BindingGen, BindingId, BootId, ControlId, OfferId, WorkerId};
use crate::execution::journal::ReservationState;
use crate::execution::spec::WorkspaceSpec;
use crate::execution::wire::{EventBody, Lane, Stream};
use journal::{Identity, Journal, Launch};
use observe::Observe;
pub use partition::Partition;
pub use signer::ReceiptSigner;

/// The worker's settings, with their defaults.
#[derive(Clone, Debug)]
pub struct Settings {
    /// From `Bound`, how long a wrapper has to register
    /// (`execution.register_deadline`).
    pub register_deadline: Duration,
    /// How long `/activate` holds a wrapper's poll.
    pub activate_hold: Duration,
    /// How long a registered wrapper's pane may look gone or foreign before
    /// it's taken as gone between reconciliations: the mirror can lag a
    /// new pane by a read.
    pub gone_grace: Duration,
    /// The wrapper's binary: the worker's own `current_exe`. Its file
    /// name is what a live wrapper's foreground process is called.
    pub wrapper: PathBuf,
    /// The socket the wrapper calls (`paths::socket`).
    pub socket: PathBuf,
    /// The PATH a Launch gets; `None`: the login shell's, read once per
    /// boot (`review::agentcli::agent_path`).
    pub path: Option<String>,
    /// How often the sweep runs.
    pub tick: Duration,
    /// How long the boot's reconciliation waits for complete coverage
    /// before it runs anyway.
    pub boot_wait: Duration,
    /// How often Rex's `instance_id` is read again while it's followed,
    /// besides each time the follower reconnects.
    pub rex_check: Duration,
    /// The slots this Mac has, counted across every control plane it takes
    /// offers from, unmanaged agents included.
    /// `u32::MAX` is no limit (M1 and M2); M3 makes it a setting,
    /// `execution.slots`, whose 0 is read as `u32::MAX`.
    pub slots: u32,
    /// M3: what lists the repos it can prepare from a clone of its own,
    /// read at each Register; none lists nothing (tests).
    pub repos: Option<fn() -> std::collections::BTreeSet<String>>,
    /// M3: how it prepares isolated Git workspaces: the clones
    /// Build and Review configure, unless a test gives its own, and the git
    /// it runs.
    pub workspace: workspace::Settings,
    /// When true, probe real installed agent CLIs, hooks, and developer tools
    /// on PATH (enabled by `worker::boot`; off by default in unit tests).
    pub probe: bool,
    /// When true, load and hot-reload `~/.config/wheelhouse/worker.json` +
    /// `settings.json` local config overrides (enabled by `worker::boot`).
    pub use_local_config: bool,
    /// Optional explicit path to `worker.json` (for tests).
    pub worker_config_path: Option<PathBuf>,
    /// Optional initial local config file (for tests without touching disk).
    pub initial_local_config: Option<config::LocalWorkerFile>,
    /// Optional root directory for prepared Git workspaces, lineages, and
    /// bundle caches (defaults to `<journal_dir>`). Used in Kubernetes
    /// sandboxes so workspaces live on `/home/agent/work/wh` while the
    /// journal and signing key stay private to the `worker` container.
    pub workspace_root: Option<PathBuf>,
    /// Optional root directory for per-attempt `whrun1_` token files
    /// (defaults to `<journal_dir>/runs`). Used in Kubernetes sandboxes so
    /// tokens live on `/run/wh/runs` in `shared_dirs`.
    pub run_dir_root: Option<PathBuf>,
}

impl Settings {
    pub fn new(wrapper: PathBuf, socket: PathBuf) -> Self {
        Settings {
            register_deadline: Duration::from_millis(crate::execution::transition::REGISTER_DEADLINE_MS),
            activate_hold: Duration::from_secs(25),
            gone_grace: Duration::from_secs(10),
            wrapper,
            socket,
            path: None,
            tick: Duration::from_secs(1),
            boot_wait: recover::BOOT_WAIT,
            rex_check: Duration::from_secs(30),
            slots: u32::MAX,
            repos: None,
            workspace: Default::default(),
            probe: false,
            use_local_config: false,
            worker_config_path: None,
            initial_local_config: None,
            workspace_root: None,
            run_dir_root: None,
        }
    }

    /// The wrapper's process name: its binary's file name.
    pub fn wrapper_name(&self) -> String {
        self.wrapper.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "wh".into())
    }
}

/// An attempt the `/exec` handler asks its control plane to admit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecStart {
    pub control: ControlId,
    pub attempt: AttemptRef,
    pub binding: BindingId,
    pub generation: BindingGen,
    pub activation: ActivationId,
    pub session: String,
    pub block: String,
}

/// What the control plane said to an exec.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Admission {
    /// A11 (or A23a from Unknown with prior Starting) committed, with the
    /// claim, and `agents::adopt` ran; or the attempt was already Running
    /// for this binding. Also a docket closed or put on hold meanwhile: it
    /// starts anyway, with a note (as M0's `settle`).
    Admitted,
    /// 409: the pen is gone (`docket_not_writable`: the worker closes the
    /// pane and sends `NotAdmitted`), or the run was canceled meanwhile
    /// (`canceled`: `Stopped {never_started}`, A21).
    Refused { reason: ReasonCode, canceled: bool },
    /// A database error: a 5xx, and the wrapper retries.
    Unavailable(String),
}

/// Blob access for the embedded worker (and tests), bypassing HTTP while
/// keeping the same digest and authorization rules.
pub trait Blobs: Send + Sync {
    /// Fetch `digest` for `attempt`.
    fn get_blob(&self, attempt: AttemptRef, digest: &crate::execution::ids::Digest) -> Result<Vec<u8>>;
    /// Store `bytes` under `digest` for `attempt` with `purpose`.
    fn put_blob(&self, attempt: AttemptRef, digest: &crate::execution::ids::Digest, purpose: &str, bytes: &[u8]) -> Result<()>;
    /// Store `check_output` bytes under `digest` for `(lineage, generation, head)`.
    fn put_lineage_blob(&self, lineage: &str, generation: u32, head: &str, digest: &crate::execution::ids::Digest, bytes: &[u8]) -> Result<()>;
}

/// What an embedded worker needs of the control plane it runs beside,
/// beyond its link. `control::admit::started_embedded`
/// and the tracker's exec-failure release implement it. Called with no
/// journal lock held; each takes the hub's lock itself.
pub trait Admit: Send + Sync {
    /// Commit A11 from Starting, or A23a from Unknown with prior
    /// Starting, idempotently, then `agents::adopt` under the same lock.
    fn started(&self, s: &ExecStart) -> Admission;
    /// The agent's exec failed after its admission: the tracker ends
    /// the attempt (A19t, `failed`, `exec_failed`).
    fn exec_failed(&self, s: &ExecStart, why: &str);
}

/// Persisted adopted hand-opened pane (`unmanaged.v1`), kept in `wj_meta`
/// under `adopted.<control>.<binding>` so worker restarts preserve holds.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AdoptedPane {
    pub control: ControlId,
    pub block: String,
    pub docket: String,
    pub binding: BindingId,
    pub generation: BindingGen,
}

pub(crate) const META_ADOPTED_PREFIX: &str = "adopted.";

/// A managed remote pane's live status and waiting permission prompt, tracked
/// across ticks so changes wake the remote link's exchange immediately.
type RemotePaneSeen = (BindingId, Option<String>, Option<crate::execution::wire::PromptSeen>);

/// Cached screen-derived prompt metadata (Codex summary and/or Antigravity
/// numbered options) on this worker, keyed by `(block, record_id, updated_at)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct CachedPromptScreen {
    pub summary: Option<String>,
    pub options: Vec<crate::approve::PromptOption>,
    pub verified: bool,
    pub attempts: u8,
}

/// What the worker keeps in memory for this boot only.
#[derive(Default)]
struct Memory {
    /// Offers reserved this boot: their workspace, then the prepared folder.
    /// A restart voids a reservation that never launched.
    spaces: HashMap<OfferId, (WorkspaceSpec, Option<String>)>,
    /// Each offered reservation's docket name, for bundle refs and result watches.
    dockets: HashMap<OfferId, String>,
    /// The register deadline's clock: when each launch was created, on this boot's clock.
    created_at: HashMap<(BindingId, u32), Instant>,
    /// When each launch's wrapper first looked gone or foreign.
    absent_since: HashMap<(BindingId, u32), Instant>,
    /// The names of panes being created now, before the mirror shows them.
    names: HashMap<(BindingId, u32), String>,
    /// Fenced launches whose pane isn't proven closed yet, and why.
    unproven: HashMap<(BindingId, u32), ReasonCode>,
    /// Panes this boot learned of, and when: the mirror may not show one
    /// yet, so its absence there proves nothing for a while.
    made: HashMap<String, Instant>,
    /// A remote attempt's agent seen gone, and since when (`remote`).
    remote_gone: HashMap<(BindingId, u32), Instant>,
    /// Remote launches whose cancel closes their pane, not proven closed yet.
    remote_close: std::collections::HashSet<(BindingId, u32)>,
    /// Negotiated protocol features per control plane from the last Welcome.
    features: HashMap<ControlId, std::collections::BTreeSet<String>>,
    /// Last seen `(binding, state, prompt)` per remote control plane, so a
    /// prompt or status change wakes the link's waiting exchange promptly.
    remote_seen: HashMap<ControlId, Vec<RemotePaneSeen>>,
    /// Cached screen-derived summaries/options for permission prompts (Codex & Antigravity).
    prompt_screens: HashMap<(String, String, String), CachedPromptScreen>,
    /// Agent app per active attempt, remembered from Offer for `subagents.v1`.
    attempt_apps: HashMap<(ControlId, AttemptRef), String>,
    /// Cached live `AttemptSubagents` snapshots per remote control plane (`subagents.v1`).
    subagents: HashMap<ControlId, Vec<crate::execution::wire::AttemptSubagents>>,
    /// When `subagents` was last refreshed for each remote control plane.
    subagents_at: HashMap<ControlId, Instant>,
    /// Fingerprints already emitted via `EventBody::Subagents` for `(control, attempt, session, id)`.
    subagents_emitted: HashMap<(ControlId, AttemptRef, String, String), crate::subagents::SubagentFingerprint>,
    /// Last seen unmanaged agent panes per remote control plane (`unmanaged.v1`).
    unmanaged_seen: HashMap<ControlId, Vec<crate::execution::wire::UnmanagedPane>>,
    /// Hand-opened local Rex panes adopted by a remote control plane (`unmanaged.v1`).
    adopted: HashMap<(ControlId, BindingId), AdoptedPane>,
    /// Last emitted usage telemetry rows per remote attempt, so steady state
    /// journals nothing when transcripts haven't changed.
    usage_sent: HashMap<(ControlId, AttemptRef), HashMap<telemetry::RowKey, telemetry::RowVal>>,
    /// Ephemeral RPC replies ready to ride the next exchange back to `control`.
    rpc_replies: HashMap<ControlId, Vec<crate::execution::wire::RpcReply>>,
    draining: bool,
    revoked: bool,
}

pub struct Inner {
    journal: Mutex<Journal>,
    pub worker: WorkerId,
    pub boot: BootId,
    started: Instant,
    pub signer: ReceiptSigner,
    pub partition: Partition,
    /// Lock-free leaf tracking attempts whose final embedded result check finished.
    pub results: results::Results,
    pub rex: rex::RexAdapter,
    /// Initial `RexSetting` passed to `Worker::open`, preserved whenever neither
    /// local config nor control-plane config explicitly overrides `rex`.
    initial_rex: rex::RexSetting,
    pub observe: Arc<dyn Observe>,
    pub settings: Settings,
    /// Leaf RwLock for hot-reloadable worker configuration (`config.v1`).
    /// Never held across I/O, awaits, or the hub lock.
    live_config: RwLock<config::LiveConfig>,
    /// Leaf Mutex for live keep-awake (`caffeinate`) telemetry tracked by `keep_awake_loop`.
    power: Mutex<status::WorkerPowerStatus>,
    admit: OnceLock<Arc<dyn Admit>>,
    blobs: OnceLock<Arc<dyn Blobs>>,
    sandbox: OnceLock<Arc<sandbox::SandboxRuntime>>,
    mem: Mutex<Memory>,
    /// An Activate arrived: wakes `/activate` polls.
    pub activations: tokio::sync::Notify,
    /// An event was journaled: wakes the link.
    pub events: tokio::sync::Notify,
    /// The boot's reconciliation has run: the link registers, and so takes
    /// offers, only after it.
    booted: tokio::sync::watch::Sender<bool>,
    path_env: OnceLock<String>,
    /// Creates under way: each Bind's runs as a task of its own.
    creates: tokio::sync::watch::Sender<usize>,
    /// Its remote control planes' links.
    pub remote: remote::Remotes,
    /// Outgoing worker-initiated live terminal WebSockets (`terminal.v1`).
    pub terminal_streams: terminal::WorkerTerminalStreams,
}

/// The worker: a cheap handle, shared by its endpoint, its link and its sweep.
#[derive(Clone)]
pub struct Worker(Arc<Inner>);

impl std::ops::Deref for Worker {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl Worker {
    /// Open the journal in `dir` and begin a boot:
    /// reservations from another boot that never launched are void, and
    /// the partition is rebuilt from the launches that haven't ended.
    pub fn open(dir: &Path, settings: Settings, observe: Arc<dyn Observe>, rex: rex::RexAdapter) -> Result<Worker> {
        Self::open_with_worker_id(dir, None, settings, observe, rex)
    }

    /// Open the journal in `dir` with an optional fixed [`WorkerId`] (used by
    /// Kubernetes sandbox workers whose ID is derived from `(provider, sandbox)`).
    pub fn open_with_worker_id(dir: &Path, fixed_worker_id: Option<WorkerId>, settings: Settings, observe: Arc<dyn Observe>, rex: rex::RexAdapter) -> Result<Worker> {
        let (mut journal, Identity { worker, key }) = Journal::open_with_worker_id(dir, fixed_worker_id)?;
        // Drained before it stopped: still drained.
        let draining = journal.meta("draining")?.as_deref() == Some("1");
        let boot = journal.begin_boot()?;
        let partition = Partition::default();
        let held = journal.tx(|t| {
            for r in t.reservations()? {
                if r.boot != boot && matches!(r.state, ReservationState::Held | ReservationState::Preparing) {
                    t.set_reservation(r.offer, ReservationState::Void)?;
                    t.event(r.control, &Stream::Attempt { attempt: r.attempt }, Lane::Run, &EventBody::Declined { offer: r.offer, reason: ReasonCode::NewBoot, permanent: false })?;
                }
            }
            let held: Vec<(String, ControlId, AttemptRef)> = open_launches(t)?.into_iter().filter_map(|l| Some((l.block()?.to_string(), l.control, l.attempt))).collect();
            deliver::settle_at_boot(t)?;
            checks::recover_at_boot(dir, t)?;
            Ok(held)
        })?;
        // Each with whom it's held for: a remote control plane's is
        // the legacy hub's never, from before `agents::load`.
        for (block, control, attempt) in held {
            let remote = remote::remote_in(&journal, control);
            partition.hold(&block, partition::Held { control, attempt, remote });
        }
        for p in remote::Pin::all(&journal)? {
            partition.set_name(p.control, p.name());
        }
        let mut adopted_map = HashMap::new();
        for (_k, v) in journal.metas(META_ADOPTED_PREFIX)? {
            if let Ok(a) = serde_json::from_str::<AdoptedPane>(&v) {
                let remote = remote::remote_in(&journal, a.control);
                let dummy = AttemptRef { run: crate::execution::ids::RunId(a.binding.0), n: 0 };
                partition.hold(&a.block, partition::Held { control: a.control, attempt: dummy, remote });
                adopted_map.insert((a.control, a.binding), a);
            }
        }
        let local_file = if let Some(init) = settings.initial_local_config.clone() {
            Some(init)
        } else if settings.use_local_config {
            let wf = settings.worker_config_path.clone().unwrap_or_else(config::worker_config_path);
            let sv = crate::settings::load().unwrap_or_default();
            Some(config::load_local(&wf, &sv))
        } else {
            None
        };
        let mut live_cfg = config::LiveConfig::from_settings(&settings, local_file);
        for (k, v) in journal.metas(config::META_CONFIG_PREFIX)? {
            let Some(hex) = k.strip_prefix(config::META_CONFIG_PREFIX) else { continue };
            if let (Ok(cid), Ok(cfg)) = (ControlId::parse(hex), serde_json::from_str::<crate::execution::worker::WorkerConfig>(&v)) {
                live_cfg.applied_revision.insert(cid, cfg.revision);
                live_cfg.remote_by_control.insert(cid, cfg);
            }
        }
        live_cfg.recompute();
        let initial_power = status::WorkerPowerStatus {
            enabled: live_cfg.effective.power_keep_awake.unwrap_or(false),
            on_battery: live_cfg.effective.power_on_battery.unwrap_or(false),
            ac_power: None,
            holding_caffeinate: false,
            last_error: None,
        };
        let initial_rex = rex.setting();
        let w = Worker(Arc::new(Inner {
            journal: Mutex::new(journal),
            worker,
            boot,
            started: Instant::now(),
            signer: ReceiptSigner::new(key),
            partition,
            results: results::Results::default(),
            rex,
            initial_rex,
            observe,
            settings,
            live_config: RwLock::new(live_cfg),
            power: Mutex::new(initial_power),
            admit: OnceLock::new(),
            blobs: OnceLock::new(),
            sandbox: OnceLock::new(),
            mem: Mutex::new(Memory { draining, adopted: adopted_map, ..Memory::default() }),
            activations: tokio::sync::Notify::new(),
            events: tokio::sync::Notify::new(),
            booted: tokio::sync::watch::Sender::new(false),
            path_env: OnceLock::new(),
            creates: tokio::sync::watch::Sender::new(0),
            remote: remote::Remotes::default(),
            terminal_streams: terminal::WorkerTerminalStreams::default(),
        }));
        w.sync_rex_setting();
        Ok(w)
    }

    /// Lock-free handle to `worker::results` state for `agents::tick`.
    pub fn results_handle(&self) -> results::Results {
        self.0.results.clone()
    }

    #[cfg(test)]
    pub(crate) fn set_test_features(&self, control: ControlId, features: std::collections::BTreeSet<String>) {
        self.mem(|m| m.features.insert(control, features));
    }

    /// Install what the control plane beside it admits through.
    pub fn set_admit(&self, a: Arc<dyn Admit>) {
        let _ = self.admit.set(a);
    }

    pub fn admit(&self) -> Option<&Arc<dyn Admit>> {
        self.admit.get()
    }

    /// Install local blob access for the embedded worker (or a test harness).
    pub fn set_blobs(&self, b: Arc<dyn Blobs>) {
        let _ = self.blobs.set(b);
    }

    pub fn blobs(&self) -> Option<&Arc<dyn Blobs>> {
        self.blobs.get()
    }

    /// Attach Kubernetes / Yard sandbox runtime state (`wh worker serve --sandbox`).
    pub fn set_sandbox(&self, sb: Arc<sandbox::SandboxRuntime>) {
        let _ = self.sandbox.set(sb);
    }

    pub fn sandbox(&self) -> Option<&Arc<sandbox::SandboxRuntime>> {
        self.sandbox.get()
    }

    pub fn is_sandbox(&self) -> bool {
        self.sandbox.get().is_some()
    }

    pub fn sandbox_relay(&self) -> Option<&str> {
        self.sandbox.get().and_then(|s| s.bootstrap.relay.as_deref())
    }

    pub fn creates_in_flight(&self) -> usize {
        *self.creates.borrow()
    }

    /// Authenticate an outbound worker HTTP/WebSocket request to `pin`:
    /// - Sandbox workers send `Authorization: Bearer whsbx1.…` (auto-refreshed via connector).
    /// - Host workers sign with `x-wh-worker` / `x-wh-sig` (`worker_api::sign_request`).
    pub(crate) async fn auth_headers(&self, pin: &remote::Pin, method: &str, path: &str, body: &[u8]) -> Result<Vec<(&'static str, String)>> {
        if let Some(sb) = self.sandbox() {
            let token = sb.creds.bearer().await?;
            return Ok(vec![("authorization", format!("Bearer {token}"))]);
        }
        let now = crate::time::unix_ms();
        Ok(crate::control::worker_api::sign_request(&self.signer.key(), pin.control, pin.worker, pin.enrollment, method, path, body, now).into())
    }

    /// Invalidate any cached `whsbx1.` sandbox credential (e.g. after a 401 from the control plane).
    pub(crate) async fn invalidate_sandbox_cred(&self) {
        if let Some(sb) = self.sandbox() {
            sb.creds.invalidate().await;
        }
    }

    /// Build an outbound `reqwest::Client` targeting `endpoint`, routing through
    /// the sandbox TCP relay (or `WH_CONTROL_RELAY`) when configured.
    pub(crate) async fn http_client_for(&self, endpoint: &str, timeout: Duration) -> Result<reqwest::Client> {
        crate::crypto::http_client_builder_for(endpoint, self.sandbox_relay())
            .await?
            .timeout(timeout)
            .connect_timeout(Duration::from_secs(10))
            .build()
            .context("building worker HTTP client")
    }

    /// Note that the boot's reconciliation has run.
    pub fn set_booted(&self) {
        self.booted.send_replace(true);
    }

    /// Note a create starting, or ending.
    pub(crate) fn creating(&self, starts: bool) {
        self.creates.send_modify(|n| *n = if starts { *n + 1 } else { n.saturating_sub(1) });
    }

    /// Wait until no create is under way: what a Bind applied so far has
    /// made, or said it couldn't.
    pub async fn until_created(&self) {
        let mut rx = self.creates.subscribe();
        let _ = rx.wait_for(|n| *n == 0).await;
    }

    /// Wait until the boot's reconciliation has run.
    pub async fn until_booted(&self) {
        let mut rx = self.booted.subscribe();
        let _ = rx.wait_for(|b| *b).await;
    }

    /// Note a pane this boot learned of (a create's reply, a registration,
    /// a reconciliation's find).
    pub fn made(&self, block: &str) {
        self.mem(|m| m.made.insert(block.to_string(), Instant::now()));
    }

    /// Whether the mirror can't be trusted yet to show `block`: this boot
    /// learned of it less than `gone_grace` ago.
    pub fn fresh(&self, block: &str) -> bool {
        self.mem(|m| m.made.get(block).is_some_and(|t| t.elapsed() < self.settings.gone_grace))
    }

    /// This boot's monotonic clock, in ms.
    pub fn mono_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// Seconds since this worker booted.
    pub fn uptime_secs(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    /// Update live keep-awake (`caffeinate`) telemetry (called by `keep_awake_loop`).
    pub fn set_power_status(&self, st: status::WorkerPowerStatus) {
        *self.power.lock().unwrap_or_else(|e| e.into_inner()) = st;
    }

    /// Current live keep-awake (`caffeinate`) telemetry, with `enabled` and
    /// `on_battery` synced from the effective worker config.
    pub fn power_status(&self) -> status::WorkerPowerStatus {
        let (enabled, on_battery) = self.effective_power();
        let mut st = self.power.lock().unwrap_or_else(|e| e.into_inner()).clone();
        st.enabled = enabled;
        st.on_battery = on_battery;
        st
    }

    /// The journal, under its lock: never across an await, never while the
    /// hub's lock is taken.
    pub fn journal<R>(&self, f: impl FnOnce(&mut Journal) -> Result<R>) -> Result<R> {
        let mut j = self.journal.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut j)
    }

    pub fn tx<R>(&self, f: impl FnOnce(&journal::Tx<'_>) -> Result<R>) -> Result<R> {
        self.journal(|j| j.tx(f))
    }

    pub fn read<R>(&self, f: impl FnOnce(&journal::Tx<'_>) -> Result<R>) -> Result<R> {
        self.journal(|j| j.read(f))
    }

    fn mem<R>(&self, f: impl FnOnce(&mut Memory) -> R) -> R {
        f(&mut self.mem.lock().unwrap_or_else(|e| e.into_inner()))
    }

    // ---- Hot-reloadable worker configuration (`config.v1`) --------------------

    /// Effective slot limit (`u32::MAX` for unlimited/0).
    pub fn effective_slots(&self) -> u32 {
        let s = self.live_config.read().unwrap_or_else(|e| e.into_inner()).effective.slots.unwrap_or(0);
        if s == 0 { u32::MAX } else { s }
    }

    /// Effective wrapper register deadline.
    pub fn effective_register_deadline(&self) -> Duration {
        let secs = self.live_config.read().unwrap_or_else(|e| e.into_inner()).effective.register_deadline_s;
        match secs {
            Some(s) if s > 0 => Duration::from_secs(s),
            _ => self.settings.register_deadline,
        }
    }

    /// Effective minimum free disk MiB for workspace prep.
    pub fn effective_min_disk_mb(&self) -> u64 {
        self.live_config.read().unwrap_or_else(|e| e.into_inner()).effective.min_disk_mb.unwrap_or(self.settings.workspace.min_disk_mb)
    }

    /// Effective repo checkouts from local + control-plane config (tilde-expanded).
    pub fn effective_checkouts(&self) -> BTreeMap<String, PathBuf> {
        let raw = self.live_config.read().unwrap_or_else(|e| e.into_inner()).effective.checkouts.clone().unwrap_or_default();
        raw.into_iter().filter(|(k, v)| crate::execution::worker::WorkerConfig::valid_repo_slug(k) && !v.trim().is_empty()).map(|(k, v)| (k, config::expand_tilde(&v))).collect()
    }

    /// Existing local checkout repo slugs declared in worker config (decoupled from Review/Build).
    pub fn effective_config_repos(&self) -> BTreeSet<String> {
        self.effective_checkouts().into_iter().filter(|(_, p)| p.is_dir()).map(|(slug, _)| slug).collect()
    }

    /// Check whether a Folder workspace path is allowed by this worker's effective `allowed_folders`.
    pub fn folder_allowed(&self, path: &Path) -> std::result::Result<(), String> {
        let allowed = self.live_config.read().unwrap_or_else(|e| e.into_inner()).effective.allowed_folders.clone();
        config::check_folder_allowed(path, allowed.as_deref())
    }

    /// Effective extra PATH directories from worker config (tilde-expanded).
    pub fn effective_path_dirs(&self) -> Vec<String> {
        let raw = self.live_config.read().unwrap_or_else(|e| e.into_inner()).effective.path_dirs.clone().unwrap_or_default();
        raw.into_iter().map(|p| config::expand_tilde(&p).to_string_lossy().into_owned()).filter(|p| !p.is_empty()).collect()
    }

    /// Effective macOS keep-awake flags `(keep_awake, on_battery)`.
    pub fn effective_power(&self) -> (bool, bool) {
        let g = self.live_config.read().unwrap_or_else(|e| e.into_inner());
        (g.effective.power_keep_awake.unwrap_or(true), g.effective.power_on_battery.unwrap_or(false))
    }

    /// Whether this worker reports hand-opened local Rex agent panes (`unmanaged.v1`).
    /// Defaults to `true` for standalone / thin workers (`wh worker serve`, no local
    /// control plane) and `false` for embedded workers inside a full dual-brain hub
    /// (whose own control plane already owns local unmanaged panes), unless explicitly
    /// overridden via `worker.json` or control-plane `WorkerConfig`.
    pub fn effective_report_unmanaged(&self) -> bool {
        let g = self.live_config.read().unwrap_or_else(|e| e.into_inner());
        let remote_val = if g.locked_keys.contains("report_unmanaged") { None } else { g.active_remote().and_then(|r| r.report_unmanaged) };
        remote_val.or(g.local.report_unmanaged).unwrap_or_else(|| self.admit.get().is_none())
    }

    /// Record an adopted hand-opened pane from `control` without disturbing the pane.
    pub fn adopt_pane(&self, control: ControlId, a: &crate::execution::wire::AdoptPane) -> Result<()> {
        if (self.is_remote(control) || self.admit.get().is_none()) && !self.grant(control).is_some_and(|g| g.trust == crate::execution::worker::TrustClass::Owner) {
            anyhow::bail!("control plane {} lacks Owner trust to adopt local panes", control.short());
        }
        let locked_off = self.live_config.read().unwrap_or_else(|e| e.into_inner()).locked_keys.contains("report_unmanaged") && !self.effective_report_unmanaged();
        if locked_off {
            anyhow::bail!("report_unmanaged is locally locked off on this worker");
        }
        match self.observe.pane(&a.block) {
            observe::Seen::Here(p) if p.is_agent() => {}
            observe::Seen::Here(_) => anyhow::bail!("pane {} is not running an agent", a.block),
            _ => anyhow::bail!("pane {} is not present on this worker", a.block),
        }
        let managed_open = self.read(|t| Ok(open_launches(t)?.iter().any(|l| l.block() == Some(a.block.as_str()))))?;
        if managed_open {
            anyhow::bail!("pane {} is already held by an open managed launch", a.block);
        }
        if self.partition.contains(&a.block) && self.partition.holder(&a.block).is_none_or(|h| h.control != control) {
            anyhow::bail!("pane {} is already held by another control plane", a.block);
        }
        let entry = AdoptedPane { control, block: a.block.clone(), docket: a.docket.clone(), binding: a.binding, generation: a.generation };
        let key = format!("{META_ADOPTED_PREFIX}{}.{}", control.hex(), a.binding.hex());
        let json = serde_json::to_string(&entry)?;
        // Remove any earlier adopted binding for the same (control, block) before inserting the new one.
        let replaced: Vec<BindingId> = self.mem(|m| {
            let old: Vec<BindingId> = m.adopted.values().filter(|x| x.control == control && x.block == a.block && x.binding != a.binding).map(|x| x.binding).collect();
            for bid in &old {
                m.adopted.remove(&(control, *bid));
            }
            m.adopted.insert((control, a.binding), entry);
            old
        });
        self.journal(|j| {
            for bid in &replaced {
                let old_key = format!("{META_ADOPTED_PREFIX}{}.{}", control.hex(), bid.hex());
                let _ = j.forget_meta(&old_key);
            }
            j.set_meta(&key, &json)
        })?;
        let remote = self.held_as(control);
        let dummy = AttemptRef { run: crate::execution::ids::RunId(a.binding.0), n: 0 };
        self.partition.hold(&a.block, partition::Held { control, attempt: dummy, remote });
        self.events.notify_waiters();
        Ok(())
    }

    /// Release an adopted pane hold.
    pub fn release_adopted(&self, control: ControlId, binding: BindingId) -> Result<()> {
        let removed = self.mem(|m| m.adopted.remove(&(control, binding)));
        let key = format!("{META_ADOPTED_PREFIX}{}.{}", control.hex(), binding.hex());
        let _ = self.journal(|j| j.forget_meta(&key));
        if let Some(a) = removed {
            let still_held = self.mem(|m| m.adopted.values().any(|x| x.block == a.block));
            let managed_open = self.read(|t| Ok(open_launches(t)?.iter().any(|l| l.block() == Some(a.block.as_str())))).unwrap_or(true);
            if !still_held && !managed_open {
                self.partition.remove(&a.block);
            }
            self.events.notify_waiters();
        }
        Ok(())
    }

    /// Active adopted panes held for `control`.
    pub fn adopted_for(&self, control: ControlId) -> Vec<AdoptedPane> {
        let mut out: Vec<AdoptedPane> = self.mem(|m| m.adopted.values().filter(|a| a.control == control).cloned().collect());
        out.sort_by_key(|a| a.binding);
        out
    }

    /// Look up one adopted pane by `(control, binding)`.
    pub fn adopted_of(&self, control: ControlId, binding: BindingId) -> Option<AdoptedPane> {
        self.mem(|m| m.adopted.get(&(control, binding)).cloned())
    }

    /// Look up an active adopted pane by its local Rex `block` ID (for `/api/hook` forwarding).
    pub fn adopted_by_block(&self, block: &str) -> Option<AdoptedPane> {
        self.mem(|m| m.adopted.values().find(|a| a.block == block).cloned())
    }

    /// Whether `block` is held as any adopted pane.
    pub fn adopted_block_held(&self, block: &str) -> bool {
        self.mem(|m| m.adopted.values().any(|a| a.block == block))
    }

    /// Under complete local Rex coverage, release any adopted pane whose pane
    /// closed or whose agent exited, returning `true` if any were released.
    pub fn prune_gone_adopted(&self, panes: &[observe::PaneView], complete: bool) -> bool {
        if !complete {
            return false;
        }
        let gone: Vec<AdoptedPane> = self.mem(|m| m.adopted.values().filter(|a| !panes.iter().any(|p| p.block == a.block && p.is_agent())).cloned().collect());
        if gone.is_empty() {
            return false;
        }
        for a in gone {
            let _ = self.release_adopted(a.control, a.binding);
        }
        true
    }

    /// Build the worker's `WorkerConfigReport` for `control`.
    pub fn config_report(&self, control: ControlId) -> crate::execution::worker::WorkerConfigReport {
        let used = self.rex.in_use();
        let mut rep = self.live_config.read().unwrap_or_else(|e| e.into_inner()).report(control, used.backend.to_string(), used.why);
        rep.effective.report_unmanaged = Some(self.effective_report_unmanaged());
        rep.effective.rex = Some(
            match self.rex.setting() {
                rex::RexSetting::Auto => "auto",
                rex::RexSetting::Api => "api",
                rex::RexSetting::Cli => "cli",
            }
            .to_string(),
        );
        rep
    }

    /// Snapshot this worker's local + effective `WorkerConfigReport` for local
    /// diagnostics (`WorkerStatus` / `wh doctor`), using the highest applied
    /// revision across enrolled control planes.
    pub fn local_config_report(&self) -> crate::execution::worker::WorkerConfigReport {
        let control = {
            let lc = self.live_config.read().unwrap_or_else(|e| e.into_inner());
            lc.applied_revision.iter().max_by_key(|(_, rev)| **rev).map(|(cid, _)| *cid).unwrap_or_else(|| ControlId(crate::execution::ids::Id128::from_bytes([0; 16])))
        };
        self.config_report(control)
    }

    /// Apply a `WorkerConfig` pushed by `control` (`Welcome.config` or `ExchangeResponse.config`)
    /// live without restarting the worker. Persists to `wj_meta` and wakes exchanges.
    pub fn apply_remote_config(&self, control: ControlId, cfg: crate::execution::worker::WorkerConfig) {
        if let Ok(json) = serde_json::to_string(&cfg) {
            let key = format!("{}{}", config::META_CONFIG_PREFIX, control.hex());
            if let Err(e) = self.journal(|j| j.set_meta(&key, &json)) {
                say!("worker: persisting remote config from {}: {e:#}", control.short());
            }
        }
        let (path_changed, power_ov) = {
            let mut lc = self.live_config.write().unwrap_or_else(|e| e.into_inner());
            let prev_path = lc.effective.path_dirs.clone();
            lc.applied_revision.insert(control, cfg.revision);
            lc.remote_by_control.insert(control, cfg);
            lc.recompute();
            let path_changed = lc.effective.path_dirs != prev_path;
            let power_ov = (lc.effective.power_keep_awake, lc.effective.power_on_battery);
            (path_changed, power_ov)
        };
        if path_changed {
            probe::invalidate();
        }
        self.sync_rex_setting();
        self.sync_power_override(power_ov);
        self.events.notify_waiters();
    }

    /// Clear in-memory remote config, adopted pane holds, and cached state for `control`
    /// when leaving it (`wh worker leave`), recomputing effective config/Rex/power/probes.
    pub(super) fn clear_control_state(&self, control: ControlId) {
        self.terminal_streams.close_for_control(control);
        let power_ov = {
            let mut lc = self.live_config.write().unwrap_or_else(|e| e.into_inner());
            lc.remote_by_control.remove(&control);
            lc.applied_revision.remove(&control);
            lc.recompute();
            (lc.effective.power_keep_awake, lc.effective.power_on_battery)
        };
        probe::invalidate();
        self.sync_rex_setting();
        self.sync_power_override(power_ov);
        let dropped_blocks: Vec<String> = self.mem(|m| {
            let mut blocks = Vec::new();
            m.adopted.retain(|(c, _), a| {
                if *c == control {
                    blocks.push(a.block.clone());
                    false
                } else {
                    true
                }
            });
            m.features.remove(&control);
            m.remote_seen.remove(&control);
            m.unmanaged_seen.remove(&control);
            m.rpc_replies.remove(&control);
            blocks
        });
        let open_blocks: BTreeSet<String> = self.read(open_launches).map(|v| v.into_iter().filter_map(|l| l.block().map(str::to_string)).collect()).unwrap_or_default();
        for blk in dropped_blocks {
            let still_adopted = self.mem(|m| m.adopted.values().any(|x| x.block == blk));
            if !still_adopted && !open_blocks.contains(&blk) {
                self.partition.remove(&blk);
            }
        }
        for (blk, h) in self.partition.remotes() {
            if h.control == control && !open_blocks.contains(&blk) && !self.mem(|m| m.adopted.values().any(|x| x.block == blk)) {
                self.partition.remove(&blk);
            }
        }
        self.events.notify_waiters();
    }

    /// Reload local config (`worker.json` + `settings.json`), recompute effective settings,
    /// invalidate cached probes if PATH changed, and wake links so Studio sees the update.
    pub fn reload_local_config(&self) {
        let (use_files, path_override) = {
            let lc = self.live_config.read().unwrap_or_else(|e| e.into_inner());
            (lc.use_local_files, lc.worker_file_override.clone())
        };
        if !use_files {
            return;
        }
        let wf = path_override.unwrap_or_else(config::worker_config_path);
        let sv = crate::settings::load().unwrap_or_default();
        let loaded = config::load_local(&wf, &sv);
        let default_rex = crate::settings::registry::worker_settings_from(&sv).1;
        let power_ov = {
            let mut lc = self.live_config.write().unwrap_or_else(|e| e.into_inner());
            lc.local = loaded.config;
            lc.locked_keys = loaded.locked_keys;
            lc.slots_ceiling = loaded.slots_ceiling;
            lc.default_rex = Some(default_rex);
            lc.recompute();
            (lc.effective.power_keep_awake, lc.effective.power_on_battery)
        };
        probe::invalidate();
        self.sync_rex_setting();
        self.sync_power_override(power_ov);
        self.events.notify_waiters();
    }

    fn sync_rex_setting(&self) {
        let (desired, fallback) = {
            let lc = self.live_config.read().unwrap_or_else(|e| e.into_inner());
            let remote_rex = if lc.locked_keys.contains("rex") { None } else { lc.active_remote().and_then(|r| r.rex.as_deref()) };
            (remote_rex.or(lc.local.rex.as_deref()).map(str::to_string), lc.default_rex.unwrap_or(self.initial_rex))
        };
        let next = match desired.as_deref() {
            Some("auto") => rex::RexSetting::Auto,
            Some("api") => rex::RexSetting::Api,
            Some("cli") => rex::RexSetting::Cli,
            Some(_) => return,
            None => fallback,
        };
        let prev = self.rex.setting();
        self.rex.set_setting(next);
        if prev != next
            && self.rex.needs_rechoose()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let w = self.clone();
            rt.spawn(async move {
                w.rex.choose().await;
                w.events.notify_waiters();
            });
        }
    }

    fn sync_power_override(&self, (keep, battery): (Option<bool>, Option<bool>)) {
        // Only the installed hub worker controls this Mac's live macOS power assertions
        // (isolated test workers must not mutate process-global power state).
        if installed().is_some_and(|w| w.worker == self.worker) {
            crate::power::set_worker_override(keep, battery);
        }
    }

    /// Base PATH synchronously (without blocking on a login shell), combined with `effective_path_dirs`.
    pub(crate) fn effective_path_sync(&self) -> String {
        let base = self.settings.path.clone().or_else(|| self.path_env.get().cloned()).unwrap_or_else(|| std::env::var("PATH").unwrap_or_default());
        let extra = self.effective_path_dirs();
        if extra.is_empty() {
            base
        } else if base.is_empty() {
            extra.join(":")
        } else {
            format!("{}:{base}", extra.join(":"))
        }
    }

    /// Queue an ephemeral RPC reply for `control` and wake the link's exchange immediately.
    pub(super) fn push_rpc_reply(&self, control: ControlId, reply: crate::execution::wire::RpcReply) {
        self.mem(|m| {
            let q = m.rpc_replies.entry(control).or_default();
            if q.len() >= 64 {
                q.remove(0);
            }
            q.push(reply);
        });
        self.events.notify_waiters();
    }

    /// Drain pending ephemeral RPC replies for `control`.
    pub(super) fn take_rpc_replies(&self, control: ControlId) -> Vec<crate::execution::wire::RpcReply> {
        self.mem(|m| m.rpc_replies.remove(&control).unwrap_or_default())
    }

    /// Journal one event on an attempt's stream, then wake the link.
    pub fn emit(&self, control: ControlId, attempt: AttemptRef, lane: Lane, body: EventBody) -> Result<()> {
        self.tx(|t| t.event(control, &Stream::Attempt { attempt }, lane, &body))?;
        self.events.notify_waiters();
        Ok(())
    }

    /// The PATH a Launch gets: the setting's, or the login shell's,
    /// read once per boot, off the hub's lock, prepended with any effective `path_dirs`.
    pub async fn path_env(&self) -> String {
        let base = if let Some(p) = &self.settings.path {
            p.clone()
        } else if let Some(p) = self.path_env.get() {
            p.clone()
        } else {
            let p = tokio::task::spawn_blocking(|| crate::review::agentcli::agent_path(&[])).await.unwrap_or_default();
            self.path_env.get_or_init(|| p).clone()
        };
        let extra = self.effective_path_dirs();
        if extra.is_empty() {
            base
        } else if base.is_empty() {
            extra.join(":")
        } else {
            format!("{}:{base}", extra.join(":"))
        }
    }

    /// The wrapper's argv for a launch: `<wh> __activate --correlation <hex> --socket <path>`.
    /// It holds no task and no secret.
    pub fn wrapper_argv(&self, correlation: crate::execution::ids::CorrelationId) -> Vec<String> {
        vec![
            self.settings.wrapper.to_string_lossy().into_owned(),
            wrapper::SUBCOMMAND.to_string(),
            "--correlation".into(),
            correlation.hex(),
            "--socket".into(),
            self.settings.socket.to_string_lossy().into_owned(),
        ]
    }

    /// Close a pane and prove it: the close succeeded, or the pane
    /// is shown gone. False when neither: try again later.
    pub async fn close_with_proof(&self, session: Option<&str>, block: &str) -> bool {
        let session = match session.filter(|s| !s.is_empty()) {
            Some(s) => Some(s.to_string()),
            None => match self.observe.pane(block) {
                observe::Seen::Here(p) => Some(p.session),
                observe::Seen::Gone if !self.fresh(block) => return true,
                observe::Seen::Gone | observe::Seen::Unknown => None,
            },
        };
        if let Some(s) = &session {
            match self.rex.close(s, block).await {
                Ok(()) => return true,
                Err(e) => say!("worker: closing {block}: {e:#}"),
            }
        }
        // Absence proves the close only once the mirror can be trusted to
        // show the pane: never for one this boot made a moment ago.
        matches!(self.observe.pane(block), observe::Seen::Gone) && !self.fresh(block)
    }
}

/// The launches that haven't ended: the newest spawn of a binding, not
/// void, whose reservation still holds.
pub fn open_launches(t: &journal::Tx<'_>) -> Result<Vec<Launch>> {
    let mut newest: HashMap<BindingId, Launch> = HashMap::new();
    for l in t.launches()? {
        match newest.get(&l.binding) {
            Some(n) if n.spawn >= l.spawn => {}
            _ => {
                newest.insert(l.binding, l);
            }
        }
    }
    let mut out = Vec::new();
    for l in newest.into_values() {
        if l.void.is_some() {
            continue;
        }
        let held = t.reservation_of(l.control, l.attempt)?.is_none_or(|r| matches!(r.state, ReservationState::Held | ReservationState::Preparing | ReservationState::Launched));
        if held {
            out.push(l);
        }
    }
    out.sort_by(|a, b| a.intent_at.cmp(&b.intent_at));
    Ok(out)
}

// ---- The embedded worker in `wh serve` ---------------------------------------

static INSTALLED: OnceLock<Worker> = OnceLock::new();
static LATER: OnceLock<Arc<observe::Later>> = OnceLock::new();

/// The worker `wh serve` booted, once it has.
pub fn installed() -> Option<Worker> {
    INSTALLED.get().cloned()
}

/// The receipt signer the tracker asks for `observed_exit` receipts.
pub fn signer() -> Option<ReceiptSigner> {
    INSTALLED.get().map(|w| w.signer.clone())
}

/// The embedded worker's lock-free results tracker, read by `agents.rs`
/// under the hub lock so A19t waits for final result checks without taking the
/// journal lock.
pub fn results_handle() -> Option<results::Results> {
    INSTALLED.get().map(|w| w.results.clone())
}

/// `worker::boot`: synchronously, before `agents::load`. Opens the
/// journal, makes the boot ID, rebuilds the partition and installs
/// the receipt signer. Takes no hub lock and calls no runtime.
pub fn boot(state_dir: &Path) -> Result<Worker> {
    if let Some(w) = INSTALLED.get() {
        return Ok(w.clone());
    }
    let wrapper = crate::paths::stable_exe().context("finding wh's own binary for the wrapper")?;
    let (settings, rex_setting) = crate::settings::registry::worker_settings(wrapper, crate::paths::socket());
    let later = LATER.get_or_init(|| Arc::new(observe::Later::default())).clone();
    let w = Worker::open(&state_dir.join("worker"), settings, later, rex::RexAdapter::open(rex_setting))?;
    let _ = INSTALLED.set(w.clone());
    Ok(installed().unwrap_or(w))
}

/// `worker::boot`, then its partition made the hub's to read (`Core::runs`),
/// all before `agents::load`: the tracker never takes a
/// pane this worker holds for another control plane, even before the
/// control plane installs the worker.
pub fn boot_into(core: &mut crate::hub::Core, state_dir: &Path) -> Result<Worker> {
    let w = boot(state_dir)?;
    expose(core, &w);
    Ok(w)
}

/// The worker's partition, the hub's to read from now on (`Core::runs`).
pub fn expose(core: &mut crate::hub::Core, w: &Worker) {
    core.runs.partition = Some(w.partition.clone());
}

/// `worker::run_embedded`: supervised in `serve` once the hub is
/// shared. It reads the hub's mirror from now on, runs its recovery,
/// then sweeps: deadlines, the wrappers' liveness, and recovery again
/// whenever Rex's `instance_id` changes. Recovery never blocks new starts.
/// Beside it, isolated worktrees go as their attempts end.
pub async fn run_embedded(shared: crate::hub::Shared) {
    let Some(w) = installed() else { return };
    if let Some(l) = LATER.get() {
        l.set(Arc::new(observe::MirrorObserve(shared)));
    }
    // Stopped with the worker, even when its run unwinds.
    let _releases = AbortOnDrop(tokio::spawn(workspace::run(w.clone())));
    let _results = AbortOnDrop(tokio::spawn(results::run(w.clone())));
    let w_cp = w.clone();
    tokio::spawn(async move {
        if let Err(e) = checkpoint::recover_pending(&w_cp).await {
            say!("worker: recovering pending checkpoints: {e:#}");
        }
    });
    if w.settings.probe {
        let _ = w.path_env().await;
    }
    w.run().await;
}

/// A task aborted when this is dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
