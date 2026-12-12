//! The worker end to end (docs/fleet-v2.md §14.2, M1-C): the real `wh`
//! binary as the wrapper, in panes `scripts/fake-rex` really runs
//! (`exec_argv`), calling the worker's real local endpoint on a socket of
//! the test's own, with the hub's real Rex follower keeping the mirror the
//! worker reads. A stand-in control plane (`Admit`, and commands applied
//! directly) plays M1-B's and M1-D's parts.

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

/// A stand-in for the control plane's admission (M1-B's `started_embedded`).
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
    _dir: crate::hub::TestDir,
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
                kill9(pid as u32);
            }
        }
    }
}

fn kill9(pid: u32) {
    let _ = std::process::Command::new("kill").arg("-9").arg(pid.to_string()).status();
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
    /// its registration while the socket is down (§8.3 step 2).
    async fn unserved(tag: &str, world: Value, tune: impl FnOnce(&mut Settings)) -> Harness {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-w{tag}-{}", random_id().short())));
        std::fs::create_dir_all(&dir.0).unwrap();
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
        let h = Harness { _dir: dir, _env: env, work, world: World(world_path), shared, w, admit, control: ControlId(random_id()), seq: Mutex::new(0), tasks };
        h.until("the follower reads fake-rex", || h.w.observe.coverage() == crate::mirror::Coverage::Complete).await;
        let _ = h.w.rex.refresh().await;
        h
    }

    fn serve(&mut self) {
        let listener = tokio::net::UnixListener::bind(&self.w.settings.socket).unwrap();
        let app = super::local::router(self.w.clone());
        self.tasks.push(tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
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

    async fn apply(&self, body: Command) {
        let c = self.cmd(body);
        self.w.apply(self.control, &c).await.unwrap();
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
        self.apply(Command::Prepare(Prepare { offer, attempt: a, source: None, inputs: vec![], lease_ms: 120_000 })).await;
        self.apply(Command::Bind(Bind { attempt: a, binding, generation: 1, spawn: 1, correlation, session_label: "wheelhouse".into(), label: label.into(), place: Place::Tab }))
            .await;
        Started { a, binding, correlation }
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
        };
        self.apply(Command::Activate(Activate { attempt: s.a, activation, binding: s.binding, generation: 1, intent_revision: 3, ttl_ms, launch })).await;
        activation
    }
}

struct Started {
    a: AttemptRef,
    binding: BindingId,
    correlation: CorrelationId,
}

/// The agent the tests start: it writes what it got, then waits.
fn agent(out: &Path) -> Vec<String> {
    let script = format!("echo \"run=$TEST_RUN_ID pwd=$(pwd) path=$PATH hc=${{HC_TERMINAL_ID:-none}}\" >> {}; exec sleep 30", out.display());
    vec!["/bin/sh".into(), "-c".into(), script]
}

/// The whole path, end to end (§8.3, B2, N4): the pane runs the real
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
    // B5: the pane carries the wrapper's record, owned by the wrapper.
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
    // N4: the wrapper isn't an agent, so nothing adopts its pane.
    {
        let core = h.shared.lock();
        let p = &core.mirror.panes[&block];
        assert!(!p.is_agent() && p.app().is_none(), "{:?}", p.app());
        assert_eq!(p.pid, Some(reg.pid), "the mirror keeps the wrapper's pid (N5)");
    }
    // The wrapper may register before the create's reply is in: either order (§8.3 step 2).
    h.until("both are said", || h.kinds(s.a).len() == 4).await;
    let mut kinds = h.kinds(s.a);
    kinds[2..].sort();
    assert_eq!(kinds, ["reserved", "prepared", "bound", "registered"]);
    let events = h.events(s.a);
    let bound = &events.iter().find(|e| e["type"] == "bound").unwrap()["binding"];
    assert_eq!((bound["block"].as_str(), bound["label"].as_str(), bound["state"].as_str()), (Some(block.as_str()), Some("D-7"), Some("pending")));
    assert_eq!(bound["instance"], "host-m1c", "the binding names Rex's host_id (B5)");
    assert!(h.w.partition.contains(&block));

    let out = h.work.join("agent.out");
    let activation = h.activate(&s, &agent(&out).iter().map(String::as_str).collect::<Vec<_>>(), 60_000).await;
    h.until("the agent runs", || out.is_file()).await;
    let line = std::fs::read_to_string(&out).unwrap();
    assert!(line.contains(&format!("run={}", s.a.run.hex())), "{line}");
    assert!(line.contains(&format!("pwd={}", h.work.canonicalize().unwrap().display())) || line.contains(&format!("pwd={}", h.work.display())), "{line}");
    assert!(line.contains("path=/usr/bin:/bin:/usr/sbin:/sbin"), "the worker's PATH (S6): {line}");
    assert!(line.contains("hc=none"), "the Launch's unset: {line}");
    // B2: admitted once, before the exec, for this binding and activation.
    let calls = h.admit.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!((calls[0].binding, calls[0].activation, calls[0].block.as_str()), (s.binding, activation, block.as_str()));
    let l = h.launch(s.binding);
    assert!(matches!(l.activation.as_ref().and_then(|a| a.exec.clone()), Some(ExecReport::Started)));
    // N4: the record was cleared before the exec; the pane runs the agent, same pid.
    let cleared = |b: &Value| !b["records"].as_array().unwrap().iter().any(|r| r["id"] == "wh");
    h.until("the pane runs the agent, its wrapper's record gone", || h.world.block(&block).is_some_and(|b| b["process"] == "sleep" && cleared(&b))).await;
    let b = h.world.block(&block).unwrap();
    assert_eq!(b["pid"].as_u64(), Some(u64::from(reg.pid)), "execvp keeps the pid");
    // The worker sent nothing for the exec: A11 is the control plane's commit (B2).
    assert_eq!(h.kinds(s.a).len(), 4);
    // `/exec` again: 200, admitted already, no second admission (N1).
    let again = h.w.exec(&super::local::ExecBody { correlation: s.correlation, ok: true, why: None }).await.unwrap();
    assert_eq!(again.status(), 200);
    assert_eq!(h.admit.calls.lock().unwrap().len(), 1);
}

