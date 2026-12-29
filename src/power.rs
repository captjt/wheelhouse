//! Keeping the Mac awake for its agents (`power.keep_awake`).
//!
//! Locking the screen stops nothing: the hub, Rex, the agents in
//! their panes and Tailscale all keep running. Sleep stops them. A locked
//! Mac turns its display off, and once the display is off macOS sleeps it
//! after its idle timer, so nothing can come in from your phone, no
//! check, review or push runs, and agents waiting for a reply stay stuck.
//! With the setting on, the hub holds a macOS power assertion of the kind
//! `caffeinate -i` takes (PreventUserIdleSystemSleep): no idle sleep while
//! the hub runs. The display still turns off, and the lock screen still
//! locks. Closing the lid still sleeps a laptop with no external display:
//! no app can stop that.
//!
//! On battery the hub lets go unless `power.on_battery` is on as well. macOS
//! drops every assertion when the process holding it exits, so a hub that
//! stops or crashes never leaves the Mac awake.

use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Value, json};

use crate::hub::Shared;

/// The setting that turns it on.
pub const KEY: &str = "power.keep_awake";
/// Overrides (and locks) `power.keep_awake`: `on` or `off`.
pub const ENV: &str = "WH_KEEP_AWAKE";

/// How often the hub looks again without a settings change: often enough to
/// notice the charger coming out within a minute or so.
const TICK: Duration = Duration::from_secs(20);

/// What macOS says the Mac runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Ac,
    Battery,
    /// No answer: a desktop with no power source info, or the call failed.
    /// Treated like AC, since a Mac that can't say runs on mains.
    Unknown,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Source::Ac => "ac",
            Source::Battery => "battery",
            Source::Unknown => "unknown",
        }
    }
}

/// Read this Mac's current power source (`Ac`, `Battery`, or `Unknown`) via IOKit.
pub fn current_source() -> Source {
    sys::source()
}

/// What the hub should be doing, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Want {
    /// The setting is off.
    Off,
    /// On, but on battery without `power.on_battery`.
    Battery,
    /// Hold the assertion.
    Awake,
}

/// The decision itself, apart from macOS.
pub fn decide(keep: bool, on_battery: bool, source: Source) -> Want {
    match (keep, source) {
        (false, _) => Want::Off,
        (true, Source::Battery) if !on_battery => Want::Battery,
        (true, _) => Want::Awake,
    }
}

/// Parse `WH_KEEP_AWAKE`. Anything that isn't a clear off is on: a variable
/// set to turn it on shouldn't fail quietly on a typo like `yes`.
pub fn parse_switch(v: &str) -> bool {
    let v = v.trim();
    !(v.is_empty() || v == "off" || v == "0" || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("no"))
}

/// Optional live power overrides pushed by a control plane to this Mac's worker
/// (`config.v1`: `power_keep_awake`, `power_on_battery`). `WH_KEEP_AWAKE` env var
/// still wins over everything.
static WORKER_OVERRIDE: Mutex<Option<(Option<bool>, Option<bool>)>> = Mutex::new(None);

/// Apply live worker-config power overrides (pass `None` for either field to fall
/// back to local `settings.json`) and immediately sync macOS power assertions.
pub fn set_worker_override(keep_awake: Option<bool>, on_battery: Option<bool>) {
    {
        let mut o = WORKER_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner());
        *o = if keep_awake.is_none() && on_battery.is_none() { None } else { Some((keep_awake, on_battery)) };
    }
    sync();
}

/// `power.keep_awake` and `power.on_battery`, both off by default, with
/// `WH_KEEP_AWAKE` winning over the first, then any live worker override, then
/// `settings.json`. `None` while `settings.json` is there but can't be read or
/// parsed (a hand edit half done): the hub keeps what it had, rather than letting
/// the Mac sleep under someone mid-edit.
fn read() -> Option<(bool, bool)> {
    let raw = match std::fs::read_to_string(crate::settings::path()) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => return None,
    };
    let set: Value = if raw.trim().is_empty() { json!({}) } else { serde_json::from_str(&raw).ok()? };
    let ov = *WORKER_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner());
    let keep = match std::env::var(ENV) {
        Ok(v) => parse_switch(&v),
        Err(_) => ov.and_then(|(k, _)| k).unwrap_or_else(|| set["power"]["keep_awake"].as_bool().unwrap_or(false)),
    };
    let battery = ov.and_then(|(_, b)| b).unwrap_or_else(|| set["power"]["on_battery"].as_bool().unwrap_or(false));
    Some((keep, battery))
}

