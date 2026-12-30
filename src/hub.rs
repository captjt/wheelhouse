//! The hub's core: the store, the keys, the mirror of Rex, and the agents it
//! tracks, behind one lock. Every entry goes through `Core::append`, which
//! signs it as its actor, chains it, and folds it into the docket's state.

use anyhow::Result;
use serde_json::{Value, json};
use sha2::Digest;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::broadcast;

use crate::agents::Tracker;
use crate::mirror::Mirror;
use crate::record::entry::Actor;
use crate::record::{Entry, Envelope, Keyring, Stored, verify};
use crate::store::{Store, Tx};

pub struct Core {
    pub store: Store,
    pub keys: Keyring,
    pub mirror: Mirror,
    pub agents: Tracker,
    pub events: broadcast::Sender<Value>,
    pub owner: String,
    /// Who this hub is in the fleet: its node id and docket prefix
    /// (`identity::resolve`, at start). Fixed while it runs.
    pub fleet: crate::identity::Identity,
    /// The prefix settings saved since it started name, when it isn't the
    /// one it runs under (`identity::held`): until it starts again under it,
    /// this hub opens no docket.
    pub fleet_held: Option<String>,
    /// The Mac's Tailscale user: the only one the tailnet listener answers.
    pub tailnet_owner: Option<String>,
    pub tailnet_host: Option<String>,
    pub started: std::time::Instant,
    /// Whether a Linear key is set up (checked at start and every few minutes).
    pub linear_ready: bool,
    /// Agents starting on each docket: admitted, their panes not on the
    /// record yet (`start::start`).
    ///
    /// Lock order: the hub lock first, then this one's, never the reverse.
    pub starting: crate::start::Starting,
    /// Fleet v2's dispatcher, for this boot: its embedded worker, its wakes
    /// and the runs callers wait on (`control::dispatch`).
    pub runs: crate::control::dispatch::Runs,
    /// The worker transport's memory: requests seen,
    /// waiting exchanges, events held past a hole, when each worker last
    /// exchanged. Cloned out and used off the hub lock.
    pub workers: crate::control::worker_api::Links,
    /// Transient in-memory broker for `"interactive.v1"` worker RPCs.
    pub rpc: crate::control::rpc::RpcHub,
    /// In-memory broker for `"terminal.v1"` worker-initiated live terminal WebSockets.
    pub terminal_streams: crate::control::terminal::TerminalStreams,
    /// Remote bindings' views, fed by their workers' events
    /// (`control::live`); a remote block never enters `agents.by_block`.
    pub live: crate::control::live::Bindings,
    /// The clock Fleet v2's timers read: the
    /// system's in `serve`, a `FakeClock` in a test or the simulator.
    pub clock: Arc<dyn crate::clock::Clock>,
    /// Previews up now, by their tailnet port.
    pub previews: std::collections::BTreeMap<u16, crate::preview::Live>,
    /// The Review protocol's live state.
    pub review: crate::review::Hub,
    /// Build's live state.
    pub build: crate::build::Hub,
    /// Something live changed since the last `live` event went out: events
    /// go out at most a few times a second (`run_live`), not once per change.
    pub live_dirty: Arc<std::sync::atomic::AtomicBool>,
    /// Dockets whose live state changed without a global live sweep:
    /// emitted as `{"type": "live", "dockets": [...]}` when `live_dirty` isn't set.
    pub live_dockets: Arc<Mutex<BTreeSet<String>>>,
    /// Monotonic settings version (starts at 1, bumped on every settings change).
    pub settings_version: u64,
    /// Serializes settings file/doc writes and watcher polls off the main `Core`
    /// mutex so racing compare-and-set saves never interleave or hold the hub
    /// lock across I/O.
    ///
    /// Lock order: always acquire `settings_lock` first, then `Shared::lock()`
    /// (the hub lock), never the reverse. `watch::run` follows the same order.
    pub settings_lock: Arc<Mutex<crate::watch::State>>,
    /// What `/api/state` last sent, part by part (`crate::listing`).
    ///
    /// Lock order: `listing` first, then the hub lock, never the reverse.
    pub listing: Arc<Mutex<crate::listing::Listing>>,
    settings_last_sent: Option<std::time::Instant>,
    settings_pending: BTreeSet<String>,
    settings_pending_broken: Option<Value>,
    /// Wheelhouse.app windows following the events: while one is, the app
    /// posts the Mac's notifications (with their actions), not the hub.
    pub mac_apps: Arc<std::sync::atomic::AtomicUsize>,
    /// Each docket's last quick check, by its head: a record that hasn't
    /// moved isn't checked again.
    verified: std::collections::HashMap<String, (String, verify::Report)>,
    /// The workspace this hub is a member of, if any (docs/teams.md).
    pub team: Option<crate::team::member::Team>,
    /// Woken when the set of Rex hosts this hub should follow or ignore
    /// changes (worker enrollment or worker revocation).
    pub rex_hosts_changed: Arc<tokio::sync::Notify>,
    /// Where images are written out for agents to open (`crate::images`).
    pub images_dir: std::path::PathBuf,
    /// A test core's own images folder, removed when the core is dropped.
    #[cfg(test)]
    pub test_dir: Option<TestDir>,
}

/// A folder (or a file) a test made, removed when it's dropped, so a test
/// run leaves nothing in the temp folder.
#[cfg(test)]
pub struct TestDir(pub std::path::PathBuf);

#[cfg(test)]
impl std::ops::Deref for TestDir {
    type Target = std::path::Path;
    fn deref(&self) -> &std::path::Path {
        &self.0
    }
}

#[cfg(test)]
impl Drop for TestDir {
    fn drop(&mut self) {
        if self.0.is_dir() {
            let _ = std::fs::remove_dir_all(&self.0);
        } else {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

#[derive(Clone)]
pub struct Shared {
    core: Arc<Mutex<Core>>,
    /// Run admission's token buckets: behind their
    /// own leaf lock, never taken under the hub lock.
    admission: Arc<crate::control::admission::Admission>,
    /// Live host & owner-token policy (`hub.allowed_hosts`, `hub.require_owner_token`),
    /// kept behind its own leaf RwLock so HTTP middleware never takes the hub lock.
    auth_cfg: Arc<std::sync::RwLock<crate::control::auth::HubAuthConfig>>,
}

impl Shared {
    pub fn new(core: Core) -> Self {
        let admission = Arc::new(crate::control::admission::Admission::new(core.clock.clone()));
        let auth_cfg = Arc::new(std::sync::RwLock::new(crate::control::auth::HubAuthConfig::load_disk()));
        Shared { core: Arc::new(Mutex::new(core)), admission, auth_cfg }
    }

    /// Run admission's limits and buckets, taken without the hub lock.
    pub fn admission(&self) -> &crate::control::admission::Admission {
        &self.admission
    }

    /// Effective host & owner-token auth policy (combining cached `settings.json`
    /// with any `WH_ALLOWED_HOSTS` / `WH_REQUIRE_OWNER_TOKEN` env overrides).
    pub fn auth_cfg(&self) -> crate::control::auth::HubAuthConfig {
        self.auth_cfg.read().unwrap_or_else(|e| e.into_inner()).effective()
    }

    /// Refresh cached host & owner-token auth policy from parsed `settings.json`.
    pub fn reload_auth_cfg(&self, settings: &Value) {
        let next = crate::control::auth::HubAuthConfig::from_settings(settings);
        *self.auth_cfg.write().unwrap_or_else(|e| e.into_inner()) = next;
    }

    /// Set host & owner-token auth policy explicitly (tests).
    #[cfg(test)]
    pub fn set_auth_cfg(&self, cfg: crate::control::auth::HubAuthConfig) {
        *self.auth_cfg.write().unwrap_or_else(|e| e.into_inner()) = cfg;
    }

    /// The hub, to itself. Everything waits while it's held (an agent's
    /// hook, an approval, every app's refresh), so a hold or a wait longer
    /// than `slow_lock()` is logged with where it was taken.
    #[track_caller]
    pub fn lock(&self) -> CoreGuard<'_> {
        let at = std::panic::Location::caller();
        let asked = std::time::Instant::now();
        let guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
        let waited = asked.elapsed();
        if waited >= slow_lock() {
            say!("waited {} ms for the hub's lock at {at}", waited.as_millis());
        }
        CoreGuard { guard, at, since: std::time::Instant::now() }
    }
}

/// A hold of the hub's lock this long, or a wait for it, is logged: 250 ms,
/// or `WH_SLOW_LOCK_MS` (read once) to measure shorter holds on a test hub.
fn slow_lock() -> std::time::Duration {
    static AT: std::sync::OnceLock<std::time::Duration> = std::sync::OnceLock::new();
    *AT.get_or_init(|| {
        let ms = std::env::var("WH_SLOW_LOCK_MS").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(250);
        std::time::Duration::from_millis(ms.max(1))
    })
}
/// Minimum interval between broadcast `settings` events (debouncing bursts).
const SETTINGS_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(200);

/// The hub, held (`Shared::lock`).
pub struct CoreGuard<'a> {
    guard: MutexGuard<'a, Core>,
    at: &'static std::panic::Location<'static>,
    since: std::time::Instant,
}

impl std::ops::Deref for CoreGuard<'_> {
    type Target = Core;
    fn deref(&self) -> &Core {
        &self.guard
    }
}

impl std::ops::DerefMut for CoreGuard<'_> {
    fn deref_mut(&mut self) -> &mut Core {
        &mut self.guard
    }
}

impl Drop for CoreGuard<'_> {
    fn drop(&mut self) {
        let held = self.since.elapsed();
        if held >= slow_lock() {
            say!("held the hub's lock {:.1} ms, taken at {}", held.as_secs_f64() * 1e3, self.at);
        }
    }
}

/// Who an entry is from. The hub works out the actor and the key.
#[derive(Clone, Debug)]
pub enum Who {
    /// What the hub saw.
    Hub,
    /// You.
    Owner,
    /// An agent, speaking through `wh` from its pane.
    Agent { app: String, block: String, session: Option<String> },
}