/// N1: a 5xx from admission sends the wrapper back to `/activate` for the
/// same Launch, then `/exec` again; the agent runs once.
#[tokio::test]
async fn a_failed_admission_sends_the_wrapper_back_for_the_same_launch() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("n1", json!({}), |_| {}).await;
    h.admit.answers.lock().unwrap().extend([Admission::Unavailable("the database is locked".into()), Admission::Unavailable("again".into())]);
    let s = h.start("D-8").await;
    h.registered(&s).await;
    let out = h.work.join("agent.out");
    h.activate(&s, &agent(&out).iter().map(String::as_str).collect::<Vec<_>>(), 60_000).await;
    h.until("the agent runs", || out.is_file()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(h.admit.calls.lock().unwrap().len(), 3, "two refusals, then the admission");
    assert_eq!(std::fs::read_to_string(&out).unwrap().lines().count(), 1, "the agent ran once");
    let calls = h.admit.calls.lock().unwrap().clone();
    assert!(calls.windows(2).all(|w| w[0] == w[1]), "the same launch each time");
}

/// T03: the create's reply is lost (`drop_create_reply`): Unknown, never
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
    h.activate(&s, &agent(&out).iter().map(String::as_str).collect::<Vec<_>>(), 60_000).await;
    h.until("the agent runs", || out.is_file()).await;
}