/// `power.keep_awake` as the hub reads it (off when it can't).
#[cfg(test)]
pub fn keep_awake() -> bool {
    read().is_some_and(|(keep, _)| keep)
}

/// `power.on_battery` as the hub reads it (off when it can't).
#[cfg(test)]
pub fn on_battery() -> bool {
    read().is_some_and(|(_, battery)| battery)
}

/// What the hub holds now, shared by its loop and `GET /api/setup`.
struct State {
    /// The assertion's id while the hub holds one.
    held: Option<u32>,
    want: Want,
    source: Source,
    /// The two settings when the hub last read them.
    keep: bool,
    on_battery: bool,
    /// The last time macOS refused to make the assertion, in words.
    error: Option<String>,
}

impl State {
    const fn new() -> Self {
        State { held: None, want: Want::Off, source: Source::Unknown, keep: false, on_battery: false, error: None }
    }
}

static STATE: Mutex<State> = Mutex::new(State::new());

fn state() -> std::sync::MutexGuard<'static, State> {
    // Nothing panics while holding it, but a poisoned lock must not stop
    // the hub from letting the Mac sleep.
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Read the setting and the power source, and take or let go of the
/// assertion to match. Cheap: a file read and two IOKit calls.
pub fn sync() {
    // Read under the lock: the loop and `GET /api/setup` both sync, and a
    // read taken before the other's step must not undo it.
    let mut st = state();
    let (source, read) = (sys::source(), read());
    settle(&mut st, read, source);
}

/// [`step`] from what was read, or from what was read last when it couldn't be.
fn settle(st: &mut State, read: Option<(bool, bool)>, source: Source) {
    let (keep, battery) = read.unwrap_or((st.keep, st.on_battery));
    (st.keep, st.on_battery) = (keep, battery);
    step(st, decide(keep, battery, source), source);
}

fn apply(want: Want, source: Source) {
    step(&mut state(), want, source);
}

/// One step toward `want`: take the assertion, let it go, or leave it.
fn step(st: &mut State, want: Want, source: Source) {
    st.source = source;
    st.want = want;
    match (want, st.held) {
        (Want::Awake, None) => match sys::hold() {
            Ok(id) => {
                st.held = Some(id);
                st.error = None;
                say!("keeping this Mac awake ({KEY} is on)");
            }
            Err(e) => {
                if st.error.as_deref() != Some(e.as_str()) {
                    say!("can't keep this Mac awake: {e}");
                }
                st.error = Some(e);
            }
        },
        (Want::Off | Want::Battery, Some(id)) => {
            sys::release(id);
            st.held = None;
            st.error = None;
            say!("letting this Mac sleep again ({})", if want == Want::Battery { "on battery" } else { "keep awake is off" });
        }
        (Want::Off | Want::Battery, None) => st.error = None,
        (Want::Awake, Some(_)) => {}
    }
}

/// For `GET /api/setup`: [`sync`], then [`report`], so a change made in
/// Settings shows the moment Settings reads it again.
pub fn status() -> Value {
    sync();
    report()
}

/// The setting, the power source, whether the hub holds the Mac awake, and
/// one sentence saying so, as the hub's loop last left them (at most [`TICK`]
/// old). For `GET /api/status`, which mustn't wait on a file or IOKit.
pub fn report() -> Value {
    // As `read` and the settings schema see it: set, and readable.
    let locked_by = std::env::var(ENV).ok().map(|_| ENV);
    let st = state();
    let holding = st.held.is_some();
    let (state, note) = match (st.want, holding, &st.error) {
        (Want::Awake, true, _) => {
            ("awake", "Keeping this Mac awake while the hub runs. The display still turns off, and closing the lid still sleeps it without an external display.".to_string())
        }
        (Want::Awake, false, Some(e)) => ("failed", format!("macOS wouldn't keep this Mac awake: {e}")),
        (Want::Awake, false, None) => ("failed", "macOS wouldn't keep this Mac awake.".to_string()),
        (Want::Battery, _, _) => ("battery", "On battery, so the Mac sleeps as usual. It stays awake again once it's on power, or turn on Also on battery.".to_string()),
        (Want::Off, _, _) => ("off", "Off: the Mac sleeps as usual when it's idle or locked, and agents stop until it wakes.".to_string()),
    };
    json!({
        "enabled": st.want != Want::Off,
        "on_battery": st.on_battery,
        "source": st.source.name(),
        "holding": holding,
        "state": state,
        "note": note,
        "locked_by": locked_by,
    })
}

