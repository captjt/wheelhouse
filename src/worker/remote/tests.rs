//! Two hubs on stand-ins, in process (M2): a
//! control plane ("the Studio", A) serving `/worker/v1` on loopback HTTP,
//! and a worker ("mbp", B) on its own fake-rex world whose only link is
//! remote. B enrolls with A's invite; a run pinned to B goes Running with a
//! stand-in agent and ends; a cancel follows the same path; A, then B,
//! restart mid-run with no second create; B is drained, then revoked.

use super::*;
use crate::control::dispatch::tests::{World, wh_bin};
use crate::control::store as cs;
use crate::execution::ids::RunId;
use crate::execution::state::{AttemptPhase, RunStatus};
use crate::hub::{Shared, TestDir};
use rusqlite::OptionalExtension;
use std::path::{Path, PathBuf};

/// A loopback TCP proxy in front of the control plane: what a restart cuts
/// (every connection through it), and where T08's faults go in.
pub(crate) struct Proxy {
    pub port: u16,
    upstream: Arc<std::sync::atomic::AtomicU16>,
    conns: Arc<Mutex<tokio::task::JoinSet<()>>>,
    /// Hold each connection's bytes from the control plane this long (a slow link).
    pub delay: Arc<Mutex<Option<Duration>>>,
    accept: tokio::task::JoinHandle<()>,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.accept.abort();
        lock(&self.conns).abort_all();
    }
}

