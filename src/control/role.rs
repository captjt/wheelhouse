//! Whether this hub is its own control plane and takes new controller work
//! (docs/fleet-v2.md §25.1, M4r1-B4, #23):
//!
//! - Intake = `control::role::intake(&Core) && controllers::on(&Core, ctl) && controllers::may_run(&shared, ctl)`.
//! - `intake` is true when `execution.control` is unset (the Studio, or a fleet
//!   of one), and false on a hub linked as another control plane's worker (the
//!   laptop, S9).
//! - On a hub with `execution.control` set, `wh review on` and `wh build resume`
//!   are refused; its in-flight work keeps going (D3).

use serde_json::Value;

use crate::fleet::controllers::{self, Ctl};
use crate::hub::{Core, Shared};
use crate::settings::registry;

/// The `execution.control` URL configured in settings, if any.
pub fn control_url() -> Option<String> {
    crate::settings::load().ok().and_then(|s| registry::control_from(&s))
}

/// Pure check against a loaded settings document: true when `execution.control`
/// is unset (this hub is its own control plane).
pub fn intake_from(settings: &Value) -> bool {
    registry::control_from(settings).is_none()
}

/// Whether this hub takes new Review and Build work (§25.1): true when
/// settings load cleanly and `execution.control` is unset, false on a hub
/// linked to another control plane or when settings cannot be read (fails
/// closed, r1-S8).
pub fn intake(_core: &Core) -> bool {
    crate::settings::load().ok().is_some_and(|s| registry::control_from(&s).is_none())
}

/// The linked control plane's display name for refusal messages: the worker's
/// live pin name when enrolled there, otherwise `"studio"`.
pub fn studio_name(core: &Core, url: &str) -> String {
    core.runs
        .worker
        .as_ref()
        .and_then(|w| w.pins().ok())
        .and_then(|pins| pins.into_iter().find(|p| p.stopped.is_none() && registry::control_url(&p.endpoint).as_deref() == Some(url)).map(|p| p.name()))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "studio".to_string())
}

/// Pure version of [`linked_refusal`] against a settings document, for tests.
pub fn linked_refusal_from(core: &Core, settings: &Value) -> Option<String> {
    let url = registry::control_from(settings)?;
    let name = studio_name(core, &url);
    Some(format!("Review and Build take new work on the Studio ({name}): turn them on there"))
}

/// The refusal message when this hub has `execution.control` set and cannot
/// turn Review or Build on here (§25.1). None when this hub is its own control
/// plane.
pub fn linked_refusal(core: &Core) -> Option<String> {
    let url = control_url()?;
    let name = studio_name(core, &url);
    Some(format!("Review and Build take new work on the Studio ({name}): turn them on there"))
}

/// The full §25.1 intake gate: `role::intake && controllers::on && controllers::may_run`.
pub async fn may_intake(shared: &Shared, ctl: Ctl) -> bool {
    let local_ok = {
        let core = shared.lock();
        intake(&core) && controllers::on(&core, ctl)
    };
    if !local_ok {
        return false;
    }
    controllers::may_run(shared, ctl).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn intake_is_true_without_execution_control_and_false_with_it() {
        let core = crate::hub::test_core();
        let unset = json!({});
        assert!(intake_from(&unset));
        assert!(linked_refusal_from(&core, &unset).is_none());

        let empty = json!({ "execution": { "control": "" } });
        assert!(intake_from(&empty));
        assert!(linked_refusal_from(&core, &empty).is_none());

        let linked = json!({ "execution": { "control": "https://studio.ts.net" } });
        assert!(!intake_from(&linked));
        let msg = linked_refusal_from(&core, &linked).expect("refusal when linked");
        assert_eq!(msg, "Review and Build take new work on the Studio (studio): turn them on there");
    }

    #[test]
    fn intake_reads_execution_control_from_settings_file() {
        let _lock = crate::settings::ENV_LOCK.blocking_lock();
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-role-test-{}", crate::control::store::new_id().hex())));
        std::fs::create_dir_all(&*dir).unwrap();
        let settings_path = dir.join("settings.json");
        let _env = crate::settings::EnvGuard::set(&[("WH_CONFIG", Some(&dir)), ("WH_SETTINGS", Some(&settings_path))]);

        let core = crate::hub::test_core();
        assert!(intake(&core), "unset execution.control allows intake");
        assert!(linked_refusal(&core).is_none());

        std::fs::write(&settings_path, r#"{"execution":{"control":"https://studio.ts.net"}}"#).unwrap();
        assert!(!intake(&core), "set execution.control disables intake");
        assert_eq!(linked_refusal(&core).as_deref(), Some("Review and Build take new work on the Studio (studio): turn them on there"));

        // r1-S8: unreadable/corrupt settings file fails closed (no intake).
        std::fs::write(&settings_path, "{not valid json").unwrap();
        assert!(!intake(&core), "corrupt settings must fail closed with intake() == false");
    }
}