impl Core {
    #[cfg(test)]
    pub fn new(store: Store, keys: Keyring, owner: &str) -> Result<Self> {
        Self::new_as(store, keys, owner, crate::identity::Identity::default())
    }

    /// A hub under a fleet identity `identity::resolve` gave it from its
    /// settings and this store. A node id is kept in the store the first
    /// time, so a later start under another one is refused.
    pub fn new_as(store: Store, keys: Keyring, owner: &str, fleet: crate::identity::Identity) -> Result<Self> {
        let (events, _) = broadcast::channel(256);
        // One clock for every Fleet v2 timer: the links read it too.
        let clock: Arc<dyn crate::clock::Clock> = Arc::new(crate::clock::SystemClock);
        let rex_hosts_changed = Arc::new(tokio::sync::Notify::new());
        let mut core = Core {
            store,
            keys,
            mirror: Mirror::default(),
            agents: Tracker::default(),
            events,
            owner: owner.to_string(),
            fleet,
            fleet_held: None,
            tailnet_owner: None,
            tailnet_host: None,
            started: std::time::Instant::now(),
            linear_ready: false,
            starting: Default::default(),
            runs: Default::default(),
            workers: crate::control::worker_api::Links::with_clock(clock.clone()),
            rpc: Default::default(),
            terminal_streams: Default::default(),
            live: Default::default(),
            clock,
            previews: Default::default(),
            review: Default::default(),
            build: Default::default(),
            live_dirty: Default::default(),
            live_dockets: Default::default(),
            settings_version: 1,
            settings_lock: Arc::new(Mutex::new(crate::watch::State::default())),
            listing: Default::default(),
            settings_last_sent: None,
            settings_pending: BTreeSet::new(),
            settings_pending_broken: None,
            mac_apps: Default::default(),
            verified: Default::default(),
            team: None,
            rex_hosts_changed,
            images_dir: crate::paths::state_dir().join("images"),
            #[cfg(test)]
            test_dir: None,
        };
        for name in ["owner", "hub"] {
            core.keys.get_or_create(name)?;
        }
        let at = crate::time::now_ms();
        let known: Vec<(String, String, Option<String>)> = core.keys.iter().map(|k| (k.keyid(), k.name.clone(), k.pubkey_base64())).collect();
        for (id, name, pubkey) in known {
            core.store.put_key_with_pub(&id, &name, pubkey.as_deref(), &at)?;
        }
        core.refold()?;
        crate::memory::rebuild_if_stale(&mut core.store);
        crate::team::member::load(&mut core)?;
        // Its workspace's handles are known once it's loaded: a node id that's
        // one is refused before the store keeps it. Once kept, a teammate who
        // joins later with that handle doesn't stop it: what's whose goes by
        // docket shape, never by handle.
        if let Some(node) = core.fleet.node().map(str::to_string)
            && core.store.fleet_node()?.is_none()
        {
            let recorded = core.fleet_recorded()?;
            anyhow::ensure!(
                !recorded.handles.contains(&node),
                "fleet.node is {node}, a member's handle in this hub's Teams workspace: a node id can't be one, or its agents would read as that teammate's"
            );
        }
        let fleet = core.fleet.clone();
        if core.store.record_fleet(&fleet)? {
            core.refold_all()?;
        }
        Ok(core)
    }

    /// What this hub's store says about whose it is, with its Teams
    /// roster's handles (`identity::resolve`).
    pub fn fleet_recorded(&self) -> Result<crate::identity::Recorded> {
        let handles = self.team.iter().flat_map(|t| t.roster.members.keys().cloned()).collect::<Vec<_>>();
        Ok(self.store.fleet_recorded()?.with_handles(handles))
    }

    /// Fold every docket again when the fold has changed since its states
    /// were saved: they're a copy of what the entries say, kept for speed.
    ///
    /// Each state says which fold made it, so one saved by an older build (a
    /// branch run against the same store) is folded again too. A docket
    /// whose entries don't read keeps its saved state and is named in the
    /// log: it doesn't stop the hub (`wh verify` shows what's wrong).
    fn refold(&mut self) -> Result<()> {
        use crate::record::fold::VERSION;
        // Stale states, and dockets with entries but no state at all.
        let fresh: std::collections::HashSet<String> = self.store.states()?.into_iter().filter(|s| s.fold == VERSION).map(|s| s.id.clone()).collect();
        // The fleet log is folded as a roster (`link::load`), never a docket;
        // a state one made before is dropped.
        self.store.drop_state(crate::record::fleet_log::LOG)?;
        let stale: Vec<String> = self.store.docket_ids()?.into_iter().filter(|id| !fresh.contains(id) && id != crate::record::fleet_log::LOG).collect();
        self.refold_these(&stale)
    }

    /// Fold every docket again: its entries' strand changed name.
    fn refold_all(&mut self) -> Result<()> {
        let all: Vec<String> = self.store.docket_ids()?.into_iter().filter(|id| id != crate::record::fleet_log::LOG).collect();
        self.refold_these(&all)
    }

    fn refold_these(&mut self, stale: &[String]) -> Result<()> {
        use crate::record::fold::VERSION;
        let (mut done, mut bad) = (0, Vec::new());
        for id in stale {
            let folded = self.store.fold(id);
            match folded {
                Ok(st) => {
                    self.store.put_state(&st)?;
                    done += 1;
                }
                Err(e) => {
                    say!("{id}: not folded again: {e:#}");
                    bad.push(id.clone());
                }
            }
        }
        if done > 0 {
            say!("folded {done} dockets again for fold v{VERSION}");
        }
        if !bad.is_empty() {
            say!("{} dockets kept their saved state ({}): run wh verify", bad.len(), bad.join(", "));
        }
        Ok(())
    }

    fn actor(&self, who: &Who) -> (Actor, String) {
        actor_of(&self.fleet, &self.owner, who)
    }

    /// Sign, chain, store and fold one entry.
    pub fn append(&mut self, docket: &str, kind: &str, who: &Who, body: Option<String>, data: Value) -> Result<Stored> {
        self.append_with(docket, kind, who, body, data, Vec::new())
    }

    /// `append`, naming files (`sha256:<hex>`, already in the blob store).
    pub fn append_with(&mut self, docket: &str, kind: &str, who: &Who, body: Option<String>, data: Value, blobs: Vec<String>) -> Result<Stored> {
        self.append_entry(docket, kind, who, body, data, blobs, None)
    }

    /// Whether this hub may write `docket`: its own dockets or a followed
    /// shared docket, never the historical fleet log `F-0` or a historical
    /// read-only docket numbered under another prefix.
    pub fn writable(&self, docket: &str) -> bool {
        self.unwritable(docket).is_none()
    }

    /// Why this hub can't write `docket` now, as `append` would refuse it,
    /// or None: checked before anything is done for it that `append` can't
    /// take back (an agent started on it, say). A shared docket is written
    /// through its workspace, unless this hub stopped following it; any
    /// other only if it is one of this hub's own dockets.
    pub fn unwritable(&self, docket: &str) -> Option<String> {
        let docket = self.team.as_ref().and_then(|t| t.aliases.get(docket)).map_or(docket, String::as_str);
        if let Some(t) = self.team.as_ref().filter(|t| t.shares(docket)) {
            return t.halted.get(docket).map(|why| format!("{docket} isn't followed: {why}"));
        }
        if docket == crate::record::fleet_log::LOG {
            return Some(format!("{docket} is the fleet's log, not a docket to work on"));
        }
        (!self.fleet.owns(docket)).then(|| format!("{docket} isn't one of this hub's dockets"))
    }

    pub fn append_replacing(&mut self, docket: &str, kind: &str, who: &Who, body: Option<String>, data: Value, replaces: Option<String>) -> Result<Stored> {
        self.append_entry(docket, kind, who, body, data, Vec::new(), replaces)
    }

    #[allow(clippy::too_many_arguments)]
    fn append_entry(&mut self, docket: &str, kind: &str, who: &Who, body: Option<String>, data: Value, blobs: Vec<String>, replaces: Option<String>) -> Result<Stored> {
        // A shared docket's entries are ordered by its workspace: signed
        // here, sent from the outbox. Nothing else but this hub's own
        // dockets (its prefix's: `D-`, `S-`) is ever written here.
        // A local docket that was shared: what's written on it now goes on
        // the shared one.
        let docket = match self.team.as_ref().and_then(|t| t.aliases.get(docket)) {
            Some(to) => &to.clone(),
            None => docket,
        };
        if self.team.as_ref().is_some_and(|t| t.shares(docket)) {
            anyhow::ensure!(replaces.is_none(), "a shared docket's entries don't replace others yet");
            return crate::team::member::append(self, docket, kind, who, body, data, blobs);
        }
        anyhow::ensure!(self.fleet.owns(docket), "{docket} isn't one of this hub's dockets");
        let (stored, _) = self.commit(std::slice::from_ref(who), |tx, s| {
            let staged = s.sign_entry(tx, docket, kind, who, body, data, blobs, replaces)?;
            tx.append_staged(&staged)
        })?;
        Ok(stored)
    }

