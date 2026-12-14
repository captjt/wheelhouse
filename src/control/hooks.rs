//! Durable controller hooks for settled effects (docs/fleet-v2.md §25.8,
//! M4r1-S1, M4r1-S12): Review and Build register an [`EffectHook`] at boot;
//! after an effect settles (`Confirmed`, `Failed`, `Invalidated`, `Denied`),
//! the publisher calls its controller's hook with no hub lock held and then
//! marks `exec_effects.handled_at`. At boot and on every pass, every settled
//! row still missing `handled_at` (`exec_effects_unhandled`) is re-driven.
//!
//! An effect with `controller = "owner"` has no hook (r2 notes): its settling
//! commit sets `handled_at` itself (and [`Registry::drive_one`] marks it if
//! still unset).

use anyhow::{Result, anyhow};
use rusqlite::{Connection, params};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, RwLock};

use crate::control::views;
use crate::execution::effect::EffectView;
use crate::execution::ids::EffectId;
use crate::hub::Shared;

/// A boxed `Send` future returned by [`EffectHook::settled`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What a controller does once one of its effects settles (§25.8).
pub trait EffectHook: Send + Sync {
    /// Called after an effect is Confirmed, Failed, Invalidated or Denied, with
    /// no lock held. Idempotent: it may run again after a crash. It returns
    /// once its own writes are done.
    fn settled<'a>(&'a self, shared: &'a Shared, e: &'a EffectView) -> BoxFuture<'a, Result<()>>;
}

/// Controller name for owner-initiated effects, which have no hook (r2 notes).
pub const OWNER_CONTROLLER: &str = "owner";

/// A map of controller name (`review`, `build`, ...) to its [`EffectHook`].
#[derive(Default)]
pub struct Registry {
    hooks: RwLock<HashMap<String, Arc<dyn EffectHook>>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register `hook` for `controller` (`review`, `build`, at boot).
    /// Replacing an existing registration overwrites it.
    pub fn register(&self, controller: &'static str, hook: Arc<dyn EffectHook>) {
        self.hooks.write().expect("hooks lock poisoned").insert(controller.to_string(), hook);
    }

    /// Look up the hook registered for `controller`, if any.
    pub fn get(&self, controller: &str) -> Option<Arc<dyn EffectHook>> {
        self.hooks.read().expect("hooks lock poisoned").get(controller).cloned()
    }

    /// Drive one settled effect through its controller's hook (with no hub
    /// lock held) and record `handled_at` in its own commit.
    ///
    /// Returns `Ok(true)` if `handled_at` was set (either after the hook ran or
    /// for an `owner` effect), and `Ok(false)` if the effect is not terminal,
    /// was already handled, or its controller has no hook registered yet.
    pub async fn drive_one(&self, shared: &Shared, e: &EffectView) -> Result<bool> {
        if !e.state.is_terminal() || e.handled_at.is_some() {
            return Ok(false);
        }
        if e.controller != OWNER_CONTROLLER {
            let Some(hook) = self.get(&e.controller) else {
                return Ok(false);
            };
            hook.settled(shared, e).await?;
        }
        let marked = {
            let mut core = shared.lock();
            let at = core.clock.wall();
            let mut changed = false;
            core.store.write(|tx| {
                changed = mark_handled(tx.conn(), e.effect, &at)?;
                Ok(())
            })?;
            changed
        };
        Ok(marked)
    }

