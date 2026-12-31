//! The worker end to end: the real `wh`
//! binary as the wrapper, in panes `scripts/fake-rex` really runs
//! (`exec_argv`), calling the worker's real local endpoint on a socket of
//! the test's own, with the hub's real Rex follower keeping the mirror the
//! worker reads. A stand-in control plane (`Admit`, and commands applied
//! directly) plays admission's and dispatch's parts.

use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::journal::random_id;
use super::observe::{MirrorObserve, PaneView, Seen};
use super::recover::{Facts, Pass, Step, judge};
use super::{Admission, Admit, ExecStart, Settings, Worker};
use crate::execution::codes::ReasonCode;
use crate::execution::ids::{ActivationId, AttemptRef, BindingId, BootId, CommandId, ControlId, CorrelationId, OfferId, RunId};
use crate::execution::input::{Delivery, DeliveryDisposition, DeliveryKind};
use crate::execution::journal::{CreateOutcome, ExecReport, WrapperRegistration};
use crate::execution::spec::{AgentProfile, Resources, RoleSpec, WorkspaceSpec};
use crate::execution::transition::Evidence;
use crate::execution::wire::{Activate, Bind, Cancel, Command, Lane, Launch, Offer, Place, Prepare, Settle, WireCommand};
use crate::execution::workspace::WorkspaceKey;
use crate::hub::Shared;

/// The `wh` binary cargo built beside this test (an integration test needs
/// it, so `cargo test` always builds it first).
fn wh_bin() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    // The profile's folder (`target/debug`), wherever cargo put this test under it.
    let bin = exe.ancestors().skip(1).map(|d| d.join("wh")).find(|p| p.is_file());
    bin.unwrap_or_else(|| panic!("no wh binary beside {}: run `cargo test` (or `cargo build`) so cargo builds it", exe.display()))
}

/// A stand-in for the control plane's admission (`started_embedded`).
#[derive(Default)]
pub(super) struct FakeAdmit {
    answers: Mutex<VecDeque<Admission>>,
    pub calls: Mutex<Vec<ExecStart>>,
    pub failed: Mutex<Vec<(ExecStart, String)>>,
}

impl Admit for FakeAdmit {
    fn started(&self, s: &ExecStart) -> Admission {
        self.calls.lock().unwrap().push(s.clone());
        self.answers.lock().unwrap().pop_front().unwrap_or(Admission::Admitted)
    }
    fn exec_failed(&self, s: &ExecStart, why: &str) {
        self.failed.lock().unwrap().push((s.clone(), why.to_string()));
    }
}

struct World(PathBuf);

impl World {
    fn read(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(&self.0).unwrap()).unwrap()
    }

    /// Change the world as fake-rex does: one writer at a time.
    fn edit(&self, f: impl FnOnce(&mut Value)) {
        let lock = PathBuf::from(format!("{}.lock", self.0.display()));
        while std::fs::create_dir(&lock).is_err() {
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut v = self.read();
        f(&mut v);
        std::fs::write(&self.0, v.to_string()).unwrap();
        std::fs::remove_dir(&lock).unwrap();
    }

    fn blocks(&self) -> Vec<Value> {
        let v = self.read();
        v["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|s| s["windows"].as_array().cloned().unwrap_or_default())
            .flat_map(|w| w["blocks"].as_array().cloned().unwrap_or_default())
            .collect()
    }

    fn block(&self, id: &str) -> Option<Value> {
        self.blocks().into_iter().find(|b| b["block_id"] == id)
    }
}

struct Harness {
    dir: crate::hub::TestDir,
    _env: crate::settings::EnvGuard,
    work: PathBuf,
    world: World,
    shared: Shared,
    w: Worker,
    admit: Arc<FakeAdmit>,
    control: ControlId,
    seq: Mutex<u64>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
        // The programs fake-rex runs end with their panes.
        for b in self.world.blocks() {
            if let Some(pid) = b["pid"].as_u64() {
                kill9(pid as u32, &self.dir.0);
            }
        }
    }
}

/// End a program a fake-rex pane runs.
fn kill9(pid: u32, owner: &Path) {
    crate::control::dispatch::tests::kill_pane_pid(u64::from(pid), owner);
}

impl Harness {
    /// A scratch worker: its own state, socket and fake-rex world (one
    /// whose new panes really run their argv), the hub's follower on it.
    async fn new(tag: &str, world: Value, tune: impl FnOnce(&mut Settings)) -> Harness {
        let mut h = Harness::unserved(tag, world, tune).await;
        h.serve();
        h
    }

    /// As `new`, with the worker's socket not served yet: a wrapper retries
    /// its registration while the socket is down.
    async fn unserved(tag: &str, world: Value, tune: impl FnOnce(&mut Settings)) -> Harness {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-w{tag}-{}", random_id().short())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let bin = dir.0.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::os::unix::fs::symlink("/bin/sleep", bin.join("sleep")).unwrap();
        let work = dir.0.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let world_path = dir.0.join("world.json");
        let mut wv = json!({ "sessions": [], "exec_argv": true, "host_id": "host-m1c", "instance_id": "rex-boot-1", "home": dir.0 });
        for (k, v) in world.as_object().cloned().unwrap_or_default() {
            wv[k] = v;
        }
        std::fs::write(&world_path, wv.to_string()).unwrap();
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");
        let env = crate::settings::EnvGuard::set(&[("WH_REX", Some(&fake)), ("WH_WORLD", Some(&world_path))]);
        let shared = Shared::new(crate::hub::test_core());
        let tasks = vec![tokio::spawn(crate::runtime::rex::follow(shared.clone()))];
        let sock = dir.0.join("w.sock");
        let mut settings = Settings::new(wh_bin(), sock.clone());
        settings.path = Some("/usr/bin:/bin:/usr/sbin:/sbin".into());
        settings.gone_grace = Duration::from_millis(600);
        settings.tick = Duration::from_millis(200);
        tune(&mut settings);
        let w = Worker::open(&dir.0.join("worker"), settings, Arc::new(MirrorObserve(shared.clone())), super::rex::RexAdapter::open(super::rex::RexSetting::Cli)).unwrap();
        let admit = Arc::new(FakeAdmit::default());
        w.set_admit(admit.clone());
        let h = Harness { dir, _env: env, work, world: World(world_path), shared, w, admit, control: ControlId(random_id()), seq: Mutex::new(0), tasks };
        h.until("the follower reads fake-rex", || h.w.observe.coverage() == crate::mirror::Coverage::Complete).await;
        let _ = h.w.rex.refresh().await;
        h
    }

    fn serve(&mut self) {
        let listener = tokio::net::UnixListener::bind(&self.w.settings.socket).unwrap();
        let app = super::local::router(self.w.clone()).layer(axum::Extension(crate::peer::OnSocket));
        self.tasks.push(tokio::spawn(async move {
            let _ = super::local::serve(listener, app).await;
        }));
    }

    async fn until(&self, what: &str, mut f: impl FnMut() -> bool) {
        for _ in 0..600 {
            if f() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("timed out waiting until {what}; world: {}", self.world.read());
    }

    /// As `until`, for a check that runs the worker's own passes.
    async fn eventually(&self, what: &str, mut f: impl AsyncFnMut() -> bool) {
        for _ in 0..300 {
            if f().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("timed out waiting until {what}; world: {}", self.world.read());
    }

    fn cmd(&self, body: Command) -> WireCommand {
        let mut s = self.seq.lock().unwrap();
        *s += 1;
        WireCommand { cmd_seq: *s, command: CommandId(random_id()), lane: Lane::Run, attempt: None, expected_revision: None, body }
    }

    /// Apply a command, then wait for a create it started (a Bind's runs
    /// as a task of its own).
    async fn apply(&self, body: Command) {
        let c = self.cmd(body);
        self.w.apply(self.control, &c).await.unwrap();
        self.w.until_created().await;
    }

    /// The events sent so far, as `type` names, for one attempt.
    fn events(&self, a: AttemptRef) -> Vec<Value> {
        let all = self.w.journal(|j| j.unacked(self.control)).unwrap();
        all.into_iter().filter(|e| e.stream == crate::execution::wire::Stream::Attempt { attempt: a }).map(|e| serde_json::from_str::<Value>(&e.bytes).unwrap()).collect()
    }

    fn kinds(&self, a: AttemptRef) -> Vec<String> {
        self.events(a).iter().map(|e| e["type"].as_str().unwrap().to_string()).collect()
    }

    fn launch(&self, b: BindingId) -> super::journal::Launch {
        self.w.read(|t| t.latest_launch(b)).unwrap().expect("a launch")
    }

    /// Offer, Prepare and Bind one attempt: its pane opens with the wrapper in it.
    async fn start(&self, label: &str) -> Started {
        let a = AttemptRef { run: RunId(random_id()), n: 1 };
        let (offer, binding, correlation) = (OfferId(random_id()), BindingId(random_id()), CorrelationId(random_id()));
        let folder = self.work.to_string_lossy().into_owned();
        self.apply(Command::Offer(Offer {
            offer,
            attempt: a,
            spec_digest: crate::execution::ids::Digest::of(b"spec"),
            docket: label.into(),
            role: RoleSpec { kind: crate::execution::spec::RoleKind::Agent, instance: None, label: None, round: None },
            agent: AgentProfile { app: crate::execution::spec::AgentApp::ClaudeCode, model: None, effort: None },
            workspace: WorkspaceSpec::Folder { path: folder.clone() },
            workspace_key: WorkspaceKey(format!("folder:{}:{folder}", self.w.worker)),
            resources: Resources { slots: 1 },
            ttl_ms: 30_000,
        }))
        .await;
        self.apply(Command::Prepare(Prepare {
            offer,
            attempt: a,
            source: None,
            inputs: vec![],
            lease_ms: 120_000,
            checkpoint: None,
            lineage_generation: None,
            offer_context: None,
        }))
        .await;
        self.apply(Command::Bind(Bind { attempt: a, binding, generation: 1, spawn: 1, correlation, session_label: "wheelhouse".into(), label: label.into(), place: Place::Tab }))
            .await;
        Started { a, binding, correlation }
    }

    /// Offer and Prepare one attempt, with no Bind: its reservation held.
    async fn start_held(&self, label: &str) -> AttemptRef {
        let a = AttemptRef { run: RunId(random_id()), n: 1 };
        let offer = OfferId(random_id());
        let folder = self.work.to_string_lossy().into_owned();
        self.apply(Command::Offer(Offer {
            offer,
            attempt: a,
            spec_digest: crate::execution::ids::Digest::of(b"spec"),
            docket: label.into(),
            role: RoleSpec { kind: crate::execution::spec::RoleKind::Agent, instance: None, label: None, round: None },
            agent: AgentProfile { app: crate::execution::spec::AgentApp::ClaudeCode, model: None, effort: None },
            workspace: WorkspaceSpec::Folder { path: folder.clone() },
            workspace_key: WorkspaceKey(format!("folder:{}:{folder}", self.w.worker)),
            resources: Resources { slots: 1 },
            ttl_ms: 30_000,
        }))
        .await;
        self.apply(Command::Prepare(Prepare {
            offer,
            attempt: a,
            source: None,
            inputs: vec![],
            lease_ms: 120_000,
            checkpoint: None,
            lineage_generation: None,
            offer_context: None,
        }))
        .await;
        a
    }

    async fn registered(&self, s: &Started) -> WrapperRegistration {
        self.until("the wrapper registers", || self.launch(s.binding).registered.is_some()).await;
        self.launch(s.binding).registered.unwrap()
    }

    async fn activate(&self, s: &Started, argv: &[&str], ttl_ms: u32) -> ActivationId {
        let activation = ActivationId(random_id());
        let mut env = BTreeMap::new();
        env.insert("TEST_RUN_ID".to_string(), s.a.run.hex());
        let launch = Launch {
            argv: argv.iter().map(|s| s.to_string()).collect(),
            env,
            unset: vec!["HC_TERMINAL_ID".into()],
            cwd: self.work.to_string_lossy().into_owned(),
            then_deliver: None,
            token: false,
            disable_codex_mcp: false,
        };
        self.apply(Command::Activate(Activate {
            attempt: s.a,
            activation,
            binding: s.binding,
            generation: 1,
            intent_revision: 3,
            ttl_ms,
            launch,
            results: vec![],
            docket: None,
            lineage_generation: None,
        }))
        .await;
        activation
    }
    fn sleep_bin(&self) -> PathBuf {
        self.dir.0.join("bin/sleep")
    }

    /// The agent the tests start: it writes what it got, then waits in a
    /// `sleep` symlink inside this harness's temp dir.
    fn agent(&self, out: &Path) -> Vec<String> {
        let script = format!("echo \"run=$TEST_RUN_ID pwd=$(pwd) path=$PATH hc=${{HC_TERMINAL_ID:-none}}\" >> {}; exec '{}' 30", out.display(), self.sleep_bin().display());
        vec!["/bin/sh".into(), "-c".into(), script]
    }
}

struct Started {
    a: AttemptRef,
    binding: BindingId,
    correlation: CorrelationId,
}

/// The whole path, end to end: the pane runs the real
/// wrapper, which reports its OSC 7501 record and registers; the Activate
/// is consumed by its poll; `/exec` admits it; it clears its record and
/// execs the agent, with the Launch's environment, folder and this
/// worker's PATH. The wrapper's pane is never an agent's.
#[tokio::test]
async fn the_wrapper_registers_activates_execs_and_clears_its_record() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("e2e", json!({}), |_| {}).await;
    let s = h.start("D-7").await;
    let reg = h.registered(&s).await;
    let block = reg.block.clone();
    // The pane carries the wrapper's record, owned by the wrapper.
    h.until(
        "the mirror shows the wrapper, its record and its pid",
        || matches!(h.w.observe.pane(&block), Seen::Here(p) if p.wrapper_record(&s.correlation.hex()).is_some() && p.runs("wh", reg.pid)),
    )
    .await;
    let b = h.world.block(&block).unwrap();
    let rec = b["records"].as_array().unwrap().iter().find(|r| r["id"] == "wh").cloned().unwrap();
    assert_eq!((rec["app"].as_str(), rec["state"].as_str(), rec["title"].as_str()), (Some("wh"), Some("working"), Some(s.correlation.hex().as_str())));
    assert_eq!(rec["msg"], super::wrapper::MESSAGE);
    assert_eq!(rec["owner"], json!({ "pid": reg.pid, "name": "wh" }), "Rex keeps who reported it");
    assert_eq!(b["process"], "wh");
    assert_eq!(b["label"], "D-7");
    // The wrapper isn't an agent, so nothing adopts its pane.
    {
        let core = h.shared.lock();
        let p = &core.mirror.panes[&block];
        assert!(!p.is_agent() && p.app().is_none(), "{:?}", p.app());
        assert_eq!(p.pid, Some(reg.pid), "the mirror keeps the wrapper's pid");
    }
    // The wrapper may register before the create's reply is in: either order.
    h.until("both are said", || h.kinds(s.a).len() == 4).await;
    let mut kinds = h.kinds(s.a);
    kinds[2..].sort();
    assert_eq!(kinds, ["reserved", "prepared", "bound", "registered"]);
    let events = h.events(s.a);
    let bound = &events.iter().find(|e| e["type"] == "bound").unwrap()["binding"];
    assert_eq!((bound["block"].as_str(), bound["label"].as_str(), bound["state"].as_str()), (Some(block.as_str()), Some("D-7"), Some("pending")));
    assert_eq!(bound["instance"], "host-m1c", "the binding names Rex's host_id");
    assert!(h.w.partition.contains(&block));

    let out = h.work.join("agent.out");
    let activation = h.activate(&s, &h.agent(&out).iter().map(String::as_str).collect::<Vec<_>>(), 60_000).await;
    h.until("the agent runs", || out.is_file()).await;
    let line = std::fs::read_to_string(&out).unwrap();
    assert!(line.contains(&format!("run={}", s.a.run.hex())), "{line}");
    assert!(line.contains(&format!("pwd={}", h.work.canonicalize().unwrap().display())) || line.contains(&format!("pwd={}", h.work.display())), "{line}");
    assert!(line.contains("path=/usr/bin:/bin:/usr/sbin:/sbin"), "the worker's PATH: {line}");
    assert!(line.contains("hc=none"), "the Launch's unset: {line}");
    // Admitted once, before the exec, for this binding and activation.
    let calls = h.admit.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!((calls[0].binding, calls[0].activation, calls[0].block.as_str()), (s.binding, activation, block.as_str()));
    let l = h.launch(s.binding);
    assert!(matches!(l.activation.as_ref().and_then(|a| a.exec.clone()), Some(ExecReport::Started)));
    // The record was cleared before the exec; the pane runs the agent, same pid.
    let cleared = |b: &Value| !b["records"].as_array().unwrap().iter().any(|r| r["id"] == "wh");
    h.until("the pane runs the agent, its wrapper's record gone", || h.world.block(&block).is_some_and(|b| b["process"] == "sleep" && cleared(&b))).await;
    let b = h.world.block(&block).unwrap();
    assert_eq!(b["pid"].as_u64(), Some(u64::from(reg.pid)), "execvp keeps the pid");
    // The worker sent nothing for the exec: A11 is the control plane's commit.
    assert_eq!(h.kinds(s.a).len(), 4);
    // `/exec` again: 200, admitted already, no second admission.
    let again = h.w.exec(&super::local::ExecBody { correlation: s.correlation, ok: true, why: None }).await.unwrap();
    assert_eq!(again.status(), 200);
    assert_eq!(h.admit.calls.lock().unwrap().len(), 1);
}

/// A 5xx from admission sends the wrapper back to `/activate` for the
/// same Launch, then `/exec` again; the agent runs once.
#[tokio::test]
async fn a_failed_admission_sends_the_wrapper_back_for_the_same_launch() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("n1", json!({}), |_| {}).await;
    h.admit.answers.lock().unwrap().extend([Admission::Unavailable("the database is locked".into()), Admission::Unavailable("again".into())]);
    let s = h.start("D-8").await;
    h.registered(&s).await;
    let out = h.work.join("agent.out");
    h.activate(&s, &h.agent(&out).iter().map(String::as_str).collect::<Vec<_>>(), 60_000).await;
    h.until("the agent runs", || out.is_file()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(h.admit.calls.lock().unwrap().len(), 3, "two refusals, then the admission");
    assert_eq!(std::fs::read_to_string(&out).unwrap().lines().count(), 1, "the agent ran once");
    let calls = h.admit.calls.lock().unwrap().clone();
    assert!(calls.windows(2).all(|w| w[0] == w[1]), "the same launch each time");
}

/// The create's reply is lost (`drop_create_reply`): Unknown, never
/// failed. The wrapper's registration proves the creation and fills in the
/// identity, and the agent starts with no second create.
#[tokio::test]
async fn a_lost_create_reply_is_settled_by_the_wrappers_registration() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let mut h = Harness::unserved("t03", json!({ "drop_create_reply": true }), |_| {}).await;
    let s = h.start("D-9").await;
    assert_eq!(h.kinds(s.a), ["reserved", "prepared", "create_uncertain"]);
    assert!(matches!(h.launch(s.binding).create, CreateOutcome::Unknown { .. }));
    // The wrapper has been retrying its registration; the socket comes up.
    h.serve();
    let reg = h.registered(&s).await;
    assert_eq!(h.kinds(s.a), ["reserved", "prepared", "create_uncertain", "registered"]);
    let l = h.launch(s.binding);
    assert!(matches!(&l.create, CreateOutcome::Created { block, .. } if block == &reg.block), "{:?}", l.create);
    assert_eq!(h.world.blocks().len(), 1, "one pane: no second create");
    let out = h.work.join("agent.out");
    h.activate(&s, &h.agent(&out).iter().map(String::as_str).collect::<Vec<_>>(), 60_000).await;
    h.until("the agent runs", || out.is_file()).await;
}