    /// Several entries and other writes in one commit. First, outside any
    /// transaction, each signer in `as_` gets its key, in the order `append`
    /// has always made one: the keyring, then the store's `keys`. Then `f`
    /// gets the store's transaction and a signer. Once it commits, each entry
    /// it stored is folded into memory and announced, as `append` does.
    pub fn commit<R>(&mut self, as_: &[Who], f: impl FnOnce(&mut Tx<'_>, &mut Signer<'_>) -> Result<R>) -> Result<(R, Vec<Staged>)> {
        let mut prepared = BTreeSet::new();
        for who in as_ {
            let (_, name) = self.actor(who);
            if prepared.contains(&name) {
                continue;
            }
            self.ready_key(&name)?;
            prepared.insert(name);
        }
        // The control key, made at start: ready if the keyring has it.
        if self.keys.iter().any(|k| k.name == CONTROL_KEY) {
            prepared.insert(CONTROL_KEY.to_string());
        }
        let Core { store, keys, fleet, fleet_held, owner, team, .. } = self;
        let mut signer = Signer { keys, fleet, fleet_held, owner, team: team.as_ref(), prepared, staged: Vec::new() };
        let out = store.write(|tx| {
            let r = f(tx, &mut signer)?;
            let staged_entries = tx.take_staged();
            // Every staged `set` closing (`done`) or dropping (`dropped`)
            // a docket — whether from `append_entry`, A19's `status_on_release`,
            // `start.rs`, or anywhere else — releases idle sandboxes for that docket.
            let mut release_providers = Vec::new();
            for (st, e) in &staged_entries {
                if e.kind == "set" && matches!(e.data.get("status").and_then(|v| v.as_str()), Some("done" | "dropped")) {
                    for p in crate::control::providers::release_docket_sandboxes(tx.conn(), &st.docket, &crate::time::now_ms())? {
                        if !release_providers.contains(&p) {
                            release_providers.push(p);
                        }
                    }
                }
            }
            Ok((r, staged_entries, release_providers))
        });
        let Signer { staged, .. } = signer;
        let (r, stored, release_providers) = out?;
        if !release_providers.is_empty() {
            self.runs.outbox.notify_waiters();
            for p in release_providers {
                self.workers.poke(&crate::control::store::provider_principal(p));
            }
        }
        let mut staged = staged;
        for (st, e) in stored {
            if let Some(slot) = staged.iter_mut().find(|x| x.stored.is_none() && x.envelope == st.envelope) {
                slot.stored = Some(st.clone());
            }
            crate::memory::after_append(&mut self.store, &st, &e);
            let _ = self.events.send(json!({ "type": "docket", "docket": st.docket }));
        }
        Ok((r, staged))
    }

    /// A key made ready to sign with, outside any transaction: in the
    /// keyring (made the first time) and named in the store's `keys`.
    fn ready_key(&mut self, name: &str) -> Result<()> {
        self.ready_key_with_alg(name, crate::crypto::Algorithm::MlDsa65)
    }

    fn ready_key_with_alg(&mut self, name: &str, alg: crate::crypto::Algorithm) -> Result<()> {
        let (keyid, pubkey, new) = {
            let (key, new) = self.keys.get_or_create_with_alg(name, alg)?;
            (key.keyid(), key.pubkey_base64(), new)
        };
        if new {
            self.store.put_key_with_pub(&keyid, name, pubkey.as_deref(), &crate::time::now_ms())?;
        }
        Ok(())
    }

    /// Make the hub's `exec-control` key ready, the
    /// way `commit` makes a signer's: before any transaction, never under
    /// one. It signs Fleet v2's control messages and a basic attempt's
    /// receipts, never a record entry. Once made, every `commit` finds it
    /// ready (`Signer::sign_control`).
    ///
    /// Defaults to FIPS 204 ML-DSA-65 for new control planes while preserving
    /// any existing Ed25519 `exec-control.seed` until `wh control rotate-key`.
    pub fn ready_control_key(&mut self) -> Result<()> {
        self.ready_key(CONTROL_KEY)
    }

    /// Rotate active local record keys (`owner`, `hub`, `agent-*`) to fresh
    /// **ML-DSA-65** keys atomically (`0600`), recording new `(keyid, name, pubkey)`
    /// rows in SQLite `keys` while preserving all historical key rows so every
    /// prior entry continues verifying. Excludes `exec-control` until S-173.
    pub fn rotate_local_keys(&mut self, targets: &[String]) -> Result<Vec<RotatedKey>> {
        let mut names: BTreeSet<String> = BTreeSet::new();
        for raw in targets {
            let t = raw.trim();
            match t {
                "all" => {
                    names.insert("owner".into());
                    names.insert("hub".into());
                    for k in self.keys.iter() {
                        if k.name.starts_with("agent-") {
                            names.insert(k.name.clone());
                        }
                    }
                }
                "owner" | "hub" => {
                    names.insert(t.into());
                }
                "agents" => {
                    for k in self.keys.iter() {
                        if k.name.starts_with("agent-") {
                            names.insert(k.name.clone());
                        }
                    }
                }
                CONTROL_KEY => {
                    anyhow::bail!("rotating {CONTROL_KEY} uses Fleet v2 dual-signed rollover: run `wh control rotate-key` (rotate owner, hub, agents, or --all here)");
                }
                other if other.starts_with("agent-") && self.keys.get(other).is_some() => {
                    names.insert(other.into());
                }
                other => {
                    anyhow::bail!("unknown key target {other:?}; use --all, owner, hub, or agents");
                }
            }
        }
        anyhow::ensure!(!names.is_empty(), "no matching local keys to rotate");
        let at = crate::time::now_ms();
        let mut rotated = Vec::new();
        for name in names {
            let (old_keyid, new_key) = self.keys.rotate(&name, crate::crypto::Algorithm::MlDsa65)?;
            let new_keyid = new_key.keyid();
            self.store.put_key_with_pub(&new_keyid, &name, new_key.pubkey_base64().as_deref(), &at)?;
            rotated.push(RotatedKey { name, old_keyid, new_keyid, algorithm: new_key.algorithm().as_str().to_string() });
        }
        self.verified.clear();
        Ok(rotated)
    }

    /// Open a new docket with its first entry.
    pub fn open(&mut self, who: &Who, title: &str, data: Value) -> Result<String> {
        if let Some(p) = &self.fleet_held {
            anyhow::bail!("this hub numbers dockets under {}-, but its settings now say {p}-: it opens no docket until it starts again (wh down && wh up)", self.fleet.prefix());
        }
        let (id, _) = self.store.next_docket(&self.fleet)?;
        self.append(&id, "open", who, Some(title.to_string()), data)?;
        Ok(id)
    }

