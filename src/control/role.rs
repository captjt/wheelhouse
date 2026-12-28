//! Whether this hub is its own control plane and takes new controller work:
//!
//! - Intake = `control::role::intake(&Core) && controllers::on(&Core, ctl) && controllers::may_run(&shared, ctl)`.
//! - `intake` is true when `execution.control` is unset (the Studio, or a fleet
//!   of one), and false on a hub linked as another control plane's worker (the
//!   laptop).
//! - On a hub with `execution.control` set, `wh review on` and `wh build resume`
//!   are refused; its in-flight work keeps going.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock};

use rusqlite::Connection;
use serde_json::{Value, json};

use crate::fleet::controllers;
use crate::hub::{Core, Shared};
use crate::settings::registry;

/// The outward-acting controller loops (Review and Build intake).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Ctl {
    Review,
    Build,
}

impl Ctl {
    pub const ALL: [Ctl; 2] = [Ctl::Review, Ctl::Build];

    pub fn key(self) -> &'static str {
        match self {
            Ctl::Review => "review",
            Ctl::Build => "build",
        }
    }

    pub fn parse(s: &str) -> Option<Ctl> {
        Ctl::ALL.into_iter().find(|c| c.key() == s)
    }

    /// As people say it.
    pub fn name(self) -> &'static str {
        match self {
            Ctl::Review => "Review",
            Ctl::Build => "Build intake",
        }
    }

    pub fn off_cmd(self) -> &'static str {
        match self {
            Ctl::Review => "wh review off",
            Ctl::Build => "wh build pause",
        }
    }

    pub fn on_cmd(self) -> &'static str {
        match self {
            Ctl::Review => "wh review on",
            Ctl::Build => "wh build resume",
        }
    }
}

/// What Build's intake takes in under `cfg`: the repos whose issues with
/// its GitHub label start a Build, and the Linear teams. Neither: it has no
/// intake (its repos alone, as Review's, take nothing in).
pub fn build_intake(cfg: &crate::build::config::Config) -> (BTreeSet<String>, BTreeSet<String>) {
    let repos = if cfg.github_label.is_some() { cfg.repos.keys().cloned().collect() } else { BTreeSet::new() };
    let teams = cfg.linear.iter().flat_map(|l| l.teams.keys().cloned()).collect();
    (repos, teams)
}

/// Whether Build has an intake to run here, by the config last read.
pub fn build_configured(core: &Core) -> bool {
    core.build.config.as_ref().is_some_and(|(c, ..)| {
        let (r, t) = build_intake(c);
        !r.is_empty() || !t.is_empty()
    })
}

/// Whether `c`'s switch is on in this hub's settings.
pub fn switch(core: &Core, c: Ctl) -> bool {
    match c {
        Ctl::Review => crate::review::enabled(core),
        Ctl::Build => !crate::build::paused(core) && build_configured(core),
    }
}

/// Set (or, with None, clear) `execution.control` (`wh worker enroll` and
/// `wh worker leave`).
pub fn set_control(shared: &Shared, url: Option<&str>) -> anyhow::Result<()> {
    let v = url.and_then(registry::control_url).map_or(Value::Null, Value::String);
    crate::settings::apply_change(shared, &json!({ "execution": { "control": v } })).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}

/// The `execution.control` URL configured in settings, if any.
pub fn control_url() -> Option<String> {
    crate::settings::load().ok().and_then(|s| registry::control_from(&s))
}

/// Pure check against a loaded settings document: true when `execution.control`
/// is unset (this hub is its own control plane).
pub fn intake_from(settings: &Value) -> bool {
    registry::control_from(settings).is_none()
}

/// Whether this hub takes new Review and Build work: true when
/// settings load cleanly and `execution.control` is unset, false on a hub
/// linked to another control plane or when settings cannot be read (fails
/// closed).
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
/// turn Review or Build on here. Fails closed on unreadable settings,
/// like [`intake`]. None when settings load cleanly and this hub is
/// its own control plane.
pub fn linked_refusal(core: &Core) -> Option<String> {
    match crate::settings::load() {
        Ok(s) => linked_refusal_from(core, &s),
        Err(_) => Some("Settings can't be read, so Review and Build can't be turned on here".into()),
    }
}