/// A lost create reply whose pane carries no wrapper record (here,
/// fake-rex runs no argv) stays Unknown through the sweeps: no event ends
/// it until its wrapper registers or a full reconciliation proves absence.
#[tokio::test]
async fn with_no_wrapper_record_a_lost_create_stays_unknown() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("b5", json!({ "drop_create_reply": true, "exec_argv": false, "play_wrapper": false }), |_| {}).await;
    let s = h.start("D-10").await;
    for _ in 0..5 {
        h.w.sweep(Pass::Tick).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(h.kinds(s.a), ["reserved", "prepared", "create_uncertain"]);
    assert!(matches!(h.launch(s.binding).create, CreateOutcome::Unknown { .. }));
    assert!(h.launch(s.binding).void.is_none());
}

/// A wrapper that never registers (fake-rex runs Claude's stand-in,
/// not the wrapper) is fenced past `register_deadline`, its pane closed
/// with proof, and `WrapperGone {wrapper_timeout}` sent.
#[tokio::test]
async fn a_wrapper_that_never_registers_is_fenced_and_closed() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("v4", json!({ "exec_argv": false, "play_wrapper": false }), |s| s.register_deadline = Duration::from_secs(2)).await;
    let s = h.start("D-11").await;
    let l = h.launch(s.binding);
    let block = l.block().unwrap().to_string();
    h.w.sweep(Pass::Tick).await;
    assert!(h.launch(s.binding).void.is_none(), "inside its deadline, it waits");
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    h.eventually("the deadline's sweep fences it", async || {
        h.w.sweep(Pass::Tick).await;
        h.launch(s.binding).void.is_some()
    })
    .await;
    let l = h.launch(s.binding);
    assert_eq!(l.void.as_ref().map(|v| v.reason), Some(ReasonCode::WrapperTimeout));
    assert!(h.world.block(&block).is_none(), "its pane is closed");
    let ev = h.events(s.a);
    assert_eq!(ev.last().unwrap(), &json!({ "type": "wrapper_gone", "binding": s.binding.hex(), "reason": "wrapper_timeout" }));
    assert!(!h.w.partition.contains(&block));
    // Its wrapper, had it come late: 410.
    let r = h.w.register(&super::local::RegisterBody { correlation: s.correlation, block: block.clone(), pid: 1 }).unwrap();
    assert_eq!(r.status(), 410);
}

/// A wrapper killed after registering ends Starting through
/// `WrapperGone`: fenced first, then its pane (a shell now) closed with proof.
#[tokio::test]
async fn a_wrapper_killed_after_registering_is_gone() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("b4", json!({ "keep_open": true }), |_| {}).await;
    let s = h.start("D-12").await;
    let reg = h.registered(&s).await;
    h.until("the mirror shows the wrapper", || matches!(h.w.observe.pane(&reg.block), Seen::Here(p) if p.runs("wh", reg.pid))).await;
    h.w.sweep(Pass::Tick).await;
    assert!(h.launch(s.binding).void.is_none(), "alive: kept");
    kill9(reg.pid, &h.dir.0);
    h.until("the pane shows a shell", || h.world.block(&reg.block).is_some_and(|b| b["process"] == "zsh")).await;
    h.eventually("the worker sees it gone", async || {
        h.w.sweep(Pass::Tick).await;
        h.launch(s.binding).void.is_some()
    })
    .await;
    h.eventually("its WrapperGone is sent", async || {
        h.w.retry_unproven().await;
        h.kinds(s.a).last().map(String::as_str) == Some("wrapper_gone")
    })
    .await;
    assert_eq!(h.launch(s.binding).void.unwrap().reason, ReasonCode::WrapperGone);
    assert!(h.world.block(&reg.block).is_none(), "the shell's pane is closed");
    // Its Activate, had it come now: refused.
    h.activate(&s, &["/bin/true"], 60_000).await;
    assert_eq!(h.kinds(s.a).last().map(String::as_str), Some("activation_refused"));
}

/// T05's `launch.intent`: the folder an attempt's Prepare
/// checked is kept in memory only. After a restart, the next spawn's Bind
/// (A8a, once recovery found the first not created) was refused "this
/// worker has no prepared folder", so the run ended `not_started` where
/// T05 wants a new spawn that runs. The folder comes from the launched
/// reservation's workspace key now, checked as Prepare checks it. A
/// reservation no spawn was launched from still gives none.
#[tokio::test]
async fn a_restarted_worker_creates_a_prepared_attempts_next_spawn() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("spawn2", json!({}), |_| {}).await;
    let s = h.start("D-31").await;
    // The worker restarts on the same journal, then gets spawn 2's Bind.
    let dir = h.w.journal(|j| Ok(j.path().parent().unwrap().to_path_buf())).unwrap();
    let w2 = Worker::open(&dir, h.w.settings.clone(), Arc::new(MirrorObserve(h.shared.clone())), super::rex::RexAdapter::open(super::rex::RexSetting::Cli)).unwrap();
    let bind = Bind {
        attempt: s.a,
        binding: BindingId(random_id()),
        generation: 1,
        spawn: 2,
        correlation: CorrelationId(random_id()),
        session_label: "wheelhouse".into(),
        label: "D-31".into(),
        place: Place::Tab,
    };
    w2.apply(h.control, &h.cmd(Command::Bind(bind.clone()))).await.unwrap();
    w2.until_created().await;
    let said: Vec<Value> = w2
        .journal(|j| j.unacked(h.control))
        .unwrap()
        .into_iter()
        .filter(|e| e.stream == crate::execution::wire::Stream::Attempt { attempt: s.a })
        .filter_map(|e| serde_json::from_str(&e.bytes).ok())
        .collect();
    let last = said.last().unwrap();
    assert_ne!(last["type"], "not_created", "spawn 2 wasn't created: {last}");
    let made = w2.read(|t| t.latest_launch(bind.binding)).unwrap().unwrap();
    let block = made.block().expect("spawn 2 has its pane").to_string();
    assert_eq!(h.world.block(&block).unwrap()["cwd"].as_str(), Some(h.work.to_string_lossy().as_ref()), "in the folder Prepare checked");

    // A reservation held, never launched, gives no folder after a restart.
    let held = h.start_held("D-32").await;
    let w3 = Worker::open(&dir, h.w.settings.clone(), Arc::new(MirrorObserve(h.shared.clone())), super::rex::RexAdapter::open(super::rex::RexSetting::Cli)).unwrap();
    let bind = Bind { attempt: held, binding: BindingId(random_id()), spawn: 1, correlation: CorrelationId(random_id()), label: "D-32".into(), ..bind };
    w3.apply(h.control, &h.cmd(Command::Bind(bind))).await.unwrap();
    let last: Value = w3
        .journal(|j| j.unacked(h.control))
        .unwrap()
        .into_iter()
        .filter(|e| e.stream == crate::execution::wire::Stream::Attempt { attempt: held })
        .filter_map(|e| serde_json::from_str(&e.bytes).ok())
        .next_back()
        .unwrap();
    assert_eq!(last["type"], "not_created", "{last}");
}

/// P01: the create takes the session the mirror knows, with no
/// session list first; one closed since it was read is refused by Rex
/// (a definite no), and the create asks the list and is made once, in the
/// session that's there.
#[tokio::test]
async fn the_create_takes_the_mirrors_session_and_a_closed_one_falls_back_to_the_list() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let world = json!({ "sessions": [{ "session_id": "session:wh-1", "label": "wheelhouse", "windows": [] }] });
    let h = Harness::new("hint", world, |_| {}).await;
    let cwd = h.work.to_string_lossy().into_owned();
    let argv = vec![h.sleep_bin().to_string_lossy().into_owned(), "30".to_string()];
    let place = Place::Tab;
    let req = |session, label| super::rex::CreateReq { session_label: "wheelhouse", session, label, cwd: &cwd, argv: &argv, place: &place, anchor: None, idempotency_key: None };
    assert_eq!(h.w.observe.session_id("wheelhouse").as_deref(), Some("session:wh-1"), "the mirror knows it");
    let made = h.w.rex.create(&req(Some("session:wh-1"), "D-41")).await;
    assert!(matches!(&made, CreateOutcome::Created { session, .. } if session == "session:wh-1"), "{made:?}");
    let made = h.w.rex.create(&req(Some("session:closed"), "D-42")).await;
    assert!(matches!(&made, CreateOutcome::Created { session, .. } if session == "session:wh-1"), "{made:?}");
    assert_eq!(h.world.read()["creates"], 2, "each made once");
}

/// fake-rex keeps following a pane's program when the program ends between
/// its two looks at it (`kill -0`, then `ps`). There `ps` fails, and under
/// `set -e` that ended fake-rex's monitor: the pane never showed the shell
/// (or closed), so `a_wrapper_killed_after_registering_is_gone` timed out
/// now and then under load. The `ps` here ends the program and
/// fails, as one that comes a moment too late does.
#[test]
fn fake_rex_follows_a_program_that_ends_while_its_name_is_read() {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-wps-{}", random_id().short())));
    let bin = dir.0.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let ps = bin.join("ps");
    std::fs::write(
        &ps,
        "#!/bin/sh\n# ps -o comm= -p PID: the program ends now, and ps finds nothing.\nwhile [ $# -gt 0 ]; do [ \"$1\" = -p ] && kill -9 \"$2\"; shift; done\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&ps, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let world = World(dir.0.join("world.json"));
    std::fs::write(&world.0, json!({ "sessions": [], "exec_argv": true, "keep_open": true }).to_string()).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");
    let out = std::process::Command::new(&fake)
        .args(["new", "ps-race", "-c", "/", "--window", "w", "--json", "--", "/bin/sleep", "60"])
        .env("WH_WORLD", &world.0)
        .env("PATH", &path)
        .output()
        .unwrap();
    assert!(out.status.success(), "fake-rex new: {}", String::from_utf8_lossy(&out.stderr));
    for _ in 0..300 {
        if world.blocks().first().is_some_and(|b| b["process"] == "zsh") {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("the pane never showed a shell after its program ended: {}", world.read());
}

/// `fake-rex` writes a new pane (and its pid) into the world
/// before running its program. Previously, `start_argv` spawned the wrapper
/// before `edit` added the pane to the world, so under load a wrapper could
/// register, run, and even be closed before its pane existed in the world,
/// after which `edit` added it back as a stray pane.
#[test]
fn fake_rex_writes_a_new_pane_to_the_world_before_running_its_program() {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-wgate-{}", random_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let world = World(dir.0.join("world.json"));
    std::fs::write(&world.0, json!({ "sessions": [], "exec_argv": true }).to_string()).unwrap();
    let lock = PathBuf::from(format!("{}.lock", world.0.display()));
    std::fs::create_dir(&lock).unwrap();
    let seen = dir.0.join("seen");
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");
    let script = format!("if grep -q \"$REX_BLOCK\" '{}'; then echo found; else echo missing; fi > '{}'", world.0.display(), seen.display());
    let child = std::process::Command::new(&fake)
        .args(["new", "gate-test", "-c", "/", "--window", "w", "--json", "--", "/bin/sh", "-c", &script])
        .env("WH_WORLD", &world.0)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Hold the world lock while fake-rex prepares the new pane: its program
    // must not run until the lock is released and the pane is written.
    std::thread::sleep(Duration::from_millis(300));
    assert!(!seen.exists(), "the pane's program ran before its pane was written to the world");
    std::fs::remove_dir(&lock).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "fake-rex new: {}", String::from_utf8_lossy(&out.stderr));
    for _ in 0..100 {
        if let Ok(text) = std::fs::read_to_string(&seen)
            && !text.is_empty()
        {
            assert_eq!(text.trim(), "found");
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("the pane's program never ran after the world write");
}

/// `fake-rex`'s `events` emits `block_created` and
/// `block_closed` even when a pane is opened and closed within one poll.
#[test]
fn r5_b1_fake_rex_emits_block_created_and_block_closed_for_short_lived_pane() {
    use std::io::BufRead;
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-wbc-{}", random_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let world = World(dir.0.join("world.json"));
    std::fs::write(&world.0, json!({ "sessions": [{ "session_id": "session:wh", "label": "wheelhouse", "windows": [] }] }).to_string()).unwrap();
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");
    let mut ev = std::process::Command::new(&fake)
        .args(["events", "--all", "--json"])
        .env("WH_WORLD", &world.0)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let stdout = ev.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<Value>();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                let _ = tx.send(v);
            }
        }
    });
    std::thread::sleep(Duration::from_millis(150));
    let out = std::process::Command::new(&fake)
        .args(["run", "-s", "session:wh", "--label", "D-1", "-c", "/", "--focus=false", "--json", "--", "claude"])
        .env("WH_WORLD", &world.0)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let made: Value = serde_json::from_slice(&out.stdout).unwrap();
    let block = made["block_ids"][0].as_str().unwrap().to_string();
    // Immediately close it inside the same 400 ms poll window.
    let close = std::process::Command::new(&fake).args(["block", "close", "-s", "session:wh", &block]).env("WH_WORLD", &world.0).output().unwrap();
    assert!(close.status.success(), "{}", String::from_utf8_lossy(&close.stderr));

    let mut saw_created = false;
    let mut saw_closed = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline && !(saw_created && saw_closed) {
        if let Ok(v) = rx.recv_timeout(Duration::from_millis(100)) {
            let inner = &v["payload"]["event"];
            if inner["payload"]["block_id"].as_str() == Some(block.as_str()) {
                match inner["type"].as_str() {
                    Some("block_created") => saw_created = true,
                    Some("block_closed") => saw_closed = true,
                    _ => {}
                }
            }
        }
    }
    // Also cover a direct world edit removing an existing block (no `.block_events` entry).
    world.edit(|w| {
        w["sessions"][0]["windows"].as_array_mut().unwrap().push(json!({
            "window_id": "window:ed",
            "label": "ed",
            "blocks": [{ "block_id": "block:direct", "label": "ed", "cwd": "/", "process": "claude", "records": [] }]
        }));
    });
    let mut saw_direct_created = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline && !saw_direct_created {
        if let Ok(v) = rx.recv_timeout(Duration::from_millis(100)) {
            let inner = &v["payload"]["event"];
            if inner["payload"]["block_id"].as_str() == Some("block:direct") && inner["type"].as_str() == Some("block_created") {
                saw_direct_created = true;
            }
        }
    }
    world.edit(|w| {
        w["sessions"][0]["windows"].as_array_mut().unwrap().clear();
    });
    let mut saw_direct_closed = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline && !saw_direct_closed {
        if let Ok(v) = rx.recv_timeout(Duration::from_millis(100)) {
            let inner = &v["payload"]["event"];
            if inner["payload"]["block_id"].as_str() == Some("block:direct") && inner["type"].as_str() == Some("block_closed") {
                saw_direct_closed = true;
            }
        }
    }
    let _ = ev.kill();
    let _ = ev.wait();
    assert!(saw_created, "fake-rex events must emit block_created for {block}");
    assert!(saw_closed, "fake-rex events must emit block_closed for {block}");
    assert!(saw_direct_created, "fake-rex events must emit block_created for direct world edit");
    assert!(saw_direct_closed, "fake-rex events must emit block_closed for direct world edit");
}

/// When a world goes away while `fake-rex` waits on its lock,
/// the gated child exits instead of running the pane's program as an orphan.
#[test]
fn r5_s2_fake_rex_gate_does_not_orphan_when_world_goes() {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-wgate-gone-{}", random_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let world = World(dir.0.join("world.json"));
    std::fs::write(&world.0, json!({ "sessions": [], "exec_argv": true }).to_string()).unwrap();
    let lock = PathBuf::from(format!("{}.lock", world.0.display()));
    std::fs::create_dir(&lock).unwrap();
    let ran = dir.0.join("orphan-ran");
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");
    let script = format!("echo ran > '{}'", ran.display());
    let mut child = std::process::Command::new(&fake)
        .args(["new", "gate-gone", "-c", "/", "--window", "w", "--json", "--", "/bin/sh", "-c", &script])
        .env("WH_WORLD", &world.0)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    // End the world while fake-rex is still waiting on the lock.
    std::fs::remove_file(&world.0).unwrap();
    let _ = std::fs::remove_dir(&lock);
    let _ = child.wait();
    std::thread::sleep(Duration::from_millis(200));
    assert!(!ran.exists(), "the gated child ran its program after the world was gone");
}