/// B5: a lost create reply whose pane carries no wrapper record (here,
/// fake-rex runs no argv) stays Unknown through the sweeps: no event ends
/// it until its wrapper registers or a full reconciliation proves absence.
#[tokio::test]
async fn with_no_wrapper_record_a_lost_create_stays_unknown() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("b5", json!({ "drop_create_reply": true, "exec_argv": false }), |_| {}).await;
    let s = h.start("D-10").await;
    for _ in 0..5 {
        h.w.sweep(Pass::Tick).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(h.kinds(s.a), ["reserved", "prepared", "create_uncertain"]);
    assert!(matches!(h.launch(s.binding).create, CreateOutcome::Unknown { .. }));
    assert!(h.launch(s.binding).void.is_none());
}

/// V4: a wrapper that never registers (fake-rex runs Claude's stand-in,
/// not the wrapper) is fenced past `register_deadline`, its pane closed
/// with proof, and `WrapperGone {wrapper_timeout}` sent.
#[tokio::test]
async fn a_wrapper_that_never_registers_is_fenced_and_closed() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Harness::new("v4", json!({ "exec_argv": false }), |s| s.register_deadline = Duration::from_secs(2)).await;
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

/// B4: a wrapper killed after registering ends Starting through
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
    kill9(reg.pid);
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

/// B4, B5: a Rex restore that leaves a shell where the wrapper was, with a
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
    kill9(reg.pid);
    h.until("the pane shows a shell", || h.world.block(&reg.block).is_some_and(|b| b["process"] == "zsh")).await;
    h.world.edit(|w| {
        w["instance_id"] = json!("rex-boot-2");
        for s in w["sessions"].as_array_mut().unwrap() {
            for win in s["windows"].as_array_mut().unwrap() {
                for b in win["blocks"].as_array_mut().unwrap() {
                    b["pid"] = json!(99_999);
                }
            }
        }
        w["restarts"] = json!(1);
    });
    let changed = h.w.rex.refresh().await.unwrap();
    assert_eq!(changed.map(|b| b.boot), Some("rex-boot-1".into()), "the adapter sees the new instance_id");
    h.until("the follower reads Rex again", || h.w.observe.coverage() == crate::mirror::Coverage::Complete && h.w.observe.connected()).await;
    h.until("the shell's pid shows", || matches!(h.w.observe.pane(&reg.block), Seen::Here(p) if p.pid == Some(99_999))).await;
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
/// {activation_expired}` sent. A consumed one is never closed so (N5).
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
        launch: Launch { argv: vec!["/bin/true".into()], env: BTreeMap::new(), unset: vec![], cwd: "/".into(), then_deliver: None, token: false },
    };
    h.w.tx(|t| t.put_activation(h.control, &act, h.w.boot, h.w.mono_ms())).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let r = h.w.try_activate(s.correlation).await.unwrap().unwrap();
    assert_eq!(r.status(), 410);
    h.w.sweep(Pass::Tick).await;
    assert_eq!(h.launch(s.binding).void.map(|v| v.reason), Some(ReasonCode::ActivationExpired));
    assert_eq!(h.kinds(s.a).last().map(String::as_str), Some("wrapper_gone"));
}

/// §8.3 step 2: a second wrapper with the same correlation gets 409
/// `duplicate_wrapper`; the same wrapper registering again gets its wait;
/// one from a replaced spawn gets 410 `gone` (V6).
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
    let h = Harness::new("nc", json!({ "exec_argv": false }), |_| {}).await;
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
    assert_eq!(caps.runtimes[0].instance, "host-m1c", "RuntimeCap::instance is host_id (B5)");
    assert_eq!(caps.runtimes[0].boot, "rex-boot-1", "RuntimeCap::boot is instance_id (B5)");
    assert_eq!(caps.runtimes[0].create_idempotency, crate::execution::worker::CreateIdempotency::None, "the Cli backend has no key (§8.4)");
}

/// A Cancel fences first (S4): a later Offer is declined, and an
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

/// N1: the control plane refuses the exec (the pen is gone): 409 to the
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
        h.activate(&s, &agent(&out).iter().map(String::as_str).collect::<Vec<_>>(), 60_000).await;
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