/// Refusal check for a `POST /api/settings` patch evaluated against the
/// settings **as patched**: a single patch setting both
/// `execution.control` and `review.enabled=true` (or `build.paused=false`) is
/// refused, and unreadable settings fail closed.
pub fn linked_refusal_for_patch(core: &Core, patch: &Value) -> Option<String> {
    let current = match crate::settings::load() {
        Ok(s) => s,
        Err(_) => return Some("Settings can't be read, so Review and Build can't be turned on here".into()),
    };
    let effective = apply_control_from_patch(&current, patch);
    linked_refusal_from(core, &effective)
}

fn apply_control_from_patch(current: &Value, patch: &Value) -> Value {
    let mut effective = current.clone();
    if let Some(obj) = patch.as_object() {
        let mut m = obj.clone();
        m.remove("expect");
        if let Ok(validated) = registry::validate_patch(&m)
            && let Some(val) = validated.settings_patch.get("execution").and_then(|e| e.get("control"))
        {
            if !effective.is_object() {
                effective = serde_json::json!({});
            }
            let root = effective.as_object_mut().unwrap();
            let exec = root.entry("execution").or_insert_with(|| serde_json::json!({}));
            if !exec.is_object() {
                *exec = serde_json::json!({});
            }
            exec.as_object_mut().unwrap().insert("control".into(), val.clone());
        }
    }
    effective
}

// ---- refuse execution.control changes while live v2 rounds exist -------------------------

/// One live v2 Review or Build round blocking a change to `execution.control`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveRound {
    pub controller: String,
    pub label: String,
}

/// Controller-registered probe reading live v2 rounds from the store.
pub type LiveRoundsProbe = Arc<dyn Fn(&Connection) -> Vec<LiveRound> + Send + Sync>;

fn live_round_probes() -> &'static Mutex<BTreeMap<String, LiveRoundsProbe>> {
    static P: OnceLock<Mutex<BTreeMap<String, LiveRoundsProbe>>> = OnceLock::new();
    P.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Register a controller's live-v2-round probe (Review's and Build's).
pub fn register_live_rounds(controller: &str, probe: LiveRoundsProbe) {
    live_round_probes().lock().unwrap_or_else(|e| e.into_inner()).insert(controller.to_ascii_lowercase(), probe);
}

#[cfg(test)]
pub(crate) fn unregister_live_rounds(controller: &str) {
    live_round_probes().lock().unwrap_or_else(|e| e.into_inner()).remove(&controller.to_ascii_lowercase());
}

fn default_live_review_rounds(c: &Connection) -> Vec<LiveRound> {
    let Ok(mut st) = c.prepare("SELECT key, body FROM review_prs ORDER BY key") else {
        return Vec::new();
    };
    let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (key, body) in rows.flatten() {
        let Ok(v) = serde_json::from_str::<Value>(&body) else { continue };
        if v.get("engine").and_then(Value::as_str) == Some("v1") {
            continue;
        }
        let state = v.get("state").and_then(Value::as_str).unwrap_or("");
        // A posted review waits on the PR's author, and an unrequested one on
        // a new request: no round runs. A linked hub never starts their next
        // round (`review::watch::apply`), so they don't hold the switch, and
        // `wh review dismiss` couldn't clear them if they did.
        if !matches!(state, "merged" | "closed" | "cleaned" | "dismissed" | "done" | "ended" | "posted" | "unrequested") {
            out.push(LiveRound { controller: "Review".into(), label: key });
        }
    }
    out
}