/// `fake-rex`'s `block close` refuses to signal a pid whose
/// process does not belong to this world's directory, even if its command is
/// `sleep`, and still signals one that does.
#[test]
fn r5_s3_fake_rex_refuses_to_kill_an_unowned_process() {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-wown-{}", random_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let world = World(dir.0.join("world.json"));
    let mut outsider = std::process::Command::new("/bin/sleep").arg("60").spawn().unwrap();
    let owned_bin = dir.0.join("sleep");
    std::os::unix::fs::symlink("/bin/sleep", &owned_bin).unwrap();
    let mut owned = std::process::Command::new(&owned_bin).arg("60").spawn().unwrap();
    std::fs::write(
        &world.0,
        json!({
            "sessions": [{
                "session_id": "session:wh",
                "label": "wheelhouse",
                "windows": [{
                    "window_id": "window:1",
                    "label": "w",
                    "blocks": [
                        { "block_id": "block:out", "label": "out", "cwd": "/", "process": "sleep", "pid": outsider.id(), "records": [] },
                        { "block_id": "block:own", "label": "own", "cwd": "/", "process": "sleep", "pid": owned.id(), "records": [] }
                    ]
                }]
            }]
        })
        .to_string(),
    )
    .unwrap();
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");
    let out = std::process::Command::new(&fake).args(["block", "close", "-s", "session:wh", "block:out"]).env("WH_WORLD", &world.0).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    std::thread::sleep(Duration::from_millis(100));
    let outsider_alive = outsider.try_wait().unwrap().is_none();
    let _ = outsider.kill();
    let _ = outsider.wait();
    assert!(outsider_alive, "fake-rex killed a sleep process that does not belong to its test world");

    let out = std::process::Command::new(&fake).args(["block", "close", "-s", "session:wh", "block:own"]).env("WH_WORLD", &world.0).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let mut exited = false;
    for _ in 0..40 {
        if owned.try_wait().unwrap().is_some() {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if !exited {
        let _ = owned.kill();
        let _ = owned.wait();
    }
    assert!(exited, "fake-rex did not signal its own test world's sleep process");
}

/// `fake-rex` generates UUID-like block IDs rather than
/// 15-bit `$RANDOM` suffixes that can collide within one grace.
#[test]
fn r7_na_fake_rex_block_ids_are_uuid_like() {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-wuid-{}", random_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let world = World(dir.0.join("world.json"));
    std::fs::write(&world.0, json!({ "sessions": [] }).to_string()).unwrap();
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");
    let out1 = std::process::Command::new(&fake).args(["new", "wh", "-c", "/", "--window", "D-1", "--json", "--", "claude"]).env("WH_WORLD", &world.0).output().unwrap();
    assert!(out1.status.success(), "{}", String::from_utf8_lossy(&out1.stderr));
    let v1: Value = serde_json::from_slice(&out1.stdout).unwrap();
    let sid = v1["session_id"].as_str().unwrap();
    let b1 = v1["initial_windows"][0]["block_ids"][0].as_str().unwrap();
    let out2 = std::process::Command::new(&fake)
        .args(["run", "-s", sid, "--label", "D-1", "-c", "/", "--focus=false", "--json", "--", "claude"])
        .env("WH_WORLD", &world.0)
        .output()
        .unwrap();
    assert!(out2.status.success(), "{}", String::from_utf8_lossy(&out2.stderr));
    let v2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    let b2 = v2["block_ids"][0].as_str().unwrap();
    assert_ne!(b1, b2);
    for b in [b1, b2] {
        let suffix = b.strip_prefix("block:D-1-").unwrap_or_else(|| panic!("unexpected block id: {b}"));
        let parts: Vec<&str> = suffix.split('-').collect();
        let lens: Vec<usize> = parts.iter().map(|p| p.len()).collect();
        assert_eq!(lens, [8, 4, 4, 4, 12], "expected UUID suffix in {b}");
        assert!(parts.iter().all(|p| p.chars().all(|c| c.is_ascii_hexdigit())), "non-hex UUID in {b}");
    }
}

/// Under `exec_argv: true`, `fake-rex new` passes the unique
/// session id chosen inside the locked edit into the spawned pane's
/// `REX_SESSION`, not the colliding pre-lock name.
#[test]
fn fake_rex_exec_argv_uses_unique_session_id_chosen_in_lock() {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-wsid-{}", random_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let world = World(dir.0.join("world.json"));
    std::fs::write(
        &world.0,
        json!({
            "sessions": [{ "session_id": "session:dup", "label": "dup", "windows": [] }],
            "exec_argv": true
        })
        .to_string(),
    )
    .unwrap();
    let seen = dir.0.join("seen-sid");
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");
    let script = format!("printf '%s' \"$REX_SESSION\" > '{}'", seen.display());
    let out =
        std::process::Command::new(&fake).args(["new", "dup", "-c", "/", "--window", "w", "--json", "--", "/bin/sh", "-c", &script]).env("WH_WORLD", &world.0).output().unwrap();
    assert!(out.status.success(), "fake-rex new: {}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let returned_sid = v["session_id"].as_str().unwrap();
    assert_ne!(returned_sid, "session:dup", "colliding session name must get a unique id");
    for _ in 0..100 {
        if let Ok(text) = std::fs::read_to_string(&seen)
            && !text.is_empty()
        {
            assert_eq!(text.trim(), returned_sid, "pane REX_SESSION must match the unique session_id chosen inside the lock");
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("the pane's program never wrote its REX_SESSION");
}

/// A Rex restore that leaves a shell where the wrapper was, with a
/// new `instance_id`: the recovery on the changed instance ends it through
/// `WrapperGone`.
#[tokio::test]
async fn a_rex_restore_that_leaves_a_shell_ends_through_wrapper_gone() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("restore", json!({ "keep_open": true }), |_| {}).await;
    let s = h.start("D-13").await;
    let reg = h.registered(&s).await;
    // Rex restarts: the program is gone, the pane comes back as a shell
    // with another pid, and Rex has a new instance_id.
    kill9(reg.pid, &h.dir.0);
    h.until("the pane shows a shell", || h.world.block(&reg.block).is_some_and(|b| b["process"] == "zsh")).await;
    h.world.edit(|w| {
        w["instance_id"] = json!("rex-boot-2");
        for s in w["sessions"].as_array_mut().unwrap() {
            for win in s["windows"].as_array_mut().unwrap() {
                for b in win["blocks"].as_array_mut().unwrap() {
                    b["pid"] = json!(1_999_999);
                }
            }
        }
        w["restarts"] = json!(1);
    });
    let changed = h.w.rex.refresh().await.unwrap();
    assert_eq!(changed.map(|b| b.boot), Some("rex-boot-1".into()), "the adapter sees the new instance_id");
    h.until("the follower reads Rex again", || h.w.observe.coverage() == crate::mirror::Coverage::Complete && h.w.observe.connected()).await;
    h.until("the shell's pid shows", || matches!(h.w.observe.pane(&reg.block), Seen::Here(p) if p.pid == Some(1_999_999))).await;
    // The pass a changed instance_id runs; under load the follower's read
    // can be partial at that moment, and the next one settles it.
    h.eventually("the restart's pass ends it", async || {
        h.w.sweep(Pass::RexRestart).await;
        h.w.retry_unproven().await;
        h.kinds(s.a).last().map(String::as_str) == Some("wrapper_gone")
    })
    .await;
    assert_eq!(h.launch(s.binding).void.map(|v| v.reason), Some(ReasonCode::WrapperGone));
    assert!(h.world.block(&reg.block).is_none());
}

/// The monotonic clock: an activation unconsumed past its TTL is refused
/// to the wrapper (410), fenced, its pane closed, and `WrapperGone
/// {activation_expired}` sent. A consumed one is never closed so.
#[tokio::test]
async fn an_activation_unconsumed_past_its_ttl_expires() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("ttl", json!({}), |_| {}).await;
    let s = h.start("D-14").await;
    h.registered(&s).await;
    // Journaled directly, as if the wrapper hadn't polled in time.
    let act = Activate {
        attempt: s.a,
        activation: ActivationId(random_id()),
        binding: s.binding,
        generation: 1,
        intent_revision: 3,
        ttl_ms: 1,
        launch: Launch { argv: vec!["/bin/true".into()], env: BTreeMap::new(), unset: vec![], cwd: "/".into(), then_deliver: None, token: false, disable_codex_mcp: false },
        results: vec![],
        docket: None,
        lineage_generation: None,
    };
    h.w.tx(|t| t.put_activation(h.control, &act, h.w.boot, h.w.mono_ms())).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let r = h.w.try_activate(s.correlation).await.unwrap().unwrap();
    assert_eq!(r.status(), 410);
    h.w.sweep(Pass::Tick).await;
    assert_eq!(h.launch(s.binding).void.map(|v| v.reason), Some(ReasonCode::ActivationExpired));
    assert_eq!(h.kinds(s.a).last().map(String::as_str), Some("wrapper_gone"));
}

/// A second wrapper with the same correlation gets 409
/// `duplicate_wrapper`; the same wrapper registering again gets its wait;
/// one from a replaced spawn gets 410 `gone`.
#[tokio::test]
async fn a_duplicate_wrapper_gets_nothing() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("dup", json!({}), |_| {}).await;
    let s = h.start("D-15").await;
    let reg = h.registered(&s).await;
    let body = |block: &str, pid: u32| super::local::RegisterBody { correlation: s.correlation, block: block.into(), pid };
    let again = h.w.register(&body(&reg.block, reg.pid)).unwrap();
    assert_eq!(again.status(), 200, "the same wrapper again (after a worker restart)");
    // As `wire/exchange.json`'s local endpoint pins them: status, code,
    // message and retry (the correlation is the log's own).
    let fixture: Value =
        serde_json::from_str(&std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1/wire/exchange.json")).unwrap()).unwrap();
    let pinned = |status: u64| fixture["local_endpoint"].as_array().unwrap().iter().find(|x| x["status"] == status).unwrap()["reply"]["error"].clone();
    let same = |got: &Value, want: &Value| {
        assert_eq!((&got["code"], &got["message"], &got["retry"]), (&want["code"], &want["message"], &want["retry"]));
        assert_eq!(got["correlation"].as_str().map(str::len), Some(8));
    };
    let other = h.w.register(&body("block:92", 48_555)).unwrap();
    assert_eq!(other.status(), 409);
    let v: Value = serde_json::from_slice(&axum::body::to_bytes(other.into_body(), 1 << 16).await.unwrap()).unwrap();
    same(&v["error"], &pinned(409));
    let fresh = fixture["local_endpoint"][0].clone();
    assert_eq!((fresh["status"].as_u64(), &fresh["reply"]), (Some(200), &json!({ "wait": true })), "a registration's 200 is a wait, as here");
    let same_pane_other_pid = h.w.register(&body(&reg.block, reg.pid + 1)).unwrap();
    assert_eq!(same_pane_other_pid.status(), 409);
    // A spawn replaced (A8a): its wrapper gets 410.
    let s2 = h.start("D-16").await;
    let r2 = h.registered(&s2).await;
    h.apply(Command::Bind(Bind {
        attempt: s2.a,
        binding: s2.binding,
        generation: 1,
        spawn: 2,
        correlation: CorrelationId(random_id()),
        session_label: "wheelhouse".into(),
        label: "D-16".into(),
        place: Place::Tab,
    }))
    .await;
    let gone = h.w.register(&super::local::RegisterBody { correlation: s2.correlation, block: r2.block.clone(), pid: r2.pid }).unwrap();
    assert_eq!(gone.status(), 410);
    let v: Value = serde_json::from_slice(&axum::body::to_bytes(gone.into_body(), 1 << 16).await.unwrap()).unwrap();
    same(&v["error"], &pinned(410));
}

/// A registration for a launch Rex said it didn't create gets 410, its
/// launch goes void, and its pane is closed: it can't be activated.
#[tokio::test]
async fn a_wrapper_rex_never_made_gets_nothing() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("nc", json!({ "exec_argv": false, "play_wrapper": false }), |_| {}).await;
    let s = h.start("D-25").await;
    // Rex said it made nothing (as `rex_refused_create` reads it).
    h.w.tx(|t| t.set_create(s.binding, 1, &CreateOutcome::NotCreated { why: "Error: no Rex server is running".into() })).unwrap();
    let r = h.w.register(&super::local::RegisterBody { correlation: s.correlation, block: "block:stray".into(), pid: 4242 }).unwrap();
    assert_eq!(r.status(), 410);
    assert_eq!(h.launch(s.binding).void.map(|v| v.reason), Some(ReasonCode::NotCreated));
    assert!(h.launch(s.binding).registered.is_none());
    // The register flow from the capabilities' side: what Register says.
    let caps = h.w.capabilities();
    assert!(caps.features.contains("activation.exec_gate"));
    assert_eq!(caps.runtimes[0].instance, "host-m1c", "RuntimeCap::instance is host_id");
    assert_eq!(caps.runtimes[0].boot, "rex-boot-1", "RuntimeCap::boot is instance_id");
    assert_eq!(caps.runtimes[0].create_idempotency, crate::execution::worker::CreateIdempotency::None, "the Cli backend has no key");
}

/// A Cancel fences first: a later Offer is declined, and an
/// unconsumed activation's wrapper is refused; the pane of one that never
/// started is closed with proof and `Stopped {never_started}` sent (A21).
#[tokio::test]
async fn a_cancel_fences_and_stops_what_never_started() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("cancel", json!({}), |_| {}).await;
    let s = h.start("D-17").await;
    let reg = h.registered(&s).await;
    h.apply(Command::Cancel(Cancel { attempt: s.a, generation: None, reason: ReasonCode::CanceledByOwner, close_pane: true })).await;
    assert_eq!(h.events(s.a).last().unwrap(), &json!({ "type": "stopped", "never_started": true, "process_gone": false, "workspace": "released" }));
    h.until("its pane closes", || h.world.block(&reg.block).is_none()).await;
    // An Offer for an attempt it hasn't seen yet, canceled first: declined.
    let a = AttemptRef { run: RunId(random_id()), n: 1 };
    h.apply(Command::Cancel(Cancel { attempt: a, generation: None, reason: ReasonCode::CanceledByOwner, close_pane: true })).await;
    let folder = h.work.to_string_lossy().into_owned();
    h.apply(Command::Offer(Offer {
        offer: OfferId(random_id()),
        attempt: a,
        spec_digest: crate::execution::ids::Digest::of(b"spec"),
        docket: "D-18".into(),
        role: RoleSpec { kind: crate::execution::spec::RoleKind::Agent, instance: None, label: None, round: None },
        agent: AgentProfile { app: crate::execution::spec::AgentApp::ClaudeCode, model: None, effort: None },
        workspace: WorkspaceSpec::Folder { path: folder.clone() },
        workspace_key: WorkspaceKey(format!("folder:x:{folder}")),
        resources: Resources { slots: 1 },
        ttl_ms: 30_000,
    }))
    .await;
    assert_eq!(h.events(a).last().unwrap()["reason"], "canceled_by_owner");
}

/// A Cancel that comes while Rex is still
/// making the pane (the create runs beside the worker's other commands)
/// ends nothing yet, as nothing proves no pane is coming. Once Rex answers,
/// the pane it made is closed with proof, and only then is
/// `Stopped {never_started}` sent (A21), as when the Cancel came after.
#[tokio::test]
async fn a_cancel_during_the_create_closes_the_pane_it_makes() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("cancel-create", json!({}), |_| {}).await;
    let a = AttemptRef { run: RunId(random_id()), n: 1 };
    let (offer, binding, correlation) = (OfferId(random_id()), BindingId(random_id()), CorrelationId(random_id()));
    let folder = h.work.to_string_lossy().into_owned();
    h.apply(Command::Offer(Offer {
        offer,
        attempt: a,
        spec_digest: crate::execution::ids::Digest::of(b"spec"),
        docket: "D-19".into(),
        role: RoleSpec { kind: crate::execution::spec::RoleKind::Agent, instance: None, label: None, round: None },
        agent: AgentProfile { app: crate::execution::spec::AgentApp::ClaudeCode, model: None, effort: None },
        workspace: WorkspaceSpec::Folder { path: folder.clone() },
        workspace_key: WorkspaceKey(format!("folder:{}:{folder}", h.w.worker)),
        resources: Resources { slots: 1 },
        ttl_ms: 30_000,
    }))
    .await;
    h.apply(Command::Prepare(Prepare { offer, attempt: a, source: None, inputs: vec![], lease_ms: 120_000, checkpoint: None, lineage_generation: None, offer_context: None }))
        .await;
    h.world.edit(|w| w["open_delay"] = json!(2));
    let bind =
        h.cmd(Command::Bind(Bind { attempt: a, binding, generation: 1, spawn: 1, correlation, session_label: "wheelhouse".into(), label: "D-19".into(), place: Place::Tab }));
    h.w.apply(h.control, &bind).await.unwrap();
    let cancel = h.cmd(Command::Cancel(Cancel { attempt: a, generation: None, reason: ReasonCode::CanceledByOwner, close_pane: true }));
    h.w.apply(h.control, &cancel).await.unwrap();
    assert!(!h.kinds(a).contains(&"stopped".to_string()), "nothing ended while Rex makes the pane: {:?}", h.kinds(a));
    h.w.until_created().await;
    h.until("Stopped once its pane is closed", || h.kinds(a).contains(&"stopped".to_string())).await;
    let block = h.launch(binding).block().map(str::to_string).expect("the pane Rex made");
    assert!(h.world.block(&block).is_none(), "the pane it made is closed");
    assert_eq!(h.events(a).last().unwrap(), &json!({ "type": "stopped", "never_started": true, "process_gone": false, "workspace": "released" }));
    assert_eq!(h.kinds(a).iter().filter(|k| *k == "stopped").count(), 1);
}

/// The control plane refuses the exec (the pen is gone): 409 to the
/// wrapper, which exits without exec; the pane is closed with proof and
/// `NotAdmitted` sent (A12). A canceled run: `Stopped {never_started}` (A21).
#[tokio::test]
async fn a_refused_exec_never_runs_the_agent() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("refused", json!({}), |_| {}).await;
    for canceled in [false, true] {
        h.admit.answers.lock().unwrap().push_back(Admission::Refused { reason: ReasonCode::DocketNotWritable, canceled });
        let s = h.start(if canceled { "D-20" } else { "D-19" }).await;
        let reg = h.registered(&s).await;
        let out = h.work.join(format!("agent-{canceled}.out"));
        h.activate(&s, &h.agent(&out).iter().map(String::as_str).collect::<Vec<_>>(), 60_000).await;
        h.until("the attempt ends", || h.kinds(s.a).iter().any(|k| k == "not_admitted" || k == "stopped")).await;
        let last = h.events(s.a).last().cloned().unwrap();
        if canceled {
            assert_eq!(last["type"], "stopped");
            assert_eq!(last["never_started"], true);
        } else {
            assert_eq!((last["type"].as_str(), last["reason"].as_str()), (Some("not_admitted"), Some("docket_not_writable")));
        }
        assert!(h.world.block(&reg.block).is_none(), "its pane is closed");
        assert!(!out.exists(), "the agent never ran");
        assert!(matches!(h.launch(s.binding).activation.and_then(|a| a.exec), Some(ExecReport::Refused { .. })));
    }
}