/// N10: the agent's exec fails after its admission: the wrapper says so,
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

/// §8.6 at boot: a new worker on the same journal votes the old boot's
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
    assert!(w2.partition.contains(&reg.block), "the partition is rebuilt (N8)");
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
    let launch = Launch { argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()], env: BTreeMap::new(), unset: vec![], cwd: "/".into(), then_deliver: None, token: false };
    let act = Activate { attempt: s.a, activation: ActivationId(random_id()), binding: s.binding, generation: 1, intent_revision: 3, ttl_ms: 60_000, launch };
    w2.tx(|t| t.put_activation(h.control, &act, w2.boot, w2.mono_ms() + 60_000)).unwrap();
    let first = w2.try_activate(s.correlation).await.unwrap().unwrap();
    let w3 = Worker::open(&dir, h.w.settings.clone(), Arc::new(MirrorObserve(h.shared.clone())), super::rex::RexAdapter::open(super::rex::RexSetting::Cli)).unwrap();
    let second = w3.try_activate(s.correlation).await.unwrap().unwrap();
    let body = |r: axum::response::Response| async { axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap() };
    assert_eq!(body(first).await, body(second).await, "the same Launch after a restart");
}

/// The link (§10.5): commands applied once in `cmd_seq` order and acked,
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
                    tuning: Tuning { max_wait_ms: 50, ..Tuning::default() },
                    acks: vec![],
                    resume: vec![],
                    signature: None,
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
                Ok(ExchangeResponse { header, acks, commands: pending, need: vec![], snapshot_wanted: false })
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
        body: Command::Settle(Settle { attempt: a, outcome: crate::execution::codes::Outcome::Exited, reason: ReasonCode::PaneClosed }),
    };
    let link = Arc::new(FakeLink { control: h.control, commands: Mutex::new(vec![offer, settle]), seen: Mutex::new(vec![]) });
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
    assert_eq!(r.state, crate::execution::journal::ReservationState::Released, "Settle frees it (B1)");
    assert!(matches!(seen[0].header.principal, Principal::Worker { worker, .. } if worker == h.w.worker));
}

/// §8.5: deliveries. A stale generation is refused at once; at Ready the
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
    h.activate(&s, &agent(&out).iter().map(String::as_str).collect::<Vec<_>>(), 60_000).await;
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

// ---- §8.6, row by row ---------------------------------------------------------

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
    Facts { pane, record, complete, wrapper: "wh".into(), boot, now_mono: 1_000, register_late: false, settled: false }
}