    /// Something live changed (an agent's state), not the record. The
    /// `live` event goes out with the next beat of `run_live`.
    pub fn live_changed(&self) {
        self.live_dirty.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Something live changed only on `dockets`. When no global
    /// `live_changed()` also fired before the next beat, `run_live` sends
    /// `{"type": "live", "dockets": [...]}` so other dockets don't refetch.
    pub fn live_changed_for(&self, dockets: &[String]) {
        if dockets.is_empty() {
            return;
        }
        let mut set = self.live_dockets.lock().unwrap_or_else(|e| e.into_inner());
        for d in dockets {
            if !d.is_empty() {
                set.insert(d.clone());
            }
        }
    }

    /// Take the pending `live` event payload, if any (tests).
    #[cfg(test)]
    pub(crate) fn take_live_event(&self) -> Option<Value> {
        take_live_payload(&self.live_dirty, &self.live_dockets)
    }

    /// Record a settings change from any source (API save, meta toggle, doc
    /// edit/reset, history restore, or file watcher), bumping `settings_version`
    /// and emitting a `settings` event (debounced to at most one every 200 ms).
    pub fn settings_changed(&mut self, changed: &[String]) -> u64 {
        self.settings_changed_with_broken(changed, None)
    }

    /// Like [`Core::settings_changed`], optionally carrying a `broken` parse
    /// error payload when `settings.json` stays invalid across two polls.
    pub fn settings_changed_with_broken(&mut self, changed: &[String], broken: Option<Value>) -> u64 {
        self.settings_version += 1;
        if changed.iter().any(|k| !k.starts_with("doc:")) {
            self.recheck_fleet_settings();
        }
        for k in changed {
            self.settings_pending.insert(k.clone());
        }
        if broken.is_some() {
            self.settings_pending_broken = broken;
        } else if changed.iter().any(|k| k == "file:settings.json" || !k.starts_with("doc:")) {
            self.settings_pending_broken = None;
        }
        self.flush_settings_event();
        self.settings_version
    }

    /// Settings saved (by Settings, a restore, or by hand) that would have
    /// this hub number under another prefix hold it from opening a docket
    /// until it starts again; ones it can't read leave it as it was.
    fn recheck_fleet_settings(&mut self) {
        let Ok(v) = crate::settings::load_checked() else {
            return;
        };
        let Ok(saved) = crate::identity::Settings::from_json(&v) else {
            return;
        };
        let held = crate::identity::held(&self.fleet, &saved);
        if held != self.fleet_held {
            match &held {
                Some(p) => say!("fleet: settings now say dockets {p}-; this hub opens none until it starts again"),
                None => say!("fleet: settings say dockets {}- again", self.fleet.prefix()),
            }
            self.fleet_held = held;
        }
    }

    /// Send any queued `settings` event once the 200 ms debounce window has passed.
    pub fn flush_settings_event(&mut self) {
        if self.settings_pending.is_empty() {
            return;
        }
        let now = std::time::Instant::now();
        if self.settings_last_sent.is_some_and(|t| now.duration_since(t) < SETTINGS_DEBOUNCE) {
            return;
        }
        let list: Vec<String> = std::mem::take(&mut self.settings_pending).into_iter().collect();
        let mut ev = json!({
            "type": "settings",
            "version": self.settings_version,
            "changed": list,
        });
        if let Some(b) = self.settings_pending_broken.take() {
            ev["broken"] = b;
        }
        let _ = self.events.send(ev);
        self.settings_last_sent = Some(now);
    }

    /// Check a docket's record, and that every file it names is kept. A
    /// record whose head hasn't moved since its last check isn't read again.
    pub fn verify(&mut self, docket: &str) -> Result<verify::Report> {
        let head = self.store.state(docket)?.map(|s| s.head);
        if let (Some(h), Some((seen, r))) = (&head, self.verified.get(docket))
            && h == seen
        {
            return Ok(r.clone());
        }
        let r = self.check(docket, false)?;
        if let Some(h) = head {
            self.verified.insert(docket.to_string(), (h, r.clone()));
        }
        Ok(r)
    }

    /// `verify`, and every file's bytes against the hash the record names.
    pub fn verify_full(&self, docket: &str) -> Result<verify::Report> {
        self.check(docket, true)
    }

    /// Fold the historical fleet log (`F-0`) read-only when present so
    /// `wh verify` checks historical paired-hub dockets and `pen` entries.
    fn historical_roster(&self) -> Option<crate::record::fleet_log::Roster> {
        let entries = self.store.entries(crate::record::fleet_log::LOG).ok()?;
        if entries.is_empty() {
            return None;
        }
        crate::record::fleet_log::Roster::fold(&entries).ok()
    }

    fn check(&self, docket: &str, hash: bool) -> Result<verify::Report> {
        let entries = self.store.entries(docket)?;
        let roster = if docket == crate::record::fleet_log::LOG || !crate::identity::is_fleet(docket) { None } else { self.historical_roster() };
        let mut r = match &self.team {
            // A shared docket checks with the keys its workspace's member
            // log names, and every entry against the rules, again.
            Some(t) if t.owns_id(docket) => crate::team::member::verify(t, docket, &entries),
            // A historical fleet log checks against its own rules, from entry 1.
            _ if docket == crate::record::fleet_log::LOG => {
                let root = entries.first().and_then(|s| s.entry().ok()).and_then(|e| e.data["root"].as_str().map(str::to_string)).unwrap_or_default();
                let mut r = verify::verify(docket, &entries, |k| !root.is_empty() && k == root);
                if let Err(e) = crate::record::fleet_log::Roster::fold(&entries) {
                    r.problems.push(format!("{e:#}"));
                }
                r.ok = r.problems.is_empty();
                r
            }
            // A historical fleet docket checks with the keys the fleet log names
            // (this hub's own also with every key it has held), and verifies
            // historical pen entries against the roster. Historical dockets
            // copied from another Mac don't require local blob copies.
            _ if crate::identity::is_fleet(docket) && roster.as_ref().is_some_and(|r| r.home_of(docket).is_some()) => {
                let r = roster.as_ref().expect("checked");
                let home = r.home_of(docket).map(|n| n.node.clone()).unwrap_or_default();
                let me = self.fleet.node().map(str::to_string);
                let local_pks = self.store.pubkey_map()?;
                let key_of = |k: &str, node: &str| r.keys.get(k).is_some_and(|x| x.node == node) || (me.as_deref() == Some(node) && local_pks.contains_key(k));
                let mut rep = verify::verify_with(docket, &entries, |k| {
                    local_pks.get(k).cloned().or_else(|| r.keys.contains_key(k).then(|| crate::crypto::PublicKey::from_ed25519_keyid(k)).flatten())
                });
                rep.problems.extend(verify::pen(&entries, &home, key_of, |n| r.nodes.contains_key(n), |n| r.nodes.get(n).and_then(|x| x.revoked_at.clone())));
                rep.ok = rep.problems.is_empty();
                if me.as_deref() != Some(home.as_str()) {
                    return Ok(rep);
                }
                rep
            }
            _ => {
                let local_pks = self.store.pubkey_map()?;
                verify::verify_with(docket, &entries, |k| local_pks.get(k).cloned())
            }
        };
        for s in &entries {
            let Ok(e) = s.entry() else { continue };
            for b in &e.blobs {
                let hex = b.strip_prefix("sha256:").unwrap_or(b);
                let problem = if hash {
                    match self.store.blob(hex)? {
                        None => Some("is missing"),
                        Some(bytes) if crate::record::hex::encode(&sha2::Sha256::digest(&bytes)) != hex => Some("doesn't match its hash: it was changed"),
                        Some(_) => None,
                    }
                } else {
                    (!self.store.has_blob(hex)?).then_some("is missing")
                };
                if let Some(p) = problem {
                    r.problems.push(format!("#{}: its file {} {p}", s.seq, &b[..b.len().min(19)]));
                }
            }
        }
        r.ok = r.problems.is_empty();
        Ok(r)
    }

    /// Fold every docket again from its entries, and say which saved states
    /// didn't match (none should).
    #[cfg(test)]
    pub fn rebuild_check(&self) -> Result<Vec<String>> {
        let mut differ = Vec::new();
        for id in self.store.docket_ids()? {
            let entries = self.store.entries(&id)?;
            let parsed: Vec<Entry> = entries.iter().map(|s| s.entry()).collect::<Result<_>>()?;
            let st = crate::record::fold::fold(&id, entries.iter().zip(&parsed).map(|(s, e)| (s.node.as_str(), s.seq, s.chain.as_str(), e)));
            if Some(st) != self.store.state(&id)? {
                differ.push(id);
            }
        }
        Ok(differ)
    }
}

/// Send the `live` event when something live changed: at most every 300 ms,
/// however many changes come in between, so a busy Rex doesn't make every
/// app refetch on every keystroke.
fn take_live_payload(dirty: &std::sync::atomic::AtomicBool, dockets: &Mutex<BTreeSet<String>>) -> Option<Value> {
    let global = dirty.swap(false, std::sync::atomic::Ordering::Relaxed);
    let mut set = dockets.lock().unwrap_or_else(|e| e.into_inner());
    let list: Vec<String> = if set.is_empty() { Vec::new() } else { std::mem::take(&mut *set).into_iter().collect() };
    drop(set);
    if global {
        Some(json!({ "type": "live" }))
    } else if !list.is_empty() {
        Some(json!({ "type": "live", "dockets": list }))
    } else {
        None
    }
}

pub async fn run_live(shared: Shared) {
    let (dirty, dockets, events) = {
        let core = shared.lock();
        (core.live_dirty.clone(), core.live_dockets.clone(), core.events.clone())
    };
    let mut beat = tokio::time::interval(std::time::Duration::from_millis(300));
    loop {
        beat.tick().await;
        if let Some(ev) = take_live_payload(&dirty, &dockets) {
            let _ = events.send(ev);
        }
    }
}

/// One local key rotated by `wh keys rotate`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct RotatedKey {
    pub name: String,
    pub old_keyid: Option<String>,
    pub new_keyid: String,
    pub algorithm: String,
}

/// The control plane's key in the hub keyring: it
/// signs Welcome and enrollment replies, and a basic attempt's receipts.
pub const CONTROL_KEY: &str = "exec-control";

/// The actor an entry is signed as, and the name of the key that signs it.
fn actor_of(fleet: &crate::identity::Identity, owner: &str, who: &Who) -> (Actor, String) {
    match who {
        Who::Hub => (Actor::new("hub", &fleet.hub_actor()), "hub".into()),
        Who::Owner => (Actor::new("person", owner), "owner".into()),
        // The key keeps its file's name (`agent-claude-code@local`) on
        // every node: a key's name is this Mac's label for it, never
        // checked against the actor, so no key is renamed or replaced
        // when the hub takes a node id (docs/fleet.md).
        Who::Agent { app, block, session } => {
            (Actor::new("agent", &fleet.agent_actor(app)).with("block", block.as_str()).with("session", session.clone()), format!("agent-{app}@local"))
        }
    }
}

/// Why this hub can't write a docket now (`Signer::writable`, `sign`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unwritable {
    /// A shared docket: its entries go through its workspace's outbox,
    /// never a `Core::commit`.
    Shared { docket: String },
    /// The historical fleet log, not a docket to work on.
    FleetLog,
    /// Not one of this hub's own dockets.
    NotOurs { docket: String },
}

impl std::fmt::Display for Unwritable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unwritable::Shared { docket } => write!(f, "{docket} is shared through a Teams workspace: its entries go through the workspace"),
            Unwritable::FleetLog => write!(f, "{} is the fleet's log, not a docket to work on", crate::record::fleet_log::LOG),
            Unwritable::NotOurs { docket } => write!(f, "{docket} isn't one of this hub's dockets"),
        }
    }
}

impl std::error::Error for Unwritable {}

/// An entry signed for a docket and not stored yet (`Signer::sign`), then
/// stored by `Tx::append_staged`. `stored` is filled in once its commit
/// went through (`Core::commit`).
#[derive(Clone, Debug)]
pub struct Staged {
    pub docket: String,
    pub kind: String,
    pub at: String,
    pub keyid: String,
    pub envelope: String,
    pub entry: Entry,
    pub stored: Option<Stored>,
}

/// What `append` checks and signs, without storing: everything it
/// reads besides the store, borrowed from `Core` beside the store's
/// transaction (`Core::commit`).
pub struct Signer<'a> {
    keys: &'a mut Keyring,
    fleet: &'a crate::identity::Identity,
    fleet_held: &'a Option<String>,
    owner: &'a str,
    team: Option<&'a crate::team::member::Team>,
    /// The keys `commit` made ready: the only ones this signer signs with.
    prepared: BTreeSet<String>,
    /// What it signed, in order.
    staged: Vec<Staged>,
}