    /// Re-drive every settled effect with no `handled_at`
    /// (`exec_effects_unhandled`), in creation order.
    ///
    /// Attempts every unhandled effect even if one fails, returning the count
    /// marked handled or the first hook error encountered.
    pub async fn drive_unhandled(&self, shared: &Shared) -> Result<usize> {
        let views_to_drive: Vec<EffectView> = {
            let core = shared.lock();
            let c = core.store.conn();
            let ids = unhandled(c)?;
            let mut out = Vec::with_capacity(ids.len());
            for id in ids {
                if let Some(v) = views::effect_view(c, id)? {
                    out.push(v);
                }
            }
            out
        };
        let mut driven = 0usize;
        let mut first_err: Option<anyhow::Error> = None;
        for view in &views_to_drive {
            match self.drive_one(shared, view).await {
                Ok(true) => driven += 1,
                Ok(false) => {}
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if let Some(e) = first_err {
            return Err(e);
        }
        Ok(driven)
    }
}

static GLOBAL: OnceLock<Registry> = OnceLock::new();

/// The process-wide hook registry, filled at boot by M4-G (`review`, `build`).
pub fn global() -> &'static Registry {
    GLOBAL.get_or_init(Registry::new)
}

/// Register a controller's [`EffectHook`] on the process-wide registry (§25.8).
pub fn register(controller: &'static str, hook: Arc<dyn EffectHook>) {
    global().register(controller, hook);
}

/// Look up a controller's [`EffectHook`] on the process-wide registry.
pub fn get(controller: &str) -> Option<Arc<dyn EffectHook>> {
    global().get(controller)
}

/// Drive one settled effect on the process-wide registry.
pub async fn drive_one(shared: &Shared, e: &EffectView) -> Result<bool> {
    global().drive_one(shared, e).await
}

/// Re-drive every settled, unhandled effect on the process-wide registry.
pub async fn drive_unhandled(shared: &Shared) -> Result<usize> {
    global().drive_unhandled(shared).await
}

/// Every settled effect with `handled_at IS NULL`, using the partial index
/// `exec_effects_unhandled` (§25.7, §25.8).
pub fn unhandled(c: &Connection) -> Result<Vec<EffectId>> {
    let mut st = c.prepare(
        "SELECT effect_id FROM exec_effects
         WHERE handled_at IS NULL AND state IN ('confirmed', 'failed', 'invalidated', 'denied')
         ORDER BY created_at, effect_id",
    )?;
    let raw = st.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    raw.into_iter().map(|s| EffectId::parse(&s).map_err(|e| anyhow!("{s:?}: {e}"))).collect()
}

/// Record `handled_at` for an effect that is still unhandled, bumping
/// `revision` and `updated_at` so the feed publishes the change (§21.1, §25.8).
/// Returns `true` when the row was updated.
pub fn mark_handled(c: &Connection, id: EffectId, at: &str) -> Result<bool> {
    let n = c.execute(
        "UPDATE exec_effects SET handled_at = ?2, updated_at = ?2, revision = revision + 1
         WHERE effect_id = ?1 AND handled_at IS NULL",
        params![id.hex(), at],
    )?;
    Ok(n == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::ids::Id128;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const AT: &str = "2026-12-13T11:30:00.000Z";

    fn shared() -> Shared {
        Shared::new(crate::hub::test_core())
    }

    fn eid(n: u8) -> EffectId {
        EffectId(Id128::from_bytes([n; 16]))
    }

    fn seed_effect(shared: &Shared, id: EffectId, op_key: &str, controller: &str, state: &str, handled_at: Option<&str>) {
        let receipt = (state == "confirmed").then_some(r#"{"kind":"pr","number":88,"url":"https://github.com/acme/api/pull/88","reused":false}"#);
        let core = shared.lock();
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, receipt, handled_at, revision, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'pr_create', 'D-40', 'acme/api', 'acme/api#88', 'sha256:fec2b2151c6e1d02eb51d310fcd29a0f6ffa209a7bbb1cf0b454c0c9c0099986', ?4, ?5, ?6, 1, ?7, ?7)",
                params![id.hex(), op_key, controller, state, receipt, handled_at, AT],
            )
            .unwrap();
    }

    struct RecordingHook {
        calls: AtomicUsize,
        fail: AtomicBool,
        seen: Mutex<Vec<EffectId>>,
    }

    impl RecordingHook {
        fn new(fail: bool) -> Arc<Self> {
            Arc::new(Self { calls: AtomicUsize::new(0), fail: AtomicBool::new(fail), seen: Mutex::new(Vec::new()) })
        }
    }

    impl EffectHook for RecordingHook {
        fn settled<'a>(&'a self, shared: &'a Shared, e: &'a EffectView) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                // Verify the hub lock is NOT held while the hook runs (§25.8).
                let _core = shared.lock();
                drop(_core);
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.seen.lock().unwrap().push(e.effect);
                if self.fail.load(Ordering::SeqCst) {
                    anyhow::bail!("transient hook failure");
                }
                Ok(())
            })
        }
    }

    /// §25.8 (M4r1-S1): a settled effect runs its controller's hook with no
    /// hub lock held, then sets `handled_at` and bumps revision; a failing
    /// hook leaves `handled_at` NULL so a later boot pass re-drives it.
    #[tokio::test]
    async fn hooks_run_unlocked_set_handled_at_and_redrive_after_failure() {
        let shared = shared();
        let reg = Registry::new();
        let build = RecordingHook::new(true);
        reg.register("build", build.clone());

        let e_conf = eid(1);
        let e_auth = eid(2);
        let e_done = eid(3);
        seed_effect(&shared, e_conf, "build:D-40:open:pr:wh/D-40:v1", "build", "confirmed", None);
        seed_effect(&shared, e_auth, "build:D-41:open:pr:wh/D-41:v1", "build", "authorized", None);
        seed_effect(&shared, e_done, "build:D-42:open:pr:wh/D-42:v1", "build", "failed", Some(AT));

        // Only e_conf is terminal and unhandled.
        assert_eq!(unhandled(shared.lock().store.conn()).unwrap(), [e_conf]);

        // First drive fails: handled_at stays NULL, so it remains unhandled.
        assert!(reg.drive_unhandled(&shared).await.is_err());
        assert_eq!(build.calls.load(Ordering::SeqCst), 1);
        assert_eq!(unhandled(shared.lock().store.conn()).unwrap(), [e_conf]);

        // Second drive (after crash / boot) succeeds: handled_at set, revision raised, no longer unhandled.
        build.fail.store(false, Ordering::SeqCst);
        assert_eq!(reg.drive_unhandled(&shared).await.unwrap(), 1);
        assert_eq!(build.calls.load(Ordering::SeqCst), 2);
        assert_eq!(unhandled(shared.lock().store.conn()).unwrap(), []);

        let view = views::effect_view(shared.lock().store.conn(), e_conf).unwrap().unwrap();
        assert!(view.handled_at.is_some());
        assert_eq!(view.revision, 2);

        // Driving again does nothing.
        assert_eq!(reg.drive_unhandled(&shared).await.unwrap(), 0);
        assert_eq!(build.calls.load(Ordering::SeqCst), 2);
    }

    /// r2 notes: an owner effect has no hook and marks `handled_at` itself;
    /// an unregistered controller stays unhandled until registered.
    #[tokio::test]
    async fn owner_effects_need_no_hook_and_unregistered_controllers_wait() {
        let shared = shared();
        let reg = Registry::new();
        let e_owner = eid(10);
        let e_review = eid(11);
        seed_effect(&shared, e_owner, "owner:D-40:v1", "owner", "denied", None);
        seed_effect(&shared, e_review, "review:acme/api#61:r1:post:111:v1", "review", "invalidated", None);

        assert_eq!(reg.drive_unhandled(&shared).await.unwrap(), 1, "owner effect marked handled; review waits");
        assert_eq!(unhandled(shared.lock().store.conn()).unwrap(), [e_review]);

        let review = RecordingHook::new(false);
        reg.register("review", review.clone());
        assert_eq!(reg.drive_unhandled(&shared).await.unwrap(), 1);
        assert_eq!(review.seen.lock().unwrap().as_slice(), [e_review]);
        assert_eq!(unhandled(shared.lock().store.conn()).unwrap(), []);
    }

    #[test]
    fn global_registry_round_trips() {
        let hook = RecordingHook::new(false);
        register("test_controller_m4a", hook);
        assert!(get("test_controller_m4a").is_some());
        assert!(get("no_such_controller_m4a").is_none());
    }
}