/// The agent's exec fails after its admission: the wrapper says so,
/// and the tracker ends the attempt (`exec_failed`, through `Admit`).
#[tokio::test]
async fn an_exec_failure_after_admission_goes_to_the_tracker() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("n10", json!({ "keep_open": true }), |_| {}).await;
    let s = h.start("D-21").await;
    h.registered(&s).await;
    h.activate(&s, &["/no/such/agent"], 60_000).await;
    h.until("the tracker hears", || !h.admit.failed.lock().unwrap().is_empty()).await;
    let (start, why) = h.admit.failed.lock().unwrap()[0].clone();
    assert_eq!(start.binding, s.binding);
    assert!(why.contains("/no/such/agent"), "{why}");
    assert!(matches!(h.launch(s.binding).activation.and_then(|a| a.exec), Some(ExecReport::Failed { .. })));
}

/// Recovery at boot: a new worker on the same journal votes the old boot's
/// unused reservations void, keeps a registered wrapper that's alive, and
/// the same wrapper polling again gets the same Launch.
#[tokio::test]
async fn a_worker_restart_keeps_a_live_wrapper_and_its_launch() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("boot", json!({}), |_| {}).await;
    let s = h.start("D-22").await;
    let reg = h.registered(&s).await;
    h.until("the mirror shows the wrapper", || matches!(h.w.observe.pane(&reg.block), Seen::Here(p) if p.runs("wh", reg.pid))).await;
    // An offer reserved and never launched, from this boot.
    let unused = AttemptRef { run: RunId(random_id()), n: 1 };
    let folder = h.work.to_string_lossy().into_owned();
    h.apply(Command::Offer(Offer {
        offer: OfferId(random_id()),
        attempt: unused,
        spec_digest: crate::execution::ids::Digest::of(b"spec"),
        docket: "D-23".into(),
        role: RoleSpec { kind: crate::execution::spec::RoleKind::Agent, instance: None, label: None, round: None },
        agent: AgentProfile { app: crate::execution::spec::AgentApp::ClaudeCode, model: None, effort: None },
        workspace: WorkspaceSpec::Folder { path: folder.clone() },
        workspace_key: WorkspaceKey(format!("folder:x:{folder}")),
        resources: Resources { slots: 1 },
        ttl_ms: 30_000,
    }))
    .await;
    // The worker restarts on the same journal.
    let dir = h.w.journal(|j| Ok(j.path().parent().unwrap().to_path_buf())).unwrap();
    let w2 = Worker::open(&dir, h.w.settings.clone(), Arc::new(MirrorObserve(h.shared.clone())), super::rex::RexAdapter::open(super::rex::RexSetting::Cli)).unwrap();
    assert_ne!(w2.boot, h.w.boot);
    assert_eq!(w2.worker, h.w.worker, "the same worker");
    assert!(w2.partition.contains(&reg.block), "the partition is rebuilt");
    let unused_ev = w2.journal(|j| j.unacked(h.control)).unwrap();
    let declined = unused_ev
        .iter()
        .filter(|e| e.stream == crate::execution::wire::Stream::Attempt { attempt: unused })
        .filter_map(|e| serde_json::from_str::<Value>(&e.bytes).ok())
        .next_back()
        .unwrap();
    assert_eq!((declined["type"].as_str(), declined["reason"].as_str()), (Some("declined"), Some("new_boot")));
    w2.sweep(Pass::Boot).await;
    assert!(w2.read(|t| t.latest_launch(s.binding)).unwrap().unwrap().void.is_none(), "its wrapper is alive: kept");
    // Activated on the new boot, consumed by the poll; polled again: the same Launch.
    let launch = Launch {
        argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
        env: BTreeMap::new(),
        unset: vec![],
        cwd: "/".into(),
        then_deliver: None,
        token: false,
        disable_codex_mcp: false,
    };
    let act = Activate {
        attempt: s.a,
        activation: ActivationId(random_id()),
        binding: s.binding,
        generation: 1,
        intent_revision: 3,
        ttl_ms: 60_000,
        launch,
        results: vec![],
        docket: None,
        lineage_generation: None,
    };
    w2.tx(|t| t.put_activation(h.control, &act, w2.boot, w2.mono_ms() + 60_000)).unwrap();
    let first = w2.try_activate(s.correlation).await.unwrap().unwrap();
    let w3 = Worker::open(&dir, h.w.settings.clone(), Arc::new(MirrorObserve(h.shared.clone())), super::rex::RexAdapter::open(super::rex::RexSetting::Cli)).unwrap();
    let second = w3.try_activate(s.correlation).await.unwrap().unwrap();
    let body = |r: axum::response::Response| async { axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap() };
    assert_eq!(body(first).await, body(second).await, "the same Launch after a restart");
}

/// The link: commands applied once in `cmd_seq` order and acked,
/// every unacked event resent until it's acked, then dropped.
#[tokio::test]
async fn the_link_applies_commands_once_and_resends_until_acked() {
    use crate::execution::wire::{ExchangeRequest, ExchangeResponse, Header, Principal, Register, Tuning, Welcome};
    struct FakeLink {
        control: ControlId,
        commands: Mutex<Vec<WireCommand>>,
        seen: Mutex<Vec<ExchangeRequest>>,
    }
    impl super::link::ControlLink for FakeLink {
        fn control(&self) -> ControlId {
            self.control
        }
        fn register(&self, r: Register) -> super::link::BoxFut<'_, anyhow::Result<Welcome>> {
            Box::pin(async move {
                let header = Header {
                    v: 1,
                    minor: 0,
                    control: self.control,
                    authority: 1,
                    principal: r.principal,
                    session: crate::execution::ids::SessionId(random_id()),
                    connection: 1,
                    boot: r.boot,
                };
                Ok(Welcome {
                    header,
                    features: Default::default(),
                    grant: None,
                    config: None,
                    tuning: Tuning { max_wait_ms: 50, ..Tuning::default() },
                    acks: vec![],
                    resume: vec![],
                    signature: None,
                    control_key_rollover: None,
                })
            })
        }
        fn exchange(&self, r: ExchangeRequest) -> super::link::BoxFut<'_, anyhow::Result<ExchangeResponse>> {
            Box::pin(async move {
                let acks = r.events.iter().map(|e| crate::execution::wire::StreamCursor { stream: e.stream.clone(), seq: e.seq }).collect();
                let pending: Vec<WireCommand> = self.commands.lock().unwrap().iter().filter(|c| c.cmd_seq > r.ack_commands).cloned().collect();
                let header = r.header.clone();
                let sent_events = !r.events.is_empty();
                self.seen.lock().unwrap().push(r);
                if !sent_events && pending.is_empty() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Ok(ExchangeResponse { header, acks, commands: pending, need: vec![], snapshot_wanted: false, grant: None, config: None, rpcs: vec![] })
            })
        }
    }
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("link", json!({}), |_| {}).await;
    let a = AttemptRef { run: RunId(random_id()), n: 1 };
    let folder = h.work.to_string_lossy().into_owned();
    let offer = WireCommand {
        cmd_seq: 1,
        command: CommandId(random_id()),
        lane: Lane::Run,
        attempt: Some(a),
        expected_revision: Some(1),
        body: Command::Offer(Offer {
            offer: OfferId(random_id()),
            attempt: a,
            spec_digest: crate::execution::ids::Digest::of(b"spec"),
            docket: "D-30".into(),
            role: RoleSpec { kind: crate::execution::spec::RoleKind::Agent, instance: None, label: None, round: None },
            agent: AgentProfile { app: crate::execution::spec::AgentApp::ClaudeCode, model: None, effort: None },
            workspace: WorkspaceSpec::Folder { path: folder.clone() },
            workspace_key: WorkspaceKey(format!("folder:x:{folder}")),
            resources: Resources { slots: 1 },
            ttl_ms: 30_000,
        }),
    };
    let settle = WireCommand {
        cmd_seq: 2,
        command: CommandId(random_id()),
        lane: Lane::Control,
        attempt: Some(a),
        expected_revision: None,
        body: Command::Settle(Settle { attempt: a, outcome: crate::execution::codes::Outcome::Exited, reason: ReasonCode::PaneClosed, workspace: None }),
    };
    let link = Arc::new(FakeLink { control: h.control, commands: Mutex::new(vec![offer, settle]), seen: Mutex::new(vec![]) });
    h.w.sweep(Pass::Boot).await;
    let w = h.w.clone();
    let l2: Arc<dyn super::link::ControlLink> = link.clone();
    let pump = tokio::spawn(async move { w.pump(l2).await });
    h.until("both commands are acked and the event is acked", || {
        let seen = link.seen.lock().unwrap();
        seen.iter().any(|r| r.ack_commands == 2) && h.w.journal(|j| j.unacked(h.control)).unwrap().is_empty()
    })
    .await;
    pump.abort();
    let seen = link.seen.lock().unwrap();
    let sent: Vec<&crate::execution::wire::WireEvent> = seen.iter().flat_map(|r| r.events.iter()).collect();
    assert_eq!(sent.len(), 1, "the Reserved, once (acked at once)");
    assert!(sent[0].bytes.contains("\"reserved\""));
    assert_eq!(h.w.journal(|j| j.commands_acked(h.control)).unwrap(), 2);
    let r = h.w.read(|t| t.reservation_of(h.control, a)).unwrap().unwrap();
    assert_eq!(r.state, crate::execution::journal::ReservationState::Released, "Settle frees it");
    assert!(matches!(seen[0].header.principal, Principal::Worker { worker, .. } if worker == h.w.worker));
}

/// Deliveries. A stale generation is refused at once; at Ready the
/// text is typed once; a repeat gets its first disposition; a draft is
/// refused with the screen; a paste whose reply was lost is uncertain and
/// never typed again.
#[tokio::test]
async fn deliveries_follow_deckhands_rules() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("deliver", json!({ "pasted": [] }), |_| {}).await;
    let s = h.start("D-24").await;
    let reg = h.registered(&s).await;
    let out = h.work.join("agent.out");
    h.activate(&s, &h.agent(&out).iter().map(String::as_str).collect::<Vec<_>>(), 60_000).await;
    h.until("the agent runs", || out.is_file()).await;
    // The agent reports itself idle at an empty prompt, as Claude Code does.
    let screen = "● ready\n────────────────\n❯\n────────────────\n  ⏵⏵ auto mode on";
    h.world.edit(|w| {
        for s in w["sessions"].as_array_mut().unwrap() {
            for win in s["windows"].as_array_mut().unwrap() {
                for b in win["blocks"].as_array_mut().unwrap() {
                    if b["block_id"] == reg.block.as_str() {
                        b["records"] = json!([{ "state": "idle", "app": "claude-code", "updated_at": "2026-12-12T18:00:00Z" }]);
                        b["screen"] = json!(screen);
                    }
                }
            }
        }
    });
    h.until("the mirror shows it idle", || matches!(h.w.observe.pane(&reg.block), Seen::Here(p) if p.records.iter().any(|r| r.state == "idle"))).await;
    let d = |generation: u32, wait_ms: u64| Delivery {
        delivery: crate::execution::ids::DeliveryId(random_id()),
        binding: s.binding,
        generation,
        kind: DeliveryKind::Message,
        text: "Run the tests again".into(),
        wait_ms,
        dismiss_safe_dialogs: true,
        steer: false,
    };
    let stale = h.w.deliver(h.control, &d(2, 0)).await;
    assert!(matches!(stale, DeliveryDisposition::Stale));
    let first = d(1, 2_000);
    let done = h.w.deliver(h.control, &first).await;
    assert!(matches!(done, DeliveryDisposition::Delivered { .. }), "{done:?}");
    let again = h.w.deliver(h.control, &first).await;
    assert!(matches!(again, DeliveryDisposition::Duplicate { first } if matches!(*first, DeliveryDisposition::Delivered { .. })));
    assert_eq!(h.world.read()["pasted"].as_array().unwrap().len(), 1, "typed once");
    // A draft in the box: refused, nothing typed, with the screen.
    h.world.edit(|w| {
        for s in w["sessions"].as_array_mut().unwrap() {
            for win in s["windows"].as_array_mut().unwrap() {
                for b in win["blocks"].as_array_mut().unwrap() {
                    if b["block_id"] == reg.block.as_str() {
                        b["screen"] = json!("────────────────\n❯ half a thought\n────────────────");
                    }
                }
            }
        }
    });
    let draft = h.w.deliver(h.control, &d(1, 0)).await;
    match draft {
        DeliveryDisposition::Refused { readiness, screen } => {
            assert_eq!(readiness, crate::execution::input::InputReadiness::Draft);
            assert!(screen.iter().any(|l| l.contains("half a thought")));
        }
        other => panic!("{other:?}"),
    }
    // A paste whose reply is lost: uncertain, and not typed again.
    h.world.edit(|w| {
        w["drop_paste_reply"] = json!(true);
        for s in w["sessions"].as_array_mut().unwrap() {
            for win in s["windows"].as_array_mut().unwrap() {
                for b in win["blocks"].as_array_mut().unwrap() {
                    if b["block_id"] == reg.block.as_str() {
                        b["screen"] = json!(screen);
                    }
                }
            }
        }
    });
    let maybe = d(1, 0);
    assert!(matches!(h.w.deliver(h.control, &maybe).await, DeliveryDisposition::Uncertain { .. }));
    assert!(matches!(h.w.deliver(h.control, &maybe).await, DeliveryDisposition::Duplicate { .. }));
    assert_eq!(h.world.read()["pasted"].as_array().unwrap().len(), 2);
    assert!(h.kinds(s.a).iter().filter(|k| *k == "delivered").count() >= 5);
}

// ---- recovery, row by row -----------------------------------------------------

fn launch(create: CreateOutcome, registered: Option<u32>, activation: Option<(bool, Option<ExecReport>, u64)>) -> super::journal::Launch {
    let binding = BindingId(random_id());
    let boot = BootId(random_id());
    super::journal::Launch {
        control: ControlId(random_id()),
        binding,
        spawn: 1,
        attempt: AttemptRef { run: RunId(random_id()), n: 1 },
        generation: 1,
        correlation: CorrelationId::parse("c0441e1a7f3b5d9e2a4c6e8f0b2d4f6a").unwrap(),
        idempotency_key: None,
        intent_at: "2026-12-12T18:00:00.000Z".into(),
        create,
        registered: registered.map(|pid| WrapperRegistration { block: "block:91".into(), pid, at: "2026-12-12T18:00:01.000Z".into() }),
        void: None,
        activation: activation.map(|(consumed, exec, deadline)| super::journal::Activation {
            control: ControlId(random_id()),
            activation: ActivationId(random_id()),
            binding,
            boot,
            deadline_mono_ms: deadline,
            received_at: "2026-12-12T18:00:02.000Z".into(),
            consumed_at: consumed.then(|| "2026-12-12T18:00:03.000Z".into()),
            exec,
            activate: None,
        }),
        fenced: false,
        label: None,
        close_fenced: false,
    }
}

fn created() -> CreateOutcome {
    CreateOutcome::Created { session: "session:wh-1".into(), window: None, block: "block:91".into() }
}

fn pane(process: &str, pid: u32, record: bool) -> PaneView {
    let records = if record {
        vec![crate::mirror::Record {
            id: "wh".into(),
            state: "working".into(),
            app: Some("wh".into()),
            title: Some("c0441e1a7f3b5d9e2a4c6e8f0b2d4f6a".into()),
            ..Default::default()
        }]
    } else {
        vec![]
    };
    PaneView {
        block: "block:91".into(),
        session: "session:wh-1".into(),
        session_label: "wheelhouse".into(),
        process: Some(process.into()),
        pid: Some(pid),
        records,
        current: true,
        ..Default::default()
    }
}

fn facts(pane: Seen, record: Option<PaneView>, complete: bool, boot: BootId) -> Facts {
    Facts { pane, record, complete, wrapper: "wh".into(), boot, now_mono: 1_000, register_late: false, settled: false, in_flight: false, labelled: None, ambiguous: false }
}

/// T05's `launch.created`: the create's reply never
/// journaled (the hub died first), and the wrapper registered before the
/// mirror showed its pane, so the launch knows its block and no session,
/// and no `Bound` was said. Where recovery finds it live (registered,
/// activated, or running), the pane the mirror shows identifies it
/// (`Created`, which says `Bound` with the session), on every pass. One
/// whose create's reply came is kept, as before.
#[test]
fn recovery_identifies_a_registered_launch_with_no_session() {
    let wrapper = pane("wh", 48_213, true);
    let agent = pane("claude", 48_213, false);
    let unknown = CreateOutcome::Unknown { why: "the reply was lost".into() };
    for (what, l, p) in [
        ("registered", launch(CreateOutcome::Pending, Some(48_213), None), &wrapper),
        ("its create unknown", launch(unknown, Some(48_213), None), &wrapper),
        ("activated", launch(CreateOutcome::Pending, Some(48_213), Some((false, None, 60_000))), &wrapper),
        ("running", launch(CreateOutcome::Pending, Some(48_213), Some((true, Some(ExecReport::Started), 60_000))), &agent),
    ] {
        let boot = l.activation.as_ref().map_or(BootId(random_id()), |a| a.boot);
        let f = facts(Seen::Here(p.clone()), Some(p.clone()), true, boot);
        for pass in [Pass::Boot, Pass::Tick, Pass::One] {
            assert_eq!(judge(&l, &f, pass), Step::Created(p.clone()), "{what}, {pass:?}");
        }
    }
    let l = launch(created(), Some(48_213), Some((true, Some(ExecReport::Started), 60_000)));
    let boot = l.activation.as_ref().unwrap().boot;
    assert_eq!(judge(&l, &facts(Seen::Here(agent.clone()), None, true, boot), Pass::Boot), Step::Keep(Some(Evidence::Live)));
}