fn default_live_build_rounds(c: &Connection) -> Vec<LiveRound> {
    let Ok(mut st) = c.prepare("SELECT docket, body FROM build_tasks ORDER BY docket") else {
        return Vec::new();
    };
    let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (docket, body) in rows.flatten() {
        let Ok(v) = serde_json::from_str::<Value>(&body) else { continue };
        if v.get("engine").and_then(Value::as_str) == Some("v1") {
            continue;
        }
        let state = v.get("state").and_then(Value::as_str).unwrap_or("");
        if !matches!(state, "merged" | "closed" | "discarded" | "done" | "ended") {
            out.push(LiveRound { controller: "Build".into(), label: docket });
        }
    }
    out
}

/// Every live v2 Review or Build round on this hub: calls any registered
/// controller probe and falls back to reading `review_prs` and `build_tasks`.
pub fn live_v2_rounds(c: &Connection) -> Vec<LiveRound> {
    let probes: BTreeMap<String, LiveRoundsProbe> = live_round_probes().lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut out = Vec::new();
    if let Some(p) = probes.get("review") {
        out.extend(p(c));
    } else {
        out.extend(default_live_review_rounds(c));
    }
    if let Some(p) = probes.get("build") {
        out.extend(p(c));
    } else {
        out.extend(default_live_build_rounds(c));
    }
    for (name, p) in &probes {
        if !matches!(name.as_str(), "review" | "build") {
            out.extend(p(c));
        }
    }
    out
}

pub fn format_live_rounds(rounds: &[LiveRound]) -> String {
    let shown: Vec<String> = rounds.iter().take(6).map(|r| format!("{} {}", r.controller, r.label)).collect();
    if rounds.len() > 6 { format!("{}, and {} more", shown.join(", "), rounds.len() - 6) } else { shown.join(", ") }
}

fn format_live_rounds_refusal(rounds: &[LiveRound]) -> String {
    format!("Can't change execution.control while fleet rounds are live ({}): finish or cancel them first", format_live_rounds(rounds))
}

/// Warning text when a hand edit to `settings.json` changed `execution.control`
/// while live v2 rounds are active on this hub.
pub fn control_change_hand_edit_warning(core: &Core, before: &Value, after: &Value) -> Option<String> {
    if registry::control_from(before) == registry::control_from(after) {
        return None;
    }
    let rounds = live_v2_rounds(core.store.conn());
    if rounds.is_empty() {
        return None;
    }
    Some(format!("settings: execution.control changed on disk while fleet rounds are live ({}): finish or cancel them first", format_live_rounds(&rounds)))
}

/// The refusal when `next` changes `execution.control` relative to `current`
/// while live v2 Review or Build rounds exist on this hub.
pub fn control_change_refusal(core: &Core, current: &Value, next: &Value) -> Option<String> {
    if registry::control_from(current) == registry::control_from(next) {
        return None;
    }
    let rounds = live_v2_rounds(core.store.conn());
    if rounds.is_empty() {
        return None;
    }
    Some(format_live_rounds_refusal(&rounds))
}

/// The refusal for a `POST /api/settings` patch that changes `execution.control`.
pub fn control_change_refusal_for_patch(core: &Core, patch: &Value) -> Option<String> {
    let touches_control = patch.get("execution").and_then(|e| e.get("control")).is_some();
    if !touches_control {
        return None;
    }
    let current = match crate::settings::load() {
        Ok(s) => s,
        Err(_) => return Some("Settings can't be read, so execution.control can't be changed here".into()),
    };
    let next = apply_control_from_patch(&current, patch);
    control_change_refusal(core, &current, &next)
}