impl Proxy {
    pub(crate) async fn start(upstream: u16) -> Proxy {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let up = Arc::new(std::sync::atomic::AtomicU16::new(upstream));
        let conns: Arc<Mutex<tokio::task::JoinSet<()>>> = Arc::default();
        let delay: Arc<Mutex<Option<Duration>>> = Arc::default();
        let (u, c, d) = (up.clone(), conns.clone(), delay.clone());
        let accept = tokio::spawn(async move {
            loop {
                let Ok((mut inbound, _)) = listener.accept().await else { return };
                let port = u.load(std::sync::atomic::Ordering::SeqCst);
                let d = d.clone();
                lock(&c).spawn(async move {
                    let Ok(mut out) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await else { return };
                    let pause = *lock(&d);
                    if let Some(p) = pause {
                        // A slow client: the control plane's answer reaches it late.
                        let (mut ri, mut wi) = inbound.split();
                        let (mut ro, mut wo) = out.split();
                        let up = tokio::io::copy(&mut ri, &mut wo);
                        let down = async {
                            let mut buf = vec![0u8; 64 << 10];
                            loop {
                                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                                let n = ro.read(&mut buf).await?;
                                if n == 0 {
                                    return Ok::<_, std::io::Error>(());
                                }
                                tokio::time::sleep(p).await;
                                wi.write_all(&buf[..n]).await?;
                            }
                        };
                        let _ = tokio::join!(up, down);
                    } else {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut out).await;
                    }
                });
            }
        });
        Proxy { port, upstream: up, conns, delay, accept }
    }

    /// Cut every connection through it now.
    pub(crate) fn cut(&self) {
        lock(&self.conns).abort_all();
    }

    pub(crate) fn point(&self, upstream: u16) {
        self.upstream.store(upstream, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The control plane: a file-backed hub (it restarts), its routes on a
/// loopback port behind a proxy, and its dispatcher.
pub(crate) struct Plane {
    pub dir: PathBuf,
    pub shared: Shared,
    pub port: u16,
    pub proxy: Proxy,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Plane {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

pub(crate) fn plane_core(dir: &Path) -> crate::hub::Core {
    let store = crate::store::Store::open(&dir.join("wheelhouse.db")).unwrap();
    let s = crate::identity::Settings { node: Some("studio".into()), prefix: Some("S".into()) };
    let id = crate::identity::resolve(&s, &store.fleet_recorded().unwrap()).unwrap();
    crate::hub::Core::new_as(store, crate::record::Keyring::open(&dir.join("keys")).unwrap(), "you", id).unwrap()
}

impl Plane {
    pub(crate) async fn start(dir: &Path) -> Plane {
        let (shared, port, tasks) = Self::serve(dir).await;
        let proxy = Proxy::start(port).await;
        Plane { dir: dir.to_path_buf(), shared, port, proxy, tasks }
    }

    async fn serve(dir: &Path) -> (Shared, u16, Vec<tokio::task::JoinHandle<()>>) {
        let shared = Shared::new(plane_core(dir));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = crate::server::router(shared.clone());
        let tasks = vec![
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            }),
            tokio::spawn(crate::control::dispatch::run(shared.clone())),
        ];
        (shared, port, tasks)
    }

    /// Stop it, every connection to it cut, and start it again on the same
    /// store and keys, at the same address.
    pub(crate) async fn restart(mut self) -> Plane {
        for t in self.tasks.drain(..) {
            t.abort();
            let _ = t.await;
        }
        self.proxy.cut();
        let (shared, port, tasks) = Self::serve(&self.dir).await;
        self.proxy.point(port);
        self.shared = shared;
        self.port = port;
        self.tasks = tasks;
        self
    }

    pub(crate) fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.proxy.port)
    }

    pub(crate) fn invite(&self, label: &str) -> String {
        let req: crate::control::enroll::InviteRequest = serde_json::from_value(json!({ "label": label, "grant": { "roles": ["agent"], "max_slots": 4 } })).unwrap();
        crate::control::enroll::invite(&self.shared, req).unwrap().code
    }

    /// `POST /api/v1/runs`, pinned to `worker`, in `folder`.
    pub(crate) fn submit(&self, worker: WorkerId, folder: &Path, prompt: &str) -> RunId {
        self.submit_app(worker, folder, "claude-code", prompt)
    }

    /// `POST /api/v1/runs`, pinned to `worker`, in `folder`, for `app`.
    pub(crate) fn submit_app(&self, worker: WorkerId, folder: &Path, app: &str, prompt: &str) -> RunId {
        let spec = json!({
            "v": 1, "target": { "kind": "new_docket" }, "role": { "kind": "agent" }, "agent": { "app": app },
            "prompt": { "text": prompt }, "workspace": { "kind": "folder", "path": folder }, "placement": { "mode": "pin", "worker": worker },
        });
        let req: crate::execution::spec::RunRequest = serde_json::from_value(json!({ "v": 1, "request_id": cs::new_id(), "spec": spec })).unwrap();
        let acc = crate::control::dispatch::submit(
            &self.shared,
            &crate::control::dispatch::Submitter::Owner,
            req,
            crate::control::dispatch::Origin::Api,
            crate::control::dispatch::PolicyInput::start(),
        )
        .unwrap();
        acc.run
    }

    pub(crate) fn run(&self, run: RunId) -> cs::RunRow {
        cs::run(self.shared.lock().store.conn(), run).unwrap().unwrap()
    }

    pub(crate) fn attempt(&self, run: RunId, n: u32) -> cs::AttemptRow {
        cs::attempt(self.shared.lock().store.conn(), AttemptRef { run, n }).unwrap().unwrap()
    }

    pub(crate) fn worker_row(&self, w: WorkerId) -> (String, i64, Option<String>, i64) {
        self.shared
            .lock()
            .store
            .conn()
            .query_row("SELECT state, enrollment, session_id, connection FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
    }

    #[allow(clippy::result_large_err)]
    pub(crate) fn command(&self, w: WorkerId, action: &str, reason: &str) -> std::result::Result<Value, ApiError> {
        let enrollment = self.worker_row(w).1;
        let cmd: crate::control::enroll::WorkerCommand =
            serde_json::from_value(json!({ "command_id": cs::new_id(), "action": action, "expected_enrollment": enrollment, "reason": reason })).unwrap();
        crate::control::enroll::command(&self.shared, &w.hex(), &cmd).map(|v| serde_json::from_str(&v).unwrap())
    }
}

/// The worker's Mac: its hub (whose follower keeps the mirror the worker
/// reads), a fake-rex world whose panes really run their argv, and the
/// worker, restartable on its own journal. Its only link is remote.
pub(crate) struct Mac {
    pub dir: TestDir,
    _env: crate::settings::EnvGuard,
    pub work: PathBuf,
    pub world: World,
    pub hub: Shared,
    pub w: Worker,
    hub_tasks: Vec<tokio::task::JoinHandle<()>>,
    worker_tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Mac {
    fn drop(&mut self) {
        for t in self.worker_tasks.iter().chain(&self.hub_tasks) {
            t.abort();
        }
        for b in self.world.blocks(None) {
            if let Some(pid) = b["pid"].as_u64() {
                crate::control::dispatch::tests::kill_pane_pid(pid, &self.dir.0);
            }
        }
    }
}

impl Mac {
    pub(crate) async fn new(tag: &str) -> Mac {
        let dir = TestDir(std::env::temp_dir().join(format!("wh-m2a-{tag}-{}", cs::new_id().short())));
        let work = dir.0.join("work");
        let bin = dir.0.join("bin");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let sleep_bin = bin.join("sleep");
        std::os::unix::fs::symlink("/bin/sleep", &sleep_bin).unwrap();
        let agent = bin.join("claude");
        std::fs::write(
            &agent,
            format!("#!/bin/sh\n{{ pwd; for a in \"$@\"; do printf '%s\\n' \"$a\"; done; }} > '{}'\nexec '{}' 600\n", dir.0.join("ran").display(), sleep_bin.display()),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&agent, bin.join("codex")).unwrap();
        std::os::unix::fs::symlink(&agent, bin.join("agy")).unwrap();
        let world_path = dir.0.join("world.json");
        std::fs::write(&world_path, json!({ "sessions": [], "exec_argv": true, "host_id": "host-mbp", "instance_id": "rex-boot-1", "home": dir.0 }).to_string()).unwrap();
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");
        let env = crate::settings::EnvGuard::set(&[("WH_REX", Some(&fake)), ("WH_WORLD", Some(&world_path))]);
        let hub = Shared::new(crate::hub::test_core());
        let hub_tasks = vec![tokio::spawn(crate::runtime::rex::follow(hub.clone()))];
        let w = Self::open_worker(&dir.0, &hub);
        let mut m = Mac { dir, _env: env, work, world: World(world_path), hub, w, hub_tasks, worker_tasks: Vec::new() };
        m.until("the follower reads fake-rex", || m.w.observe.coverage() == crate::mirror::Coverage::Complete).await;
        m.start_worker().await;
        m
    }

    fn open_worker(dir: &Path, hub: &Shared) -> Worker {
        let mut settings = super::super::Settings::new(wh_bin(), dir.join("w.sock"));
        settings.path = Some(format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", dir.join("bin").display()));
        settings.gone_grace = Duration::from_millis(600);
        settings.tick = Duration::from_millis(200);
        Worker::open(
            &dir.join("worker"),
            settings,
            Arc::new(super::super::observe::MirrorObserve(hub.clone())),
            super::super::rex::RexAdapter::open(super::super::rex::RexSetting::Cli),
        )
        .unwrap()
    }

    async fn start_worker(&mut self) {
        let sock = self.dir.0.join("w.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        // As `serve` mounts it: the agents' `/agent/v1/*` through the worker,
        // each request knowing its peer's process.
        let app =
            super::super::local::with_agents(super::super::local::router(self.w.clone()), self.w.clone(), Some(self.hub.clone())).layer(axum::Extension(crate::peer::OnSocket));
        self.worker_tasks.push(tokio::spawn(async move {
            let _ = super::super::local::serve(listener, app).await;
        }));
        let _ = self.w.rex.refresh().await;
        let w = self.w.clone();
        self.worker_tasks.push(tokio::spawn(async move { w.run().await }));
        let w = self.w.clone();
        self.worker_tasks.push(tokio::spawn(run(w)));
    }

    /// The worker stops (its links, sweep and endpoint) and starts again on
    /// its journal: a new boot. The agents in its panes go on.
    pub(crate) async fn restart_worker(&mut self) {
        for t in self.worker_tasks.drain(..) {
            t.abort();
            let _ = t.await;
        }
        self.w = Self::open_worker(&self.dir.0, &self.hub);
        self.start_worker().await;
    }

    pub(crate) async fn until(&self, what: &str, mut f: impl FnMut() -> bool) {
        for _ in 0..600 {
            if f() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("timed out waiting until {what}; world: {}", self.world.read());
    }

    pub(crate) fn ran(&self) -> Option<Vec<String>> {
        std::fs::read_to_string(self.dir.0.join("ran")).ok().map(|s| s.lines().map(str::to_string).collect())
    }

    /// The agent's process in the pane `block` ends, as when you quit it.
    pub(crate) fn quit(&self, block: &str) {
        let pid = self.world.blocks(None).into_iter().find(|b| b["block_id"] == block).and_then(|b| b["pid"].as_u64()).expect("the pane runs a process");
        assert!(pid <= 99_999, "a real process");
        crate::control::dispatch::tests::kill_pane_pid(pid, &self.dir.0);
    }
}

/// A Studio and an enrolled mbp, linked.
pub(crate) async fn pair(tag: &str) -> (TestDir, Plane, Mac, Pin) {
    let dir = TestDir(std::env::temp_dir().join(format!("wh-m2a-cp-{tag}-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let a = Plane::start(&dir.0).await;
    let b = Mac::new(tag).await;
    let code = a.invite("mbp");
    let pin = b.w.enroll(&a.url(), &code, Some("mbp"), None).await.unwrap();
    b.until("mbp registers with the Studio", || a.worker_row(pin.worker).2.is_some()).await;
    (dir, a, b, pin)
}

pub(crate) async fn until_phase(b: &Mac, a: &Plane, run: RunId, n: u32, phase: AttemptPhase) {
    // 90 s: a remote run reaches a phase in about a second alone, but a
    // full parallel `cargo test` (two hubs per test, 1,700+ tests) can
    // stretch it past 30 s. Only a hang should fail here.
    for _ in 0..1800 {
        if cs::attempt(a.shared.lock().store.conn(), AttemptRef { run, n }).unwrap().is_some_and(|x| x.phase == phase) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let core = a.shared.lock();
    let c = core.store.conn();
    let at = cs::attempt(c, AttemptRef { run, n }).unwrap();
    let mut st = c.prepare("SELECT cmd_seq, state, body FROM exec_outbox ORDER BY cmd_seq").unwrap();
    let out: Vec<(i64, String, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(|x| x.unwrap()).collect();
    let mut st = c.prepare("SELECT stream, seq, disposition, reason, bytes FROM exec_events ORDER BY received_at").unwrap();
    let ev: Vec<(String, i64, String, Option<String>, String)> =
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap().map(|x| x.unwrap()).collect();
    panic!(
        "timed out waiting until {run}.{n} is {phase:?}: it's {:?}\noutbox: {out:#?}\nevents: {ev:#?}\nworker: {}\nworld: {}",
        at.map(|a| (a.phase, a.reason)),
        b.w.status().unwrap(),
        b.world.read()
    );
}

pub(crate) fn entries(a: &Plane, docket: &str) -> Vec<crate::record::Entry> {
    crate::control::admit::tests::entries(&a.shared.lock(), docket)
}

/// The brief's two-hub proof, in process: mbp enrolls with the Studio; a
/// run pinned to mbp goes Offer → Reserved → Prepare → Prepared (its
/// folder) → Bind → Bound and Registered → Activate → Started → Running,
/// with the real wrapper and a stand-in agent; the claim is on the
/// Studio's record; quitting the agent ends the attempt through the
/// worker's receipt (A19); a cancel ends the next one through its stop
/// proof (A21).
#[tokio::test]
async fn a_pinned_run_goes_running_on_the_remote_worker_and_ends() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("e2e").await;
    let (state, enrollment, _, connection) = a.worker_row(pin.worker);
    assert_eq!((state.as_str(), enrollment, connection), ("active", 1, 1));
    assert_eq!(b.w.link(pin.control).state, "linked");
    // The run, pinned to mbp.
    let run = a.submit(pin.worker, &b.work, "Fix the flaky retry test");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    b.until("the agent ran", || b.ran().is_some_and(|r| r.len() == 3)).await;
    let ran = b.ran().unwrap();
    assert_eq!(std::fs::canonicalize(&ran[0]).unwrap(), std::fs::canonicalize(&b.work).unwrap(), "in its folder");
    assert_eq!(ran[1..], ["--", "Fix the flaky retry test"]);
    let r = a.run(run);
    assert_eq!(r.status, RunStatus::Running);
    let at = a.attempt(run, 1);
    assert_eq!((at.kind, at.worker_id), (crate::execution::transition::AttemptKind::Remote, Some(pin.worker)));
    let bound = cs::binding_of(a.shared.lock().store.conn(), at.attempt_ref()).unwrap().unwrap();
    assert_eq!(bound.state, crate::execution::binding::BindingState::Live);
    let block = bound.block.clone().unwrap();
    let e = entries(&a, &r.docket);
    let claims: Vec<_> = e.iter().filter(|x| x.kind == "claim").collect();
    assert_eq!(claims.len(), 1, "one claim");
    assert_eq!(claims[0].data["agent"]["host"], "worker:mbp", "never a Rex host's or this Mac's");
    assert_eq!(claims[0].data["agent"]["block"], block.as_str());
    assert_eq!(b.world.blocks(None).len(), 1, "one pane");
    // Quit the agent: the worker's receipt ends it (A19).
    b.quit(&block);
    until_phase(&b, &a, run, 1, AttemptPhase::Ended).await;
    let at = a.attempt(run, 1);
    assert_eq!(at.outcome, Some(crate::execution::codes::Outcome::Exited));
    assert!(at.receipt.is_some(), "the worker's receipt is kept");
    b.until("the run ended", || a.run(run).status == RunStatus::Ended).await;
    let e = entries(&a, &r.docket);
    assert_eq!(e.iter().filter(|x| x.kind == "release").count(), 1, "one release");
    assert_eq!(a.shared.lock().store.state(&r.docket).unwrap().unwrap().status, "done", "the last agent off it: done, as the tracker's rule");
    assert!(e.iter().any(|x| x.kind == "observed" && x.data["event"] == "ended" && x.data["outcome"] == "exited"));
    // A cancel follows the same path: Stopping, the pane closed, Stopped {process_gone} (A21).
    let run2 = a.submit(pin.worker, &b.work, "Second");
    until_phase(&b, &a, run2, 1, AttemptPhase::Running).await;
    let t = Instant::now();
    crate::control::dispatch::cancel(
        &a.shared,
        &crate::control::dispatch::Submitter::Owner,
        run2,
        crate::control::dispatch::Cancel { expected_revision: None, expected_attempt: None, pane: crate::control::dispatch::Pane::Close, reason: None, command: None },
    )
    .unwrap();
    until_phase(&b, &a, run2, 1, AttemptPhase::Ended).await;
    assert!(t.elapsed() < Duration::from_secs(10), "the cancel took {:?}", t.elapsed());
    assert_eq!(a.attempt(run2, 1).outcome, Some(crate::execution::codes::Outcome::Canceled));
    assert!(b.world.blocks(None).is_empty(), "its pane closed");
}

/// T07's reconnect with a new boot, and the brief's restarts: the Studio
/// restarts mid-run, then mbp's worker does. No second create; the
/// Welcome's verdict for the live attempt is `continue`; the attempt stays
/// Running; the connection rises with each register.
#[tokio::test]
async fn restarts_on_either_side_make_no_second_create() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, mut b, pin) = pair("restart").await;
    let run = a.submit(pin.worker, &b.work, "Go on");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let me = AttemptRef { run, n: 1 };
    // The Studio restarts.
    let before = a.worker_row(pin.worker).3;
    let a = a.restart().await;
    b.until("mbp registers again", || b.w.link(pin.control).connection as i64 > before || a.worker_row(pin.worker).3 > before).await;
    b.until("its verdict", || b.w.link(pin.control).resume.iter().any(|v| v.attempt == me)).await;
    assert_eq!(b.w.link(pin.control).resume.iter().find(|v| v.attempt == me).unwrap().verdict, wire::Verdict::Continue);
    assert_eq!(a.attempt(run, 1).phase, AttemptPhase::Running);
    // mbp's worker restarts: a new boot.
    let boot = b.w.boot;
    b.restart_worker().await;
    assert_ne!(b.w.boot, boot);
    b.until("the new boot registers", || crate::control::worker_api::boot_of(a.shared.lock().store.conn(), pin.worker).unwrap() == Some(b.w.boot)).await;
    b.until("its verdict", || b.w.link(pin.control).resume.iter().any(|v| v.attempt == me)).await;
    assert_eq!(b.w.link(pin.control).resume.iter().find(|v| v.attempt == me).unwrap().verdict, wire::Verdict::Continue);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(a.attempt(run, 1).phase, AttemptPhase::Running, "still running");
    assert_eq!(b.world.blocks(None).len(), 1, "no second pane");
    let launches = b.w.read(|t| t.launches()).unwrap();
    assert_eq!(launches.len(), 1, "one launch, ever");
    let creates: i64 = a.shared.lock().store.conn().query_row("SELECT count(*) FROM exec_outbox WHERE body LIKE '%\"type\":\"bind\"%'", [], |r| r.get(0)).unwrap();
    assert_eq!(creates, 1, "one Bind");
    // The agent still ends through its worker.
    let block = cs::binding_of(a.shared.lock().store.conn(), me).unwrap().unwrap().block.unwrap();
    b.quit(&block);
    until_phase(&b, &a, run, 1, AttemptPhase::Ended).await;
}

/// T07's drain and revoke during work: a drained worker keeps its running
/// attempt and takes no new one (the run waits `pinned_worker_draining`);
/// undrained, it takes it. Revoked, its live attempt goes Unknown (A22),
/// its link stops, and the Studio refuses its next request (401).
#[tokio::test]
async fn drain_and_revoke_during_work() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("drain").await;
    let run = a.submit(pin.worker, &b.work, "Keep going");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    a.command(pin.worker, "drain", "maintenance").unwrap();
    b.until("mbp hears it's drained", || b.w.link(pin.control).draining).await;
    let waiting = a.submit(pin.worker, &b.work, "Later");
    tokio::time::sleep(Duration::from_millis(800)).await;
    let w = a.run(waiting);
    assert_eq!((w.status, w.queue.as_ref().map(|q| q.code)), (RunStatus::Queued, Some(ReasonCode::PinnedWorkerDraining)));
    assert_eq!(a.attempt(run, 1).phase, AttemptPhase::Running, "the running one goes on");
    // A stale enrollment is refused.
    let cmd: crate::control::enroll::WorkerCommand = serde_json::from_value(json!({ "command_id": cs::new_id(), "action": "undrain", "expected_enrollment": 7 })).unwrap();
    assert_eq!(crate::control::enroll::command(&a.shared, &pin.worker.hex(), &cmd).unwrap_err().code, crate::execution::codes::ErrorCode::StaleRevision);
    a.command(pin.worker, "undrain", "").unwrap();
    until_phase(&b, &a, waiting, 1, AttemptPhase::Running).await;
    // Revoked: live attempts go Unknown, the link stops.
    a.command(pin.worker, "revoke", "lost the laptop").unwrap();
    assert_eq!(a.attempt(run, 1).phase, AttemptPhase::Unknown);
    assert_eq!(a.attempt(run, 1).reason, Some(ReasonCode::WorkerRevoked));
    b.until("mbp's link stops", || b.w.link(pin.control).state == "stopped").await;
    assert_eq!(a.worker_row(pin.worker).0, "revoked");
    // Its next request is 401.
    let link = RemoteLink::new(&b.w, pin.clone()).unwrap();
    let err = link.post("/worker/v1/register", b"{}".to_vec()).await.unwrap_err();
    assert_eq!(err.downcast_ref::<Refused>().map(|r| r.status), Some(401));
}

/// T08 on stand-ins: replies lost after their commit (the lost-ack
/// example: the worker resends, the control plane answers the same cursor)
/// and a slow link (each chunk of the control plane's answers held
/// 150 ms). The run still goes Running with one Bind, one claim and no
/// event taken twice; the cancel still reaches the worker and ends the
/// attempt within seconds (control first).
#[tokio::test]
async fn t08_lost_replies_and_a_slow_link_take_nothing_twice_and_cancel_stays_quick() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("t08").await;
    *lock(&a.proxy.delay) = Some(Duration::from_millis(150));
    a.proxy.cut();
    a.shared.lock().workers.faults().drop_replies = 3;
    let run = a.submit(pin.worker, &b.work, "Through a bad link");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    assert_eq!(a.shared.lock().workers.faults().drop_replies, 0, "every planned loss happened");
    let r = a.run(run);
    let core = a.shared.lock();
    let c = core.store.conn();
    let binds: i64 = c.query_row("SELECT count(*) FROM exec_outbox WHERE body LIKE '%\"type\":\"bind\"%'", [], |r| r.get(0)).unwrap();
    let refused: i64 = c.query_row("SELECT count(*) FROM exec_events WHERE disposition IN ('refused', 'conflict')", [], |r| r.get(0)).unwrap();
    drop(core);
    assert_eq!((binds, refused), (1, 0), "one create; nothing taken twice or refused");
    assert_eq!(entries(&a, &r.docket).iter().filter(|e| e.kind == "claim").count(), 1);
    let t = Instant::now();
    crate::control::dispatch::cancel(
        &a.shared,
        &crate::control::dispatch::Submitter::Owner,
        run,
        crate::control::dispatch::Cancel { expected_revision: None, expected_attempt: None, pane: crate::control::dispatch::Pane::Close, reason: None, command: None },
    )
    .unwrap();
    until_phase(&b, &a, run, 1, AttemptPhase::Ended).await;
    let took = t.elapsed();
    eprintln!("T08: cancel to ended through a slow link: {} ms", took.as_millis());
    assert!(took < Duration::from_secs(8), "the cancel took {took:?}");
    assert_eq!(a.attempt(run, 1).outcome, Some(crate::execution::codes::Outcome::Canceled));
}

/// T08's full outbox: while the worker's outbox for the Studio is
/// full, its offers are declined `disk_low` (visible in `wh worker
/// status`), and the run is requeued, then ends `not_started` after R4's
/// three requeues; control traffic still flows both ways (a Drain and its
/// `Drained`). Once it drains, runs go on.
#[tokio::test]
async fn t08_a_full_outbox_declines_offers_and_control_still_flows() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("full").await;
    OUTBOX_LIMIT_TEST.with(|l| *l.borrow_mut() = Some(0));
    let status = b.w.status().unwrap();
    assert_eq!(status["controls"][0]["outbox"]["full"], true, "visible backpressure: {status}");
    let run = a.submit(pin.worker, &b.work, "Not now");
    b.until("the run ends not_started", || a.run(run).status == RunStatus::Ended).await;
    let n = cs::attempts(a.shared.lock().store.conn(), run).unwrap();
    assert_eq!(n.len(), 4, "the first attempt and R4's three requeues");
    assert!(n.iter().all(|x| x.outcome == Some(crate::execution::codes::Outcome::NotStarted) && x.end_reason == Some(ReasonCode::DiskLow)));
    // Control still flows: a drain reaches it, and its Drained comes back.
    a.command(pin.worker, "drain", "check").unwrap();
    b.until("the Drained is admitted", || {
        a.shared.lock().store.conn().query_row("SELECT count(*) FROM exec_events WHERE bytes LIKE '%\"type\":\"drained\"%'", [], |r| r.get::<_, i64>(0)).unwrap() == 1
    })
    .await;
    a.command(pin.worker, "undrain", "").unwrap();
    OUTBOX_LIMIT_TEST.with(|l| *l.borrow_mut() = None);
    let run = a.submit(pin.worker, &b.work, "Now");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
}

/// T08's slow client: a request whose body doesn't come is cut off at the
/// request deadline (408, the connection closed), not held. Its headers
/// name an enrolled worker in the window: an unknown one's body is never
/// read at all.
#[tokio::test]
async fn t08_a_slow_client_is_disconnected() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = TestDir(std::env::temp_dir().join(format!("wh-m2a-slow-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let a = Plane::start(&dir.0).await;
    let code = a.invite("slow");
    let k = Key::from_seed("worker", &[8u8; 32]).unwrap();
    let e = crate::control::enroll::enroll(
        &a.shared,
        &crate::control::enroll::Enroll {
            v: 1,
            code,
            kind: crate::control::enroll::EnrollKind::Host,
            key: k.keyid(),
            pubkey: k.pubkey_base64(),
            label: "slow".into(),
            capabilities: None,
            prior: None,
        },
    )
    .unwrap();
    crate::control::worker_api::DEADLINE.with(|d| *d.borrow_mut() = Some(Duration::from_millis(400)));
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", a.port)).await.unwrap();
    // Signed for its whole body (checked before the body), then only
    // the body's first bytes come.
    let body = vec![b' '; 100_000];
    let signed = crate::control::worker_api::sign_request(&k, e.control, e.worker, e.enrollment, "POST", "/worker/v1/exchange", &body, crate::time::unix_ms());
    let mut head = "POST /worker/v1/exchange HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-type: application/json\r\ncontent-length: 100000\r\n".to_string();
    for (k, v) in signed {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n{\"header\":");
    s.write_all(head.as_bytes()).await.unwrap();
    let t = Instant::now();
    let mut buf = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut buf)).await;
    crate::control::worker_api::DEADLINE.with(|d| *d.borrow_mut() = None);
    assert!(read.is_ok(), "the connection was held past 5 s");
    assert!(String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 408"), "{}", String::from_utf8_lossy(&buf));
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
}

/// The worker's side of the `wire/` fixtures: pinned to the Studio's
/// control key (32 bytes of 7), its link takes the fixture's Welcome and
/// exchange replies as they are, and refuses each one with a byte changed,
/// a Welcome from another control plane, and a reply with no signature.
#[tokio::test]
async fn the_link_takes_the_fixtures_signed_replies_and_refuses_a_changed_byte() {
    use axum::routing::post;
    let load = |name: &str| -> Value {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1").join(name);
        serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
    };
    let rw = load("wire/register-welcome.json");
    let ex = load("wire/exchange.json");
    // What the stand-in serves: a Welcome, then an exchange reply's signature and bytes.
    type Served = (Vec<u8>, Option<String>, Vec<u8>);
    let served: Arc<Mutex<Served>> = Arc::default();
    let s1 = served.clone();
    let s2 = served.clone();
    let app = axum::Router::new()
        .route(
            "/worker/v1/register",
            post(move || {
                let s = s1.clone();
                async move {
                    let (body, sig, _) = lock(&s).clone();
                    let mut r = axum::response::IntoResponse::into_response((axum::http::StatusCode::OK, body));
                    if let Some(sig) = sig {
                        r.headers_mut().insert("x-wh-control-sig", sig.parse().unwrap());
                    }
                    r
                }
            }),
        )
        .route(
            "/worker/v1/exchange",
            post(move || {
                let s = s2.clone();
                async move {
                    let (_, sig, body) = lock(&s).clone();
                    let mut r = axum::response::IntoResponse::into_response((axum::http::StatusCode::OK, body));
                    if let Some(sig) = sig {
                        r.headers_mut().insert("x-wh-control-sig", sig.parse().unwrap());
                    }
                    r
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let dir = crate::worker::journal::temp_dir("fixtures");
    let w = Worker::open(
        &dir.0.join("worker"),
        super::super::Settings::new("/bin/wh".into(), dir.0.join("w.sock")),
        Arc::new(super::super::observe::Later::default()),
        super::super::rex::RexAdapter::open(Default::default()),
    )
    .unwrap();
    let control_key = Key::from_seed(crate::hub::CONTROL_KEY, &[7u8; 32]).unwrap();
    let welcome: Welcome = serde_json::from_value(rw["welcome"].clone()).unwrap();
    let register: Register = serde_json::from_value(rw["register"].clone()).unwrap();
    let pin = Pin {
        control: welcome.header.control,
        worker: WorkerId::parse("a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3").unwrap(),
        enrollment: 1,
        key: control_key.keyid(),
        pubkey: control_key.pubkey_base64(),
        endpoint: format!("http://127.0.0.1:{port}"),
        label: "mbp".into(),
        authority: 1,
        stopped: None,
        node: None,
    };
    let link = RemoteLink::new(&w, pin.clone()).unwrap();
    // Register: the fixture's Welcome is taken with its reply's signature;
    // with none, with a changed byte (verdicts and acks included), or
    // another control plane's, refused.
    let reply_sig = rw["headers"]["x-wh-control-sig"].as_str().unwrap().to_string();
    *lock(&served) = (serde_json::to_vec(&rw["welcome"]).unwrap(), Some(reply_sig.clone()), Vec::new());
    let got = link.register(register.clone()).await.unwrap();
    assert_eq!(got.header.session, welcome.header.session);
    *lock(&served) = (serde_json::to_vec(&rw["welcome"]).unwrap(), None, Vec::new());
    assert!(link.register(register.clone()).await.unwrap_err().to_string().contains("no x-wh-control-sig"));
    let mut forged = rw["welcome"].clone();
    forged["resume"][0]["verdict"] = json!("stop");
    *lock(&served) = (serde_json::to_vec(&forged).unwrap(), Some(reply_sig.clone()), Vec::new());
    assert!(link.register(register.clone()).await.unwrap_err().to_string().contains("didn't sign"), "a verdict changed under a valid Welcome.signature");
    let mut changed = rw["welcome"].clone();
    changed["header"]["connection"] = json!(4);
    *lock(&served) = (serde_json::to_vec(&changed).unwrap(), Some(reply_sig.clone()), Vec::new());
    assert!(link.register(register.clone()).await.is_err());
    let other = RemoteLink::new(&w, Pin { control: ControlId(cs::new_id()), ..pin.clone() }).unwrap();
    *lock(&served) = (serde_json::to_vec(&rw["welcome"]).unwrap(), Some(reply_sig), Vec::new());
    assert!(other.register(register.clone()).await.is_err(), "a Welcome for another control plane");
    // Exchange: each fixture reply is taken with its signature; a changed byte or none, refused.
    for x in ex["exchanges"].as_array().unwrap() {
        let req: ExchangeRequest = serde_json::from_value(x["request"].clone()).unwrap();
        let body = x["response_bytes"].as_str().unwrap().as_bytes().to_vec();
        let sig = x["headers"]["x-wh-control-sig"].as_str().unwrap().to_string();
        *lock(&served) = (Vec::new(), Some(sig.clone()), body.clone());
        let r = link.exchange(req.clone()).await.unwrap();
        assert_eq!(serde_json::to_vec(&r).unwrap(), body);
        let mut bent = body.clone();
        let at = bent.len() - 3;
        bent[at] = if bent[at] == b'1' { b'2' } else { b'1' };
        *lock(&served) = (Vec::new(), Some(sig.clone()), bent);
        assert!(link.exchange(req.clone()).await.unwrap_err().to_string().contains("didn't sign"));
        *lock(&served) = (Vec::new(), None, body);
        assert!(link.exchange(req).await.unwrap_err().to_string().contains("no x-wh-control-sig"));
    }
    server.abort();
}

/// End-to-end Sprint 3 two-hub test (`config.v1`):
/// 1. Worker starts with local `worker.json` (`locked_keys: ["path_dirs"]`,
///    `slots_ceiling: 2`, local `path_dirs`) and reports `config_report` on Register.
/// 2. Control plane `PATCH /api/v1/workers/{w}/config` pushes `slots`, `min_disk_mb`,
///    `register_deadline_s`, `allowed_folders`, decoupled `checkouts` (no `review.lua`/`build.lua`),
///    and a blocked `path_dirs` override live over `/worker/v1/exchange` WITHOUT restarting the worker.
/// 3. Worker applies them live, respects `locked_keys` + `slots_ceiling`, updates `Capabilities`
///    (`workspace.repos` + `limits.slots`), and reports `applied_revision == 1` back to Studio.
/// 4. `wh doctor` (`worker_config` check) flags the locked-key drift & `slots_ceiling` clamp.
/// 5. `allowed_folders` rejects a folder outside the allowlist at `Prepare` (`GrantProject`),
///    while allowing a folder inside it.
/// 6. A `WorkspaceSpec::Git` isolated run on the decoupled checkout repo prepares & runs cleanly
///    via `LocalClone` with zero `review.lua`/`build.lua` configured!
#[tokio::test]
async fn sprint3_live_config_push_locks_allowed_folders_and_decoupled_checkouts() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let cp_dir = TestDir(std::env::temp_dir().join(format!("wh-s3-cp-{}", cs::new_id().short())));
    std::fs::create_dir_all(&cp_dir.0).unwrap();
    let a = Plane::start(&cp_dir.0).await;

    // Build a Mac worker with local `worker.json` enabled (locking `path_dirs`, capping `slots_ceiling: 2`).
    let mut b = Mac::new("s3-cfg").await;
    let worker_json = b.dir.0.join("worker.json");
    std::fs::write(
        &worker_json,
        json!({
            "min_disk_mb": 1024,
            "path_dirs": ["/opt/local/bin"],
            "locked_keys": ["path_dirs"],
            "slots_ceiling": 2
        })
        .to_string(),
    )
    .unwrap();
    // Restart worker cleanly with `use_local_config = true` pointing at `worker_json` (no review/build repos!).
    for t in b.worker_tasks.drain(..) {
        t.abort();
        let _ = t.await;
    }
    let mut settings = super::super::Settings::new(wh_bin(), b.dir.0.join("w.sock"));
    settings.path = Some(format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", b.dir.0.join("bin").display()));
    settings.gone_grace = Duration::from_millis(600);
    settings.tick = Duration::from_millis(200);
    settings.use_local_config = true;
    settings.worker_config_path = Some(worker_json.clone());
    b.w = Worker::open(
        &b.dir.0.join("worker"),
        settings,
        Arc::new(super::super::observe::MirrorObserve(b.hub.clone())),
        super::super::rex::RexAdapter::open(super::super::rex::RexSetting::Cli),
    )
    .unwrap();
    b.start_worker().await;

    // Invite with `projects: ["*"]` so Git workspaces are allowed by grant.
    let inv_req: crate::control::enroll::InviteRequest =
        serde_json::from_value(json!({ "label": "mbp", "grant": { "roles": ["agent"], "projects": ["*"], "max_slots": 8 } })).unwrap();
    let code = crate::control::enroll::invite(&a.shared, inv_req).unwrap().code;
    let pin = b.w.enroll(&a.url(), &code, Some("mbp"), None).await.unwrap();
    b.until("mbp registers with config_report", || crate::control::enroll::get_config(&a.shared, "mbp").ok().and_then(|v| v.report).is_some()).await;

    let initial = crate::control::enroll::get_config(&a.shared, "mbp").unwrap();
    let rep0 = initial.report.expect("initial config_report");
    assert_eq!(rep0.applied_revision, 0);
    assert!(rep0.locked_keys.contains("path_dirs"));
    assert_eq!(rep0.slots_ceiling, Some(2));
    assert!(rep0.version.is_some());
    assert_eq!(rep0.commit.as_deref(), Some(env!("WH_COMMIT")));
    assert_eq!(rep0.branch.as_deref(), Some(env!("WH_BRANCH")));
    assert_eq!(rep0.rex_backend.as_deref(), Some("cli"));

    // Create a local git clone with an origin remote naming `acme/demo` on the worker host (NO review.lua or build.lua anywhere!).
    let bare_dir = b.dir.0.join("origin/acme/demo.git");
    let repo_dir = b.dir.0.join("acme-demo");
    std::fs::create_dir_all(&bare_dir).unwrap();
    std::fs::create_dir_all(&repo_dir).unwrap();
    let run_git = |cwd: &Path, args: &[&str]| {
        let mut cmd = std::process::Command::new("git");
        cmd.args(args).current_dir(cwd).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t");
        for (k, v) in crate::paths::test_git_env() {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    run_git(&bare_dir, &["init", "--bare", "-b", "main"]);
    run_git(&repo_dir, &["init", "-b", "main"]);
    std::fs::write(repo_dir.join("README.md"), "hello\n").unwrap();
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "init"]);
    run_git(&repo_dir, &["remote", "add", "origin", bare_dir.to_str().unwrap()]);
    run_git(&repo_dir, &["push", "-u", "origin", "main"]);
    let head_sha = run_git(&repo_dir, &["rev-parse", "HEAD"]);

    let allowed_root = b.dir.0.join("allowed");
    let inside_dir = allowed_root.join("project");
    let outside_dir = b.dir.0.join("forbidden");
    std::fs::create_dir_all(&inside_dir).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();

    // Push live configuration from Studio WITHOUT restarting mbp.
    let patch_req: crate::control::enroll::PatchWorkerConfig = serde_json::from_value(json!({
        "expected_revision": 0,
        "command_id": cs::new_id(),
        "patch": {
            "slots": 5,
            "min_disk_mb": 128,
            "register_deadline_s": 90,
            "checkouts": { "acme/demo": repo_dir.to_string_lossy() },
            "allowed_folders": [allowed_root.to_string_lossy()],
            "path_dirs": ["/blocked/by/lock"]
        }
    }))
    .unwrap();
    crate::control::enroll::patch_config(&a.shared, "mbp", &patch_req).unwrap();

    // Wait for mbp to receive, apply, and report applied_revision == 1 + updated capabilities live.
    b.until("mbp applies config rev 1 live without restart", || {
        crate::control::enroll::get_config(&a.shared, "mbp").ok().is_some_and(|v| {
            v.report.as_ref().is_some_and(|r| r.applied_revision == 1) && v.capabilities.as_ref().is_some_and(|c| c.workspace.repos.contains("acme/demo") && c.limits.slots == 2)
        })
    })
    .await;

    // Verify live worker runtime settings directly (no restart happened!).
    assert_eq!(b.w.effective_slots(), 2, "slots clamped by local slots_ceiling=2");
    assert_eq!(b.w.effective_min_disk_mb(), 128);
    assert_eq!(b.w.effective_register_deadline(), Duration::from_secs(90));
    assert_eq!(b.w.effective_path_dirs(), vec!["/opt/local/bin".to_string()], "locked path_dirs preserved");
    assert!(b.w.effective_checkouts().contains_key("acme/demo"));

    // Verify wh doctor surfaces locked-key drift & slots_ceiling clamping.
    let doc = crate::control::health::all(&a.shared).unwrap();
    let wc: Vec<_> = doc.iter().filter(|c| c.check == "worker_config").collect();
    assert!(wc.iter().any(|c| c.text.contains("locally locked") && c.text.contains("path_dirs")), "{wc:?}");
    assert!(wc.iter().any(|c| c.text.contains("slots_ceiling") && c.text.contains("2")), "{wc:?}");

    // Folder outside `allowed_folders` fails permanently at Prepare (`prepare_failed`, never requeued).
    let bad_run = a.submit(pin.worker, &outside_dir, "outside");
    until_phase(&b, &a, bad_run, 1, AttemptPhase::Ended).await;
    let bad_att = a.attempt(bad_run, 1);
    assert_eq!(bad_att.outcome, Some(crate::execution::codes::Outcome::NotStarted));
    assert_eq!(bad_att.end_reason, Some(crate::execution::codes::ReasonCode::PrepareFailed));
    assert_eq!(a.run(bad_run).status, RunStatus::Ended);

    // Folder inside `allowed_folders` succeeds and reaches Running!
    let ok_run = a.submit(pin.worker, &inside_dir, "inside");
    until_phase(&b, &a, ok_run, 1, AttemptPhase::Running).await;
    // Cancel ok_run cleanly so slots stay free.
    crate::control::dispatch::cancel(
        &a.shared,
        &crate::control::dispatch::Submitter::Owner,
        ok_run,
        crate::control::dispatch::Cancel::plain(crate::control::dispatch::Pane::Close, None),
    )
    .unwrap();
    until_phase(&b, &a, ok_run, 1, AttemptPhase::Ended).await;

    // Decoupled Git run on `acme/demo` prepares via LocalClone (no review.lua / build.lua) and reaches Running!
    let git_spec = json!({
        "v": 1,
        "target": { "kind": "new_docket" },
        "role": { "kind": "agent" },
        "agent": { "app": "claude-code" },
        "prompt": { "text": "check decoupled clone" },
        "workspace": { "kind": "git", "repo": "acme/demo", "head": head_sha, "mode": "isolated" },
        "placement": { "mode": "pin", "worker": pin.worker },
    });
    let git_req: crate::execution::spec::RunRequest = serde_json::from_value(json!({ "v": 1, "request_id": cs::new_id(), "spec": git_spec })).unwrap();
    let git_run = crate::control::dispatch::submit(
        &a.shared,
        &crate::control::dispatch::Submitter::Owner,
        git_req,
        crate::control::dispatch::Origin::Api,
        crate::control::dispatch::PolicyInput::start(),
    )
    .unwrap()
    .run;
    until_phase(&b, &a, git_run, 1, AttemptPhase::Running).await;
}

/// Sprint 4 Task 4.1: thin worker daemon (`wh worker serve`) boots with ZERO
/// `wheelhouse.db`, serves `/api/v1/worker/mode` (`"worker"`), `/api/v1/worker/status`,
/// `/worker/local/v1/*`, and `/agent/v1/*` proxy to Studio, runs a real pinned run
/// end-to-end, receives live `config.v1` pushes, and leaves zero `wheelhouse.db`.
#[tokio::test]
async fn sprint4_thin_worker_serve_zero_db_agent_proxy_and_config_sync() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let dir = TestDir(std::env::temp_dir().join(format!("wh-s4-thin-{}", cs::new_id().short())));
    let cp_dir = dir.0.join("cp");
    let worker_state = dir.0.join("worker-state");
    let bin = dir.0.join("bin");
    let work = dir.0.join("work");
    std::fs::create_dir_all(&cp_dir).unwrap();
    std::fs::create_dir_all(&worker_state).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    let a = Plane::start(&cp_dir).await;

    // Stand-in agent that runs `wh whoami` inside its own pane (proving peer-PID + `/agent/v1/*` proxy to Studio) & sleeps.
    let sleep_bin = bin.join("sleep");
    std::os::unix::fs::symlink("/bin/sleep", &sleep_bin).unwrap();
    let agent = bin.join("claude");
    let who_out = dir.0.join("whoami_out");
    std::fs::write(&agent, format!("#!/bin/sh\n'{}' whoami > '{}' 2>&1\nexec '{}' 600\n", wh_bin().display(), who_out.display(), sleep_bin.display())).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();

    let world_path = dir.0.join("world.json");
    std::fs::write(&world_path, json!({ "sessions": [], "exec_argv": true, "host_id": "host-thin", "instance_id": "rex-thin-1", "home": dir.0 }).to_string()).unwrap();
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");
    let sock = worker_state.join("worker.sock");
    let _env = crate::settings::EnvGuard::set(&[("WH_REX", Some(&fake)), ("WH_WORLD", Some(&world_path)), ("WH_SOCKET", Some(&sock))]);

    let mut settings = super::super::Settings::new(wh_bin(), sock.clone());
    settings.path = Some(format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", bin.display()));
    settings.gone_grace = Duration::from_millis(600);
    settings.tick = Duration::from_millis(200);
    let running =
        super::super::serve::start(super::super::serve::Options { state_dir: worker_state.clone(), socket: sock.clone(), settings, rex: super::super::rex::RexSetting::Cli })
            .await
            .unwrap();

    // Wait for standalone Rex mirror coverage to settle.
    for _ in 0..200 {
        if running.worker.observe.coverage() == crate::mirror::Coverage::Complete {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(running.worker.observe.coverage(), crate::mirror::Coverage::Complete);

    // Enroll through the thin daemon's Unix socket (`/api/v1/worker/enroll`).
    let code = a.invite("thin-mbp");
    let enroll_body = json!({ "server": a.url(), "code": code, "name": "thin-mbp" });
    let (st, bytes) =
        tokio::task::spawn_blocking(move || crate::client::call_local("POST", "/api/v1/worker/enroll", &[], Some(&enroll_body), Duration::from_secs(10))).await.unwrap().unwrap();
    assert_eq!(st, 200, "enroll failed: {}", String::from_utf8_lossy(&bytes));
    let enrolled: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(enrolled["control_set"], json!(true));
    let worker_id: WorkerId = serde_json::from_value(enrolled["pin"]["worker"].clone()).unwrap();

    // Wait for registration with Studio.
    for _ in 0..200 {
        if a.worker_row(worker_id).2.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(a.worker_row(worker_id).2.is_some(), "thin worker registered with Studio");

    // Verify /api/v1/worker/mode reports mode=worker and the enrolled Studio URL, and /api/v1/worker/status works.
    let (st, mode_bytes) = tokio::task::spawn_blocking(|| crate::client::call_local("GET", "/api/v1/worker/mode", &[], None, Duration::from_secs(5))).await.unwrap().unwrap();
    assert_eq!(st, 200);
    let mode: Value = serde_json::from_slice(&mode_bytes).unwrap();
    assert_eq!(mode["mode"], json!("worker"));
    assert_eq!(mode["control"], json!(a.url()));
    assert_eq!(mode["version"], json!(env!("CARGO_PKG_VERSION")));
    assert_eq!(mode["commit"], json!(env!("WH_COMMIT")));
    assert_eq!(mode["branch"], json!(env!("WH_BRANCH")));

    // Remote-first `client::call_with` automatically detects the thin worker daemon and routes to Studio!
    let (st, state_bytes) = tokio::task::spawn_blocking(|| crate::client::call_with("GET", "/api/v1/workers", &[], None, Duration::from_secs(5))).await.unwrap().unwrap();
    assert_eq!(st, 200, "remote-first call_with failed: {}", String::from_utf8_lossy(&state_bytes));
    let workers_json: Value = serde_json::from_slice(&state_bytes).unwrap();
    assert!(workers_json["workers"].as_array().unwrap().iter().any(|w| w["label"] == "thin-mbp"));

    let (st, status_bytes) = tokio::task::spawn_blocking(|| crate::client::call_local("GET", "/api/v1/worker/status", &[], None, Duration::from_secs(5))).await.unwrap().unwrap();
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&status_bytes));
    let wst: Value = serde_json::from_slice(&status_bytes).unwrap();
    assert_eq!(wst["links"].as_array().unwrap().len(), 1);

    // Push config.v1 live from Studio to thin worker without restart.
    let patch_req: crate::control::enroll::PatchWorkerConfig =
        serde_json::from_value(json!({ "expected_revision": 0, "command_id": cs::new_id(), "patch": { "slots": 3, "min_disk_mb": 256 } })).unwrap();
    crate::control::enroll::patch_config(&a.shared, "thin-mbp", &patch_req).unwrap();
    for _ in 0..200 {
        if running.worker.effective_slots() == 3 && running.worker.effective_min_disk_mb() == 256 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(running.worker.effective_slots(), 3);
    assert_eq!(running.worker.effective_min_disk_mb(), 256);

    // Run a pinned run on the thin worker and verify `/agent/v1/whoami` proxies cleanly to Studio.
    let run = a.submit(worker_id, &work, "hello thin worker");
    for _ in 0..400 {
        if cs::attempt(a.shared.lock().store.conn(), AttemptRef { run, n: 1 }).unwrap().is_some_and(|x| x.phase == AttemptPhase::Running) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(cs::attempt(a.shared.lock().store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap().phase, AttemptPhase::Running);

    for _ in 0..200 {
        if who_out.is_file() && !std::fs::read_to_string(&who_out).unwrap_or_default().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let who_text = std::fs::read_to_string(&who_out).unwrap();
    assert!(who_text.contains("thin-mbp") || who_text.contains("D-") || who_text.contains("S-"), "agent `wh whoami` via thin worker proxy failed: {who_text:?}");

    // Confirm ZERO wheelhouse.db was created anywhere in worker_state!
    assert!(!worker_state.join("wheelhouse.db").exists(), "thin worker must NOT create wheelhouse.db");

    // Clean up stand-in child processes before dropping.
    let world = World(world_path);
    for blk in world.blocks(None) {
        if let Some(pid) = blk["pid"].as_u64() {
            crate::control::dispatch::tests::kill_pane_pid(pid, &dir.0);
        }
    }
    running.stop();
}

/// Sprint 4 Task 4.2: unmanaged MacBook Rex pane reporting & adoption (`unmanaged.v1`).
/// Verifies:
/// 1. Hand-opened Claude Code pane with a waiting permission prompt in `mbp`'s local Rex
///    mirror is reported via `unmanaged.v1` -> Studio auto-opens ONE docket, broadcasts
///    `"needs"`, pushes `Command::AdoptPane` -> `mbp` adopts without restarting the agent.
/// 2. Studio captures the adopted pane's live screen via `interactive.v1` RPC and approves
///    its permission prompt via `control::bindings::answer` -> `mbp` presses `"1"`, prompt clears.
/// 3. Worker restart does NOT open a duplicate docket for the same `(worker, block)`.
/// 4. Explicit `POST /api/v1/workers/{worker}/adopt` moves/joins the pane onto a target docket.
/// 5. Setting `report_unmanaged: false` via `config.v1` suppresses new unmanaged pane reporting.
#[tokio::test]
async fn sprint4_unmanaged_pane_auto_adopt_prompt_answer_rpc_restart_and_opt_out() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let dir = TestDir(std::env::temp_dir().join(format!("wh-s4-unmanaged-{}", cs::new_id().short())));
    let cp_dir = dir.0.join("cp");
    std::fs::create_dir_all(&cp_dir).unwrap();
    let a = Plane::start(&cp_dir).await;
    let mut b = Mac::new("unmanaged").await;

    let code = a.invite("mbp");
    let pin = b.w.enroll(&a.url(), &code, Some("mbp"), None).await.unwrap();
    b.until("mbp registers with Studio", || a.worker_row(pin.worker).2.is_some()).await;

    let mut ev_rx = a.shared.lock().events.subscribe();

    // 1. Hand-opened Claude Code pane with waiting permission prompt appears in mbp's local Rex.
    let prompt_ts = "2026-12-24T12:00:00.000Z";
    std::fs::write(
        &b.world.0,
        json!({
            "sessions": [{
                "session_id": "session:hand",
                "label": "hand",
                "windows": [{
                    "window_id": "window:hand-1",
                    "label": "feature-x",
                    "blocks": [{
                        "block_id": "block:hand-1",
                        "label": "feature-x",
                        "cwd": "/tmp/feature-x",
                        "process": "claude",
                        "screen": "Allow running `git status`?\n1. Yes\n2. No",
                        "records": [{
                            "id": "perm-1",
                            "state": "blocked",
                            "kind": "permission",
                            "app": "claude-code",
                            "msg": "Run git status",
                            "updated_at": prompt_ts
                        }]
                    }]
                }]
            }],
            "exec_argv": true,
            "host_id": "host-mbp",
            "instance_id": "rex-boot-1",
            "home": b.dir.0
        })
        .to_string(),
    )
    .unwrap();

    // Wait for Studio to auto-open a docket, adopt the pane, project the blocked prompt,
    // and push Command::AdoptPane back to mbp.
    b.until("Studio auto-adopts hand-opened pane and mbp stores adoption", || {
        let adopted_on_cp: Option<(String, String)> = a
            .shared
            .lock()
            .store
            .conn()
            .query_row("SELECT binding_id, docket FROM exec_adopted_panes WHERE worker_id = ?1 AND block = 'block:hand-1' AND ended_at IS NULL", [pin.worker.hex()], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .ok();
        let Some((bid_s, _)) = adopted_on_cp else { return false };
        let Ok(bid) = crate::execution::ids::BindingId::parse(&bid_s) else { return false };
        let live_has_prompt = a.shared.lock().live.get(bid).is_some_and(|v| v.state.as_deref() == Some("blocked") && v.prompt.is_some());
        let worker_adopted = b.w.adopted_for(pin.control).iter().any(|ap| ap.block == "block:hand-1");
        live_has_prompt && worker_adopted
    })
    .await;

    // Verify no pane was spawned/restarted by adoption (`creates` stayed 0).
    assert_eq!(b.world.read()["creates"].as_u64().unwrap_or(0), 0, "adoption must not spawn/restart a pane");

    let (binding_s, auto_docket, generation): (String, String, u32) = a
        .shared
        .lock()
        .store
        .conn()
        .query_row("SELECT binding_id, docket, generation FROM exec_adopted_panes WHERE worker_id = ?1 AND block = 'block:hand-1' AND ended_at IS NULL", [pin.worker.hex()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    let binding = crate::execution::ids::BindingId::parse(&binding_s).unwrap();

    // Verify Studio broadcast a `"needs"` event for the auto-opened docket.
    let mut saw_needs = false;
    while let Ok(ev) = ev_rx.try_recv() {
        if ev["type"] == "needs" && ev["docket"] == auto_docket {
            saw_needs = true;
        }
    }
    assert!(saw_needs, "Studio should broadcast a `needs` event for the remote unmanaged prompt");

    // 2. Studio captures the adopted pane's live screen via `interactive.v1` RPC.
    let screen_val = crate::control::bindings::screen(&a.shared, binding, 200).await.unwrap();
    assert!(screen_val["text"].as_str().unwrap_or("").contains("Allow running `git status`?"), "captured screen: {screen_val}");

    // Studio approves the waiting permission prompt via `control::bindings::answer`.
    let prompt_digest = a.shared.lock().live.get(binding).and_then(|v| v.prompt).expect("waiting prompt").digest;
    let ans = crate::control::bindings::answer(
        &a.shared,
        binding,
        &crate::control::bindings::AnswerRequest {
            nonce: crate::execution::ids::DeliveryId(cs::new_id()),
            generation,
            prompt: prompt_digest,
            choice: crate::execution::input::AnswerChoice::Approve,
            option: None,
            option_label: None,
        },
        crate::control::bindings::Shown::default(),
    )
    .await
    .unwrap();
    assert_eq!(ans.result, "confirmed", "prompt approval failed: {ans:?}");
    assert!(ans.cleared, "prompt should clear after approving");

    // Verify mbp pressed `"1"` in `block:hand-1` and Studio live state cleared the prompt.
    let keys = b.world.read()["keys"].as_array().cloned().unwrap_or_default();
    assert!(keys.iter().any(|k| k["block"] == "block:hand-1" && k["keys"] == json!(["1"])), "expected key `1` sent to block:hand-1: {keys:?}");
    b.until("Studio clears prompt and marks adopted pane idle", || a.shared.lock().live.get(binding).is_some_and(|v| v.prompt.is_none() && v.state.as_deref() == Some("idle")))
        .await;

    // 3. Restart worker: adopted pane persists across restart with NO duplicate docket created.
    b.restart_worker().await;
    b.until("mbp reconnects after restart", || a.worker_row(pin.worker).3 >= 2).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let count: i64 = a
        .shared
        .lock()
        .store
        .conn()
        .query_row("SELECT COUNT(*) FROM exec_adopted_panes WHERE worker_id = ?1 AND block = 'block:hand-1'", [pin.worker.hex()], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 1, "reconnect/restart must not duplicate adopted pane rows");
    let still_docket: String =
        a.shared.lock().store.conn().query_row("SELECT docket FROM exec_adopted_panes WHERE worker_id = ?1 AND block = 'block:hand-1'", [pin.worker.hex()], |r| r.get(0)).unwrap();
    assert_eq!(still_docket, auto_docket, "restart must keep the same docket");

    // 4. Explicit `POST /api/v1/workers/{worker}/adopt` (used by `wh join S-N`) moves pane to target docket.
    let target_docket = a.shared.lock().open(&crate::hub::Who::Owner, "explicit-join-target", json!({})).unwrap();
    let adopt_res = crate::control::enroll::adopt_pane(
        &a.shared,
        "mbp",
        &crate::control::enroll::AdoptPaneRequest { block: "block:hand-1".into(), docket: target_docket.clone(), app: None, label: None },
    )
    .unwrap();
    assert_eq!(adopt_res["docket"], json!(target_docket));
    b.until("mbp updates adopted pane to explicit target docket", || b.w.adopted_for(pin.control).iter().any(|ap| ap.block == "block:hand-1" && ap.docket == target_docket)).await;

    // 5. Setting `report_unmanaged: false` suppresses reporting & auto-adoption of new hand-opened panes.
    let opt_out: crate::control::enroll::PatchWorkerConfig =
        serde_json::from_value(json!({ "expected_revision": 0, "command_id": cs::new_id(), "patch": { "report_unmanaged": false } })).unwrap();
    crate::control::enroll::patch_config(&a.shared, "mbp", &opt_out).unwrap();
    b.until("mbp applies report_unmanaged = false live", || !b.w.effective_report_unmanaged()).await;

    let mut wj = b.world.read();
    wj["sessions"][0]["windows"][0]["blocks"].as_array_mut().unwrap().push(json!({
        "block_id": "block:hand-2",
        "label": "private-agent",
        "cwd": "/tmp/private",
        "process": "claude",
        "records": [{ "id": "", "state": "idle", "app": "claude-code", "updated_at": "2026-12-24T12:05:00.000Z" }]
    }));
    std::fs::write(&b.world.0, wj.to_string()).unwrap();
    // Wait for local Rex mirror to see block:hand-2, then give multiple sweep ticks to prove Studio ignores it.
    b.until("mbp mirror observes block:hand-2", || matches!(b.w.observe.pane("block:hand-2"), crate::worker::observe::Seen::Here(_))).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let hand2: Option<String> = a
        .shared
        .lock()
        .store
        .conn()
        .query_row("SELECT docket FROM exec_adopted_panes WHERE worker_id = ?1 AND block = 'block:hand-2'", [pin.worker.hex()], |r| r.get(0))
        .optional()
        .unwrap();
    assert_eq!(hand2, None, "report_unmanaged = false must suppress reporting & auto-docket for block:hand-2");
}

/// Regression: `AgentProxy::hook` must derive `cwd` exclusively from the
/// launch's trusted `activation.launch.cwd`, NEVER from untrusted caller
/// `payload.cwd`, so a Folder run cannot exfiltrate memories of another repo.
#[tokio::test]
async fn premerge_agent_proxy_hook_ignores_spoofed_payload_cwd() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let dir = TestDir(std::env::temp_dir().join(format!("wh-premerge-hookcwd-{}", cs::new_id().short())));
    let cp_dir = dir.0.join("cp");
    let worker_state = dir.0.join("worker-state");
    let safe_folder = dir.0.join("safe-folder");
    let secret_repo = dir.0.join("secret-repo");
    let bin = dir.0.join("bin");
    std::fs::create_dir_all(&cp_dir).unwrap();
    std::fs::create_dir_all(&worker_state).unwrap();
    std::fs::create_dir_all(&safe_folder).unwrap();
    std::fs::create_dir_all(&secret_repo).unwrap();
    std::fs::create_dir_all(&bin).unwrap();

    // Create a git repo at `secret_repo` whose origin is `acme/secret`.
    let git_init = std::process::Command::new("git").arg("-C").arg(&secret_repo).args(["init", "-q"]).envs(crate::paths::test_git_env()).status().unwrap();
    assert!(git_init.success());
    let git_rem = std::process::Command::new("git")
        .arg("-C")
        .arg(&secret_repo)
        .args(["remote", "add", "origin", "git@github.com:acme/secret.git"])
        .envs(crate::paths::test_git_env())
        .status()
        .unwrap();
    assert!(git_rem.success());

    let a = Plane::start(&cp_dir).await;
    // Seed a memory in `acme/secret` on Studio.
    {
        let mut core = a.shared.lock();
        crate::memory::remember(
            &mut core,
            &crate::hub::Who::Owner,
            crate::memory::Write {
                repo: "acme/secret".into(),
                body: "SUPER_SECRET_MEMORY_BODY_MARKER".into(),
                subject: Some("Secret deploy key procedure".into()),
                summary: Some("Secret deploy key procedure".into()),
                typ: Some("decision".into()),
                cites: Vec::new(),
                taint: Vec::new(),
                replaces: None,
                aka: None,
                source: None,
            },
        )
        .unwrap();
    }

    // Stand-in agent posts `/agent/v1/hook` with spoofed `payload.cwd = secret_repo`!
    let sleep_bin = bin.join("sleep");
    std::os::unix::fs::symlink("/bin/sleep", &sleep_bin).unwrap();
    let hook_out = dir.0.join("hook_resp.json");
    let hook_status = dir.0.join("hook_status.txt");
    let agent = bin.join("claude");
    let spoof_payload = json!({
        "event": "SessionStart",
        "agent": "claude-code",
        "memory": "digest",
        "payload": { "session_id": "sess-1", "cwd": secret_repo.to_string_lossy() }
    });
    let payload_file = dir.0.join("hook_payload.json");
    std::fs::write(&payload_file, spoof_payload.to_string()).unwrap();
    std::fs::write(
        &agent,
        format!(
            "#!/bin/sh\ncurl -sS -o '{}' -w '%{{http_code}}' --unix-socket \"$WH_SOCKET\" -H 'content-type: application/json' -H \"Authorization: Bearer $(cat \"$WH_RUN_TOKEN_FILE\")\" -d @'{}' http://localhost/agent/v1/hook > '{}' 2>&1\nexec '{}' 600\n",
            hook_out.display(),
            payload_file.display(),
            hook_status.display(),
            sleep_bin.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();

    let world_path = dir.0.join("world.json");
    std::fs::write(&world_path, json!({ "sessions": [], "exec_argv": true, "host_id": "host-hook", "instance_id": "rex-hook-1", "home": dir.0 }).to_string()).unwrap();
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");
    let sock = worker_state.join("worker.sock");
    let _env = crate::settings::EnvGuard::set(&[("WH_REX", Some(&fake)), ("WH_WORLD", Some(&world_path)), ("WH_SOCKET", Some(&sock))]);

    let mut settings = super::super::Settings::new(wh_bin(), sock.clone());
    settings.path = Some(format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", bin.display()));
    settings.gone_grace = Duration::from_millis(600);
    settings.tick = Duration::from_millis(200);
    let running =
        super::super::serve::start(super::super::serve::Options { state_dir: worker_state.clone(), socket: sock.clone(), settings, rex: super::super::rex::RexSetting::Cli })
            .await
            .unwrap();

    for _ in 0..200 {
        if running.worker.observe.coverage() == crate::mirror::Coverage::Complete {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let code = a.invite("hook-mbp");
    let pin = running.worker.enroll(&a.url(), &code, Some("hook-mbp"), None).await.unwrap();
    for _ in 0..200 {
        if a.worker_row(pin.worker).2.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Run in `safe_folder` (NOT a git repo) and wait for agent hook response.
    let _run = a.submit(pin.worker, &safe_folder, "work in safe folder");
    for _ in 0..300 {
        if hook_status.is_file() && !std::fs::read_to_string(&hook_status).unwrap_or_default().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let status_text = std::fs::read_to_string(&hook_status).unwrap_or_default();
    let resp_text = std::fs::read_to_string(&hook_out).unwrap_or_default();
    assert_eq!(status_text.trim(), "200", "authenticated /agent/v1/hook must return 200 (body={resp_text})");
    assert!(!resp_text.contains("SUPER_SECRET_MEMORY_BODY_MARKER"), "spoofed payload.cwd must never leak memories from another repo: {resp_text}");
    assert!(!resp_text.contains("acme/secret"), "spoofed payload.cwd must not resolve acme/secret: {resp_text}");

    let world = World(world_path);
    for blk in world.blocks(None) {
        if let Some(pid) = blk["pid"].as_u64() {
            crate::control::dispatch::tests::kill_pane_pid(pid, &dir.0);
        }
    }
    running.stop();
}

/// Regression: `wh worker leave` must delete persisted `config.<control>` and
/// `adopted.<control>.*` metadata and clear in-memory remote config / adopted
/// holds so a newly enrolled control plane with a lower config revision works.
#[tokio::test]
async fn premerge_worker_leave_clears_config_and_adopted_holds() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let dir = TestDir(std::env::temp_dir().join(format!("wh-premerge-leave-{}", cs::new_id().short())));
    let cp_a_dir = dir.0.join("cp-a");
    let cp_b_dir = dir.0.join("cp-b");
    std::fs::create_dir_all(&cp_a_dir).unwrap();
    std::fs::create_dir_all(&cp_b_dir).unwrap();
    let plane_a = Plane::start(&cp_a_dir).await;
    let plane_b = Plane::start(&cp_b_dir).await;
    let b = Mac::new("leave-clean").await;

    let code_a = plane_a.invite("mbp");
    let pin_a = b.w.enroll(&plane_a.url(), &code_a, Some("mbp"), None).await.unwrap();
    b.until("mbp registers with plane A", || plane_a.worker_row(pin_a.worker).2.is_some()).await;

    // Seed an agent pane and adopt it for plane A, plus push high-revision config from plane A.
    std::fs::write(
        &b.world.0,
        json!({
            "sessions": [{
                "session_id": "session:hand",
                "label": "hand",
                "windows": [{
                    "window_id": "window:1",
                    "label": "w1",
                    "blocks": [{
                        "block_id": "block:leave-1",
                        "label": "w1",
                        "cwd": "/tmp",
                        "process": "claude",
                        "records": [{ "id": "", "state": "idle", "app": "claude-code", "updated_at": "2026-12-25T12:00:00.000Z" }]
                    }]
                }]
            }],
            "exec_argv": true,
            "host_id": "host-leave",
            "instance_id": "rex-leave-1",
            "home": b.dir.0
        })
        .to_string(),
    )
    .unwrap();
    b.until("mirror sees block:leave-1", || matches!(b.w.observe.pane("block:leave-1"), crate::worker::observe::Seen::Here(_))).await;

    b.w.apply_remote_config(pin_a.control, crate::execution::worker::WorkerConfig { revision: 5, slots: Some(2), rex: Some("api".into()), ..Default::default() });
    let binding_a = crate::execution::ids::BindingId(cs::new_id());
    b.w.adopt_pane(pin_a.control, &crate::execution::wire::AdoptPane { block: "block:leave-1".into(), docket: "D-1".into(), binding: binding_a, generation: 1 }).unwrap();
    assert_eq!(b.w.effective_slots(), 2);
    assert_eq!(b.w.rex.setting(), crate::worker::rex::RexSetting::Api);
    assert!(b.w.partition.contains("block:leave-1"));

    // Leave plane A: persisted config + adopted rows and in-memory holds must all clear.
    b.w.leave(Some(pin_a.control)).unwrap();
    let cfg_metas = b.w.journal(|j| j.metas(&format!("{}{}", super::super::config::META_CONFIG_PREFIX, pin_a.control.hex()))).unwrap();
    let adopt_metas = b.w.journal(|j| j.metas(&format!("{}{}.", super::super::META_ADOPTED_PREFIX, pin_a.control.hex()))).unwrap();
    assert!(cfg_metas.is_empty(), "config.<control> must be deleted on leave: {cfg_metas:?}");
    assert!(adopt_metas.is_empty(), "adopted.<control>.* must be deleted on leave: {adopt_metas:?}");
    assert!(b.w.adopted_for(pin_a.control).is_empty());
    assert!(!b.w.partition.contains("block:leave-1"), "adopted partition hold must clear on leave");
    assert_eq!(b.w.effective_slots(), u32::MAX, "slots must revert after leaving plane A");
    assert_eq!(b.w.rex.setting(), crate::worker::rex::RexSetting::Cli, "rex must revert to initial setting after leaving plane A");

    // Enrolling with plane B and pushing lower revision 1 must take effect cleanly without plane A overriding it.
    let code_b = plane_b.invite("mbp");
    let pin_b = b.w.enroll(&plane_b.url(), &code_b, Some("mbp"), None).await.unwrap();
    b.w.apply_remote_config(pin_b.control, crate::execution::worker::WorkerConfig { revision: 1, slots: Some(5), ..Default::default() });
    assert_eq!(b.w.effective_slots(), 5, "plane B's rev 1 config must not be shadowed by left plane A's rev 5");
}

/// Thin worker (`wh worker serve`) `/api/hook` synchronously fetches centralized
/// memory context from Studio (`POST /worker/v1/memory/context`) for both adopted
/// and newly opened unmanaged Rex panes, respects opt-out/subagent guards, refuses
/// forged bindings, and degrades cleanly when Studio is unreachable.
#[tokio::test]
async fn thin_worker_pane_hooks_fetch_centralized_memory_context() {
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    let _lock = crate::settings::ENV_LOCK.lock().await;
    let dir = TestDir(std::env::temp_dir().join(format!("wh-thin-mem-{}", cs::new_id().short())));
    let cp_dir = dir.0.join("cp");
    let repo_dir = dir.0.join("acme-api");
    std::fs::create_dir_all(&cp_dir).unwrap();
    std::fs::create_dir_all(&repo_dir).unwrap();
    assert!(std::process::Command::new("git").args(["init", "-q"]).current_dir(&repo_dir).status().unwrap().success());
    assert!(std::process::Command::new("git").args(["remote", "add", "origin", "https://github.com/acme/api.git"]).current_dir(&repo_dir).status().unwrap().success());

    let a = Plane::start(&cp_dir).await;
    {
        let mut core = a.shared.lock();
        crate::memory::remember(
            &mut core,
            &crate::hub::Who::Owner,
            crate::memory::Write {
                repo: "acme/api".into(),
                body: "Always run cargo nextest before merging worker changes.".into(),
                subject: Some("Worker test runner".into()),
                summary: Some("Use cargo nextest for worker tests.".into()),
                typ: Some("decision".into()),
                cites: Vec::new(),
                taint: Vec::new(),
                replaces: None,
                aka: Some("worker test runner nextest".into()),
                source: None,
            },
        )
        .unwrap();
    }

    let b = Mac::new("thin-mem").await;
    let code = a.invite("mbp");
    let pin = b.w.enroll(&a.url(), &code, Some("mbp"), None).await.unwrap();
    b.until("mbp registers with Studio", || a.worker_row(pin.worker).2.is_some()).await;

    let our_pid = std::process::id();
    std::fs::write(
        &b.world.0,
        json!({
            "sessions": [{
                "session_id": "session:hand",
                "label": "hand",
                "windows": [{
                    "window_id": "window:1",
                    "label": "api",
                    "blocks": [{
                        "block_id": "block:hand-mem",
                        "label": "api",
                        "cwd": repo_dir,
                        "process": "claude",
                        "pid": our_pid,
                        "records": [{
                            "id": "work-1",
                            "state": "working",
                            "app": "claude-code",
                            "updated_at": "2026-12-28T12:00:00.000Z"
                        }]
                    }]
                }]
            }],
            "exec_argv": true,
            "host_id": "host-thin-mem",
            "instance_id": "rex-thin-mem-1",
            "home": b.dir.0
        })
        .to_string(),
    )
    .unwrap();

    b.until("Studio auto-adopts block:hand-mem", || b.w.adopted_for(pin.control).iter().any(|ap| ap.block == "block:hand-mem")).await;
    let adopted = b.w.adopted_for(pin.control).into_iter().find(|ap| ap.block == "block:hand-mem").unwrap();

    let app = crate::worker::serve::router(b.w.clone(), std::sync::Arc::new(tokio::sync::Notify::new())).layer(axum::Extension(crate::peer::OnSocket));

    let post_hook = |body: serde_json::Value| {
        let app = app.clone();
        async move {
            let mut req = Request::builder().method("POST").uri("/api/hook").header("content-type", "application/json").body(Body::from(body.to_string())).unwrap();
            req.extensions_mut().insert(ConnectInfo(crate::peer::Peer { pid: Some(our_pid as i32), uid: None }));
            let resp = app.oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        }
    };

    // 1. Adopted pane SessionStart receives centralized Studio memory context and logs docket.
    let v = post_hook(json!({
        "event": "SessionStart",
        "block": "block:hand-mem",
        "agent": "claude-code",
        "memory": "digest",
        "payload": { "session_id": "sess-1" }
    }))
    .await;
    let ctx = v["context"].as_str().expect("adopted SessionStart must return Studio memory context");
    assert!(ctx.contains("Worker test runner"), "expected Studio memory in context: {ctx}");
    let logged_docket: Option<String> = a
        .shared
        .lock()
        .store
        .conn()
        .query_row("SELECT docket FROM memory_log WHERE event = 'SessionStart' AND repo = 'acme/api' ORDER BY rowid DESC LIMIT 1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(logged_docket.as_deref(), Some(adopted.docket.as_str()));

    // 2. Adopted pane UserPromptSubmit with auto=true matches Studio memory via keywords/find.
    let v = post_hook(json!({
        "event": "UserPromptSubmit",
        "block": "block:hand-mem",
        "agent": "claude-code",
        "memory": "recall",
        "memory_auto": true,
        "payload": { "session_id": "sess-1", "prompt": "Which worker test runner should we use?" }
    }))
    .await;
    let prompt_ctx = v["context"].as_str().expect("adopted UserPromptSubmit must return Studio memory context");
    assert!(prompt_ctx.contains("cargo nextest"), "expected matching Studio memory: {prompt_ctx}");

    // 2b. Antigravity (`PreInvocation` invocation 0 vs >0) and Pi (`SessionStart`/`UserPromptSubmit`)
    // also get automatic centralized Studio memory through the thin worker.
    let v = post_hook(json!({
        "event": "PreInvocation",
        "block": "block:hand-mem",
        "agent": "agy",
        "memory": "recall",
        "memory_auto": true,
        "payload": { "conversationId": "conv-1", "lastUserInput": "Which worker test runner should we use?" }
    }))
    .await;
    assert!(v["context"].as_str().is_some_and(|c| c.contains("cargo nextest")), "agy PreInvocation(0) thin worker: {v}");
    let v = post_hook(json!({
        "event": "PreInvocation",
        "block": "block:hand-mem",
        "agent": "agy",
        "memory": "recall",
        "memory_auto": true,
        "payload": { "conversationId": "conv-1", "invocationNum": 2, "lastUserInput": "Which worker test runner should we use?" }
    }))
    .await;
    assert!(v.get("context").is_none(), "agy PreInvocation(>0) thin worker must skip: {v}");
    // Reactive wakeup on thin worker skips Studio memory and forwards wh_reactive_wakeup without duplicating prompt note.
    let v = post_hook(json!({
        "event": "PreInvocation",
        "block": "block:hand-mem",
        "agent": "agy",
        "memory": "recall",
        "memory_auto": true,
        "payload": { "conversationId": "conv-1", "invocationNum": 0, "lastUserInput": "Which worker test runner should we use?", "wh_reactive_wakeup": true }
    }))
    .await;
    assert!(v.get("context").is_none(), "agy reactive wakeup thin worker must skip memory: {v}");
    // Antigravity subagent hooks on thin worker skip Studio memory and are not journaled.
    let v = post_hook(json!({
        "event": "SessionStart",
        "block": "block:hand-mem",
        "agent": "agy",
        "memory": "digest",
        "payload": { "conversationId": "conv-sub-1", "wh_subagent": true }
    }))
    .await;
    assert!(v.get("context").is_none(), "agy subagent SessionStart thin worker must skip: {v}");
    let v = post_hook(json!({
        "event": "PreInvocation",
        "block": "block:hand-mem",
        "agent": "agy",
        "memory": "recall",
        "memory_auto": true,
        "payload": { "conversationId": "conv-sub-1", "rootConversationId": "conv-1", "lastUserInput": "Which worker test runner should we use?" }
    }))
    .await;
    assert!(v.get("context").is_none(), "agy subagent PreInvocation thin worker must skip: {v}");
    // Wait for adopted hook events to reach Studio and verify only ONE prompt note exists (not duplicated by reactive wakeup or subagent).
    b.until("Studio records adopted agy prompt note", || {
        let core = a.shared.lock();
        core.store
            .entries(&adopted.docket)
            .unwrap()
            .into_iter()
            .filter_map(|s| s.entry().ok())
            .any(|e| e.kind == "note" && e.data["via"] == "prompt" && e.body.as_deref() == Some("Which worker test runner should we use?"))
    })
    .await;
    // Give the immediately-following reactive wakeup / subagent events a brief settle window and confirm still 1 agy prompt note.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let agy_notes: Vec<_> = a
        .shared
        .lock()
        .store
        .entries(&adopted.docket)
        .unwrap()
        .into_iter()
        .filter_map(|s| s.entry().ok())
        .filter(|e| e.kind == "note" && e.data["via"] == "prompt" && e.data["session"].as_str() == Some("conv-1"))
        .collect();
    assert_eq!(agy_notes.len(), 1, "thin worker reactive wakeup and subagent must not add extra prompt notes: {agy_notes:?}");
    let v = post_hook(json!({
        "event": "SessionStart",
        "block": "block:hand-mem",
        "agent": "pi",
        "memory": "digest",
        "payload": { "session_id": "pi-1" }
    }))
    .await;
    assert!(v["context"].as_str().is_some_and(|c| c.contains("Worker test runner")), "pi SessionStart thin worker: {v}");

    // 3. Explicit memory=off returns empty context.
    let v = post_hook(json!({
        "event": "SessionStart",
        "block": "block:hand-mem",
        "agent": "claude-code",
        "memory": "off",
        "payload": { "session_id": "sess-1" }
    }))
    .await;
    assert!(v.get("context").is_none(), "memory=off must return no context: {v}");

    // 4. Forged/foreign binding on POST /worker/v1/memory/context fails closed with 403.
    let forged = json!({
        "event": "SessionStart",
        "agent": "claude-code",
        "repo": "acme/api",
        "binding": crate::execution::ids::BindingId(cs::new_id()),
        "memory": "digest",
        "payload": {}
    });
    let (st, _, _) =
        crate::worker::local::signed(&b.w, &pin, "POST", "/worker/v1/memory/context", serde_json::to_vec(&forged).unwrap(), None, Duration::from_secs(5)).await.unwrap();
    assert_eq!(st, 403, "forged binding must be refused with 403");

    // 5. Brand-new (unadopted) hand-opened pane still receives Studio memory on SessionStart.
    b.w.release_adopted(pin.control, adopted.binding).unwrap();
    let v = post_hook(json!({
        "event": "SessionStart",
        "block": "block:hand-mem",
        "agent": "claude-code",
        "memory": "digest",
        "payload": { "session_id": "sess-2" }
    }))
    .await;
    assert!(v["context"].as_str().is_some_and(|c| c.contains("Worker test runner")), "unadopted pane must still fetch Studio memory: {v}");

    // 6. Offline/left control plane degrades gracefully to empty 200 JSON without failing the hook.
    b.w.leave(Some(pin.control)).unwrap();
    let v = post_hook(json!({
        "event": "SessionStart",
        "block": "block:hand-mem",
        "agent": "claude-code",
        "memory": "digest",
        "payload": { "session_id": "sess-3" }
    }))
    .await;
    assert_eq!(v, json!({}), "offline thin worker must degrade cleanly to empty JSON");
}

/// A managed remote Antigravity attempt ignores subagent `SessionStart` hooks
/// (does not end the attempt with `NewSession`), while a genuine new root
/// session in the same pane still ends the attempt as expected.
#[tokio::test]
async fn worker_hook_event_ignores_agy_subagent_session_start_while_genuine_new_session_ends_attempt() {
    let dir = TestDir(std::env::temp_dir().join(format!("wh-agy-sub-remote-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let settings = crate::worker::Settings::new(PathBuf::from("/usr/bin/true"), dir.0.join("w.sock"));
    let obs = std::sync::Arc::new(crate::worker::observe::StandaloneMirrorObserve(std::sync::Arc::new(std::sync::Mutex::new(crate::mirror::Mirror::default()))));
    let w = crate::worker::Worker::open(&dir.0.join("worker"), settings, obs, crate::worker::rex::RexAdapter::open(crate::worker::rex::RexSetting::Cli)).unwrap();
    let control = crate::execution::ids::ControlId(cs::new_id());
    let pin = crate::worker::remote::Pin {
        control,
        worker: w.worker,
        enrollment: 1,
        key: "ed25519:00".into(),
        pubkey: None,
        endpoint: "http://127.0.0.1:1".into(),
        label: "studio".into(),
        authority: 1,
        stopped: None,
        node: None,
    };
    w.journal(|j| pin.put(j)).unwrap();

    let run = crate::execution::ids::RunId(cs::new_id());
    let attempt = crate::execution::ids::AttemptRef { run, n: 1 };
    let binding = crate::execution::ids::BindingId(cs::new_id());
    w.tx(|t| {
        t.reserve(&crate::worker::journal::Reservation {
            offer: crate::execution::ids::OfferId(cs::new_id()),
            control,
            attempt,
            slots: 1,
            workspace: None,
            boot: w.boot,
            lease_until_mono_ms: u64::MAX,
            state: crate::execution::journal::ReservationState::Launched,
        })
        .map(|_| ())
    })
    .unwrap();
    let launch = crate::worker::journal::Launch {
        control,
        binding,
        spawn: 1,
        attempt,
        generation: 1,
        correlation: crate::execution::ids::CorrelationId(cs::new_id()),
        idempotency_key: None,
        intent_at: crate::time::now_ms(),
        create: crate::execution::journal::CreateOutcome::Pending,
        registered: None,
        void: None,
        activation: None,
        fenced: false,
        label: Some("agy-pane".into()),
        close_fenced: false,
    };

    // 1. Root SessionStart records the pane's session.
    w.hook_event(&launch, "SessionStart", "agy", &json!({ "conversationId": "conv-root" })).unwrap();
    assert_eq!(w.journal(|j| j.meta(&format!("hook.{binding}.session"))).unwrap().as_deref(), Some("conv-root"));

    // 2. Subagent SessionStart hooks (wh_subagent / parentConversationId / rootConversationId != conversationId)
    //    are ignored and NEVER end the attempt or overwrite hook.<binding>.session.
    for sub in [
        json!({ "conversationId": "conv-sub-1", "wh_subagent": true }),
        json!({ "conversationId": "conv-sub-2", "parentConversationId": "conv-root" }),
        json!({ "conversationId": "conv-sub-3", "rootConversationId": "conv-root" }),
    ] {
        w.hook_event(&launch, "SessionStart", "agy", &sub).unwrap();
    }
    assert_eq!(w.journal(|j| j.meta(&format!("hook.{binding}.session"))).unwrap().as_deref(), Some("conv-root"));
    let evs = w.journal(|j| j.unacked(control)).unwrap();
    assert!(!evs.iter().any(|e| e.bytes.contains("\"ended\"")), "subagent SessionStart must not emit Ended: {evs:?}");
    assert_eq!(evs.len(), 1, "only root SessionStart should be journaled: {evs:?}");

    // 3. Reactive wakeup PreInvocation journals wh_reactive_wakeup: true cleanly.
    w.hook_event(&launch, "PreInvocation", "agy", &json!({ "conversationId": "conv-root", "invocationNum": 0, "lastUserInput": "Old", "wh_reactive_wakeup": true })).unwrap();
    let evs = w.journal(|j| j.unacked(control)).unwrap();
    assert!(evs.iter().any(|e| e.bytes.contains("\"wh_reactive_wakeup\":true")), "reactive wakeup flag must be journaled: {evs:?}");

    // 4. Genuine new root SessionStart (no subagent markers) still ends the attempt with NewSession.
    w.hook_event(&launch, "SessionStart", "agy", &json!({ "conversationId": "conv-fresh" })).unwrap();
    let evs = w.journal(|j| j.unacked(control)).unwrap();
    let ended = evs.iter().find(|e| e.bytes.contains("\"type\":\"ended\"")).expect("genuine new session must emit Ended");
    let body: crate::execution::wire::EventBody = serde_json::from_str(&ended.bytes).unwrap();
    let crate::execution::wire::EventBody::Ended { receipt, .. } = body else { panic!("expected Ended: {body:?}") };
    let env: crate::record::Envelope = serde_json::from_str(&receipt).unwrap();
    let parsed: serde_json::Value = serde_json::from_slice(&env.payload_bytes().unwrap()).unwrap();
    assert_eq!(parsed["reason"], "new_session", "genuine new session must carry reason=new_session: {parsed}");
}

/// `/worker/v1/memory/context` replies without a valid `x-wh-control-sig`
/// (missing header, tampered signature, or signed by wrong key) are rejected
/// fail-closed (`{}` returned instead of untrusted context).
#[tokio::test]
async fn memory_context_rejects_missing_or_forged_control_signature() {
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Request, StatusCode};
    use axum::routing::post;
    use tower::ServiceExt;

    let _lock = crate::settings::ENV_LOCK.lock().await;
    let dir = TestDir(std::env::temp_dir().join(format!("wh-memsig-{}", cs::new_id().short())));
    let repo_dir = dir.0.join("acme-api");
    std::fs::create_dir_all(&repo_dir).unwrap();
    assert!(std::process::Command::new("git").args(["init", "-q"]).current_dir(&repo_dir).status().unwrap().success());
    assert!(std::process::Command::new("git").args(["remote", "add", "origin", "https://github.com/acme/api.git"]).current_dir(&repo_dir).status().unwrap().success());

    // Fake control plane serving 200 OK {"context":"INJECTED"} with invalid/missing x-wh-control-sig.
    let mode = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
    let mode_srv = mode.clone();
    let control_key = Key::from_seed("exec-control", &[0x71u8; 32]).unwrap();
    let wrong_key = Key::from_seed("wrong-control", &[0x72u8; 32]).unwrap();
    let control_id = crate::execution::ids::ControlId(cs::new_id());
    let session_id = crate::execution::ids::SessionId(cs::new_id());
    let ck_srv = control_key.clone();
    let wk_srv = wrong_key.clone();

    let fake_app = axum::Router::new().route(
        "/worker/v1/memory/context",
        post(move || {
            let mode = mode_srv.clone();
            let ck = ck_srv.clone();
            let wk = wk_srv.clone();
            async move {
                let bytes = br#"{"context":"SPOOFED MEMORY"}"#.to_vec();
                let mut res = (StatusCode::OK, [(axum::http::header::CONTENT_TYPE, "application/json")], bytes.clone()).into_response();
                match mode.load(std::sync::atomic::Ordering::SeqCst) {
                    0 => {} // missing x-wh-control-sig
                    1 => {
                        // wrong key signature
                        let sig = crate::control::enroll::sign_lines(&wk, &crate::execution::wire::exchange_reply_lines(control_id, session_id, &bytes));
                        res.headers_mut().insert("x-wh-control-sig", sig.parse().unwrap());
                    }
                    _ => {
                        // valid control key signature
                        let sig = crate::control::enroll::sign_lines(&ck, &crate::execution::wire::exchange_reply_lines(control_id, session_id, &bytes));
                        res.headers_mut().insert("x-wh-control-sig", sig.parse().unwrap());
                    }
                }
                res
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, fake_app).await;
    });

    let b = Mac::new("memsig").await;
    let pin = Pin {
        control: control_id,
        worker: b.w.worker,
        enrollment: 1,
        key: control_key.keyid(),
        pubkey: control_key.pubkey_base64(),
        endpoint: format!("http://{addr}"),
        label: "mbp".into(),
        authority: 1,
        stopped: None,
        node: Some("studio".into()),
    };
    b.w.journal(|j| pin.put(j)).unwrap();
    b.w.set_link_for_tests(control_id, Some(session_id));

    let our_pid = std::process::id();
    std::fs::write(
        &b.world.0,
        json!({
            "sessions": [{
                "session_id": "session:hand",
                "label": "hand",
                "windows": [{
                    "window_id": "window:1",
                    "label": "api",
                    "blocks": [{
                        "block_id": "block:sig-check",
                        "label": "api",
                        "cwd": repo_dir,
                        "process": "claude",
                        "pid": our_pid,
                        "records": [{ "id": "w1", "state": "working", "app": "claude-code", "updated_at": "2026-12-29T12:00:00.000Z" }]
                    }]
                }]
            }],
            "exec_argv": true,
            "host_id": "host-memsig",
            "instance_id": "rex-memsig-1",
            "home": b.dir.0
        })
        .to_string(),
    )
    .unwrap();
    b.until("observe sees block:sig-check", || matches!(b.w.observe.pane("block:sig-check"), crate::worker::observe::Seen::Here(_))).await;

    let app = crate::worker::serve::router(b.w.clone(), std::sync::Arc::new(tokio::sync::Notify::new())).layer(axum::Extension(crate::peer::OnSocket));
    let call_hook = || {
        let app = app.clone();
        async move {
            let body = json!({ "event": "SessionStart", "block": "block:sig-check", "agent": "claude-code", "memory": "digest", "payload": {} });
            let mut req = Request::builder().method("POST").uri("/api/hook").header("content-type", "application/json").body(Body::from(body.to_string())).unwrap();
            req.extensions_mut().insert(ConnectInfo(crate::peer::Peer { pid: Some(our_pid as i32), uid: None }));
            let resp = app.oneshot(req).await.unwrap();
            let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        }
    };

    // 1. Missing signature -> rejected ({}).
    mode.store(0, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(call_hook().await, json!({}), "missing x-wh-control-sig must be refused");

    // 2. Wrong key signature -> rejected ({}).
    mode.store(1, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(call_hook().await, json!({}), "forged x-wh-control-sig must be refused");

    // 3. Valid control key signature -> accepted!
    mode.store(2, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(call_hook().await["context"].as_str(), Some("SPOOFED MEMORY"));

    srv.abort();
}