/// Recovery's table, each row at boot (a full pass), with this boot's activations.
#[test]
fn recovery_judges_every_row_of_section_8_6() {
    let boot_of = |l: &super::journal::Launch| l.activation.as_ref().map_or(BootId(random_id()), |a| a.boot);
    // Each row is judged at boot and on a changed instance_id alike.
    let j = |l: &super::journal::Launch, pane: Seen, record: Option<PaneView>, complete: bool| {
        let f = facts(pane, record, complete, boot_of(l));
        let at_boot = judge(l, &f, Pass::Boot);
        assert_eq!(at_boot, judge(l, &f, Pass::RexRestart), "the same row on a Rex restart");
        at_boot
    };
    let wrapper = || pane("wh", 48_213, true);
    let shell = || pane("zsh", 50_001, false);
    // intent, no create reply
    let l = launch(CreateOutcome::Pending, None, None);
    assert_eq!(j(&l, Seen::Unknown, Some(wrapper()), true), Step::Created(wrapper()), "a pane carries its record: created");
    assert_eq!(j(&l, Seen::Unknown, None, true), Step::NotCreated, "no record anywhere: not created");
    assert_eq!(j(&l, Seen::Unknown, None, false), Step::Uncertain, "partial coverage: unknown");
    let l = launch(CreateOutcome::Unknown { why: "lost".into() }, None, None);
    assert_eq!(j(&l, Seen::Unknown, Some(wrapper()), true), Step::Created(wrapper()));
    // created, not registered
    let l = launch(created(), None, None);
    assert_eq!(j(&l, Seen::Here(wrapper()), None, true), Step::Keep(Some(Evidence::Live)), "the wrapper's there: it registers");
    assert_eq!(j(&l, Seen::Here(shell()), None, true), Step::WrapperGone { reason: ReasonCode::WrapperTimeout, close: true }, "a shell");
    assert_eq!(j(&l, Seen::Gone, None, true), Step::WrapperGone { reason: ReasonCode::WrapperGone, close: false }, "its pane gone: A12");
    let late = Facts { register_late: true, ..facts(Seen::Here(wrapper()), None, true, BootId(random_id())) };
    assert_eq!(judge(&l, &late, Pass::Tick), Step::WrapperGone { reason: ReasonCode::WrapperTimeout, close: true }, "past register_deadline");
    // registered, not activated
    let l = launch(created(), Some(48_213), None);
    assert_eq!(j(&l, Seen::Here(wrapper()), None, true), Step::Keep(Some(Evidence::Live)), "foreground wh with its pid");
    assert_eq!(j(&l, Seen::Here(shell()), None, true), Step::WrapperGone { reason: ReasonCode::WrapperGone, close: true }, "a shell");
    assert_eq!(j(&l, Seen::Here(pane("wh", 1, true)), None, true), Step::WrapperGone { reason: ReasonCode::WrapperGone, close: true }, "another pid");
    assert_eq!(j(&l, Seen::Gone, None, true), Step::WrapperGone { reason: ReasonCode::WrapperGone, close: false }, "its pane gone");
    // activation received, not consumed, past its deadline: anything
    let l = launch(created(), Some(48_213), Some((false, None, 10)));
    assert_eq!(j(&l, Seen::Here(wrapper()), None, true), Step::WrapperGone { reason: ReasonCode::ActivationExpired, close: true });
    assert_eq!(j(&l, Seen::Unknown, None, false), Step::WrapperGone { reason: ReasonCode::ActivationExpired, close: true }, "even partial");
    let mut other_boot = launch(created(), Some(48_213), Some((false, None, 1_000_000)));
    let f = facts(Seen::Here(wrapper()), None, true, BootId(random_id()));
    assert_eq!(judge(&other_boot, &f, Pass::Boot), Step::WrapperGone { reason: ReasonCode::ActivationExpired, close: true }, "received in another boot");
    other_boot.activation.as_mut().unwrap().consumed_at = Some("x".into());
    assert_ne!(judge(&other_boot, &f, Pass::Boot), Step::WrapperGone { reason: ReasonCode::ActivationExpired, close: true }, "never a consumed one");
    // activation consumed, exec admitting, Starting or Unknown
    let agent = pane("claude", 48_213, false);
    let l = launch(created(), Some(48_213), Some((true, Some(ExecReport::Admitting), 1_000_000)));
    assert_eq!(j(&l, Seen::Here(wrapper()), None, true), Step::Readmit, "the wrapper alive: admission again");
    assert_eq!(j(&l, Seen::Here(agent.clone()), None, true), Step::Readmit, "or its agent");
    assert_eq!(j(&l, Seen::Here(shell()), None, true), Step::NotAdmitted { close: true }, "the wrapper gone: NotAdmitted");
    assert_eq!(j(&l, Seen::Gone, None, true), Step::NotAdmitted { close: false });
    // activation consumed, exec started
    let l = launch(created(), Some(48_213), Some((true, Some(ExecReport::Started), 1_000_000)));
    assert_eq!(j(&l, Seen::Here(agent), None, true), Step::Keep(Some(Evidence::Live)), "Continue");
    assert_eq!(j(&l, Seen::Here(shell()), None, true), Step::Keep(Some(Evidence::Doubt)), "a shell: never Continue; the tracker's grace ends it");
    assert_eq!(j(&l, Seen::Gone, None, true), Step::Keep(Some(Evidence::Doubt)), "the tracker's, never Continue");
    // activation consumed, no exec report
    let l = launch(created(), Some(48_213), Some((true, None, 1_000_000)));
    assert_eq!(j(&l, Seen::Here(wrapper()), None, true), Step::Keep(Some(Evidence::Live)), "it polls again");
    assert_eq!(j(&l, Seen::Here(shell()), None, true), Step::NotAdmitted { close: true });
    assert_eq!(j(&l, Seen::Gone, None, true), Step::NotAdmitted { close: false });
    // anything under partial coverage: Unknown (A22), nothing done
    for l in [launch(created(), None, None), launch(created(), Some(48_213), None), launch(created(), Some(48_213), Some((true, Some(ExecReport::Admitting), 1_000_000)))] {
        assert_eq!(j(&l, Seen::Unknown, None, false), Step::Keep(Some(Evidence::Doubt)));
    }
}

/// Between reconciliations (a tick), a pane that looks wrong waits out the
/// grace, and a new pane isn't judged before its deadline: the mirror can
/// lag a read. A full pass on a changed instance_id judges at once.
#[test]
fn a_tick_waits_out_the_grace_and_a_restart_does_not() {
    let l = launch(created(), Some(48_213), None);
    let f = facts(Seen::Here(pane("zsh", 1, false)), None, true, BootId(random_id()));
    assert_eq!(judge(&l, &f, Pass::Tick), Step::Keep(Some(Evidence::Doubt)));
    assert_eq!(judge(&l, &Facts { settled: true, ..f.clone() }, Pass::Tick), Step::WrapperGone { reason: ReasonCode::WrapperGone, close: true });
    assert_eq!(judge(&l, &f, Pass::RexRestart), Step::WrapperGone { reason: ReasonCode::WrapperGone, close: true });
    let fresh = launch(created(), None, None);
    assert_eq!(judge(&fresh, &f, Pass::Tick), Step::Keep(Some(Evidence::Doubt)), "a login shell before the wrapper starts");
    let unseen = Facts { settled: true, ..facts(Seen::Gone, None, true, BootId(random_id())) };
    assert_eq!(judge(&fresh, &unseen, Pass::Tick), Step::Keep(Some(Evidence::Doubt)), "a new pane the mirror hasn't shown: its deadline decides");
    let intent = launch(CreateOutcome::Pending, None, None);
    assert_eq!(judge(&intent, &facts(Seen::Unknown, None, true, BootId(random_id())), Pass::Tick), Step::Keep(None), "absence is proved only by a full pass");
}

/// The wrapper's bytes are the ones captured from Rex 1.0.1
/// (`tests/fixtures/execution/v1/rex/osc-7501.json`); Rex's answer reads
/// into the mirror as a wrapper's record that's never the pane's app, its
/// owner the foreground process; and fake-rex makes the same record from
/// the same bytes.
#[tokio::test]
async fn the_osc_7501_record_is_rexs() {
    let fx: Value = serde_json::from_str(&std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1/rex/osc-7501.json")).unwrap()).unwrap();
    let c = fx["correlation"].as_str().unwrap();
    assert_eq!(super::wrapper::report(c), fx["report"].as_str().unwrap(), "the wrapper writes the captured bytes");
    assert_eq!(super::wrapper::CLEAR, fx["clear"].as_str().unwrap());
    assert_eq!(fx["clear_check"]["after"]["records"], json!([]), "Rex dropped the record on the clear");
    // Rex's answer, as the mirror keeps it.
    let rec: crate::mirror::Record = serde_json::from_value(fx["wrapper"]["program_status"]["records"][0].clone()).unwrap();
    assert!(rec.is_wrapper() && rec.title.as_deref() == Some(c));
    let fg = &fx["wrapper"]["process"]["foreground"];
    let owner = rec.owner.clone().unwrap();
    assert_eq!((json!(owner.pid), json!(owner.name)), (fg["pid"].clone(), fg["name"].clone()), "its owner is the foreground process");
    let mut m = crate::mirror::Mirror::default();
    m.apply_pane_status("s", "b", vec![rec.clone()], Some(&fx["wrapper"]["process"]), None);
    assert!(!m.panes["b"].is_agent() && m.panes["b"].app().is_none());
    let view = PaneView { process: Some("wh".into()), pid: Some(owner.pid), records: vec![rec.clone()], ..Default::default() };
    assert!(view.runs("wh", owner.pid) && view.wrapper_record(c).is_some());
    // fake-rex, from the same bytes.
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-wosc-{}", random_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let bytes = dir.0.join("report.bin");
    std::fs::write(&bytes, fx["report"].as_str().unwrap()).unwrap();
    let world = World(dir.0.join("world.json"));
    std::fs::write(&world.0, json!({ "sessions": [], "exec_argv": true }).to_string()).unwrap();
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");
    let sleep_bin = dir.0.join("sleep");
    std::os::unix::fs::symlink("/bin/sleep", &sleep_bin).unwrap();
    let out = std::process::Command::new(&fake)
        .env("WH_WORLD", &world.0)
        .args(["new", "wheelhouse", "-c", "/", "--window", "osc", "--json", "--", "/bin/sh", "-c", &format!("cat {}; exec '{}' 5", bytes.display(), sleep_bin.display())])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let mut made = None;
    for _ in 0..100 {
        made = world.blocks().first().and_then(|b| b["records"].as_array().and_then(|r| r.first().cloned()));
        if made.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let made = made.expect("fake-rex keeps the record");
    let want = &fx["wrapper"]["program_status"]["records"][0];
    for k in ["id", "state", "app", "effective_app", "title", "msg"] {
        assert_eq!(made[k], want[k], "{k}");
    }
    assert!(made["owner"]["pid"].is_u64() && made["owner"]["name"].is_string());
    if let Some(pid) = world.blocks().first().and_then(|b| b["pid"].as_u64()) {
        kill9(pid as u32, &dir.0);
    }
}

/// With Rex never read in full, the boot's reconciliation
/// still runs once its wait is over, and a launch it can't show is
/// Unknown (`create_uncertain`), never left pending.
#[tokio::test]
async fn the_boots_reconciliation_runs_under_partial_coverage_after_its_wait() {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-wbootwait-{}", random_id().short())));
    let mut settings = Settings::new(wh_bin(), dir.0.join("w.sock"));
    settings.boot_wait = Duration::from_millis(200);
    settings.tick = Duration::from_millis(50);
    let blind = Arc::new(super::observe::Later::default());
    let w = Worker::open(&dir.0.join("worker"), settings, blind, super::rex::RexAdapter::open(super::rex::RexSetting::Cli)).unwrap();
    let (control, a, b) = (ControlId(random_id()), AttemptRef { run: RunId(random_id()), n: 1 }, BindingId(random_id()));
    w.tx(|t| t.put_launch(control, a, b, 1, 1, CorrelationId(random_id()), None)).unwrap();
    let run = tokio::spawn({
        let w = w.clone();
        async move { w.run().await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(matches!(w.read(|t| t.launch(b, 1)).unwrap().unwrap().create, CreateOutcome::Pending), "inside its wait");
    tokio::time::sleep(Duration::from_millis(400)).await;
    run.abort();
    assert!(matches!(w.read(|t| t.launch(b, 1)).unwrap().unwrap().create, CreateOutcome::Unknown { .. }), "after it: Unknown");
    let ev = w.journal(|j| j.unacked(control)).unwrap();
    assert!(ev.iter().any(|e| e.bytes.contains("\"create_uncertain\"")));
}

// ==== Round 2 regressions (the `r2_` tests) ====
//
// Each uses only what 0f9af04 had too (the Harness, these helpers, the
// worker's public calls), so it ran against that commit to show it failing.
// The `r2_c13` test sets one setting that commit lacks (`rex_check`).

/// A stand-in control plane over the link: it registers with a Welcome
/// carrying `resume`, serves `commands` above the worker's ack, acks every
/// event at once, and keeps what each exchange carried.
struct R2Link {
    control: ControlId,
    resume: Vec<crate::execution::wire::ResumeVerdict>,
    commands: Mutex<Vec<WireCommand>>,
    registers: Mutex<usize>,
    seen: Mutex<Vec<crate::execution::wire::ExchangeRequest>>,
}

impl R2Link {
    fn new(control: ControlId, resume: Vec<crate::execution::wire::ResumeVerdict>, commands: Vec<WireCommand>) -> Arc<R2Link> {
        Arc::new(R2Link { control, resume, commands: Mutex::new(commands), registers: Mutex::new(0), seen: Mutex::new(vec![]) })
    }
}

impl super::link::ControlLink for R2Link {
    fn control(&self) -> ControlId {
        self.control
    }
    fn register(&self, r: crate::execution::wire::Register) -> super::link::BoxFut<'_, anyhow::Result<crate::execution::wire::Welcome>> {
        Box::pin(async move {
            *self.registers.lock().unwrap() += 1;
            let header = crate::execution::wire::Header {
                v: 1,
                minor: 0,
                control: self.control,
                authority: 1,
                principal: r.principal,
                session: crate::execution::ids::SessionId(random_id()),
                connection: 1,
                boot: r.boot,
            };
            let tuning = crate::execution::wire::Tuning { max_wait_ms: 50, ..Default::default() };
            Ok(crate::execution::wire::Welcome {
                header,
                features: Default::default(),
                grant: None,
                config: None,
                tuning,
                acks: vec![],
                resume: self.resume.clone(),
                signature: None,
                control_key_rollover: None,
            })
        })
    }
    fn exchange(&self, r: crate::execution::wire::ExchangeRequest) -> super::link::BoxFut<'_, anyhow::Result<crate::execution::wire::ExchangeResponse>> {
        Box::pin(async move {
            let acks = r.events.iter().map(|e| crate::execution::wire::StreamCursor { stream: e.stream.clone(), seq: e.seq }).collect();
            let pending: Vec<WireCommand> = self.commands.lock().unwrap().iter().filter(|c| c.cmd_seq > r.ack_commands).cloned().collect();
            let header = r.header.clone();
            let idle = r.events.is_empty() && pending.is_empty();
            self.seen.lock().unwrap().push(r);
            if idle {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Ok(crate::execution::wire::ExchangeResponse { header, acks, commands: pending, need: vec![], snapshot_wanted: false, grant: None, config: None, rpcs: vec![] })
        })
    }
}

/// Start an attempt whose wrapper holds its Launch while admission keeps
/// failing: consumed, `exec: admitting`, never admitted.
async fn r2_consumed_unadmitted(h: &Harness, label: &str) -> (Started, WrapperRegistration, PathBuf) {
    h.admit.answers.lock().unwrap().extend((0..500).map(|_| Admission::Unavailable("the database is locked".into())));
    let s = h.start(label).await;
    let reg = h.registered(&s).await;
    let out = h.work.join(format!("{label}.out"));
    h.activate(&s, &h.agent(&out).iter().map(String::as_str).collect::<Vec<_>>(), 60_000).await;
    h.until("its Launch is consumed, its admission failing", || {
        h.launch(s.binding).activation.is_some_and(|a| a.consumed_at.is_some() && matches!(a.exec, Some(ExecReport::Admitting)))
    })
    .await;
    (s, reg, out)
}

/// A Cancel of an attempt whose wrapper holds its Launch but was never
/// admitted ends it `Stopped {never_started}` (A21), never `NotAdmitted`
/// (no edge from Stopping); its pane is closed and the agent never runs.
#[tokio::test]
async fn r2_c1_a_cancel_of_a_consumed_unadmitted_activation_stops_it() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("r2c1", json!({}), |_| {}).await;
    let (s, reg, out) = r2_consumed_unadmitted(&h, "D-40").await;
    h.apply(Command::Cancel(Cancel { attempt: s.a, generation: None, reason: ReasonCode::CanceledByOwner, close_pane: true })).await;
    h.eventually("the cancel ends it", async || {
        h.w.sweep(Pass::Tick).await;
        h.kinds(s.a).iter().any(|k| k == "stopped" || k == "not_admitted")
    })
    .await;
    // A few more passes: nothing else follows.
    for _ in 0..4 {
        h.w.sweep(Pass::Tick).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let ends: Vec<String> = h.kinds(s.a).into_iter().filter(|k| k == "stopped" || k == "not_admitted" || k == "wrapper_gone").collect();
    assert_eq!(ends, ["stopped"], "{:?}", h.kinds(s.a));
    assert_eq!(h.events(s.a).last().unwrap(), &json!({ "type": "stopped", "never_started": true, "process_gone": false, "workspace": "released" }));
    assert!(h.world.block(&reg.block).is_none(), "its pane is closed");
    assert!(!out.exists(), "the agent never ran");
}

/// Welcome's `Stop` for the same attempt does the same.
#[tokio::test]
async fn r2_c1_welcomes_stop_stops_a_consumed_unadmitted_activation() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("r2c1w", json!({}), |_| {}).await;
    let (s, reg, out) = r2_consumed_unadmitted(&h, "D-41").await;
    h.until("the mirror shows the wrapper", || matches!(h.w.observe.pane(&reg.block), Seen::Here(p) if p.runs("wh", reg.pid))).await;
    h.w.sweep(Pass::Boot).await;
    let link = R2Link::new(h.control, vec![crate::execution::wire::ResumeVerdict { attempt: s.a, verdict: crate::execution::wire::Verdict::Stop }], vec![]);
    let w = h.w.clone();
    let l: Arc<dyn super::link::ControlLink> = link.clone();
    let pump = tokio::spawn(async move { w.pump(l).await });
    // What the link carried, and what's still to send: the link acks as it goes.
    let kinds = || -> Vec<String> {
        let sent: Vec<String> = link
            .seen
            .lock()
            .unwrap()
            .iter()
            .flat_map(|r| r.events.iter())
            .filter(|e| e.stream == crate::execution::wire::Stream::Attempt { attempt: s.a })
            .map(|e| serde_json::from_str::<Value>(&e.bytes).unwrap()["type"].as_str().unwrap().to_string())
            .collect();
        [sent, h.kinds(s.a)].concat()
    };
    h.eventually("Stop ends it", async || {
        h.w.sweep(Pass::Tick).await;
        kinds().iter().any(|k| k == "stopped" || k == "not_admitted")
    })
    .await;
    pump.abort();
    assert!(kinds().iter().any(|k| k == "stopped") && !kinds().iter().any(|k| k == "not_admitted"), "{:?}", kinds());
    assert!(h.world.block(&reg.block).is_none());
    assert!(!out.exists());
}

/// A Cancel whose close isn't proven yet is retried by the sweep until
/// it is, then `Stopped {never_started}`.
#[tokio::test]
async fn r2_c2_a_cancel_whose_close_isnt_proven_is_retried() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("r2c2", json!({}), |_| {}).await;
    let s = h.start("D-42").await;
    let reg = h.registered(&s).await;
    h.until("the mirror shows the wrapper", || matches!(h.w.observe.pane(&reg.block), Seen::Here(p) if p.runs("wh", reg.pid))).await;
    h.world.edit(|w| w["fail_close"] = json!(1));
    h.apply(Command::Cancel(Cancel { attempt: s.a, generation: None, reason: ReasonCode::CanceledByOwner, close_pane: true })).await;
    assert!(!h.kinds(s.a).iter().any(|k| k == "stopped"), "no proof yet, no end yet");
    assert!(h.world.block(&reg.block).is_some(), "the close failed");
    h.eventually("a sweep closes it and ends it", async || {
        h.w.sweep(Pass::Tick).await;
        h.kinds(s.a).iter().any(|k| k == "stopped")
    })
    .await;
    assert!(h.world.block(&reg.block).is_none());
}

/// A fenced launch never ends through `WrapperGone` (no edge from
/// Stopping), even when its wrapper dies before the close is proven.
#[tokio::test]
async fn r2_c2_a_fenced_launch_never_ends_through_wrapper_gone() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("r2c2g", json!({}), |_| {}).await;
    let s = h.start("D-43").await;
    let reg = h.registered(&s).await;
    h.until("the mirror shows the wrapper", || matches!(h.w.observe.pane(&reg.block), Seen::Here(p) if p.runs("wh", reg.pid))).await;
    h.world.edit(|w| w["fail_close"] = json!(100));
    h.apply(Command::Cancel(Cancel { attempt: s.a, generation: None, reason: ReasonCode::CanceledByOwner, close_pane: true })).await;
    kill9(reg.pid, &h.dir.0);
    h.until("its pane closes with its program", || h.world.block(&reg.block).is_none()).await;
    h.eventually("the sweep ends it", async || {
        h.w.sweep(Pass::Tick).await;
        h.kinds(s.a).iter().any(|k| k == "stopped" || k == "wrapper_gone")
    })
    .await;
    assert!(h.kinds(s.a).iter().any(|k| k == "stopped") && !h.kinds(s.a).iter().any(|k| k == "wrapper_gone"), "{:?}", h.kinds(s.a));
}

/// The wrapper can't apply its Launch (the folder is gone): nothing
/// ran, and the launch ends now: its pane closed, `NotAdmitted
/// {exec_failed}` (A12). No admission, no tracker call.
#[tokio::test]
async fn r2_c3_an_exec_that_fails_before_admission_ends_the_launch() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("r2c3", json!({}), |_| {}).await;
    let s = h.start("D-44").await;
    let reg = h.registered(&s).await;
    let launch = Launch {
        argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
        env: BTreeMap::new(),
        unset: vec![],
        cwd: "/no/such/folder".into(),
        then_deliver: None,
        token: false,
        disable_codex_mcp: false,
    };
    h.apply(Command::Activate(Activate {
        attempt: s.a,
        activation: ActivationId(random_id()),
        binding: s.binding,
        generation: 1,
        intent_revision: 3,
        ttl_ms: 60_000,
        launch,
        results: vec![],
        docket: None,
        lineage_generation: None,
    }))
    .await;
    h.eventually("the launch ends", async || h.kinds(s.a).iter().any(|k| k == "not_admitted")).await;
    let last = h.events(s.a).last().cloned().unwrap();
    assert_eq!((last["type"].as_str(), last["reason"].as_str()), (Some("not_admitted"), Some("exec_failed")));
    assert!(h.admit.calls.lock().unwrap().is_empty() && h.admit.failed.lock().unwrap().is_empty());
    h.until("its pane is closed", || h.world.block(&reg.block).is_none()).await;
}