/// Whether a `settings` event's changed key can move `power.*`: the key
/// itself, or `settings.json` changed whole (a hand edit, a reset, a
/// restore from history).
fn touches_power(key: &str) -> bool {
    key.starts_with("power.") || key == "file:settings.json"
}

/// The hub's loop: look again on every change that can move a `power.*`
/// setting, and every [`TICK`] for the charger.
pub async fn run(shared: Shared) {
    let mut rx = shared.lock().events.subscribe();
    loop {
        // A file read and IOKit calls: off the async workers.
        let _ = tokio::task::spawn_blocking(sync).await;
        let wait = async {
            loop {
                match rx.recv().await {
                    Ok(ev) if ev["type"] == "settings" && ev["changed"].as_array().is_some_and(|c| c.iter().any(|k| k.as_str().is_some_and(touches_power))) => {
                        return true;
                    }
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => return true,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return false,
                }
            }
        };
        tokio::select! {
            open = wait => {
                if !open {
                    let source = state().source;
                    apply(Want::Off, source);
                    return;
                }
            }
            _ = tokio::time::sleep(TICK) => {}
        }
    }
}

/// macOS: IOKit's power assertions and power sources.
#[cfg(target_os = "macos")]
mod sys {
    use std::ffi::{c_char, c_void};

    use super::Source;

    type CFTypeRef = *const c_void;
    type CFStringRef = *const c_void;

    const UTF8: u32 = 0x0800_0100; // kCFStringEncodingUTF8
    const LEVEL_ON: u32 = 255; // kIOPMAssertionLevelOn

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithBytes(alloc: CFTypeRef, bytes: *const u8, len: isize, encoding: u32, external: u8) -> CFStringRef;
        fn CFStringGetCString(s: CFStringRef, buf: *mut c_char, size: isize, encoding: u32) -> u8;
        fn CFRelease(cf: CFTypeRef);
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(kind: CFStringRef, level: u32, name: CFStringRef, id: *mut u32) -> i32;
        fn IOPMAssertionRelease(id: u32) -> i32;
        fn IOPSCopyPowerSourcesInfo() -> CFTypeRef;
        fn IOPSGetProvidingPowerSourceType(snapshot: CFTypeRef) -> CFStringRef;
    }

    /// A CFString the caller owns, released on drop.
    struct CfString(CFStringRef);

    impl CfString {
        fn new(s: &str) -> Option<Self> {
            // SAFETY: the bytes are valid UTF-8 for their length; a null
            // allocator means the default one.
            let r = unsafe { CFStringCreateWithBytes(std::ptr::null(), s.as_ptr(), s.len() as isize, UTF8, 0) };
            (!r.is_null()).then(|| CfString(r))
        }
    }

    impl Drop for CfString {
        fn drop(&mut self) {
            // SAFETY: we made it with a Create call, and release it once.
            unsafe { CFRelease(self.0) }
        }
    }

    pub fn hold() -> Result<u32, String> {
        let kind = CfString::new("PreventUserIdleSystemSleep").ok_or("couldn't make the assertion's type")?;
        let name = CfString::new("Wheelhouse keeps this Mac awake for its agents (Settings, Setup, Keep this Mac awake)").ok_or("couldn't make the assertion's name")?;
        let mut id: u32 = 0;
        // SAFETY: both strings live past the call; `id` is a valid out pointer.
        let r = unsafe { IOPMAssertionCreateWithName(kind.0, LEVEL_ON, name.0, &mut id) };
        if r == 0 { Ok(id) } else { Err(format!("IOPMAssertionCreateWithName returned {r:#x}")) }
    }

    pub fn release(id: u32) {
        // SAFETY: an id IOKit gave us, released once. A failure means it's
        // gone already, which is what we want.
        let _ = unsafe { IOPMAssertionRelease(id) };
    }

    pub fn source() -> Source {
        // SAFETY: the snapshot is ours to release (a Copy call). The type
        // string follows the Get rule: it belongs to the snapshot, so we read
        // it before releasing the snapshot and never release it ourselves.
        unsafe {
            let snap = IOPSCopyPowerSourcesInfo();
            if snap.is_null() {
                return Source::Unknown;
            }
            let t = IOPSGetProvidingPowerSourceType(snap);
            let mut buf = [0 as c_char; 64];
            let ok = !t.is_null() && CFStringGetCString(t, buf.as_mut_ptr(), buf.len() as isize, UTF8) != 0;
            CFRelease(snap);
            if !ok {
                return Source::Unknown;
            }
            match std::ffi::CStr::from_ptr(buf.as_ptr()).to_bytes() {
                b"AC Power" | b"UPS Power" => Source::Ac,
                b"Battery Power" => Source::Battery,
                _ => Source::Unknown,
            }
        }
    }
}