/// In-memory and store check for restoring a parsed `settings.json` history
/// entry (`restored`), with `current` already read off the hub lock.
pub fn refuse_restored_settings(core: &Core, id: &str, current: Option<&Value>, restored: &Value) -> anyhow::Result<()> {
    if !live_v2_rounds(core.store.conn()).is_empty() {
        let current = current.ok_or_else(|| anyhow::anyhow!("Settings can't be read, so restoring {id} while fleet rounds are live is refused"))?;
        if let Some(msg) = control_change_refusal(core, current, restored) {
            anyhow::bail!("{msg}");
        }
    }
    let Some(msg) = linked_refusal_from(core, restored) else {
        return Ok(());
    };
    let turns_on_in_doc = restored.pointer("/review/enabled").and_then(Value::as_bool) == Some(true) || restored.pointer("/build/paused").and_then(Value::as_bool) == Some(false);
    let on_in_meta = controllers::on(core, Ctl::Review) || (build_configured(core) && controllers::on(core, Ctl::Build));
    if turns_on_in_doc || on_in_meta {
        anyhow::bail!("{msg}");
    }
    Ok(())
}

/// Refuse restoring a `settings.json` history entry when it cannot be read or
/// parsed (fails closed), when it changes `execution.control` while
/// live v2 rounds exist, or when the restored settings have
/// `execution.control` set while Review or Build is turned on (in the restored
/// document or already on in this hub's meta).
pub fn refuse_history_restore(core: &Core, id: &str) -> anyhow::Result<()> {
    if !crate::settings::history::is_settings(id) {
        return Ok(());
    }
    let text = crate::settings::history::read(id).map_err(|_| anyhow::anyhow!("History entry {id} can't be read, so restoring it is refused"))?;
    let restored: Value = serde_json::from_str(&text).map_err(|_| anyhow::anyhow!("History entry {id} can't be parsed, so restoring it is refused"))?;
    let current = crate::settings::load().ok();
    refuse_restored_settings(core, id, current.as_ref(), &restored)
}