/// The consume itself refuses a fenced attempt: a Cancel committed
/// between a read and the consume can't let the Launch out.
#[test]
fn r2_c4_a_fenced_activation_is_never_consumed() {
    let dir = super::journal::temp_dir("r2c4");
    let (mut j, _) = super::journal::Journal::open(&dir.0).unwrap();
    let (c, a, b) = (ControlId(random_id()), AttemptRef { run: RunId(random_id()), n: 1 }, BindingId(random_id()));
    j.tx(|t| t.put_launch(c, a, b, 1, 1, CorrelationId(random_id()), None)).unwrap();
    let act = Activate {
        attempt: a,
        activation: ActivationId(random_id()),
        binding: b,
        generation: 1,
        intent_revision: 3,
        ttl_ms: 60_000,
        launch: Launch { argv: vec!["claude".into()], env: BTreeMap::new(), unset: vec![], cwd: "/".into(), then_deliver: None, token: false, disable_codex_mcp: false },
        results: vec![],
        docket: None,
        lineage_generation: None,
    };
    j.tx(|t| t.put_activation(c, &act, BootId(random_id()), 60_000)).unwrap();
    j.tx(|t| t.fence(c, a)).unwrap();
    assert!(!j.tx(|t| t.consume(b, 1)).unwrap(), "a fenced attempt's activation isn't consumed");
    assert!(!j.read(|t| t.launch(b, 1)).unwrap().unwrap().consumed());
}

/// A full pass doesn't close a fresh, unregistered wrapper whose record
/// the mirror hasn't shown yet, nor a pane whose foreground isn't read yet:
/// only a foreground known not to be the wrapper, or the deadline.
#[test]
fn r2_c5_a_full_pass_leaves_a_fresh_wrapper_to_its_deadline() {
    let l = launch(created(), None, None);
    let bare_wrapper = pane("wh", 48_213, false);
    let unread = PaneView { block: "block:91".into(), session: "session:wh-1".into(), ..Default::default() };
    for pass in [Pass::Boot, Pass::RexRestart] {
        for p in [bare_wrapper.clone(), unread.clone()] {
            let step = judge(&l, &facts(Seen::Here(p.clone()), None, true, BootId(random_id())), pass);
            assert!(!matches!(step, Step::WrapperGone { .. }), "{pass:?} {p:?}: {step:?}");
        }
    }
    let shell = judge(&l, &facts(Seen::Here(pane("zsh", 50_001, false)), None, true, BootId(random_id())), Pass::Boot);
    assert_eq!(shell, Step::WrapperGone { reason: ReasonCode::WrapperTimeout, close: true }, "a shell from a restore still is");
}

/// The link sends no Register, and so takes no offers, until the boot's
/// reconciliation has run.
#[tokio::test]
async fn r2_c5_no_register_before_the_boots_reconciliation() {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-wr2c5-{}", random_id().short())));
    let mut settings = Settings::new(wh_bin(), dir.0.join("w.sock"));
    settings.boot_wait = Duration::from_millis(500);
    settings.tick = Duration::from_millis(50);
    let blind = Arc::new(super::observe::Later::default());
    let w = Worker::open(&dir.0.join("worker"), settings, blind, super::rex::RexAdapter::open(super::rex::RexSetting::Cli)).unwrap();
    let link = R2Link::new(ControlId(random_id()), vec![], vec![]);
    let l: Arc<dyn super::link::ControlLink> = link.clone();
    let pump = tokio::spawn({
        let w = w.clone();
        async move { w.pump(l).await }
    });
    let run = tokio::spawn({
        let w = w.clone();
        async move { w.run().await }
    });
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(*link.registers.lock().unwrap(), 0, "no Register before the boot's pass");
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(*link.registers.lock().unwrap(), 1, "then one");
    pump.abort();
    run.abort();
}

/// The first registration wins, in its own transaction; a second
/// wrapper's is refused and changes nothing.
#[test]
fn r2_c6_the_first_registration_wins() {
    let dir = super::journal::temp_dir("r2c6");
    let (mut j, _) = super::journal::Journal::open(&dir.0).unwrap();
    let (c, a, b) = (ControlId(random_id()), AttemptRef { run: RunId(random_id()), n: 1 }, BindingId(random_id()));
    j.tx(|t| t.put_launch(c, a, b, 1, 1, CorrelationId(random_id()), None)).unwrap();
    let reg = |block: &str, pid: u32| WrapperRegistration { block: block.into(), pid, at: "2026-12-12T18:00:00.000Z".into() };
    j.tx(|t| {
        let _ = t.set_registered(b, 1, &reg("block:91", 48_213));
        Ok(())
    })
    .unwrap();
    j.tx(|t| {
        let _ = t.set_registered(b, 1, &reg("block:92", 48_555));
        Ok(())
    })
    .unwrap();
    let r = j.read(|t| t.launch(b, 1)).unwrap().unwrap().registered.unwrap();
    assert_eq!((r.block.as_str(), r.pid), ("block:91", 48_213));
}

/// A launch hands its Launch only to the wrapper in the pane Rex made:
/// registered from another block, `/activate` and `/exec` refuse it.
#[tokio::test]
async fn r2_c6_the_launch_goes_only_to_its_own_panes_wrapper() {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-wr2c6-{}", random_id().short())));
    let mut settings = Settings::new(wh_bin(), dir.0.join("w.sock"));
    settings.path = Some("/usr/bin:/bin".into());
    let w = Worker::open(&dir.0.join("worker"), settings, Arc::new(super::observe::Later::default()), super::rex::RexAdapter::open(super::rex::RexSetting::Cli)).unwrap();
    let (c, a, b, corr) = (ControlId(random_id()), AttemptRef { run: RunId(random_id()), n: 1 }, BindingId(random_id()), CorrelationId(random_id()));
    w.tx(|t| t.put_launch(c, a, b, 1, 1, corr, None)).unwrap();
    w.tx(|t| t.set_create(b, 1, &CreateOutcome::Created { session: "session:wh".into(), window: None, block: "block:made".into() })).unwrap();
    w.tx(|t| {
        let _ = t.set_registered(b, 1, &WrapperRegistration { block: "block:elsewhere".into(), pid: 7, at: "x".into() });
        Ok(())
    })
    .unwrap();
    let act = Activate {
        attempt: a,
        activation: ActivationId(random_id()),
        binding: b,
        generation: 1,
        intent_revision: 3,
        ttl_ms: 60_000,
        launch: Launch { argv: vec!["claude".into()], env: BTreeMap::new(), unset: vec![], cwd: "/".into(), then_deliver: None, token: false, disable_codex_mcp: false },
        results: vec![],
        docket: None,
        lineage_generation: None,
    };
    w.tx(|t| t.put_activation(c, &act, w.boot, w.mono_ms() + 60_000)).unwrap();
    let r = w.try_activate(corr).await.unwrap().unwrap();
    assert_eq!(r.status(), 409, "not its pane's wrapper");
    assert!(!w.read(|t| t.launch(b, 1)).unwrap().unwrap().consumed());
}

/// A create reply that comes after the journal says Created
/// never downgrades it, and nothing says the create was uncertain after
/// `Bound`. Here the reply is held while a reconciliation runs, then lost.
#[tokio::test]
async fn r2_c7_a_late_create_reply_never_downgrades_created() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let mut h = Harness::unserved("r2c7", json!({ "drop_create_reply": true, "hold_reply": true }), |_| {}).await;
    let poke = async {
        h.until("the mirror shows the wrapper's record", || h.w.observe.panes().iter().any(|p| p.records.iter().any(|r| r.is_wrapper()))).await;
        h.w.sweep(Pass::Boot).await;
        h.world.edit(|w| w["hold_reply"] = json!(false));
    };
    let (s, ()) = tokio::join!(h.start("D-45"), poke);
    let kinds = h.kinds(s.a);
    if let Some(bound) = kinds.iter().position(|k| k == "bound") {
        assert!(!kinds[bound..].iter().any(|k| k == "create_uncertain" || k == "not_created"), "{kinds:?}");
        assert!(matches!(h.launch(s.binding).create, CreateOutcome::Created { .. }), "{:?}", h.launch(s.binding).create);
    }
    // Its wrapper registers once the socket is up, and that settles it.
    h.serve();
    h.registered(&s).await;
    assert!(matches!(h.launch(s.binding).create, CreateOutcome::Created { .. }));
}

/// After its exec, a shell or a foreign process in the pane is doubt at
/// most, never Continue.
#[test]
fn r2_c8_a_shell_after_the_exec_is_never_live() {
    let l = launch(created(), Some(48_213), Some((true, Some(ExecReport::Started), 1_000_000)));
    for p in [pane("zsh", 50_001, false), pane("node", 61_000, false)] {
        let step = judge(&l, &facts(Seen::Here(p), None, true, BootId(random_id())), Pass::Boot);
        assert_eq!(step, Step::Keep(Some(Evidence::Doubt)));
    }
    let agent = judge(&l, &facts(Seen::Here(pane("claude", 48_213, false)), None, true, BootId(random_id())), Pass::Boot);
    assert_eq!(agent, Step::Keep(Some(Evidence::Live)), "its own process: Continue");
}

/// A word that isn't UTF-8 never panics `wh`, whatever the command.
#[test]
fn r2_c9_a_word_that_isnt_utf8_never_panics() {
    use std::os::unix::ffi::OsStrExt;
    for args in [vec![std::ffi::OsStr::from_bytes(b"\xff\xfe")], vec![std::ffi::OsStr::new("show"), std::ffi::OsStr::from_bytes(b"D-\xff")]] {
        let out = std::process::Command::new(wh_bin()).args(&args).env("WH_SOCKET", "/nonexistent/wh.sock").output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_ne!(out.status.code(), Some(101), "{args:?}: {err}");
        assert!(!err.contains("panicked"), "{args:?}: {err}");
    }
}

/// A record whose `owner` doesn't read is kept, owner-less: an
/// agent's status never vanishes for it.
#[test]
fn r2_c10_a_bad_owner_keeps_its_record() {
    for owner in [json!({ "name": "claude" }), json!("garbage"), json!({ "pid": -1, "name": 3 })] {
        let rec = json!({ "id": "", "state": "blocked", "app": "claude-code", "updated_at": "2026-12-12T18:00:00Z", "owner": owner });
        let r: crate::mirror::Record = serde_json::from_value(rec.clone()).unwrap_or_else(|e| panic!("{owner}: {e}"));
        assert_eq!((r.state.as_str(), r.app.as_deref(), r.owner), ("blocked", Some("claude-code"), None));
        let mut m = crate::mirror::Mirror::default();
        let ev = json!({ "type": "session_event", "payload": { "session_id": "session:r2c10", "event": { "type": "block_event", "payload": {
            "block_id": "block:r2c10", "creator_name": "com.superlogical.terminal", "name": "program_status_changed", "payload": { "id": "", "record": rec } } } } });
        crate::runtime::rex::apply_event(&mut m, &ev);
        assert_eq!(m.panes["block:r2c10"].records.get("").map(|r| r.state.as_str()), Some("blocked"), "{owner}");
    }
}

/// The wrapper keeps to its 120 s budget, whatever a poll's hold: here
/// the endpoint holds each `activate` for 29 s. Slow (two minutes): run it
/// with `--ignored`.
#[test]
#[ignore]
fn r2_c11_the_wrapper_keeps_to_its_budget() {
    use std::io::{Read, Write};
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-wr2c11-{}", random_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let sock = dir.0.join("w.sock");
    let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    std::thread::spawn(move || {
        for mut s in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                if String::from_utf8_lossy(&req).contains("/activate") {
                    std::thread::sleep(Duration::from_secs(29));
                }
                let body = r#"{"wait":true}"#;
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            });
        }
    });
    let start = std::time::Instant::now();
    let out = std::process::Command::new(wh_bin())
        .args(["__activate", "--correlation", "c0441e1a7f3b5d9e2a4c6e8f0b2d4f6a", "--socket"])
        .arg(&sock)
        .env("REX_BLOCK", "block:r2c11")
        .output()
        .unwrap();
    let took = start.elapsed();
    assert_eq!(out.status.code(), Some(75), "{}", String::from_utf8_lossy(&out.stdout));
    assert!(took < Duration::from_secs(123), "it took {took:?} of a 120 s budget");
}

/// A command that fails to apply is journaled `rejected` and
/// `CommandRejected` says so; the link goes on to the next one.
#[tokio::test]
async fn r2_c12_a_command_that_fails_to_apply_is_rejected() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("r2c12", json!({}), |_| {}).await;
    let a = AttemptRef { run: RunId(random_id()), n: 1 };
    let (offer, binding, correlation) = (OfferId(random_id()), BindingId(random_id()), CorrelationId(random_id()));
    let folder = h.work.to_string_lossy().into_owned();
    let cmd = |seq: u64, body: Command| WireCommand { cmd_seq: seq, command: CommandId(random_id()), lane: Lane::Run, attempt: Some(a), expected_revision: None, body };
    let bind = Command::Bind(Bind { attempt: a, binding, generation: 1, spawn: 1, correlation, session_label: "wheelhouse".into(), label: "D-46".into(), place: Place::Tab });
    let dup = cmd(4, bind.clone());
    let commands = vec![
        cmd(
            1,
            Command::Offer(Offer {
                offer,
                attempt: a,
                spec_digest: crate::execution::ids::Digest::of(b"spec"),
                docket: "D-46".into(),
                role: RoleSpec { kind: crate::execution::spec::RoleKind::Agent, instance: None, label: None, round: None },
                agent: AgentProfile { app: crate::execution::spec::AgentApp::ClaudeCode, model: None, effort: None },
                workspace: WorkspaceSpec::Folder { path: folder.clone() },
                workspace_key: WorkspaceKey(format!("folder:x:{folder}")),
                resources: Resources { slots: 1 },
                ttl_ms: 30_000,
            }),
        ),
        cmd(2, Command::Prepare(Prepare { offer, attempt: a, source: None, inputs: vec![], lease_ms: 120_000, checkpoint: None, lineage_generation: None, offer_context: None })),
        cmd(3, bind),
        // The same Bind again under another command ID: it can't be applied.
        dup.clone(),
        cmd(5, Command::Drain(crate::execution::wire::Drain { reason: "a test".into() })),
    ];
    h.w.sweep(Pass::Boot).await;
    let link = R2Link::new(h.control, vec![], commands);
    let w = h.w.clone();
    let l: Arc<dyn super::link::ControlLink> = link.clone();
    let pump = tokio::spawn(async move { w.pump(l).await });
    h.until("every command is acked", || link.seen.lock().unwrap().iter().any(|r| r.ack_commands == 5)).await;
    pump.abort();
    let principal: Vec<Value> = link
        .seen
        .lock()
        .unwrap()
        .iter()
        .flat_map(|r| r.events.iter())
        .filter(|e| e.stream == crate::execution::wire::Stream::Principal)
        .map(|e| serde_json::from_str(&e.bytes).unwrap())
        .collect();
    let rejected = principal.iter().find(|e| e["type"] == "command_rejected").expect("a CommandRejected");
    assert_eq!(rejected["command"], dup.command.hex());
    assert!(principal.iter().any(|e| e["type"] == "drained"), "the link went on past it");
}