/// Anywhere else: nothing to hold.
#[cfg(not(target_os = "macos"))]
mod sys {
    use super::Source;

    pub fn hold() -> Result<u32, String> {
        Err("keeping the computer awake works on macOS only".into())
    }

    pub fn release(_id: u32) {}

    pub fn source() -> Source {
        Source::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decides_from_the_setting_and_the_power_source() {
        for s in [Source::Ac, Source::Battery, Source::Unknown] {
            assert_eq!(decide(false, false, s), Want::Off, "off is off on {s:?}");
            assert_eq!(decide(false, true, s), Want::Off, "on battery alone doesn't turn it on, on {s:?}");
        }
        assert_eq!(decide(true, false, Source::Ac), Want::Awake);
        assert_eq!(decide(true, false, Source::Unknown), Want::Awake, "a Mac that can't say runs on mains");
        assert_eq!(decide(true, false, Source::Battery), Want::Battery, "lets go on battery unless asked");
        assert_eq!(decide(true, true, Source::Battery), Want::Awake);
    }

    #[test]
    fn wakes_for_power_keys_and_whole_file_changes_only() {
        assert!(touches_power("power.keep_awake") && touches_power("power.on_battery"));
        assert!(touches_power("file:settings.json"), "a hand edit, reset or restore");
        assert!(!touches_power("notify.enabled") && !touches_power("file:review.lua"));
    }

    #[test]
    fn the_env_switch_reads_like_the_others() {
        for on in ["on", "1", "true", "TRUE", "yes", " on "] {
            assert!(parse_switch(on), "{on:?}");
        }
        for off in ["off", "0", "false", "False", "no", "", "  "] {
            assert!(!parse_switch(off), "{off:?}");
        }
    }

    /// A real assertion, held and let go: it shows in `pmset -g assertions`
    /// for a moment and goes when released (or when the test process exits).
    #[cfg(target_os = "macos")]
    #[test]
    fn holds_and_releases_a_real_assertion() {
        let id = sys::hold().expect("macOS makes the assertion");
        assert_ne!(id, 0);
        sys::release(id);
        // Releasing again is harmless: the hub never does, but it mustn't crash.
        sys::release(id);
        let _ = sys::source();
    }

    #[test]
    fn an_unreadable_settings_file_keeps_what_the_hub_had() {
        let mut st = State::new();
        settle(&mut st, Some((true, false)), Source::Ac);
        assert_eq!(st.want, Want::Awake);
        let held = st.held;
        settle(&mut st, None, Source::Ac);
        assert_eq!((st.want, st.held), (Want::Awake, held), "a half-done edit doesn't let the Mac sleep");
        settle(&mut st, None, Source::Battery);
        assert_eq!(st.want, Want::Battery, "the charger still counts");
        settle(&mut st, Some((false, false)), Source::Ac);
        assert_eq!((st.want, st.held), (Want::Off, None));
    }

    #[test]
    fn steps_take_and_let_go_once() {
        // A State of its own: the hub's is shared with every test that reads
        // /api/setup.
        let mut st = State::new();
        step(&mut st, Want::Off, Source::Ac);
        assert!(st.held.is_none());
        step(&mut st, Want::Awake, Source::Ac);
        let first = st.held;
        if cfg!(target_os = "macos") {
            assert!(first.is_some(), "holds on AC");
            step(&mut st, Want::Awake, Source::Ac);
            assert_eq!(st.held, first, "doesn't take a second one");
        } else {
            assert!(st.error.is_some(), "says why elsewhere");
        }
        step(&mut st, Want::Battery, Source::Battery);
        assert!(st.held.is_none(), "lets go on battery");
        assert_eq!((st.want, st.source), (Want::Battery, Source::Battery));
        step(&mut st, Want::Off, Source::Ac);
        assert!(st.held.is_none() && st.error.is_none());
    }
}