impl Signer<'_> {
    /// `append`'s checks, then the signature: the entry, signed as `who`,
    /// for `tx.append_staged`. A shared docket or one that isn't this hub's
    /// is refused here, before anything is stored. A docket `next_docket`
    /// just made is this hub's own and passes. Never makes a key: one
    /// `commit` didn't make ready is an error.
    #[allow(clippy::too_many_arguments)]
    pub fn sign(&mut self, tx: &Tx<'_>, docket: &str, kind: &str, who: &Who, body: Option<String>, data: Value, blobs: Vec<String>) -> Result<Staged> {
        self.sign_entry(tx, docket, kind, who, body, data, blobs, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn sign_entry(
        &mut self,
        _tx: &Tx<'_>,
        docket: &str,
        kind: &str,
        who: &Who,
        body: Option<String>,
        data: Value,
        blobs: Vec<String>,
        replaces: Option<String>,
    ) -> Result<Staged> {
        let docket = self.alias(docket);
        if self.team.is_some_and(|t| t.shares(&docket)) {
            return Err(Unwritable::Shared { docket }.into());
        }
        if docket == crate::record::fleet_log::LOG {
            return Err(Unwritable::FleetLog.into());
        }
        if !self.fleet.owns(&docket) {
            return Err(Unwritable::NotOurs { docket }.into());
        }
        let (actor, key_name) = actor_of(self.fleet, self.owner, who);
        anyhow::ensure!(self.prepared.contains(&key_name), "the key {key_name} wasn't made ready for this commit");
        let at = crate::time::now_ms();
        let mut e = Entry::new(&docket, kind, &at, actor);
        e.body = body;
        e.data = data;
        e.blobs = blobs;
        e.replaces = replaces;
        let (key, _) = self.keys.get_or_create(&key_name)?;
        let envelope = Envelope::sign(&e.to_bytes(), key).to_string_compact();
        let keyid = key.keyid();
        // What a peer, or a workspace, takes: a long text goes as a file.
        let max = crate::team::roster::MAX_ENVELOPE;
        anyhow::ensure!(envelope.len() <= max, "an entry of {} KB: at most {} KB. Attach a long text as a file", envelope.len() / 1024, max / 1024);
        let staged = Staged { docket, kind: kind.to_string(), at, keyid, envelope, entry: e, stored: None };
        self.staged.push(staged.clone());
        Ok(staged)
    }

    /// Accept's and A1's recheck: this hub writes `docket` now (its own,
    /// not a shared docket, not a shared docket's local alias, not `F-0`).
    pub fn writable(&self, _tx: &Tx<'_>, docket: &str) -> std::result::Result<(), Unwritable> {
        let docket = self.alias(docket);
        if self.team.is_some_and(|t| t.shares(&docket)) {
            return Err(Unwritable::Shared { docket });
        }
        if docket == crate::record::fleet_log::LOG {
            return Err(Unwritable::FleetLog);
        }
        if !self.fleet.owns(&docket) {
            return Err(Unwritable::NotOurs { docket });
        }
        Ok(())
    }

    /// A new docket's name, in this transaction: refused while this hub's
    /// settings name another prefix than the one it runs under, as
    /// `Core::open` is.
    pub fn next_docket(&self, tx: &mut Tx<'_>) -> Result<(String, i64)> {
        if let Some(p) = self.fleet_held {
            anyhow::bail!("this hub numbers dockets under {}-, but its settings now say {p}-: it opens no docket until it starts again (wh down && wh up)", self.fleet.prefix());
        }
        tx.next_docket(self.fleet)
    }

    /// Sign `payload` under `payload_type` with this hub's `exec-control`
    /// key: a basic attempt's `control_observed`
    /// receipt. Never a record entry. The key is made before any
    /// transaction (`Core::ready_control_key`); one that isn't ready is
    /// refused, never made here under the transaction.
    pub fn sign_control(&mut self, payload_type: &str, payload: &[u8]) -> Result<String> {
        anyhow::ensure!(self.prepared.contains(CONTROL_KEY), "the {CONTROL_KEY} key isn't ready: Core::ready_control_key makes it, outside a transaction");
        let (key, _) = self.keys.get_or_create(CONTROL_KEY)?;
        Ok(Envelope::sign_as(payload_type, payload, key).to_string_compact())
    }

    /// You, as the record names you (`Who::Owner`'s actor).
    pub fn owner(&self) -> &str {
        self.owner
    }

    /// The docket a shared docket's local alias stands for, or `docket`.
    fn alias(&self, docket: &str) -> String {
        self.team.and_then(|t| t.aliases.get(docket)).map_or(docket, String::as_str).to_string()
    }
}

#[cfg(test)]
pub fn test_core() -> Core {
    let mut core = Core::new(Store::in_memory().unwrap(), Keyring::in_memory(), "you").unwrap();
    // Never the real state's: each test core its own.
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    core.images_dir = std::env::temp_dir().join(format!("wh-test-images-{}-{n}", std::process::id()));
    // Gone with the core: a test run leaves no folders behind.
    core.test_dir = Some(TestDir(core.images_dir.clone()));
    core
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_state_an_older_build_saved_is_folded_again_and_a_bad_docket_doesnt_stop_the_hub() {
        let mut core = test_core();
        let a = core.open(&Who::Hub, "An agent's", json!({ "protocol": "agent", "agent": { "app": "claude-code", "host": "local", "block": "b1" } })).unwrap();
        let b = core.open(&Who::Owner, "Broken", json!({})).unwrap();
        // An older build saved a's state without what this fold adds.
        let mut old = core.store.state(&a).unwrap().unwrap();
        old.agents.clear();
        old.fold = 0;
        core.store.put_state(&old).unwrap();
        // b's entry no longer reads (and its state is stale too).
        let mut stale = core.store.state(&b).unwrap().unwrap();
        stale.fold = 0;
        core.store.put_state(&stale).unwrap();
        core.store.conn_for_tests().execute("UPDATE entries SET envelope = 'not an envelope' WHERE docket = ?1", [&b]).unwrap();

        core.refold().expect("a docket that doesn't read doesn't stop the hub");
        let st = core.store.state(&a).unwrap().unwrap();
        assert_eq!(st.agents.len(), 1, "folded again");
        assert_eq!(st.fold, crate::record::fold::VERSION);
        assert_eq!(core.store.state(&b).unwrap().unwrap().fold, 0, "kept its saved state");
        // Nothing stale left but the broken one: a second start folds only it.
        core.refold().unwrap();
        assert_eq!(core.store.state(&a).unwrap().unwrap(), st);

        // A stale state that gets another entry stays stale, so it's folded
        // at the next start; a docket with entries but no state gets one.
        let mut old = core.store.state(&a).unwrap().unwrap();
        old.agents.clear();
        old.fold = 0;
        core.store.put_state(&old).unwrap();
        core.append(&a, "note", &Who::Owner, Some("later".into()), json!({})).unwrap();
        assert_eq!(core.store.state(&a).unwrap().unwrap().fold, 0);
        core.store.conn_for_tests().execute("DELETE FROM dockets WHERE id = ?1", [&a]).unwrap();
        core.refold().unwrap();
        let st = core.store.state(&a).unwrap().expect("a state again");
        assert_eq!((st.fold, st.agents.len(), st.notes), (crate::record::fold::VERSION, 1, 1));
    }

    #[test]
    fn appended_entries_verify_and_fold() {
        let mut core = test_core();
        let id = core.open(&Who::Owner, "Retry failed webhooks", json!({})).unwrap();
        core.append(&id, "note", &Who::Owner, Some("cap it at 3".into()), Value::Null).unwrap();
        core.append(&id, "set", &Who::Owner, None, json!({ "status": "done" })).unwrap();
        let r = core.verify(&id).unwrap();
        assert!(r.ok, "{:?}", r.problems);
        let st = core.store.state(&id).unwrap().unwrap();
        assert_eq!(st.title, "Retry failed webhooks");
        assert_eq!(st.status, "done");
        assert_eq!(Some(st.head.clone()), r.head);
        assert!(core.rebuild_check().unwrap().is_empty());
    }

    #[test]
    fn each_actor_signs_with_its_own_key() {
        let mut core = test_core();
        let id = core.open(&Who::Hub, "Claude Code in ~/git/api", json!({ "protocol": "agent" })).unwrap();
        core.append(&id, "note", &Who::Owner, Some("fix the test".into()), json!({ "via": "prompt" })).unwrap();
        let agent = Who::Agent { app: "claude-code".into(), block: "block:1".into(), session: Some("s1".into()) };
        core.append(&id, "note", &agent, Some("done".into()), Value::Null).unwrap();
        let keys: Vec<Option<String>> = core.store.entries(&id).unwrap().iter().map(|s| s.keyid()).collect();
        assert_eq!(keys.len(), 3);
        assert!(keys[0] != keys[1] && keys[1] != keys[2] && keys[0] != keys[2]);
        let named: Vec<String> = core.store.keys().unwrap().into_iter().map(|(_, n)| n).collect();
        assert!(named.contains(&"agent-claude-code@local".to_string()), "{named:?}");
        assert!(core.verify(&id).unwrap().ok);
    }

    /// `Core::commit`: several entries, on two
    /// dockets and by two signers, and rows of the caller's own, commit
    /// together; each is folded and announced once it has. One that fails
    /// keeps nothing, and announces nothing.
    #[test]
    fn a_commit_stores_several_entries_or_none() {
        let mut core = test_core();
        let a = core.open(&Who::Owner, "First", json!({})).unwrap();
        let b = core.open(&Who::Owner, "Second", json!({})).unwrap();
        let mut events = core.events.subscribe();
        let (n, staged) = core
            .commit(&[Who::Hub, Who::Owner], |tx, s| {
                let one = s.sign(tx, &a, "note", &Who::Owner, Some("one".into()), json!({}), Vec::new())?;
                tx.append_staged(&one)?;
                let two = s.sign(tx, &b, "observed", &Who::Hub, None, json!({ "what": "run", "v": 1, "event": "requested" }), Vec::new())?;
                tx.append_staged(&two)?;
                let three = s.sign(tx, &a, "set", &Who::Hub, None, json!({ "status": "in_progress" }), Vec::new())?;
                tx.append_staged(&three)?;
                tx.conn().execute("INSERT INTO meta (k, v) VALUES ('mine', '1')", [])?;
                Ok(3)
            })
            .unwrap();
        assert_eq!(n, 3);
        assert_eq!(
            staged.iter().map(|x| (x.docket.as_str(), x.kind.as_str(), x.stored.as_ref().map(|y| y.seq))).collect::<Vec<_>>(),
            [(a.as_str(), "note", Some(2)), (b.as_str(), "observed", Some(2)), (a.as_str(), "set", Some(3))]
        );
        let st = core.store.state(&a).unwrap().unwrap();
        assert_eq!((st.status.as_str(), st.entries), ("in_progress", 3));
        assert_eq!(core.store.meta_get("mine").unwrap().as_deref(), Some("1"));
        let said: Vec<String> = std::iter::from_fn(|| events.try_recv().ok()).filter_map(|e| e["docket"].as_str().map(str::to_string)).collect();
        assert_eq!(said, [a.clone(), b.clone(), a.clone()]);
        assert!(core.verify(&a).unwrap().ok && core.verify(&b).unwrap().ok);
        assert!(core.rebuild_check().unwrap().is_empty());

        // A refusal in the middle: the entry before it is gone too.
        let before = (core.store.entries(&a).unwrap().len(), core.store.entries(&b).unwrap().len());
        let err = core
            .commit(&[Who::Hub, Who::Owner], |tx, s| {
                let one = s.sign(tx, &a, "note", &Who::Owner, Some("kept?".into()), json!({}), Vec::new())?;
                tx.append_staged(&one)?;
                tx.conn().execute("INSERT INTO meta (k, v) VALUES ('mine', '2')", [])?;
                Ok(())
            })
            .unwrap_err();
        assert!(err.to_string().contains("UNIQUE constraint"), "{err}");
        assert_eq!((core.store.entries(&a).unwrap().len(), core.store.entries(&b).unwrap().len()), before);
        assert_eq!(core.store.state(&a).unwrap().unwrap().entries, 3);
        assert!(events.try_recv().is_err(), "nothing announced");
    }

    /// A signer signs only with the keys its commit made ready: it never
    /// makes one under the store's transaction.
    #[test]
    fn a_signer_never_makes_a_key() {
        let mut core = test_core();
        let d = core.open(&Who::Owner, "Keys", json!({})).unwrap();
        let agent = Who::Agent { app: "codex".into(), block: "block:9".into(), session: None };
        let err = core.commit(&[Who::Hub], |tx, s| s.sign(tx, &d, "note", &agent, Some("hi".into()), json!({}), Vec::new()).map(|_| ())).unwrap_err();
        assert!(err.to_string().contains("agent-codex@local wasn't made ready"), "{err}");
        assert!(!core.store.keys().unwrap().iter().any(|(_, n)| n == "agent-codex@local"));
        // Made ready by the commit, it's made once, kept, and signs.
        let ((), staged) = core
            .commit(std::slice::from_ref(&agent), |tx, s| {
                let x = s.sign(tx, &d, "note", &agent, Some("hi".into()), json!({}), Vec::new())?;
                tx.append_staged(&x).map(|_| ())
            })
            .unwrap();
        assert!(core.store.keys().unwrap().iter().any(|(_, n)| n == "agent-codex@local"));
        assert_eq!(staged[0].stored.as_ref().map(|x| x.seq), Some(2));
        assert!(core.verify(&d).unwrap().ok);
    }
}

#[cfg(test)]
pub(crate) mod fleet_tests {
    use super::*;
    use crate::identity::Identity;

    fn scratch() -> TestDir {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("wh-test-fleet-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TestDir(dir)
    }

    #[test]
    fn the_fleet_log_is_never_a_docket() {
        use crate::record::Key;
        use crate::record::fleet_log::{LOG, tests::Log};
        let d = scratch();
        let (log, _) = Log::fleet(&[("mbp", "owner", &Key::generate_ed25519("owner")), ("mbp", "hub", &Key::generate_ed25519("hub"))]);
        {
            let mut core = hub(&d, Some("mbp"), Some("D")).unwrap();
            for s in &log.entries {
                let e = s.entry().unwrap();
                core.store.insert_ordered(s, &e.kind, &e.at, "", |_, _| None).unwrap();
            }
        }
        let core = hub(&d, Some("mbp"), Some("D")).unwrap();
        assert!(core.store.state(LOG).unwrap().is_none(), "the fleet log was folded into a docket");
        assert!(core.store.states().unwrap().iter().all(|s| s.id != LOG));
        assert!(!core.writable(LOG) && core.writable("D-1"));
    }

    /// Historical `F-0`, multi-prefix `D-`/`S-`, and `pen` entries verify
    /// read-only via `wh verify` without paired-hub state.
    #[test]
    fn historical_fleet_log_and_pen_records_still_verify() {
        use crate::record::Key;
        use crate::record::fleet_log::{
            LOG,
            tests::{Log, key_data},
        };
        let d = scratch();
        // Historical paired-hub keys on studio were bare-hex legacy Ed25519 seeds.
        let keys_dir = d.0.join("keys");
        std::fs::create_dir_all(&keys_dir).unwrap();
        std::fs::write(keys_dir.join("hub.seed"), format!("{}\n", crate::record::hex::encode(&[0x31u8; 32]))).unwrap();
        std::fs::write(keys_dir.join("owner.seed"), format!("{}\n", crate::record::hex::encode(&[0x32u8; 32]))).unwrap();
        let mut core = hub(&d, Some("studio"), Some("S")).unwrap();
        let (sh, so) = (core.keys.get_or_create("hub").unwrap().0.clone(), core.keys.get_or_create("owner").unwrap().0.clone());
        let (mh, mo) = (Key::generate_ed25519("hub"), Key::generate_ed25519("owner"));
        let (mut log, _) = Log::fleet(&[("mbp", "owner", &mo), ("mbp", "hub", &mh)]);
        log.push("node", json!({ "node": "studio", "prefix": "S", "added_by": "root" })).unwrap();
        let fid = log.roster.id.clone();
        log.push("key", key_data(&fid, "studio", "hub", &sh)).unwrap();
        log.push("key", key_data(&fid, "studio", "owner", &so)).unwrap();
        for s in &log.entries {
            let e = s.entry().unwrap();
            core.store.insert_ordered(s, &e.kind, &e.at, "", |_, _| None).unwrap();
        }
        // Historical D-1 opened on mbp, pen passed to studio, note written by studio, pen returned to mbp.
        let mut prev = crate::record::chain::GENESIS;
        let items: Vec<(&str, &str, Value, &Key)> = vec![
            ("mbp", "open", json!({ "protocol": "none" }), &mh),
            ("mbp", "pen", json!({ "to": "studio", "request": { "by": "you", "on": "mbp", "how": "give" } }), &mh),
            ("studio", "note", json!({}), &sh),
            ("studio", "pen", json!({ "to": "mbp", "request": { "by": "you", "on": "studio", "how": "give" } }), &sh),
            ("mbp", "note", json!({}), &mh),
        ];
        for (i, (node, kind, data, key)) in items.into_iter().enumerate() {
            let mut e = Entry::new("D-1", kind, &format!("2026-12-10T10:00:{:02}.000Z", i), Actor::new("hub", &format!("hub@{node}")));
            e.data = data;
            let env = Envelope::sign(&e.to_bytes(), key).to_string_compact();
            let id = crate::record::chain::entry_id(env.as_bytes());
            prev = crate::record::chain::next(&prev, &id);
            let stored = Stored {
                docket: "D-1".into(),
                node: node.into(),
                seq: i as i64 + 1,
                id: crate::record::chain::id_string(&id),
                chain: crate::record::hex::encode(&prev),
                envelope: env,
            };
            let pen = crate::store::pen_of(kind, &stored.envelope);
            core.store
                .conn()
                .execute(
                    "INSERT INTO entries (docket, node, seq, id, chain, kind, at, keyid, envelope, pen) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    rusqlite::params![stored.docket, stored.node, stored.seq, stored.id, stored.chain, kind, e.at, key.keyid(), stored.envelope, pen],
                )
                .unwrap();
        }
        let log_rep = core.verify_full(LOG).unwrap();
        assert!(log_rep.ok, "F-0 problems: {:?}", log_rep.problems);
        let d_rep = core.verify_full("D-1").unwrap();
        assert!(d_rep.ok, "D-1 problems: {:?}", d_rep.problems);
        assert!(!core.writable("D-1"), "historical D-1 stays read-only on studio");
    }

    fn hub(dir: &std::path::Path, node: Option<&str>, prefix: Option<&str>) -> Result<Core> {
        let store = Store::open(&dir.join("wheelhouse.db"))?;
        let s = crate::identity::Settings { node: node.map(Into::into), prefix: prefix.map(Into::into) };
        let id = crate::identity::resolve(&s, &store.fleet_recorded()?)?;
        let mut core = Core::new_as(store, Keyring::open(&dir.join("keys"))?, "you", id)?;
        core.images_dir = dir.join("images");
        Ok(core)
    }

    fn actors(core: &Core, id: &str) -> Vec<String> {
        core.store.entries(id).unwrap().iter().map(|s| s.entry().unwrap().actor.id).collect()
    }

    fn agent(block: &str) -> Who {
        Who::Agent { app: "claude-code".into(), block: block.into(), session: Some("s1".into()) }
    }

    /// B-3: the hub's `exec-control` key is made outside any transaction,
    /// the way a signer's key is (the keyring, then the store's `keys`);
    /// every commit after finds it ready, and the receipt it signs verifies.
    /// The fleet log doesn't name it: it signs no entry.
    #[test]
    fn the_control_key_is_made_outside_a_transaction() {
        let dir = scratch();
        let mut core = hub(&dir, Some("mbp"), Some("D")).unwrap();
        let seed = dir.join("keys").join(format!("{CONTROL_KEY}.seed"));
        assert!(!seed.exists(), "no hub makes it until it's asked for");
        core.ready_control_key().unwrap();
        assert!(seed.exists());
        let named: Vec<String> = core.store.keys().unwrap().into_iter().filter(|(_, n)| n == CONTROL_KEY).map(|(k, _)| k).collect();
        assert_eq!(named.len(), 1, "named in the store");
        core.ready_control_key().unwrap();
        assert_eq!(core.store.keys().unwrap().iter().filter(|(_, n)| n == CONTROL_KEY).count(), 1, "once");
        let (env, _) = core.commit(&[Who::Hub], |_, s| s.sign_control("application/vnd.wheelhouse.receipt+json", b"{}")).unwrap();
        let env: Envelope = serde_json::from_str(&env).unwrap();
        let ck = core.keys.iter().find(|k| k.name == CONTROL_KEY).cloned().unwrap();
        assert_eq!(env.verify_with("application/vnd.wheelhouse.receipt+json", |k| (k == named[0]).then(|| ck.public_key().clone())).unwrap(), named[0]);
    }

    /// B-3: a signer only uses the control key a commit made ready; with
    /// none, it refuses and makes none, so a transaction that rolls back
    /// leaves no key behind.
    #[test]
    fn the_signer_never_makes_the_control_key() {
        let dir = scratch();
        let mut core = hub(&dir, Some("mbp"), Some("D")).unwrap();
        core.keys = Keyring::in_memory();
        let err = core.commit(&[Who::Hub], |_, s| s.sign_control("application/vnd.wheelhouse.receipt+json", b"{}")).unwrap_err();
        assert!(err.to_string().contains("isn't ready"), "{err}");
        assert!(!core.keys.iter().any(|k| k.name == CONTROL_KEY), "no key made under the transaction");
    }

    #[test]
    fn a_studio_hub_numbers_under_s_and_names_its_node() {
        let dir = scratch();
        let mut core = hub(&dir, Some("studio"), Some("S")).unwrap();
        let a = core.open(&Who::Hub, "One", json!({ "protocol": "agent", "agent": { "app": "claude-code", "host": "local", "block": "b1" } })).unwrap();
        let b = core.open(&Who::Owner, "Two", json!({})).unwrap();
        assert_eq!((a.as_str(), b.as_str()), ("S-1", "S-2"));
        core.append(&a, "note", &agent("b1"), Some("on it".into()), Value::Null).unwrap();
        assert_eq!(actors(&core, &a), ["hub@studio", "claude-code@studio"]);
        // The agent's key keeps the one name every node gives it.
        let named: Vec<String> = core.store.keys().unwrap().into_iter().map(|(_, n)| n).collect();
        assert!(named.contains(&"agent-claude-code@local".to_string()), "{named:?}");
        assert!(dir.join("keys/agent-claude-code@local.seed").exists());
        // Its own agent, not a teammate's: the node isn't a member.
        let st = core.store.state(&a).unwrap().unwrap();
        assert_eq!(st.own_agents_on(None, core.store.own()).count(), 1, "{:?}", st.agents);
        assert!(st.agents.iter().all(|x| x.member.is_none()));
        assert!(core.verify(&a).unwrap().ok);
        // Nothing but its own is written here: not the MacBook Pro's, not a
        // team's, not an id in another spelling.
        for other in ["D-1", "D-3", "ACME-1", "ACME-0", "s-1", "S-01", "S-0", "S1", "F-0"] {
            let e = core.append(other, "note", &Who::Owner, Some("x".into()), Value::Null).unwrap_err().to_string();
            assert!(e.contains("isn't one of this hub's dockets"), "{other}: {e}");
        }
        assert_eq!(core.store.docket_ids().unwrap().len(), 2);
        // Started again, the same.
        drop(core);
        let mut core = hub(&dir, Some("studio"), Some("S")).unwrap();
        assert_eq!(core.open(&Who::Owner, "Three", json!({})).unwrap(), "S-3");
    }

    #[test]
    fn the_mbp_takes_its_node_id_with_the_same_keys_and_record() {
        let dir = scratch();
        // Before the fleet: @local, D-.
        let mut core = hub(&dir, None, None).unwrap();
        let a = core.open(&Who::Hub, "Before", json!({ "protocol": "agent", "agent": { "app": "claude-code", "host": "local", "block": "b1" } })).unwrap();
        core.append(&a, "note", &agent("b1"), Some("before".into()), Value::Null).unwrap();
        let b = core.open(&Who::Owner, "Also before", json!({})).unwrap();
        assert_eq!((a.as_str(), b.as_str()), ("D-1", "D-2"));
        let before: Vec<(String, String)> = core.store.entries(&a).unwrap().iter().map(|s| (s.id.clone(), s.envelope.clone())).collect();
        let keys_before = core.store.keys().unwrap();
        let head_before = core.store.state(&a).unwrap().unwrap().head;
        drop(core);

        // fleet.node mbp, fleet.prefix D: numbering goes on, @mbp from now.
        let mut core = hub(&dir, Some("mbp"), Some("D")).unwrap();
        let after: Vec<(String, String)> = core.store.entries(&a).unwrap().iter().map(|s| (s.id.clone(), s.envelope.clone())).collect();
        assert_eq!(after, before, "not a byte changed");
        assert_eq!(core.store.state(&a).unwrap().unwrap().head, head_before);
        core.append(&a, "note", &agent("b1"), Some("after".into()), Value::Null).unwrap();
        assert_eq!(actors(&core, &a), ["hub@local", "claude-code@local", "claude-code@mbp"]);
        assert_eq!(core.open(&Who::Owner, "After", json!({})).unwrap(), "D-3");
        // The same keys sign: none made, none renamed.
        let keys_after = core.store.keys().unwrap();
        assert_eq!(keys_after, keys_before);
        let seeds: std::collections::BTreeSet<String> = std::fs::read_dir(dir.join("keys")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(seeds, ["agent-claude-code@local.seed", "hub.seed", "owner.seed"].map(String::from).into());
        // One agent all along, this hub's own, before and after.
        let st = core.store.state(&a).unwrap().unwrap();
        assert_eq!((st.agents.len(), st.own_agents_on(None, core.store.own()).count()), (1, 1), "{:?}", st.agents);
        for d in [&a, &b] {
            let r = core.verify(d).unwrap();
            assert!(r.ok, "{d}: {:?}", r.problems);
        }
        drop(core);

        // A node id is for life: not back to @local, not another name.
        let e = hub(&dir, None, None).err().unwrap().to_string();
        assert!(e.contains("this store was written as node mbp"), "{e}");
        assert!(hub(&dir, Some("studio"), Some("D")).is_err());
        // Nor another prefix.
        let e = hub(&dir, Some("mbp"), Some("M")).err().unwrap().to_string();
        assert!(e.contains("fleet.prefix is M, but this store was written with prefix D (meta fleet_prefix)"), "{e}");
    }

    /// A docket that spans the switch: opened and claimed under `@local`,
    /// then `fleet.node` set, then more from the same pane under `@mbp`.
    #[test]
    fn a_docket_that_spans_the_switch_is_one_agent_and_its_memories_keep_their_tier() {
        let dir = scratch();
        let mut core = hub(&dir, None, None).unwrap();
        let d = core.open(&Who::Hub, "Spans the switch", json!({ "protocol": "agent", "agent": { "app": "claude-code", "host": "local", "block": "b1" } })).unwrap();
        core.append(&d, "claim", &Who::Hub, None, json!({ "agent": { "app": "claude-code", "host": "local", "block": "b1" }, "session": "s1" })).unwrap();
        core.append(&d, "turn", &Who::Hub, Some("first turn".into()), json!({ "block": "b1", "state": "done" })).unwrap();
        core.append(&d, "note", &agent("b1"), Some("before".into()), Value::Null).unwrap();
        let write = |body: &str| serde_json::from_value::<crate::memory::Write>(json!({ "repo": "o/api", "body": body, "type": "convention" })).unwrap();
        crate::memory::remember(&mut core, &agent("b1"), write("Releases are tagged on main.")).unwrap();
        crate::memory::remember(&mut core, &Who::Owner, write("Run just check before a push.")).unwrap();
        // A PR footer written now: `Docket: D-1 @ <8 hex>`.
        let footer = core.store.state(&d).unwrap().unwrap().short_head().to_string();
        let footer_seq = core.store.state(&d).unwrap().unwrap().entries;
        let tiers = |core: &Core| -> Vec<(String, String, String)> {
            let conn = core.store.conn();
            let mut st = conn.prepare("SELECT body, actor, tier FROM memory ORDER BY n").unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap()
        };
        let tiers_before = tiers(&core);
        assert_eq!(tiers_before.iter().map(|t| t.2.as_str()).collect::<Vec<_>>(), ["agent", "accepted"]);
        drop(core);

        let mut core = hub(&dir, Some("mbp"), Some("D")).unwrap();
        core.append(&d, "turn", &Who::Hub, Some("second turn".into()), json!({ "block": "b1", "state": "done" })).unwrap();
        core.append(&d, "note", &agent("b1"), Some("after".into()), Value::Null).unwrap();
        crate::memory::remember(&mut core, &agent("b1"), write("Docs go in docs/.")).unwrap();
        assert_eq!(actors(&core, &d), ["hub@local", "hub@local", "hub@local", "claude-code@local", "hub@mbp", "claude-code@mbp"]);
        // One agent, this hub's own, active since the switch.
        let st = core.store.state(&d).unwrap().unwrap();
        assert_eq!((st.agents.len(), st.own_agents_on(None, core.store.own()).count(), st.turns), (1, 1, 2), "{:?}", st.agents);
        assert_eq!(st.agents[0].agent.block, "b1");
        // The same folded again from the entries alone.
        let again = crate::record::fold::fold(
            &d,
            core.store
                .entries(&d)
                .unwrap()
                .iter()
                .map(|s| (s.node.clone(), s.seq, s.chain.clone(), s.entry().unwrap()))
                .collect::<Vec<_>>()
                .iter()
                .map(|(o, n, c, e)| (o.as_str(), *n, c.as_str(), e)),
        );
        assert_eq!(again.agents, st.agents);
        // Memories keep their tier and their writer, rebuilt from the record too.
        let mut want = tiers_before.clone();
        want.push(("Docs go in docs/.".into(), "claude-code@mbp".into(), "agent".into()));
        assert_eq!(tiers(&core), want);
        crate::memory::rebuild(&mut core.store).unwrap();
        assert_eq!(tiers(&core), want);
        // The old footer still names the entry it named, and the record verifies.
        let at = core.store.entries(&d).unwrap().into_iter().find(|s| s.chain.starts_with(&footer)).expect("the footer's entry");
        assert_eq!(at.seq, footer_seq);
        let r = core.verify(&d).unwrap();
        assert!(r.ok, "{:?}", r.problems);
        for m in crate::memory::docket_for(&mut core, "o/api").into_iter() {
            assert!(core.verify(&m).unwrap().ok, "{m}");
        }
    }

    #[test]
    fn the_studios_stray_store_wont_start_as_s() {
        let dir = scratch();
        let mut core = hub(&dir, None, None).unwrap();
        core.open(&Who::Owner, "A stray D-1", json!({})).unwrap();
        drop(core);
        let e = hub(&dir, Some("studio"), Some("S")).err().unwrap().to_string();
        assert!(e.contains("fleet.prefix is S, but this store's dockets are numbered under D- (1 docket)"), "{e}");
        // And nothing was kept of the attempt.
        assert_eq!(Store::open(&dir.join("wheelhouse.db")).unwrap().fleet_recorded().unwrap().node, None);
    }

    #[test]
    fn a_hub_that_wrote_another_macs_docket_still_starts_as_itself() {
        let dir = scratch();
        let mut core = hub(&dir, Some("studio"), Some("S")).unwrap();
        core.open(&Who::Owner, "Its own", json!({})).unwrap();
        // mbp's D-6, which the studio wrote #3 of while it held D-6's pen,
        // followed here.
        core.store
            .conn()
            .execute_batch(
                "INSERT INTO entries (docket, node, seq, id, chain, kind, at, keyid, envelope, pen) VALUES
                 ('D-6', 'mbp', 1, 'sha256:1', '00', 'open', '2026-12-10T00:00:00.000Z', 'k', '{}', NULL),
                 ('D-6', 'mbp', 2, 'sha256:3', '00', 'pen', '2026-12-10T00:00:00.500Z', 'k', '{}', 'studio'),
                 ('D-6', 'studio', 3, 'sha256:2', '00', 'note', '2026-12-10T00:00:01.000Z', 'k', '{}', NULL);",
            )
            .unwrap();
        drop(core);
        let core = hub(&dir, Some("studio"), Some("S")).expect("starts as studio, prefix S");
        assert_eq!(core.store.fleet_recorded().unwrap().prefixes.into_keys().collect::<Vec<_>>(), ["S"]);
    }

    #[test]
    fn a_number_already_used_is_never_used_again() {
        let mut core = test_core();
        assert_eq!(core.open(&Who::Owner, "One", json!({})).unwrap(), "D-1");
        // The count falls behind (a store copied back, a hand edit).
        core.store.meta_set("docket_n", "0").unwrap();
        assert_eq!(core.open(&Who::Owner, "Two", json!({})).unwrap(), "D-2");
        assert_eq!(core.store.entries("D-1").unwrap().len(), 1, "D-1 untouched");
        core.store.meta_set("docket_n", "not a number").unwrap();
        assert!(core.open(&Who::Owner, "Three", json!({})).is_err());
        core.store.meta_set("docket_n", "999999999").unwrap();
        assert!(core.open(&Who::Owner, "Too many", json!({})).unwrap_err().to_string().contains("every docket"));
    }

    #[test]
    fn identity_a_test_core_has_is_as_before() {
        let core = test_core();
        assert_eq!(core.fleet, Identity::default());
    }

    #[test]
    fn fresh_hub_defaults_to_mldsa65_and_legacy_bare_hex_loads_unchanged() {
        use std::os::unix::fs::PermissionsExt;

        // 1. Fresh hub creates atomic 0600 tagged ML-DSA-65 seeds and populates keys.pubkey.
        let fresh_dir = scratch();
        let mut fresh = hub(&fresh_dir, None, None).unwrap();
        let owner = fresh.keys.get("owner").unwrap();
        let hub_k = fresh.keys.get("hub").unwrap();
        assert_eq!(owner.algorithm(), crate::crypto::Algorithm::MlDsa65);
        assert_eq!(hub_k.algorithm(), crate::crypto::Algorithm::MlDsa65);
        assert!(owner.keyid().starts_with("mldsa65:"));
        assert_eq!(owner.keyid().len(), 72);

        let owner_seed_path = fresh_dir.join("keys/owner.seed");
        assert_eq!(std::fs::metadata(&owner_seed_path).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(std::fs::read_to_string(&owner_seed_path).unwrap().starts_with("mldsa65:"));

        let d = fresh.open(&Who::Owner, "PQ docket", json!({ "protocol": "none" })).unwrap();
        fresh.append(&d, "note", &Who::Hub, Some("hub witnessed".into()), json!({})).unwrap();
        assert!(fresh.verify_full(&d).unwrap().ok);
        let rows = fresh.store.key_rows().unwrap();
        assert!(rows.iter().any(|r| r.name == "owner" && r.keyid.starts_with("mldsa65:") && r.pubkey.is_some()));

        // 2. Legacy bare-hex .seed files load strictly as Ed25519 without mutating disk bytes.
        let legacy_dir = scratch();
        let keys_dir = legacy_dir.join("keys");
        std::fs::create_dir_all(&keys_dir).unwrap();
        let raw_owner = format!("{}\n", crate::record::hex::encode(&[0x41u8; 32]));
        let raw_hub = format!("{}\n", crate::record::hex::encode(&[0x42u8; 32]));
        std::fs::write(keys_dir.join("owner.seed"), &raw_owner).unwrap();
        std::fs::write(keys_dir.join("hub.seed"), &raw_hub).unwrap();
        let mut legacy = hub(&legacy_dir, None, None).unwrap();
        assert_eq!(legacy.keys.get("owner").unwrap().algorithm(), crate::crypto::Algorithm::Ed25519);
        assert_eq!(legacy.keys.get("hub").unwrap().algorithm(), crate::crypto::Algorithm::Ed25519);
        assert_eq!(std::fs::read_to_string(keys_dir.join("owner.seed")).unwrap(), raw_owner, "legacy seed file must not be mutated");
        assert_eq!(std::fs::read_to_string(keys_dir.join("hub.seed")).unwrap(), raw_hub, "legacy seed file must not be mutated");
        let ld = legacy.open(&Who::Owner, "Legacy docket", json!({ "protocol": "none" })).unwrap();
        assert!(legacy.verify_full(&ld).unwrap().ok);
    }

    #[test]
    fn rotate_local_keys_upgrades_to_mldsa65_while_preserving_historical_ed25519_verification() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch();
        let keys_dir = dir.join("keys");
        std::fs::create_dir_all(&keys_dir).unwrap();
        std::fs::write(keys_dir.join("owner.seed"), format!("{}\n", crate::record::hex::encode(&[0x51u8; 32]))).unwrap();
        std::fs::write(keys_dir.join("hub.seed"), format!("{}\n", crate::record::hex::encode(&[0x52u8; 32]))).unwrap();
        std::fs::write(keys_dir.join("agent-claude-code@local.seed"), format!("{}\n", crate::record::hex::encode(&[0x53u8; 32]))).unwrap();

        let mut core = hub(&dir, None, None).unwrap();
        let old_owner = core.keys.get("owner").unwrap().keyid();
        let old_hub = core.keys.get("hub").unwrap().keyid();
        assert!(old_owner.starts_with("ed25519:") && old_hub.starts_with("ed25519:"));

        let d = core.open(&Who::Owner, "Mixed algo docket", json!({ "protocol": "none" })).unwrap();
        core.append(&d, "note", &Who::Hub, Some("signed by legacy ed25519 hub".into()), json!({})).unwrap();
        core.append(&d, "note", &Who::Agent { app: "claude-code".into(), block: "b1".into(), session: None }, Some("signed by legacy ed25519 agent".into()), json!({})).unwrap();

        // exec-control rotation is refused until S-173.
        assert!(core.rotate_local_keys(&[CONTROL_KEY.into()]).is_err());

        // Rotate all local record keys to ML-DSA-65.
        let rotated = core.rotate_local_keys(&["all".into()]).unwrap();
        assert_eq!(rotated.len(), 3);
        for r in &rotated {
            assert!(r.new_keyid.starts_with("mldsa65:"), "{r:?}");
            assert!(r.old_keyid.as_deref().is_some_and(|o| o.starts_with("ed25519:")), "{r:?}");
            let seed_path = keys_dir.join(format!("{}.seed", r.name));
            assert_eq!(std::fs::metadata(&seed_path).unwrap().permissions().mode() & 0o777, 0o600);
            assert!(std::fs::read_to_string(&seed_path).unwrap().starts_with("mldsa65:"));
        }

        // Write new entries signed by rotated ML-DSA-65 keys onto the same docket.
        core.append(&d, "note", &Who::Owner, Some("signed by new ML-DSA-65 owner".into()), json!({})).unwrap();
        core.append(&d, "note", &Who::Hub, Some("signed by new ML-DSA-65 hub".into()), json!({})).unwrap();
        let rep = core.verify_full(&d).unwrap();
        assert!(rep.ok, "mixed-algorithm docket must verify: {:?}", rep.problems);
        assert_eq!(rep.entries, 5);

        // Reopen from disk and confirm historical Ed25519 + new ML-DSA-65 still verify.
        drop(core);
        let reopened = hub(&dir, None, None).unwrap();
        assert_eq!(reopened.keys.get("owner").unwrap().algorithm(), crate::crypto::Algorithm::MlDsa65);
        let rep2 = reopened.verify_full(&d).unwrap();
        assert!(rep2.ok, "reopened mixed-algorithm docket must verify: {:?}", rep2.problems);
    }
}

#[cfg(test)]
mod test_dir_tests {
    #[test]
    fn a_test_cores_images_folder_goes_with_it() {
        let core = super::test_core();
        let dir = core.images_dir.clone();
        std::fs::create_dir_all(dir.join("D-1")).unwrap();
        std::fs::write(dir.join("D-1").join("x.png"), b"x").unwrap();
        drop(core);
        assert!(!dir.exists(), "{} is still there", dir.display());
    }
}