/// An Observe the `r2_c13` test drives: one pane, always followed in full.
struct R2Observe(Mutex<PaneView>);

impl super::observe::Observe for R2Observe {
    fn coverage(&self) -> crate::mirror::Coverage {
        crate::mirror::Coverage::Complete
    }
    fn connected(&self) -> bool {
        true
    }
    fn pane(&self, block: &str) -> Seen {
        let p = self.0.lock().unwrap().clone();
        if p.block == block { Seen::Here(p) } else { Seen::Gone }
    }
    fn panes(&self) -> Vec<PaneView> {
        vec![self.0.lock().unwrap().clone()]
    }
}

/// A Rex restart the follower recovers from between two looks at its
/// link (here it never looks disconnected) is still caught: the worker
/// reads `instance_id` again, sees it changed, and reconciles at once.
#[tokio::test]
async fn r2_c13_a_quick_rex_restart_is_caught() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-wr2c13-{}", random_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let world = World(dir.0.join("world.json"));
    std::fs::write(&world.0, json!({ "sessions": [], "host_id": "host-r2c13", "instance_id": "rex-boot-1" }).to_string()).unwrap();
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");
    let _env = crate::settings::EnvGuard::set(&[("WH_REX", Some(&fake)), ("WH_WORLD", Some(&world.0))]);
    let correlation = CorrelationId(random_id());
    let wrapper = PaneView {
        block: "block:r2c13".into(),
        session: "session:wheelhouse".into(),
        session_label: "wheelhouse".into(),
        label: "D-47".into(),
        process: Some("wh".into()),
        pid: Some(4242),
        records: vec![crate::mirror::Record { id: "wh".into(), state: "working".into(), app: Some("wh".into()), title: Some(correlation.hex()), ..Default::default() }],
        current: true,
        ..Default::default()
    };
    let observe = Arc::new(R2Observe(Mutex::new(wrapper)));
    let mut settings = Settings::new(wh_bin(), dir.0.join("w.sock"));
    settings.tick = Duration::from_secs(60);
    settings.rex_check = Duration::from_millis(300);
    let w = Worker::open(&dir.0.join("worker"), settings, observe.clone(), super::rex::RexAdapter::open(super::rex::RexSetting::Cli)).unwrap();
    let (c, a, b) = (ControlId(random_id()), AttemptRef { run: RunId(random_id()), n: 1 }, BindingId(random_id()));
    w.tx(|t| {
        t.put_launch(c, a, b, 1, 1, correlation, None)?;
        t.set_create(b, 1, &CreateOutcome::Created { session: "session:wheelhouse".into(), window: None, block: "block:r2c13".into() })?;
        let _ = t.set_registered(b, 1, &WrapperRegistration { block: "block:r2c13".into(), pid: 4242, at: "x".into() })?;
        Ok(())
    })
    .unwrap();
    let run = tokio::spawn({
        let w = w.clone();
        async move { w.run().await }
    });
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(w.read(|t| t.launch(b, 1)).unwrap().unwrap().void.is_none(), "alive at boot: kept");
    // Rex restarts and comes back at once: a shell where the wrapper was.
    {
        let mut p = observe.0.lock().unwrap();
        p.process = Some("zsh".into());
        p.pid = Some(1_999_998);
        p.records.clear();
    }
    world.edit(|v| v["instance_id"] = json!("rex-boot-2"));
    let mut caught = false;
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if w.read(|t| t.launch(b, 1)).unwrap().unwrap().void.is_some() {
            caught = true;
            break;
        }
    }
    assert!(caught, "the restart's reconciliation ran within 3 s");
    // The fence comes first, then the pane's close through Rex, then
    // `WrapperGone`: under load the close takes a while.
    let mut said = false;
    for _ in 0..30 {
        if w.journal(|j| j.unacked(c)).unwrap().iter().any(|e| e.bytes.contains("\"wrapper_gone\"")) {
            said = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    run.abort();
    assert!(said, "WrapperGone follows the fence");
}

// ==== end of round 2 regressions ====

// ==== Round 3 regressions (the reviewer's probes, the `r3_` tests) ====

/// A Cancel during the create, then the worker restarts
/// before Rex answers (its create task gone with it). The new boot's
/// passes find the launch fenced, create Pending, no pane: does anything
/// end it?
#[tokio::test]
async fn r3_r2_4_a_cancel_during_the_create_then_a_restart_ends_with_proof() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("probe-restart", json!({}), |_| {}).await;
    let a = AttemptRef { run: RunId(random_id()), n: 1 };
    let (offer, binding, correlation) = (OfferId(random_id()), BindingId(random_id()), CorrelationId(random_id()));
    let folder = h.work.to_string_lossy().into_owned();
    h.apply(Command::Offer(Offer {
        offer,
        attempt: a,
        spec_digest: crate::execution::ids::Digest::of(b"spec"),
        docket: "D-77".into(),
        role: RoleSpec { kind: crate::execution::spec::RoleKind::Agent, instance: None, label: None, round: None },
        agent: AgentProfile { app: crate::execution::spec::AgentApp::ClaudeCode, model: None, effort: None },
        workspace: WorkspaceSpec::Folder { path: folder.clone() },
        workspace_key: WorkspaceKey(format!("folder:{}:{folder}", h.w.worker)),
        resources: Resources { slots: 1 },
        ttl_ms: 30_000,
    }))
    .await;
    h.apply(Command::Prepare(Prepare { offer, attempt: a, source: None, inputs: vec![], lease_ms: 120_000, checkpoint: None, lineage_generation: None, offer_context: None }))
        .await;
    h.world.edit(|w| w["open_delay"] = json!(4));
    let bind =
        h.cmd(Command::Bind(Bind { attempt: a, binding, generation: 1, spawn: 1, correlation, session_label: "wheelhouse".into(), label: "D-77".into(), place: Place::Tab }));
    h.w.apply(h.control, &bind).await.unwrap();
    let cancel = h.cmd(Command::Cancel(Cancel { attempt: a, generation: None, reason: ReasonCode::CanceledByOwner, close_pane: true }));
    h.w.apply(h.control, &cancel).await.unwrap();
    // The restart: a new boot on the same journal, nothing in memory.
    let w2 =
        Worker::open(&h.dir.0.join("worker"), h.w.settings.clone(), Arc::new(MirrorObserve(h.shared.clone())), super::rex::RexAdapter::open(super::rex::RexSetting::Cli)).unwrap();
    let l = w2.read(|t| t.launch(binding, 1)).unwrap().unwrap();
    assert!(l.fenced && l.block().is_none() && matches!(l.create, CreateOutcome::Pending), "fenced, its create's reply never journaled");
    for pass in [super::recover::Pass::Boot, super::recover::Pass::RexRestart, super::recover::Pass::One, super::recover::Pass::Tick] {
        w2.sweep(pass).await;
    }
    let events: Vec<String> = w2
        .journal(|j| j.unacked(h.control))
        .unwrap()
        .into_iter()
        .filter(|e| e.stream == crate::execution::wire::Stream::Attempt { attempt: a })
        .map(|e| serde_json::from_str::<Value>(&e.bytes).unwrap()["type"].as_str().unwrap().to_string())
        .collect();
    assert!(events.contains(&"stopped".to_string()), "the new boot's passes never end the canceled launch: {events:?}");
}

/// The last spawn's create (spawn 2 = MAX_SPAWN) is in
/// flight when the Cancel comes, and Rex refuses it (NotCreated). Does the
/// worker still send `Stopped`, the only event that ends a Stopping attempt?
#[tokio::test]
async fn r3_r2_3_a_cancel_during_the_last_spawns_refused_create_sends_stopped() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("probe-spawn2", json!({}), |_| {}).await;
    let a = AttemptRef { run: RunId(random_id()), n: 1 };
    let (offer, binding, correlation) = (OfferId(random_id()), BindingId(random_id()), CorrelationId(random_id()));
    let folder = h.work.to_string_lossy().into_owned();
    h.apply(Command::Offer(Offer {
        offer,
        attempt: a,
        spec_digest: crate::execution::ids::Digest::of(b"spec"),
        docket: "D-78".into(),
        role: RoleSpec { kind: crate::execution::spec::RoleKind::Agent, instance: None, label: None, round: None },
        agent: AgentProfile { app: crate::execution::spec::AgentApp::ClaudeCode, model: None, effort: None },
        workspace: WorkspaceSpec::Folder { path: folder.clone() },
        workspace_key: WorkspaceKey(format!("folder:{}:{folder}", h.w.worker)),
        resources: Resources { slots: 1 },
        ttl_ms: 30_000,
    }))
    .await;
    h.apply(Command::Prepare(Prepare { offer, attempt: a, source: None, inputs: vec![], lease_ms: 120_000, checkpoint: None, lineage_generation: None, offer_context: None }))
        .await;
    h.world.edit(|w| w["fail_open"] = json!(true));
    // Spawn 1: refused (A8a on the control plane sends spawn 2).
    h.apply(Command::Bind(Bind { attempt: a, binding, generation: 1, spawn: 1, correlation, session_label: "wheelhouse".into(), label: "D-78".into(), place: Place::Tab })).await;
    assert_eq!(h.kinds(a).last().map(String::as_str), Some("not_created"));
    // Spawn 2, and the owner's Cancel while its create runs.
    let bind2 = h.cmd(Command::Bind(Bind {
        attempt: a,
        binding,
        generation: 1,
        spawn: 2,
        correlation: CorrelationId(random_id()),
        session_label: "wheelhouse".into(),
        label: "D-78".into(),
        place: Place::Tab,
    }));
    h.w.apply(h.control, &bind2).await.unwrap();
    let cancel = h.cmd(Command::Cancel(Cancel { attempt: a, generation: None, reason: ReasonCode::CanceledByOwner, close_pane: true }));
    h.w.apply(h.control, &cancel).await.unwrap();
    h.w.until_created().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    for _ in 0..3 {
        h.w.sweep(Pass::Tick).await;
        h.w.sweep(Pass::One).await;
    }
    let kinds = h.kinds(a);
    assert!(kinds.contains(&"stopped".to_string()), "no Stopped: the Stopping attempt has no event that ends it: {kinds:?}");
}

/// A Cancel during the create, and Rex's reply is lost
/// after it made the pane (Unknown). Is `Stopped {never_started}` sent
/// while that pane is still there?
#[tokio::test]
async fn r3_r2_4_a_cancel_during_a_create_whose_reply_is_lost_closes_its_pane_first() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("probe-unknown", json!({ "exec_argv": false, "play_wrapper": false }), |_| {}).await;
    let a = AttemptRef { run: RunId(random_id()), n: 1 };
    let (offer, binding, correlation) = (OfferId(random_id()), BindingId(random_id()), CorrelationId(random_id()));
    let folder = h.work.to_string_lossy().into_owned();
    h.apply(Command::Offer(Offer {
        offer,
        attempt: a,
        spec_digest: crate::execution::ids::Digest::of(b"spec"),
        docket: "D-79".into(),
        role: RoleSpec { kind: crate::execution::spec::RoleKind::Agent, instance: None, label: None, round: None },
        agent: AgentProfile { app: crate::execution::spec::AgentApp::ClaudeCode, model: None, effort: None },
        workspace: WorkspaceSpec::Folder { path: folder.clone() },
        workspace_key: WorkspaceKey(format!("folder:{}:{folder}", h.w.worker)),
        resources: Resources { slots: 1 },
        ttl_ms: 30_000,
    }))
    .await;
    h.apply(Command::Prepare(Prepare { offer, attempt: a, source: None, inputs: vec![], lease_ms: 120_000, checkpoint: None, lineage_generation: None, offer_context: None }))
        .await;
    h.world.edit(|w| {
        w["open_delay"] = json!(1);
        w["open_reply"] = json!("lost");
    });
    let bind =
        h.cmd(Command::Bind(Bind { attempt: a, binding, generation: 1, spawn: 1, correlation, session_label: "wheelhouse".into(), label: "D-79".into(), place: Place::Tab }));
    h.w.apply(h.control, &bind).await.unwrap();
    let cancel = h.cmd(Command::Cancel(Cancel { attempt: a, generation: None, reason: ReasonCode::CanceledByOwner, close_pane: true }));
    h.w.apply(h.control, &cancel).await.unwrap();
    h.w.until_created().await;
    let kinds = h.kinds(a);
    let panes: Vec<String> =
        h.world.blocks().iter().filter(|b| b["label"].as_str().is_some_and(|l| l.starts_with("D-79"))).map(|b| b["block_id"].as_str().unwrap().to_string()).collect();
    assert!(!(kinds.contains(&"stopped".to_string()) && !panes.is_empty()), "Stopped sent with the pane it made still open");
    // The sweep's rule: its pane, by the name it was given, is identified,
    // then closed with proof, and only then is Stopped sent.
    h.eventually("Stopped once its pane is closed", async || {
        h.w.sweep(Pass::Tick).await;
        h.kinds(a).contains(&"stopped".to_string())
    })
    .await;
    assert!(h.world.blocks().iter().all(|b| !b["label"].as_str().is_some_and(|l| l.starts_with("D-79"))), "the pane it made is closed");
    assert_eq!(h.kinds(a).iter().filter(|k| *k == "stopped").count(), 1);
}

/// A Cancel reads its launch in
/// the fence's transaction; the create's task can commit `Created` and
/// drop its name before `stop` looks. `stop` reads the launch again, so the
/// pane Rex made is closed with proof before `Stopped` is sent. Before, it
/// ended the stale launch, with no block: `Stopped`, the pane still open.
#[tokio::test]
async fn r3_r2_5_a_stop_that_read_its_launch_before_the_create_answered_closes_the_pane() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("stale", json!({}), |_| {}).await;
    let s = h.start("D-80").await;
    let l = h.launch(s.binding);
    let block = l.block().expect("created").to_string();
    // What the Cancel read before the create's task committed its reply.
    let mut stale = l.clone();
    stale.create = CreateOutcome::Pending;
    stale.registered = None;
    stale.fenced = true;
    h.w.tx(|t| t.fence(h.control, s.a)).unwrap();
    h.w.stop(&stale, true).await.unwrap();
    let stopped = h.kinds(s.a).iter().filter(|k| *k == "stopped").count();
    assert!(stopped == 0 || h.world.block(&block).is_none(), "Stopped sent with the pane still open");
    h.until("the pane is closed, then Stopped", || h.world.block(&block).is_none() && h.kinds(s.a).contains(&"stopped".to_string())).await;
    assert_eq!(h.kinds(s.a).iter().filter(|k| *k == "stopped").count(), 1);
}

// ==== PROBES (the `probe_r3_` tests) ====

/// The other ordering of the `r3_r2_3` test. The control plane's cancel commits
/// (Stopping) while the last spawn's create is in flight; Rex refuses it
/// before the Cancel reaches the worker. `created` sees no fence yet, so it
/// releases the reservation and sends NotCreated (refused from Stopping,
/// `no_edge`). The Cancel arrives next. Does the worker still send Stopped?
#[tokio::test]
async fn probe_r3_cancel_after_the_last_spawns_refusal_sends_stopped() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("probe-r3-w1", json!({}), |_| {}).await;
    let a = AttemptRef { run: RunId(random_id()), n: 1 };
    let (offer, binding, correlation) = (OfferId(random_id()), BindingId(random_id()), CorrelationId(random_id()));
    let folder = h.work.to_string_lossy().into_owned();
    h.apply(Command::Offer(Offer {
        offer,
        attempt: a,
        spec_digest: crate::execution::ids::Digest::of(b"spec"),
        docket: "D-91".into(),
        role: RoleSpec { kind: crate::execution::spec::RoleKind::Agent, instance: None, label: None, round: None },
        agent: AgentProfile { app: crate::execution::spec::AgentApp::ClaudeCode, model: None, effort: None },
        workspace: WorkspaceSpec::Folder { path: folder.clone() },
        workspace_key: WorkspaceKey(format!("folder:{}:{folder}", h.w.worker)),
        resources: Resources { slots: 1 },
        ttl_ms: 30_000,
    }))
    .await;
    h.apply(Command::Prepare(Prepare { offer, attempt: a, source: None, inputs: vec![], lease_ms: 120_000, checkpoint: None, lineage_generation: None, offer_context: None }))
        .await;
    h.world.edit(|w| w["fail_open"] = json!(true));
    h.apply(Command::Bind(Bind { attempt: a, binding, generation: 1, spawn: 1, correlation, session_label: "wheelhouse".into(), label: "D-91".into(), place: Place::Tab })).await;
    let bind2 = h.cmd(Command::Bind(Bind {
        attempt: a,
        binding,
        generation: 1,
        spawn: 2,
        correlation: CorrelationId(random_id()),
        session_label: "wheelhouse".into(),
        label: "D-91".into(),
        place: Place::Tab,
    }));
    h.w.apply(h.control, &bind2).await.unwrap();
    // Rex refuses spawn 2 before the Cancel gets here.
    h.w.until_created().await;
    eprintln!("PROBE: before the Cancel: {:?}", h.kinds(a));
    let cancel = h.cmd(Command::Cancel(Cancel { attempt: a, generation: None, reason: ReasonCode::CanceledByOwner, close_pane: true }));
    h.w.apply(h.control, &cancel).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    for _ in 0..3 {
        h.w.sweep(Pass::Tick).await;
        h.w.sweep(Pass::One).await;
    }
    let one = h.w.reconcile_one(h.control, a).await;
    let kinds = h.kinds(a);
    eprintln!("PROBE: after the Cancel and sweeps: {kinds:?}; reconcile_one: {one:?}");
    // The control plane ends it on spawn 2's NotCreated (A8s),
    // whether or not the Cancel had reached the worker then: what the worker
    // owes it is that NotCreated (control::admit::tests::r5_v13b_…).
    assert_eq!(kinds.iter().filter(|k| *k == "not_created").count(), 2, "both spawns' NotCreated: {kinds:?}");
}