/// §8.6's table, each row at boot (a full pass), with this boot's activations.
#[test]
fn recovery_judges_every_row_of_section_8_6() {
    let boot_of = |l: &super::journal::Launch| l.activation.as_ref().map_or(BootId(random_id()), |a| a.boot);
    // Each row is judged at boot and on a changed instance_id alike (B4, B5).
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
    assert_eq!(j(&l, Seen::Unknown, None, false), Step::Uncertain, "partial coverage: unknown (B5)");
    let l = launch(CreateOutcome::Unknown { why: "lost".into() }, None, None);
    assert_eq!(j(&l, Seen::Unknown, Some(wrapper()), true), Step::Created(wrapper()));
    // created, not registered
    let l = launch(created(), None, None);
    assert_eq!(j(&l, Seen::Here(wrapper()), None, true), Step::Keep(Some(Evidence::Live)), "the wrapper's there: it registers");
    assert_eq!(j(&l, Seen::Here(shell()), None, true), Step::WrapperGone { reason: ReasonCode::WrapperTimeout, close: true }, "a shell (V4)");
    assert_eq!(j(&l, Seen::Gone, None, true), Step::WrapperGone { reason: ReasonCode::WrapperGone, close: false }, "its pane gone: A12");
    let late = Facts { register_late: true, ..facts(Seen::Here(wrapper()), None, true, BootId(random_id())) };
    assert_eq!(judge(&l, &late, Pass::Tick), Step::WrapperGone { reason: ReasonCode::WrapperTimeout, close: true }, "past register_deadline (V4)");
    // registered, not activated
    let l = launch(created(), Some(48_213), None);
    assert_eq!(j(&l, Seen::Here(wrapper()), None, true), Step::Keep(Some(Evidence::Live)), "foreground wh with its pid");
    assert_eq!(j(&l, Seen::Here(shell()), None, true), Step::WrapperGone { reason: ReasonCode::WrapperGone, close: true }, "a shell (B4)");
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
    assert_ne!(judge(&other_boot, &f, Pass::Boot), Step::WrapperGone { reason: ReasonCode::ActivationExpired, close: true }, "never a consumed one (N5)");
    // activation consumed, exec admitting, Starting or Unknown
    let agent = pane("claude", 48_213, false);
    let l = launch(created(), Some(48_213), Some((true, Some(ExecReport::Admitting), 1_000_000)));
    assert_eq!(j(&l, Seen::Here(wrapper()), None, true), Step::Readmit, "the wrapper alive: admission again (N1, V3)");
    assert_eq!(j(&l, Seen::Here(agent.clone()), None, true), Step::Readmit, "or its agent");
    assert_eq!(j(&l, Seen::Here(shell()), None, true), Step::NotAdmitted { close: true }, "the wrapper gone: NotAdmitted");
    assert_eq!(j(&l, Seen::Gone, None, true), Step::NotAdmitted { close: false });
    // activation consumed, exec started
    let l = launch(created(), Some(48_213), Some((true, Some(ExecReport::Started), 1_000_000)));
    assert_eq!(j(&l, Seen::Here(agent), None, true), Step::Keep(Some(Evidence::Live)), "Continue");
    assert_eq!(j(&l, Seen::Here(shell()), None, true), Step::Keep(Some(Evidence::Live)), "the tracker's grace ends it (B1): the worker does nothing");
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
    assert_eq!(judge(&l, &f, Pass::Tick), Step::Keep(None));
    assert_eq!(judge(&l, &Facts { settled: true, ..f.clone() }, Pass::Tick), Step::WrapperGone { reason: ReasonCode::WrapperGone, close: true });
    assert_eq!(judge(&l, &f, Pass::RexRestart), Step::WrapperGone { reason: ReasonCode::WrapperGone, close: true });
    let fresh = launch(created(), None, None);
    assert_eq!(judge(&fresh, &f, Pass::Tick), Step::Keep(None), "a login shell before the wrapper starts");
    let unseen = Facts { settled: true, ..facts(Seen::Gone, None, true, BootId(random_id())) };
    assert_eq!(judge(&fresh, &unseen, Pass::Tick), Step::Keep(Some(Evidence::Doubt)), "a new pane the mirror hasn't shown: its deadline decides");
    let intent = launch(CreateOutcome::Pending, None, None);
    assert_eq!(judge(&intent, &facts(Seen::Unknown, None, true, BootId(random_id())), Pass::Tick), Step::Keep(None), "absence is proved only by a full pass");
}

/// B5, N4: the wrapper's bytes are the ones captured from Rex 1.0.1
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
    let out = std::process::Command::new(&fake)
        .env("WH_WORLD", &world.0)
        .args(["new", "wheelhouse", "-c", "/", "--window", "osc", "--json", "--", "/bin/sh", "-c", &format!("cat {}; exec sleep 5", bytes.display())])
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
        kill9(pid as u32);
    }
}

/// §8.6 step 2: with Rex never read in full, the boot's reconciliation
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
    assert!(matches!(w.read(|t| t.launch(b, 1)).unwrap().unwrap().create, CreateOutcome::Unknown { .. }), "after it: Unknown (B5)");
    let ev = w.journal(|j| j.unacked(control)).unwrap();
    assert!(ev.iter().any(|e| e.bytes.contains("\"create_uncertain\"")));
}