/// The full intake gate: `role::intake && publisher booted && controllers::on && controllers::may_run`.
pub async fn may_intake(shared: &Shared, ctl: Ctl) -> bool {
    let local_ok = {
        let core = shared.lock();
        intake(&core) && !super::publisher::boot_pending(core.store.conn()) && controllers::on(&core, ctl)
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

        // An unreadable/corrupt settings file fails closed for BOTH intake() and linked_refusal().
        std::fs::write(&settings_path, "{not valid json").unwrap();
        assert!(!intake(&core), "corrupt settings must fail closed with intake() == false");
        assert!(linked_refusal(&core).is_some(), "corrupt settings must fail closed with linked_refusal().is_some()");
        assert!(linked_refusal_for_patch(&core, &json!({ "review": { "enabled": true } })).is_some(), "corrupt settings must fail closed for linked_refusal_for_patch");

        // linked_refusal_for_patch checks settings as patched (both adding and clearing execution.control).
        std::fs::write(&settings_path, "{}").unwrap();
        assert!(linked_refusal_for_patch(&core, &json!({ "review": { "enabled": true } })).is_none());
        assert_eq!(
            linked_refusal_for_patch(&core, &json!({ "execution": { "control": "https://studio.ts.net" }, "review": { "enabled": true } })).as_deref(),
            Some("Review and Build take new work on the Studio (studio): turn them on there"),
        );
        std::fs::write(&settings_path, r#"{"execution":{"control":"https://studio.ts.net"}}"#).unwrap();
        assert!(linked_refusal_for_patch(&core, &json!({ "execution": { "control": "" }, "review": { "enabled": true } })).is_none());

        // refuse_history_restore fails closed on missing or corrupt settings.json history entries.
        assert!(refuse_history_restore(&core, "settings.json.20261213T000000Z").is_err(), "missing history entry must fail closed");
        let hist_dir = dir.join(".history");
        std::fs::create_dir_all(&hist_dir).unwrap();
        std::fs::write(hist_dir.join("settings.json.20261213T000001Z"), "{corrupt json").unwrap();
        assert!(refuse_history_restore(&core, "settings.json.20261213T000001Z").is_err(), "unparseable history entry must fail closed");
    }

    #[test]
    fn r2_v22_registered_live_round_probe_refuses_control_change() {
        let _lock = crate::settings::ENV_LOCK.blocking_lock();
        let core = crate::hub::test_core();
        struct Unreg;
        impl Drop for Unreg {
            fn drop(&mut self) {
                unregister_live_rounds("test_v22");
            }
        }
        register_live_rounds("test_v22", Arc::new(|_| vec![LiveRound { controller: "Review".into(), label: "acme/api#99".into() }]));
        let _u = Unreg;
        let cur = json!({});
        let next = json!({ "execution": { "control": "https://studio.ts.net" } });
        let msg = control_change_refusal(&core, &cur, &next).expect("registered probe must refuse");
        assert!(msg.contains("Review acme/api#99") && msg.contains("finish or cancel them first"), "{msg}");
        assert!(control_change_refusal(&core, &cur, &cur).is_none(), "no-op control value passes");
    }

    #[test]
    fn r3_7_fallback_probes_treat_missing_engine_as_v2() {
        let _lock = crate::settings::ENV_LOCK.blocking_lock();
        let core = crate::hub::test_core();
        let c = core.store.conn();
        // Rows with no `engine` field default to v2 (`effective_engine` semantics).
        c.execute(
            "INSERT INTO review_prs (key, repo, pr, docket, body, updated_at) VALUES ('acme/api#201', 'acme/api', 201, 'D-201', ?1, '2026-12-16T12:00:00Z')",
            [json!({ "state": "reviewing" }).to_string()],
        )
        .unwrap();
        c.execute("INSERT INTO build_tasks (docket, body, updated_at) VALUES ('D-202', ?1, '2026-12-16T12:00:00Z')", [json!({ "state": "running" }).to_string()]).unwrap();
        // Explicit `engine: "v1"` rows are skipped.
        c.execute(
            "INSERT INTO review_prs (key, repo, pr, docket, body, updated_at) VALUES ('acme/api#203', 'acme/api', 203, 'D-203', ?1, '2026-12-16T12:00:00Z')",
            [json!({ "engine": "v1", "state": "reviewing" }).to_string()],
        )
        .unwrap();
        c.execute("INSERT INTO build_tasks (docket, body, updated_at) VALUES ('D-204', ?1, '2026-12-16T12:00:00Z')", [json!({ "engine": "v1", "state": "running" }).to_string()])
            .unwrap();

        let live = live_v2_rounds(c);
        assert_eq!(live, vec![LiveRound { controller: "Review".into(), label: "acme/api#201".into() }, LiveRound { controller: "Build".into(), label: "D-202".into() },]);
    }

    /// A review that's posted (waiting on the author) or unrequested runs no
    /// round, so it doesn't hold `execution.control`; queued and reviewing do.
    /// A MacBook Pro with reviews posted weeks ago could never enroll for real.
    #[test]
    fn posted_and_unrequested_reviews_dont_hold_the_control_switch() {
        let _lock = crate::settings::ENV_LOCK.blocking_lock();
        let core = crate::hub::test_core();
        let c = core.store.conn();
        for (n, state, phase) in [(301, "posted", Some("awaiting")), (302, "posted", None), (303, "unrequested", None), (304, "queued", None), (305, "reviewing", Some("checking"))]
        {
            let mut body = json!({ "state": state });
            if let Some(p) = phase {
                body["phase"] = json!(p);
            }
            c.execute(
                "INSERT INTO review_prs (key, repo, pr, docket, body, updated_at) VALUES (?1, 'acme/api', ?2, ?3, ?4, '2026-12-17T12:00:00Z')",
                rusqlite::params![format!("acme/api#{n}"), n, format!("D-{n}"), body.to_string()],
            )
            .unwrap();
        }
        let live: Vec<String> = live_v2_rounds(c).into_iter().map(|r| r.label).collect();
        assert_eq!(live, vec!["acme/api#304".to_string(), "acme/api#305".to_string()]);
        let next = json!({ "execution": { "control": "https://studio.ts.net" } });
        let msg = control_change_refusal(&core, &json!({}), &next).expect("queued and reviewing still refuse");
        assert!(!msg.contains("#301") && !msg.contains("#302") && !msg.contains("#303"), "{msg}");
    }
}