/// The `r3_r2_4` tests' "a pane by the name its Bind gave it". A Cancel
/// during a create whose reply is lost, and Rex in fact made nothing (here
/// its pane taken out of the world unseen): the fenced launch waits, with no
/// block, for the absence grace. Meanwhile the next start on the same docket
/// gets the same name (no pane shows it), and Rex shows its pane before its
/// reply. Is the new launch's pane left alone?
#[tokio::test]
async fn probe_r3_a_fenced_unknown_launch_takes_the_next_launchs_pane_by_its_name() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("probe-r3-w2", json!({ "exec_argv": false, "play_wrapper": false }), |s| s.gone_grace = Duration::from_secs(10)).await;
    let folder = h.work.to_string_lossy().into_owned();
    let offer_prepare = async |a: AttemptRef, offer: OfferId| {
        h.apply(Command::Offer(Offer {
            offer,
            attempt: a,
            spec_digest: crate::execution::ids::Digest::of(b"spec"),
            docket: "D-82".into(),
            role: RoleSpec { kind: crate::execution::spec::RoleKind::Agent, instance: None, label: None, round: None },
            agent: AgentProfile { app: crate::execution::spec::AgentApp::ClaudeCode, model: None, effort: None },
            workspace: WorkspaceSpec::Folder { path: folder.clone() },
            workspace_key: WorkspaceKey(format!("folder:{}:{folder}", h.w.worker)),
            resources: Resources { slots: 1 },
            ttl_ms: 30_000,
        }))
        .await;
        h.apply(Command::Prepare(Prepare { offer, attempt: a, source: None, inputs: vec![], lease_ms: 120_000, checkpoint: None, lineage_generation: None, offer_context: None }))
            .await;
    };
    // Attempt A: its reply lost, canceled while Rex worked.
    let a = AttemptRef { run: RunId(random_id()), n: 1 };
    let (ab, ac) = (BindingId(random_id()), CorrelationId(random_id()));
    offer_prepare(a, OfferId(random_id())).await;
    h.world.edit(|w| {
        w["open_delay"] = json!(1);
        w["open_reply"] = json!("lost");
    });
    let bind = h.cmd(Command::Bind(Bind {
        attempt: a,
        binding: ab,
        generation: 1,
        spawn: 1,
        correlation: ac,
        session_label: "wheelhouse".into(),
        label: "D-82".into(),
        place: Place::Tab,
    }));
    h.w.apply(h.control, &bind).await.unwrap();
    let cancel = h.cmd(Command::Cancel(Cancel { attempt: a, generation: None, reason: ReasonCode::CanceledByOwner, close_pane: true }));
    h.w.apply(h.control, &cancel).await.unwrap();
    h.w.until_created().await;
    // Rex made nothing after all.
    h.world.edit(|w| {
        w["sessions"] = json!([]);
        w["open_delay"] = json!(0);
        w["open_reply"] = Value::Null;
    });
    h.until("the mirror shows no pane", || h.w.observe.panes().is_empty()).await;
    eprintln!("PROBE: A is {:?} with no block: {:?}", h.launch(ab).create, h.kinds(a));
    // Attempt B, the next start on D-82: its reply held, so its pane shows first.
    let b = AttemptRef { run: RunId(random_id()), n: 1 };
    let (bb, bc) = (BindingId(random_id()), CorrelationId(random_id()));
    offer_prepare(b, OfferId(random_id())).await;
    h.world.edit(|w| w["hold_reply"] = json!(true));
    let bind_b = h.cmd(Command::Bind(Bind {
        attempt: b,
        binding: bb,
        generation: 1,
        spawn: 1,
        correlation: bc,
        session_label: "wheelhouse".into(),
        label: "D-82".into(),
        place: Place::Tab,
    }));
    h.w.apply(h.control, &bind_b).await.unwrap();
    h.until("B's pane shows", || h.w.observe.panes().iter().any(|p| p.label.starts_with("D-82"))).await;
    let b_pane = h.w.observe.panes().into_iter().find(|p| p.label.starts_with("D-82")).unwrap();
    // A's open launch holds D-82, so B's pane gets a name of its own.
    assert_eq!(b_pane.label, "D-82-2", "B's own name");
    let b_block = b_pane.block.clone();
    for _ in 0..3 {
        h.w.sweep(Pass::Tick).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    eprintln!("PROBE: A's launch now {:?}; A's events {:?}; B's pane {b_block} there: {}", h.launch(ab).create, h.kinds(a), h.world.block(&b_block).is_some());
    h.world.edit(|w| w["hold_reply"] = json!(false));
    h.w.until_created().await;
    eprintln!("PROBE: B's launch {:?}; B's events {:?}", h.launch(bb).create, h.kinds(b));
    assert!(h.world.block(&b_block).is_some(), "PROBE: the canceled launch A took B's pane by its name and closed it");
}

/// The sweep re-drives a stuck close for a basic or attached
/// attempt only. An embedded agent that ran, canceled with close_pane: the
/// worker's one close fails (`fail_close`). Does anything close it again?
#[tokio::test]
async fn probe_r3_an_embedded_agent_whose_cancel_close_failed_is_closed_again() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("probe-r3-w3", json!({}), |_| {}).await;
    let s = h.start("D-93").await;
    h.registered(&s).await;
    let out = h.work.join("agent.out");
    h.activate(&s, &h.agent(&out).iter().map(String::as_str).collect::<Vec<_>>(), 60_000).await;
    h.until("the agent runs", || out.is_file()).await;
    let block = h.launch(s.binding).block().unwrap().to_string();
    h.world.edit(|w| w["fail_close"] = json!(1));
    let cancel = h.cmd(Command::Cancel(Cancel { attempt: s.a, generation: None, reason: ReasonCode::CanceledByOwner, close_pane: true }));
    h.w.apply(h.control, &cancel).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    for _ in 0..3 {
        h.w.sweep(Pass::Tick).await;
        h.w.sweep(Pass::One).await;
        h.w.retry_unproven().await;
    }
    let one = h.w.reconcile_one(h.control, s.a).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    eprintln!(
        "PROBE: fail_close left {}; pane {block} there: {}; reconcile_one: {one:?}; events {:?}",
        h.world.read()["fail_close"],
        h.world.block(&block).is_some(),
        h.kinds(s.a)
    );
    assert!(h.world.block(&block).is_none(), "PROBE: the canceled embedded agent keeps running; nothing closes it again");
}

/// A fenced launch with no pane known looks for its
/// pane by its name only when the name is its own: with two panes carrying
/// it (or another create in flight using it), the judge finds doubt and
/// moves nothing, never taking the first; with one, it identifies it.
#[test]
fn r5_v13c_a_name_two_panes_carry_moves_nothing() {
    let boot = BootId(random_id());
    let mut l = launch(CreateOutcome::Unknown { why: "the reply was lost".into() }, None, None);
    l.fenced = true;
    l.label = Some("wheelhouse/D-84".into());
    let mut f = facts(Seen::Unknown, None, true, boot);
    f.ambiguous = true;
    for pass in [Pass::Tick, Pass::One, Pass::Boot] {
        assert_eq!(judge(&l, &f, pass), Step::Keep(Some(Evidence::Doubt)), "{pass:?}");
    }
    let mut one = pane("claude", 7, false);
    one.label = "D-84".into();
    let f = Facts { ambiguous: false, labelled: Some(one.clone()), ..facts(Seen::Unknown, None, true, boot) };
    assert_eq!(judge(&l, &f, Pass::Tick), Step::Created(one), "one pane by its name: its own");
}

/// M3's capabilities: its
/// slots from `execution.slots` (0 sent as `u32::MAX`, unlimited), the
/// repos it has clones of with `isolated` and `local_clone`, and the free
/// disk of the volume holding `WH_STATE`, in its Register and inventory.
#[tokio::test]
async fn capabilities_report_slots_repos_and_disk() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    fn two() -> std::collections::BTreeSet<String> {
        ["acme/api".to_string(), "acme/web".to_string()].into()
    }
    let h = Harness::new("caps", json!({}), |s| {
        s.slots = 6;
        s.repos = Some(two);
    })
    .await;
    // Read off the async threads, as the link does before it registers.
    crate::worker::link::refresh_disk(crate::paths::state_dir()).await;
    let caps = h.w.capabilities();
    assert_eq!(caps.limits.slots, 6);
    assert_eq!(caps.workspace.repos, two());
    assert!(
        caps.workspace.local_clone
            && caps.workspace.bundles
            && caps.workspace.modes
                == [crate::execution::spec::IsolationMode::Isolated, crate::execution::spec::IsolationMode::Blind, crate::execution::spec::IsolationMode::Writable,].into()
    );
    assert_eq!(caps.limits.max_bundle_mb, 1024);
    assert!(caps.workspace.folder, "registered folders, as M1");
    assert!(caps.limits.disk_free_mb > 0, "this Mac's disk reads");
    let inv = h.w.inventory(h.control).unwrap();
    assert_eq!((inv.capacity.slots_total, inv.capacity.slots_free), (6, 6));
    // Whole GiB in Limits, 256 MiB steps in capacity.
    let (gib, live) = (caps.limits.disk_free_mb, inv.capacity.disk_free_mb);
    assert!(gib % 1024 == 0 && live % 256 == 0 && live >= gib && live - gib < 1024, "{gib} {live}");

    // The defaults: unlimited, no clones, as M1 and M2 sent.
    let plain = Harness::new("caps-plain", json!({}), |_| {}).await;
    let caps = plain.w.capabilities();
    assert_eq!(caps.limits.slots, u32::MAX);
    assert!(
        caps.workspace.repos.is_empty()
            && !caps.workspace.local_clone
            && caps.workspace.bundles
            && caps.workspace.modes
                == [crate::execution::spec::IsolationMode::Isolated, crate::execution::spec::IsolationMode::Blind, crate::execution::spec::IsolationMode::Writable,].into()
    );
    let wire = serde_json::to_value(&caps.workspace).unwrap();
    assert!(wire.get("repos").is_none(), "an older control plane reads the same bytes");
}

/// T09's clean Git, end to end: an isolated workspace prepared
/// from the configured clone (a scratch one), its pane made in the
/// worktree, and the real wrapper running the agent there, though the
/// Activate's Launch named no folder. The tracker's `Settle` ends it with
/// the pane still open, so the worktree stays; once the pane closes, it
/// goes, from the clone's list too.
#[tokio::test]
async fn an_isolated_git_run_starts_in_its_own_worktree_and_leaves_nothing() {
    use crate::execution::spec::IsolationMode;
    use crate::execution::workspace::CodeSource;
    use crate::worker::workspace::tests::{HERMETIC, Scratch, real_git};
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let root = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-wgit-{}", random_id().short())));
    std::fs::create_dir_all(&root.0).unwrap();
    let scratch = Scratch::new(&root.0);
    let clone = scratch.clone.clone();
    let git_dir = Path::new(&real_git()).parent().unwrap().to_string_lossy().into_owned();
    let h = Harness::new("git", json!({}), move |s| {
        s.path = Some(format!("{git_dir}:/usr/bin:/bin:/usr/sbin:/sbin"));
        s.repos = Some(|| ["acme/api".to_string()].into());
        s.workspace.clones = Some([("acme/api".to_string(), clone)].into());
        s.workspace.env = HERMETIC.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    })
    .await;
    let a = AttemptRef { run: RunId(random_id()), n: 1 };
    let (offer, binding, correlation) = (OfferId(random_id()), BindingId(random_id()), CorrelationId(random_id()));
    h.apply(Command::Offer(Offer {
        offer,
        attempt: a,
        spec_digest: crate::execution::ids::Digest::of(b"spec"),
        docket: "D-31".into(),
        role: RoleSpec { kind: crate::execution::spec::RoleKind::Agent, instance: None, label: None, round: None },
        agent: AgentProfile { app: crate::execution::spec::AgentApp::ClaudeCode, model: None, effort: None },
        workspace: WorkspaceSpec::Git { repo: "acme/api".into(), base: None, head: scratch.first.clone(), mode: IsolationMode::Isolated, lineage: None },
        workspace_key: WorkspaceKey(format!("git:acme/api:isolated:{a}")),
        resources: Resources { slots: 1 },
        ttl_ms: 30_000,
    }))
    .await;
    h.apply(Command::Prepare(Prepare {
        offer,
        attempt: a,
        source: Some(CodeSource::LocalClone { repo: "acme/api".into() }),
        inputs: vec![],
        lease_ms: 120_000,
        checkpoint: None,
        lineage_generation: None,
        offer_context: None,
    }))
    .await;
    h.until("the worktree is prepared", || h.kinds(a).iter().any(|k| k == "prepared" || k == "prepare_failed")).await;
    let wt = h.w.ws_path(a);
    let prepared = h.events(a).into_iter().find(|e| e["type"] == "prepared").expect("prepared");
    assert_eq!((prepared["cwd"].as_str(), prepared["head"].as_str()), (Some(wt.to_string_lossy().as_ref()), Some(scratch.first.as_str())));
    h.apply(Command::Bind(Bind { attempt: a, binding, generation: 1, spawn: 1, correlation, session_label: "wheelhouse".into(), label: "D-31".into(), place: Place::Tab })).await;
    let s = Started { a, binding, correlation };
    h.registered(&s).await;
    let out = root.0.join("agent.out");
    let launch = Launch { argv: h.agent(&out), env: BTreeMap::new(), unset: vec![], cwd: String::new(), then_deliver: None, token: false, disable_codex_mcp: false };
    h.apply(Command::Activate(Activate {
        attempt: a,
        activation: ActivationId(random_id()),
        binding,
        generation: 1,
        intent_revision: 3,
        ttl_ms: 60_000,
        launch,
        results: vec![],
        docket: None,
        lineage_generation: None,
    }))
    .await;
    h.until("the agent runs", || out.is_file()).await;
    let line = std::fs::read_to_string(&out).unwrap();
    let real = wt.canonicalize().unwrap();
    assert!(line.contains(&format!("pwd={} ", real.display())) || line.contains(&format!("pwd={} ", wt.display())), "{line}");
    assert_eq!(std::fs::read_to_string(wt.join("README.md")).unwrap(), "acme/api\n");

    // The tracker's end with the pane still open (`/clear`, say): kept.
    h.apply(Command::Settle(Settle { attempt: a, outcome: crate::execution::codes::Outcome::Exited, reason: ReasonCode::NewSession, workspace: None })).await;
    assert!(crate::worker::workspace::release(&h.w).await.unwrap().is_empty(), "its pane is open");
    assert!(wt.join("README.md").is_file());
    // Once the pane closes, it goes.
    let l = h.launch(binding);
    let block = l.block().unwrap().to_string();
    h.w.rex.close(l.session().unwrap(), &block).await.unwrap();
    h.until("the mirror shows the pane closed", || matches!(h.w.observe.pane(&block), Seen::Gone) && !h.w.fresh(&block)).await;
    assert_eq!(crate::worker::workspace::release(&h.w).await.unwrap(), std::slice::from_ref(&wt));
    assert!(!wt.exists());
    assert_eq!(scratch.worktrees().len(), 1, "{:?}", scratch.worktrees());
}

/// Regression for the runtimes-2 approve flake: `scripts/fake-rex`'s
/// `send-key` must stamp millisecond-precision UTC times so clearing a
/// prompt within the same second never moves `updated_at` backwards (which
/// caused `runtime::rex::apply_block_event` to drop the `idle` transition),
/// and `send-key enter` from a message delivery must never re-stamp a
/// blocked subagent prompt.
#[test]
fn fake_rex_send_key_preserves_subagent_prompts_and_monotonic_timestamps() {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-fakerex-key-{}", random_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let world = dir.0.join("rex.json");
    let now = crate::time::now_ms();
    // Pick a millisecond timestamp in the current second whose fractional
    // part is non-zero (950 ms) or the live ms, so whole-second truncation
    // moves backwards relative to it.
    let prompt_at = format!("{}.950Z", &now[..19]);
    let initial = json!({
        "home": dir.0.display().to_string(),
        "pasted": [],
        "keys": [],
        "focused": [],
        "sessions": [{
            "session_id": "session:api",
            "label": "api",
            "windows": [{
                "window_id": "window:1",
                "label": "builder",
                "blocks": [{
                    "block_id": "block:builder-2",
                    "label": "builder",
                    "cwd": dir.0.display().to_string(),
                    "process": "claude",
                    "records": [
                        { "state": "working", "app": "claude-code", "updated_at": &prompt_at },
                        { "id": "sub1", "state": "blocked", "kind": "permission", "app": "claude-code", "msg": "Run subagent ls?", "updated_at": &prompt_at }
                    ]
                }]
            }]
        }]
    });
    std::fs::write(&world, serde_json::to_string(&initial).unwrap()).unwrap();
    let fake_rex = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");

    // 1. A delayed `send-key enter` must not re-stamp the blocked subagent prompt.
    let out = std::process::Command::new(&fake_rex).args(["send-key", "-s", "session:api", "-b", "block:builder-2", "enter"]).env("WH_WORLD", &world).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let after_enter: Value = serde_json::from_str(&std::fs::read_to_string(&world).unwrap()).unwrap();
    let recs = after_enter["sessions"][0]["windows"][0]["blocks"][0]["records"].as_array().unwrap();
    let sub1 = recs.iter().find(|r| r["id"] == "sub1").unwrap();
    assert_eq!(sub1["updated_at"].as_str(), Some(prompt_at.as_str()), "send-key enter must not re-stamp a blocked subagent prompt");

    // 2. Answering with `1` must stamp an `updated_at` with millisecond precision
    //    not earlier than a prompt created earlier in the same second.
    let exact_now = crate::time::now_ms();
    let mut w2 = initial.clone();
    w2["sessions"][0]["windows"][0]["blocks"][0]["records"][1]["updated_at"] = json!(exact_now);
    std::fs::write(&world, serde_json::to_string(&w2).unwrap()).unwrap();
    let out = std::process::Command::new(&fake_rex).args(["send-key", "-s", "session:api", "-b", "block:builder-2", "1"]).env("WH_WORLD", &world).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let after_one: Value = serde_json::from_str(&std::fs::read_to_string(&world).unwrap()).unwrap();
    let sub1_after = after_one["sessions"][0]["windows"][0]["blocks"][0]["records"].as_array().unwrap().iter().find(|r| r["id"] == "sub1").unwrap();
    assert_eq!(sub1_after["state"], "idle");
    let stamped = sub1_after["updated_at"].as_str().unwrap();
    let t_before = crate::time::parse(&exact_now).unwrap();
    let t_after = crate::time::parse(stamped).unwrap();
    assert!(t_after >= t_before, "send-key 1 stamped {stamped} earlier than {exact_now} (causes Rex follower to drop idle event)");
}
