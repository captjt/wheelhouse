//! The dispatcher against scratch hubs (docs/fleet-v2.md §14.2, M1-D): the
//! start route end to end through the real worker and its wrapper (the
//! real `wh` binary, in panes `scripts/fake-rex` really runs), basic hosts,
//! the S8 hold, S10, the creation surfaces, cancels (N3), a forced pen
//! move's cancel (A20), and §7.2's grep.

use super::*;

/// M3-B's tests of the pass, its rechecks, the withdraw and the run edges.
pub(crate) mod m3;
use crate::control::admit::tests::{commands, entries, kinds, running};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// How many runs went through `submit_in`: a test double counting the
/// creation surfaces that reach the one entry point (§14.2).
pub(crate) static SUBMITS: AtomicUsize = AtomicUsize::new(0);

/// The `wh` binary cargo built beside this test (an integration test needs
/// it, so `cargo test` always builds it first).
pub(crate) fn wh_bin() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let bin = exe.ancestors().skip(1).map(|d| d.join("wh")).find(|p| p.is_file());
    bin.unwrap_or_else(|| panic!("no wh binary beside {}: run `cargo test` (or `cargo build`) so cargo builds it", exe.display()))
}

/// A fake-rex world, edited as fake-rex edits it: one writer at a time.
pub(crate) struct World(pub PathBuf);

impl World {
    pub(crate) fn read(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(&self.0).unwrap()).unwrap()
    }

    pub(crate) fn edit(&self, f: impl FnOnce(&mut Value)) {
        self.locked(|| {
            let mut v = self.read();
            f(&mut v);
            v
        });
    }

    /// The whole world, written under fake-rex's lock, as `edit` writes:
    /// a fake-rex edit under way (its read, then its write) can't write
    /// the world it read over this one.
    pub(crate) fn put(&self, v: Value) {
        self.locked(|| v);
    }

    fn locked(&self, f: impl FnOnce() -> Value) {
        let lock = PathBuf::from(format!("{}.lock", self.0.display()));
        while std::fs::create_dir(&lock).is_err() {
            std::thread::sleep(Duration::from_millis(20));
        }
        let v = f();
        // Whole or not at all, as fake-rex writes it: a read never sees half.
        let tmp = PathBuf::from(format!("{}.edit", self.0.display()));
        std::fs::write(&tmp, v.to_string()).unwrap();
        std::fs::rename(&tmp, &self.0).unwrap();
        std::fs::remove_dir(&lock).unwrap();
    }

    /// Every pane in a server's part of the world: this Mac's (None), or a host's.
    pub(crate) fn blocks(&self, host: Option<&str>) -> Vec<Value> {
        let v = self.read();
        let part = match host {
            Some(h) => v["hosts"][h].clone(),
            None => v,
        };
        part["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|s| s["windows"].as_array().cloned().unwrap_or_default())
            .flat_map(|w| w["blocks"].as_array().cloned().unwrap_or_default())
            .collect()
    }
}

/// Whether a `ps -ww -o ucomm=,args=` line names a stand-in pane program
/// owned by `owner` (`wh __activate`, `sleep`, `claude`, or a test `/bin/sh`
/// running one, with `owner` in its args) and never an unrelated process or
/// real `claude` that reused the pid (R3-2, S3, N2).
fn is_pane_program(ps_line: &str, owner: &Path) -> bool {
    let line = ps_line.trim();
    let Some((comm, args)) = line.split_once(char::is_whitespace) else {
        return false;
    };
    let args = args.trim_start();
    let Some(owner) = owner.to_str().filter(|s| !s.is_empty()) else {
        return false;
    };
    let owned = args.contains(&format!("{owner}/")) || args.split_whitespace().any(|t| t == owner);
    if !owned {
        return false;
    }
    let base = comm.rsplit('/').next().unwrap_or("");
    match base {
        "sleep" | "claude" => true,
        "wh" => args.split_whitespace().any(|a| a == "__activate"),
        "sh" | "bash" => args.contains("sleep") || args.contains("/bin/claude"),
        _ => false,
    }
}

/// End a program a fake-rex pane runs (R3-2, S3, N2). Never a pid above
/// 99,999 (fake-rex's synthetic shell pids), and only when a single `ps`
/// call (`ucomm=,args=`, avoiding macOS 16-column path truncation of `comm=`)
/// shows it still runs a stand-in pane program owned by `owner`.
pub(crate) fn kill_pane_pid(pid: u64, owner: &Path) {
    if pid == 0 || pid > 99_999 {
        return;
    }
    let id = pid.to_string();
    let Ok(out) = std::process::Command::new("ps").args(["-ww", "-o", "ucomm=,args=", "-p", &id]).output() else {
        return;
    };
    if !out.status.success() {
        return;
    }
    if !is_pane_program(&String::from_utf8_lossy(&out.stdout), owner) {
        return;
    }
    let _ = std::process::Command::new("kill").arg("-9").arg(id).status();
}

/// A scratch hub with its embedded worker, as `wh serve` runs them: its own
/// state, a fake-rex world whose new panes really run their argv (so the
/// real wrapper registers), the hub's Rex follower, the worker's endpoint
/// on a socket of its own, its sweep, the dispatcher and the link. The
/// Launch's PATH finds a stand-in `claude`, which notes what it ran with.
pub(crate) struct Scratch {
    pub dir: crate::hub::TestDir,
    _env: crate::settings::EnvGuard,
    pub work: PathBuf,
    pub world: World,
    pub shared: Shared,
    pub w: crate::worker::Worker,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
        for b in self.world.blocks(None) {
            if let Some(pid) = b["pid"].as_u64() {
                kill_pane_pid(pid, &self.dir.0);
            }
        }
        // What opened on a Rex host is remembered process-wide as that
        // host's (`runtime::rex::remember`), by ids fake-rex gives every
        // server alike (`session:wheelhouse`): forgotten, so another test's
        // pane of the same id is its own server's.
        let v = self.world.read();
        for (_, host) in v["hosts"].as_object().cloned().unwrap_or_default() {
            for s in host["sessions"].as_array().into_iter().flatten() {
                crate::runtime::rex::remember(s["session_id"].as_str().unwrap_or_default(), None);
                for w in s["windows"].as_array().into_iter().flatten() {
                    for b in w["blocks"].as_array().into_iter().flatten() {
                        crate::runtime::rex::remember(b["block_id"].as_str().unwrap_or_default(), None);
                    }
                }
            }
        }
    }
}

impl Scratch {
    pub(crate) async fn new(tag: &str, world: Value) -> Scratch {
        let h = Scratch::unlinked(tag, world).await;
        let mut h = h;
        h.tasks.push(tokio::spawn(crate::control::embedded::run(h.shared.clone())));
        h.until("the worker's link registers", || h.shared.lock().runs.linked()).await;
        h
    }

    /// As `new`, with the worker's link never started: it never registers.
    pub(crate) async fn unlinked(tag: &str, world: Value) -> Scratch {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-d1{tag}-{}", cs::new_id().short())));
        let work = dir.0.join("work");
        let bin = dir.0.join("bin");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        // The agent: says where it ran and with what, then waits as one does.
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
        let world_path = dir.0.join("world.json");
        let mut wv = json!({ "sessions": [], "exec_argv": true, "host_id": "host-here", "instance_id": "rex-boot-1", "home": dir.0 });
        for (k, v) in world.as_object().cloned().unwrap_or_default() {
            wv[k] = v;
        }
        std::fs::write(&world_path, wv.to_string()).unwrap();
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");
        let env = crate::settings::EnvGuard::set(&[("WH_REX", Some(&fake)), ("WH_WORLD", Some(&world_path)), ("WH_RUNTIME", Some(Path::new("rex")))]);
        let shared = Shared::new(crate::hub::test_core());
        let mut tasks = vec![tokio::spawn(crate::runtime::rex::follow(shared.clone())), tokio::spawn(crate::runtime::rex::follow_hosts(shared.clone()))];
        let sock = dir.0.join("w.sock");
        let mut settings = crate::worker::Settings::new(wh_bin(), sock.clone());
        settings.path = Some(format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", bin.display()));
        settings.gone_grace = Duration::from_millis(600);
        settings.tick = Duration::from_millis(200);
        let w = crate::worker::Worker::open(
            &dir.0.join("worker"),
            settings,
            Arc::new(crate::worker::observe::MirrorObserve(shared.clone())),
            crate::worker::rex::RexAdapter::open(crate::worker::rex::RexSetting::Cli),
        )
        .unwrap();
        crate::control::embedded::install(&shared, &w).unwrap();
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let app = crate::worker::local::router(w.clone()).layer(axum::Extension(crate::peer::OnSocket));
        tasks.push(tokio::spawn(async move {
            let _ = crate::worker::local::serve(listener, app).await;
        }));
        let h = Scratch { dir, _env: env, work, world: World(world_path), shared, w, tasks };
        h.until("the follower reads fake-rex", || h.w.observe.coverage() == crate::mirror::Coverage::Complete).await;
        let _ = h.w.rex.refresh().await;
        let mut h = h;
        let w = h.w.clone();
        h.tasks.push(tokio::spawn(async move { w.run().await }));
        h.tasks.push(tokio::spawn(super::run(h.shared.clone())));
        h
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

    /// `POST /api/agents/start`, through the hub's own router.
    pub(crate) async fn post_start(&self, body: Value, request: Option<&str>) -> (u16, Value) {
        use tower::ServiceExt;
        let mut req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/agents/start")
            .header("host", "127.0.0.1:7500")
            .header("x-wheelhouse", "1")
            .header("content-type", "application/json");
        if let Some(r) = request {
            req = req.header("x-wh-request-id", r);
        }
        let res = crate::server::router(self.shared.clone()).oneshot(req.body(axum::body::Body::from(body.to_string())).unwrap()).await.unwrap();
        let status = res.status().as_u16();
        let v: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap_or(Value::Null);
        (status, v)
    }

    /// What the stand-in agent ran with: its folder, then its words.
    pub(crate) fn ran(&self) -> Option<Vec<String>> {
        std::fs::read_to_string(self.dir.0.join("ran")).ok().map(|s| s.lines().map(str::to_string).collect())
    }

    fn runs(&self) -> usize {
        let core = self.shared.lock();
        core.store.conn().query_row("SELECT count(*) FROM exec_runs", [], |r| r.get::<_, i64>(0)).unwrap() as usize
    }

    async fn hosted(&self, host: &str) {
        self.until(&format!("{host} is followed"), || self.shared.lock().mirror.host_links.get(host).is_some_and(|l| l.connected)).await;
    }
}

const REQ: &str = "d799ea38df6c4621924c0e6580551bf0";

fn rid(s: &str) -> RequestId {
    RequestId::parse(s).unwrap()
}

// ---- the start route, end to end -------------------------------------------------------

/// T04, T05's happy path, B2, §7.2's start row: `POST /api/agents/start`
/// in a scratch hub runs the real wrapper in a fake-rex pane, which
/// registers, is activated, is admitted (A11) and execs the agent, with its
/// prompt, in its folder. The answer is today's plus the run's, and the
/// docket has exactly one claim. The same request ID again answers for the
/// same run, with no second pane.
#[tokio::test]
async fn a_start_runs_the_real_wrapper_and_claims_once() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Scratch::new("e2e", json!({})).await;
    let before = SUBMITS.load(Ordering::Relaxed);
    let started = std::time::Instant::now();
    let (status, v) = h.post_start(json!({ "app": "claude", "cwd": h.work, "prompt": "  Fix the flaky retry test\n", "title": "" }), Some(REQ)).await;
    assert_eq!(status, 200, "{v}");
    assert!(started.elapsed() < Duration::from_secs(20), "bound on the watch, not a timeout: {:?}", started.elapsed());
    assert!(SUBMITS.load(Ordering::Relaxed) > before, "through submit");
    let d = v["docket"].as_str().unwrap().to_string();
    let block = v["block"].as_str().unwrap().to_string();
    assert_eq!(v["pane"], format!("wheelhouse/{d}"));
    assert_eq!((v["others"].as_u64(), v["attempt"].as_u64(), v["request_id"].as_str()), (Some(0), Some(1), Some(REQ)));
    let run = RunId::parse(v["run"].as_str().unwrap()).unwrap();
    // The agent ran, with its prompt as a prompt, in its folder.
    h.until("the agent ran", || h.ran().is_some_and(|r| r.len() == 3)).await;
    let work = std::fs::canonicalize(&h.work).unwrap().to_string_lossy().into_owned();
    assert_eq!(h.ran().unwrap(), [work.as_str(), "--", "Fix the flaky retry test"]);
    // One pane, the wrapper's, running the agent now.
    let panes = h.world.blocks(None);
    assert_eq!(panes.len(), 1, "{panes:?}");
    assert_eq!(panes[0]["block_id"], block.as_str());
    assert_eq!(panes[0]["argv"][1], "__activate", "the pane started the wrapper, with no task in its argv");
    {
        let core = h.shared.lock();
        let c = core.store.conn();
        let r = cs::run(c, run).unwrap().unwrap();
        assert_eq!((r.status, r.revision, r.origin.as_str(), r.made_docket), (RunStatus::Running, 5, "start", true));
        let a = cs::attempt(c, AttemptRef { run, n: 1 }).unwrap().unwrap();
        assert_eq!((a.kind, a.phase), (AttemptKind::Embedded, AttemptPhase::Running));
        assert_eq!(a.workspace_key.as_deref(), Some(format!("folder:{}:{work}", h.w.worker).as_str()));
        let b = cs::binding_of(c, a.attempt_ref()).unwrap().unwrap();
        assert_eq!((b.state, b.block.as_deref(), b.instance.as_str()), (crate::execution::binding::BindingState::Live, Some(block.as_str()), "host-here"));
        assert!(b.correlation.is_some());
        // The record: the open, run requested, one claim with the run's fields, the prompt.
        assert_eq!(kinds(&core, &d), ["open", "observed", "claim", "note"]);
        let e = entries(&core, &d);
        assert_eq!(e[1].data["event"], "requested");
        assert_eq!(e[1].data["origin"], "start");
        assert_eq!(e[2].data["run"], run.hex());
        assert_eq!(e[2].data["attempt"], 1);
        assert_eq!(e[2].data["worker"], "this-mac");
        assert_eq!(e[2].data["agent"]["block"], block.as_str());
        assert_eq!(e[3].body.as_deref(), Some("Fix the flaky retry test"));
        assert_eq!(core.agents.by_block.get(&block).map(|t| t.docket.as_str()), Some(d.as_str()), "tracked on its run's docket");
        // The embedded worker, enrolled before its link registered, and its Rex.
        let label: String = c.query_row("SELECT label FROM exec_workers WHERE kind = 'embedded'", [], |r| r.get(0)).unwrap();
        assert_eq!(label, "this-mac");
        let rt: String = c.query_row("SELECT worker_id FROM exec_runtimes WHERE instance = 'host-here'", [], |r| r.get(0)).unwrap();
        assert_eq!(rt, h.w.worker.hex(), "one driver per Rex: this Rex is the embedded worker's");
    }
    // The same request again: the same run and pane, no second create, no second claim.
    let (status, again) = h.post_start(json!({ "app": "claude", "cwd": h.work, "prompt": "  Fix the flaky retry test\n", "title": "" }), Some(REQ)).await;
    assert_eq!(status, 200, "{again}");
    assert_eq!((again["run"].as_str(), again["block"].as_str()), (Some(run.hex().as_str()), Some(block.as_str())));
    assert_eq!(h.world.blocks(None).len(), 1);
    assert_eq!(h.runs(), 1);
    assert_eq!(kinds(&h.shared.lock(), &d).iter().filter(|k| *k == "claim").count(), 1);
}

/// A local start whose pane Rex won't make ends not started (A8a, then
/// A8), and the route answers 400 with Rex's own words, as M0 did; the
/// docket made for it is dropped, the reason first.
#[tokio::test]
async fn a_start_rex_wont_make_is_400_with_rexs_words() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Scratch::new("notmade", json!({})).await;
    h.world.edit(|v| v["fail_open"] = json!(true));
    let (status, v) = h.post_start(json!({ "app": "claude", "cwd": h.work, "prompt": "Never made" }), None).await;
    assert_eq!((status, v["code"].as_str()), (400, Some("not_created")), "{v}");
    assert!(v["error"].as_str().unwrap().contains("no Rex server is running"), "{v}");
    assert!(v["error"].as_str().unwrap().starts_with("starting claude in Rex on this Mac: "), "M0's words: {v}");
    let d = v["docket"].as_str().unwrap();
    let core = h.shared.lock();
    assert_eq!(core.store.state(d).unwrap().unwrap().status, "dropped");
    let binds = cs::binds_of(core.store.conn(), AttemptRef { run: RunId::parse(v["run"].as_str().unwrap()).unwrap(), n: 1 }).unwrap();
    assert_eq!(binds.iter().map(|b| b.spawn).collect::<Vec<_>>(), [1, 2], "one more spawn after a definite NotCreated (A8a), then the end (A8)");
}

/// The e2e suites' worlds don't run argvs: fake-rex plays the wrapper
/// there (registers, is activated, execs through the worker's socket), so
/// a scratch `wh serve` starts agents through its worker as a Mac does,
/// and no real program runs. The pane shows the agent after, with the
/// agent's argv for a test to read.
#[tokio::test]
async fn a_world_that_runs_nothing_gets_a_played_wrapper() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Scratch::new("played", json!({ "exec_argv": false })).await;
    let (status, v) = h.post_start(json!({ "app": "codex", "cwd": h.work, "prompt": "Write the changelog" }), None).await;
    assert_eq!(status, 200, "{v}");
    // Admitted first; the played wrapper's exec follows its 200.
    h.until("the pane shows the agent", || h.world.blocks(None).first().is_some_and(|p| p["process"] == "codex")).await;
    let panes = h.world.blocks(None);
    assert_eq!(panes.len(), 1);
    assert_eq!(panes[0]["records"][0]["app"].as_str(), Some("codex"));
    assert_eq!(panes[0]["argv"], json!(["codex", "--", "Write the changelog"]));
    assert!(h.ran().is_none(), "nothing ran");
    let d = v["docket"].as_str().unwrap();
    assert_eq!(kinds(&h.shared.lock(), d).iter().filter(|k| *k == "claim").count(), 1);
}

/// D1-2 (review m1-d1 r1): concurrent starts don't queue behind each
/// other's Rex create. Five starts against a Rex that takes 5 s to open
/// each pane all bind well inside the start's budget; with the creates in
/// turn they'd take 25 s or more.
#[tokio::test]
async fn five_starts_on_a_slow_rex_bind_together() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Scratch::new("five", json!({ "exec_argv": false, "open_delay": 5, "sessions": [{ "session_id": "session:wheelhouse", "label": "wheelhouse", "windows": [] }] })).await;
    h.until("the follower knows the wheelhouse session", || h.shared.lock().mirror.sessions.values().any(|s| s.label == "wheelhouse")).await;
    let t = std::time::Instant::now();
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..5 {
        let (shared, work) = (h.shared.clone(), h.work.clone());
        tasks.spawn(async move {
            let b = crate::control::normalize::Legacy { app: "claude".into(), cwd: work.to_string_lossy().into(), prompt: Some(format!("Start {i}")), ..Default::default() };
            match crate::start::request(&shared, &b, None).await {
                Ok(v) => (200, v),
                Err(a) => (a.status, a.body),
            }
        });
    }
    let answers = tasks.join_all().await;
    let took = t.elapsed();
    for (status, v) in &answers {
        assert_eq!(*status, 200, "{v}");
    }
    assert!(took < Duration::from_secs(20), "five starts took {took:?}: their creates waited on each other");
    assert_eq!(h.world.blocks(None).len(), 5);
}

/// D1-3 (review m1-d1 r1): until the embedded worker's link registers (its
/// boot pass can take 30 s), a start takes M0's path, exactly as before M1:
/// M0's pane, and no run.
#[tokio::test]
async fn a_start_before_the_worker_registers_answers_as_m0() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Scratch::unlinked("unlinked", json!({ "exec_argv": false })).await;
    assert!(!h.shared.lock().runs.linked());
    let (status, v) = h.post_start(json!({ "app": "claude", "cwd": h.work, "prompt": "Before the link" }), None).await;
    assert_eq!(status, 200, "{v}");
    assert!(v.get("run").is_none(), "M0's answer: {v}");
    let panes = h.world.blocks(None);
    assert_eq!(panes.len(), 1);
    assert_eq!(panes[0]["argv"][0], "env", "M0's argv, no wrapper: {}", panes[0]["argv"]);
    assert_eq!(h.runs(), 0);
    // D1-8 on this path too: a blank docket is refused as M0 refused it.
    let (status, v) = h.post_start(json!({ "app": "claude", "cwd": h.work, "docket": " ", "prompt": "x" }), None).await;
    assert_eq!(status, 400, "{v}");
    assert_eq!(v["error"], "no docket  ", "M0's words");
}

/// D1-4: the start's deadline counts from the request, not from accept:
/// with the checks before accept taking 2 s (a slow `rex hosts list`), a
/// start that never binds still answers 502 inside its wait.
#[tokio::test]
async fn the_answers_deadline_counts_from_the_request() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h =
        Scratch::new("deadline", json!({ "hosts": { "mac": { "this_machine": true, "sessions": [] }, "mini": { "home": "/srv", "sessions": [], "host_id": "host-mini" } } })).await;
    h.until("mini is followed", || h.shared.lock().mirror.host_links.get("mini").is_some_and(|l| l.connected)).await;
    h.world.edit(|v| {
        v["hosts_delay"] = json!(2);
        v["hosts"]["mini"]["hold_reply"] = json!(true);
    });
    let b = crate::control::normalize::Legacy { app: "claude".into(), cwd: "/srv/app".into(), host: Some("rex:mini".into()), prompt: Some("Held".into()), ..Default::default() };
    let t = std::time::Instant::now();
    let e = crate::start::request_within(&h.shared, &b, None, Duration::from_secs(4)).await.unwrap_err();
    let took = t.elapsed();
    h.world.edit(|v| v["hosts"]["mini"]["hold_reply"] = json!(false));
    assert_eq!((e.status, e.body["code"].as_str()), (502, Some("outcome_unknown")), "{}", e.body);
    assert!(took < Duration::from_millis(5_000), "answered after {took:?}: its wait began after the 2 s of checks");
}

/// D1-8: M0's words and inputs. An empty or blank docket is refused as M0
/// refused it ("no docket"), with no run; a folder the host can't resolve
/// gets a code.
#[tokio::test]
async fn the_route_keeps_m0s_words_for_a_blank_docket_and_a_bad_folder() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h =
        Scratch::new("m0words", json!({ "hosts": { "mac": { "this_machine": true, "sessions": [] }, "mini": { "home": "/srv", "sessions": [], "host_id": "host-mini" } } })).await;
    h.until("mini is followed", || h.shared.lock().mirror.host_links.get("mini").is_some_and(|l| l.connected)).await;
    for d in ["", "  "] {
        let (status, v) = h.post_start(json!({ "app": "claude", "cwd": h.work, "docket": d, "prompt": "x" }), None).await;
        assert_eq!((status, v["code"].as_str()), (400, Some("not_found")), "{d:?}: {v}");
        assert_eq!(v["error"].as_str().unwrap(), format!("no docket {d}"), "M0's words");
    }
    let (status, v) = h.post_start(json!({ "app": "claude", "host": "rex:mini", "cwd": "git/app", "prompt": "x" }), None).await;
    assert_eq!((status, v["code"].as_str()), (400, Some("invalid_spec")), "{v}");
    assert!(v["error"].as_str().unwrap().contains("folder"), "{v}");
    assert_eq!(h.runs(), 0);
}

/// D1-8: a replay by request ID gets its first answer before any check that
/// could refuse it now: here S10, the host's Rex enrolled since.
#[test]
fn a_replay_is_found_before_the_checks_run() {
    let mut core = crate::control::admit::tests::core();
    let mut spec = crate::control::admit::tests::spec_a();
    spec.placement = Placement::Basic { host: "rex:mini".into() };
    let hosts = BTreeMap::from([("rex:mini".to_string(), "host-mini".to_string())]);
    let first = submit_in(&mut core, &Submitter::Owner, rid(REQ), spec.clone(), None, Origin::Start, PolicyInput::start(), &hosts).unwrap();
    let at = crate::time::now_ms();
    core.store
        .write(|tx| {
            tx.conn().execute(
                "INSERT INTO exec_workers (worker_id, kind, label, enrollment, state, grant_json, created_at, updated_at) VALUES ('a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3', 'host', 'laptop', 1, 'active', '{}', ?1, ?1)",
                [&at],
            )?;
            tx.conn().execute("INSERT INTO exec_runtimes (runtime, instance, worker_id, seen_at) VALUES ('rex', 'host-mini', 'a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3', ?1)", [&at])?;
            Ok(())
        })
        .unwrap();
    let again = submit_in(&mut core, &Submitter::Owner, rid(REQ), spec.clone(), None, Origin::Start, PolicyInput::start(), &hosts).unwrap();
    assert!(again.replayed && again.run == first.run && again.body == first.body);
    let other = submit_in(&mut core, &Submitter::Owner, rid("2c3d4e5f60718293a4b5c6d7e8f90a1b"), spec, None, Origin::Start, PolicyInput::start(), &hosts).unwrap_err();
    assert_eq!(other.code, ErrorCode::RuntimeEnrolled, "a new request is checked");
}

/// §7.2's refusals: 400 with today's words and a code, before any runtime
/// call and with no run kept (T01, I04). A request ID that isn't one is
/// `malformed`.
#[tokio::test]
async fn the_route_refuses_with_todays_words_and_a_code() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Scratch::new("refuse", json!({})).await;
    let (shut, held) = {
        let mut core = h.shared.lock();
        let shut = core.open(&Who::Owner, "Shut", Value::Null).unwrap();
        core.append(&shut, "set", &Who::Owner, None, json!({ "status": "done" })).unwrap();
        let held = core.open(&Who::Owner, "Held", Value::Null).unwrap();
        core.append(&held, "set", &Who::Owner, None, json!({ "hold": "waiting on review" })).unwrap();
        (shut, held)
    };
    let cases = [
        (json!({ "app": "claude", "cwd": h.work, "docket": shut, "prompt": "Refused task" }), "docket_closed", format!("{shut} is done: reopen it first")),
        (json!({ "app": "claude", "cwd": h.work, "docket": held, "prompt": "Refused task" }), "docket_held", format!("{held} is on hold (waiting on review): resume it first")),
        (json!({ "app": "claude", "cwd": h.work, "docket": "D-999", "prompt": "Refused task" }), "not_found", "no docket D-999".into()),
        (json!({ "app": "opencode", "cwd": h.work, "prompt": "Refused task" }), "invalid_spec", "not opencode".into()),
        (json!({ "app": "claude", "cwd": h.dir.0.join("nowhere"), "prompt": "Refused task" }), "invalid_spec", "isn't a folder on this Mac".into()),
    ];
    for (body, code, words) in cases {
        let (status, v) = h.post_start(body.clone(), None).await;
        assert_eq!((status, v["code"].as_str()), (400, Some(code)), "{body}: {v}");
        assert!(v["error"].as_str().unwrap().contains(&words) && !v["error"].as_str().unwrap().ends_with('.'), "{body}: {v}");
    }
    let (status, v) = h.post_start(json!({ "app": "claude", "cwd": h.work }), Some("not-an-id")).await;
    assert_eq!((status, v["code"].as_str()), (400, Some("malformed")), "{v}");
    assert!(h.world.blocks(None).is_empty(), "no pane opened");
    assert!(!h.world.read().to_string().contains("Refused task"), "no task went out");
    assert_eq!(h.runs(), 0, "no run kept");
}

/// §7.2: a start whose pane isn't bound in time answers 502
/// `outcome_unknown` with its docket, run and request ID, never an
/// invented pane. (Here fake-rex doesn't run the wrapper, so it never
/// registers.)
#[tokio::test]
async fn a_start_not_bound_in_time_is_502_outcome_unknown() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Scratch::new("slow", json!({ "exec_argv": false, "play_wrapper": false })).await;
    let b = crate::control::normalize::Legacy { app: "claude".into(), cwd: h.work.to_string_lossy().into(), prompt: Some("Wait for me".into()), ..Default::default() };
    let e = crate::start::request_within(&h.shared, &b, Some(rid(REQ)), Duration::from_secs(3)).await.unwrap_err();
    assert_eq!((e.status, e.body["code"].as_str()), (502, Some("outcome_unknown")), "{}", e.body);
    assert_eq!(e.body["request_id"], REQ);
    assert!(e.body["docket"].as_str().is_some() && e.body["run"].as_str().is_some() && e.body["block"].is_null(), "{}", e.body);
    assert!(e.body["error"].as_str().unwrap().contains("wh run show"), "{}", e.body);
}

/// §7.2's Herdr row (N9, Rex only): a Herdr start keeps M0's body, with
/// no run and nothing through `submit`.
#[tokio::test]
async fn a_herdr_start_takes_the_legacy_path_with_no_run() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Scratch::new("herdr", json!({})).await;
    let before = SUBMITS.load(Ordering::Relaxed);
    let (status, v) = h.post_start(json!({ "app": "claude", "cwd": "~", "host": "herdr:dgx", "prompt": "x" }), None).await;
    assert_eq!(status, 400, "no Herdr here: M0's refusal, {v}");
    assert!(v.get("code").is_none(), "M0's body, as today: {v}");
    assert_eq!(h.runs(), 0);
    assert_eq!(SUBMITS.load(Ordering::Relaxed), before, "not through submit");
}

// ---- basic placement (A30, A31, A31n, A31u, S10) ---------------------------------------

fn mini() -> Value {
    json!({ "hosts": { "mac": { "this_machine": true, "sessions": [] }, "mini": { "home": "/srv", "sessions": [], "host_id": "host-mini" } } })
}

/// §7.2's `rex:<h>` row: a basic placement, born Starting (A30), naming the
/// embedded worker, with no journal and no wrapper; M0's Created takes A31
/// (the binding live, naming the host's Rex by its `host_id`; the claim);
/// the agent gets its brief in its prompt (`prompt_elsewhere`).
#[tokio::test]
async fn a_basic_start_is_the_hubs_with_no_wrapper() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Scratch::new("basic", mini()).await;
    h.hosted("mini").await;
    let before = SUBMITS.load(Ordering::Relaxed);
    let (status, v) = h.post_start(json!({ "app": "claude", "host": "rex:mini", "cwd": "/srv/app", "prompt": "Ship it" }), None).await;
    assert_eq!(status, 200, "{v}");
    assert!(SUBMITS.load(Ordering::Relaxed) > before, "through submit");
    let (d, block) = (v["docket"].as_str().unwrap().to_string(), v["block"].as_str().unwrap().to_string());
    let made = h.world.blocks(Some("mini"));
    assert_eq!(made.len(), 1, "one pane on mini: {made:?}");
    assert!(h.world.blocks(None).is_empty(), "none on this Mac");
    let argv: Vec<String> = serde_json::from_value(made[0]["argv"].clone()).unwrap();
    assert_eq!(&argv[..6], ["/bin/sh", "-c", "exec \"${SHELL:-/bin/sh}\" -i -l -c 'exec \"$@\"' sh \"$@\"", "sh", "claude", "--"]);
    assert!(argv[6].starts_with("Ship it") && argv[6].contains(&format!("docket {d}, on mini")), "its brief comes with it: {}", argv[6]);
    let core = h.shared.lock();
    let c = core.store.conn();
    let run = RunId::parse(v["run"].as_str().unwrap()).unwrap();
    let a = cs::attempt(c, AttemptRef { run, n: 1 }).unwrap().unwrap();
    assert_eq!((a.kind, a.phase, a.worker_id, a.offer_id), (AttemptKind::Basic, AttemptPhase::Running, Some(h.w.worker), None));
    let b = cs::binding_of(c, a.attempt_ref()).unwrap().unwrap();
    assert_eq!((b.instance.as_str(), b.block.as_deref(), b.correlation), ("host-mini", Some(block.as_str()), None));
    let claim = entries(&core, &d).into_iter().find(|e| e.kind == "claim").unwrap();
    assert_eq!((claim.data["agent"]["host"].as_str(), claim.data["run"].as_str()), (Some("rex:mini"), Some(run.hex().as_str())));
    let launches = h.w.read(|t| t.launches()).unwrap();
    assert!(launches.is_empty(), "no journal: {launches:?}");
    // Its end will be signed with the hub's exec-control key (N7): the
    // accept made it ready, outside any transaction (M1-B's B-3).
    assert!(core.keys.iter().any(|k| k.name == "exec-control"));
}

/// N6: M0's other outcomes. NotCreated takes A31n (the docket made for it
/// dropped, with the reason first; a 400 with Rex's words); Unknown takes
/// A31u (the docket stays open, noted with where to look; a 502).
#[tokio::test]
async fn a_basic_starts_other_outcomes_are_a31n_and_a31u() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Scratch::new("basic-no", mini()).await;
    h.hosted("mini").await;
    h.world.edit(|v| v["hosts"]["mini"]["fail_open"] = json!(true));
    let (status, v) = h.post_start(json!({ "app": "claude", "host": "rex:mini", "cwd": "/srv/app", "prompt": "Never starts" }), None).await;
    assert_eq!((status, v["code"].as_str()), (400, Some("not_created")), "{v}");
    assert!(v["error"].as_str().unwrap().contains("no Rex server is running"), "{v}");
    let gone = v["docket"].as_str().unwrap().to_string();
    {
        let core = h.shared.lock();
        let st = core.store.state(&gone).unwrap().unwrap();
        assert_eq!(st.status, "dropped");
        assert!(entries(&core, &gone).iter().any(|e| e.kind == "note" && e.body.as_deref().is_some_and(|b| b.starts_with("Its agent didn't start"))));
        let run = RunId::parse(v["run"].as_str().unwrap()).unwrap();
        let a = cs::attempt(core.store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap();
        assert_eq!((a.outcome, a.end_reason), (Some(Outcome::NotStarted), Some(ReasonCode::NotCreated)));
    }
    h.world.edit(|v| {
        v["hosts"]["mini"]["fail_open"] = json!(false);
        v["hosts"]["mini"]["open_reply"] = json!("lost");
    });
    let (status, v) = h.post_start(json!({ "app": "claude", "host": "rex:mini", "cwd": "/srv/app", "prompt": "Reply lost" }), Some(REQ)).await;
    assert_eq!((status, v["code"].as_str(), v["request_id"].as_str()), (502, Some("outcome_unknown"), Some(REQ)), "{v}");
    assert!(v["error"].as_str().unwrap().contains("stays open: its agent may have started"), "{v}");
    let d = v["docket"].as_str().unwrap().to_string();
    let core = h.shared.lock();
    assert_ne!(core.store.state(&d).unwrap().unwrap().status, "dropped");
    let notes: Vec<_> = entries(&core, &d).into_iter().filter(|e| e.kind == "note" && e.data["start"] == "unknown").collect();
    assert_eq!(notes.len(), 1);
    assert!(notes[0].body.as_deref().unwrap().contains(" on rex:mini before starting another"), "{:?}", notes[0].body);
    let run = RunId::parse(v["run"].as_str().unwrap()).unwrap();
    let a = cs::attempt(core.store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap();
    assert_eq!((a.phase, a.reason, a.prior_phase), (AttemptPhase::Unknown, Some(ReasonCode::CreateUnknown), Some(AttemptPhase::Starting)));
    // Its pending binding, for the tracker's adoption by name (A31a): the
    // pane's name and its host's Rex, no block yet.
    let b = cs::binding_of(core.store.conn(), a.attempt_ref()).unwrap().unwrap();
    assert_eq!(
        (b.state, b.label.as_str(), b.instance.as_str(), b.block.as_deref(), b.correlation),
        (crate::execution::binding::BindingState::Pending, d.as_str(), "host-mini", None, None)
    );
    assert_eq!(notes[0].data["name"], d.as_str(), "M0's note names the same pane");
    assert!(cs::blocking_pen(core.store.conn(), &d).unwrap().is_empty(), "a basic attempt in Unknown never blocks the pen (N6)");
}

/// S10: a basic start on a Rex that's an enrolled worker's runtime is
/// refused, 409 `runtime_enrolled`, before anything is kept or created.
#[tokio::test]
async fn a_basic_start_on_an_enrolled_rex_is_refused() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Scratch::new("s10", mini()).await;
    h.hosted("mini").await;
    {
        let mut core = h.shared.lock();
        core.store
            .write(|tx| {
                let at = crate::time::now_ms();
                tx.conn().execute(
                    "INSERT INTO exec_workers (worker_id, kind, label, enrollment, state, grant_json, created_at, updated_at) VALUES ('a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3', 'host', 'mbp', 1, 'active', '{}', ?1, ?1)",
                    [&at],
                )?;
                tx.conn().execute("INSERT INTO exec_runtimes (runtime, instance, worker_id, seen_at) VALUES ('rex', 'host-mini', 'a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3', ?1)", [&at])?;
                Ok(())
            })
            .unwrap();
    }
    let (status, v) = h.post_start(json!({ "app": "claude", "host": "rex:mini", "cwd": "/srv/app", "prompt": "One driver" }), None).await;
    assert_eq!((status, v["code"].as_str()), (409, Some("runtime_enrolled")), "{v}");
    assert!(v["error"].as_str().unwrap().contains("mbp"), "{v}");
    assert!(h.world.blocks(Some("mini")).is_empty(), "nothing created");
    assert_eq!(h.runs(), 0, "nothing kept");
}

// ---- submit: the owner API's refusals ------------------------------------------------

/// What `submit` refuses before accept: a version it doesn't know, a
/// feature it doesn't know, a pool (no pools yet, §7.5), a shared docket.
#[test]
fn submit_refuses_what_m1_cant_run() {
    let raw = |placement: Value| -> RunRequest {
        serde_json::from_value(json!({
            "v": 1, "request_id": REQ,
            "spec": { "v": 1, "target": { "kind": "new_docket" }, "role": { "kind": "agent" }, "agent": { "app": "claude" },
                      "workspace": { "kind": "folder", "path": "/abs" }, "placement": placement }
        }))
        .unwrap()
    };
    let shared = Shared::new(crate::control::admit::tests::core());
    let mut r = raw(json!({ "mode": "auto" }));
    r.v = 2;
    assert_eq!(submit(&shared, &Submitter::Owner, r, Origin::Api, PolicyInput::start()).unwrap_err().code, ErrorCode::UnsupportedVersion);
    let mut r = raw(json!({ "mode": "auto" }));
    r.requires.insert("gpu".into());
    assert_eq!(submit(&shared, &Submitter::Owner, r, Origin::Api, PolicyInput::start()).unwrap_err().code, ErrorCode::UnsupportedFeature);
    // A folder is on one Mac (§18.5); a pool nobody defined is refused before accept.
    let e = submit(&shared, &Submitter::Owner, raw(json!({ "mode": "pool", "pool": "yard:rex-claude" })), Origin::Api, PolicyInput::start()).unwrap_err();
    assert!(e.code == ErrorCode::InvalidSpec && e.message.contains("A folder is on one Mac"), "{e:?}");
    let mut git = raw(json!({ "mode": "pool", "pool": "gpu" }));
    git.spec.workspace = WorkspaceSpec::Git {
        repo: "acme/api".into(),
        base: None,
        head: crate::execution::ids::GitOid::parse(&"2".repeat(40)).unwrap(),
        mode: IsolationMode::Isolated,
        lineage: None,
    };
    let e = submit(&shared, &Submitter::Owner, git, Origin::Api, PolicyInput::start()).unwrap_err();
    assert_eq!((e.code, e.message.as_str()), (ErrorCode::InvalidSpec, "There's no pool `gpu`."));
    assert_eq!(cs::runs_on(shared.lock().store.conn(), "D-1").unwrap().len(), 0);
}

/// A dispatched run's effective policy (§7.1): the Launch the wrapper
/// execs once activated (A10 needs it), as `wh start` derives it, with the
/// other runtime's pane variables unset and no PATH (the worker's, S6).
#[test]
fn a_dispatched_runs_policy_carries_its_launch() {
    let spec = crate::control::admit::tests::spec_a();
    let p = effective(&spec, &PolicyInput::start(), &BTreeMap::new()).unwrap();
    let l = p.launch.expect("A10 issues no Activate without it");
    assert_eq!(l.argv, ["claude", "--", "Fix the flaky retry test"]);
    assert_eq!(l.cwd, "/Users/you/git/api");
    assert_eq!(l.unset, ["HC_TERMINAL_ID", "HC_SCOPE", "HC_TERMINAL_SOCKET"]);
    assert!(!l.env.contains_key("PATH"));
    assert_eq!((p.session_label.as_str(), p.label.as_deref(), p.shown.as_deref()), ("wheelhouse", None, Some("/Users/you/git/api")));
    // A controller's own argv; a basic run has no Launch (no wrapper there).
    let argv = PolicyInput { launch: LaunchInput::Argv(vec!["wall".into(), "claude".into()]), ..PolicyInput::start() };
    assert_eq!(effective(&spec, &argv, &BTreeMap::new()).unwrap().launch.unwrap().argv, ["wall", "claude"]);
    let mut basic = spec.clone();
    basic.placement = Placement::Basic { host: "rex:mini".into() };
    let hosts = BTreeMap::from([("rex:mini".to_string(), "host-mini".to_string())]);
    let p = effective(&basic, &PolicyInput::start(), &hosts).unwrap();
    assert!(p.launch.is_none());
    assert_eq!(p.shown.as_deref(), Some("mini:/Users/you/git/api"));
    assert_eq!(p.rest["instance"], "host-mini");
}

// ---- placing, and the pen (S8) --------------------------------------------------------

/// The studio passes `docket`'s pen back to mbp: what mbp takes from it.
fn pen_back(core: &Core, docket: &str, studio: &crate::record::Key) -> crate::fleet::store::Wire {
    let head = core.store.state(docket).unwrap().unwrap();
    let mut e = crate::record::Entry::new(docket, "pen", "2026-12-12T21:50:00.000Z", crate::record::entry::Actor::new("hub", "hub@studio"));
    e.data = json!({ "to": "mbp", "request": { "by": "you", "on": "studio", "how": "give" } });
    let env = crate::record::Envelope::sign(&e.to_bytes(), studio).to_string_compact();
    let chain = crate::record::hex::encode(&crate::record::chain::next(&crate::record::chain::parse_chain(&head.head).unwrap(), &crate::record::chain::entry_id(env.as_bytes())));
    crate::fleet::store::Wire { journal: 1, docket: docket.into(), node: "studio".into(), seq: head.entries + 1, chain, envelope: env }
}

/// S8 and its note: a queued run whose docket's pen left while it waited
/// is held `pen_away`, with no attempt and no offer. The pen's return (a
/// change on that docket) wakes the dispatcher, which places it at once.
#[tokio::test]
async fn a_run_whose_pen_left_is_held_and_placed_when_it_returns() {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-d1-pen-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let (mut core, studio) = crate::hub::fleet_tests::mbp_with_studio(&dir);
    crate::control::admit::tests::enroll(&mut core);
    let d = core.open(&Who::Owner, "Moving", json!({ "protocol": "agent" })).unwrap();
    let mut spec = crate::control::admit::tests::spec_a();
    spec.target = Target::Docket { docket: d.clone() };
    // Accepted while the pen was here; placed after it left.
    let acc = accept::submit_in(&mut core, &crate::control::admit::tests::submission(spec, REQ)).unwrap();
    crate::hub::fleet_tests::pen_to_studio(&mut core, &d);
    let shared = Shared::new(core);
    let loop_ = tokio::spawn(run(shared.clone()));
    let held = || {
        let core = shared.lock();
        cs::run(core.store.conn(), acc.run).unwrap().unwrap()
    };
    for _ in 0..100 {
        if held().queue.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let r = held();
    let q = r.queue.clone().expect("held");
    assert_eq!((r.status, q.code), (RunStatus::Queued, ReasonCode::PenAway));
    assert!(q.text.contains("pen is on studio"), "{}", q.text);
    assert!(cs::attempts(shared.lock().store.conn(), acc.run).unwrap().is_empty(), "no attempt");
    assert!(commands(&shared.lock()).is_empty(), "no offer");
    // The pen comes back: placed well before the loop's five-second tick.
    let back = pen_back(&shared.lock(), &d, &studio);
    let t = std::time::Instant::now();
    crate::fleet::follow::take(&shared, "studio", vec![back]).await.unwrap();
    while held().status != RunStatus::Placing {
        assert!(t.elapsed() < Duration::from_secs(3), "not woken by the pen's return");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(held().queue.is_none());
    assert!(commands(&shared.lock()).iter().any(|c| matches!(c.body, Command::Offer(_))), "offered now");
    loop_.abort();
}

/// A1 as success.json counts it: the run placing at revision 2, an
/// embedded attempt offered with its offer and workspace key, its slot
/// charged provisionally, the Offer in the outbox; a reserved attempt then
/// gets its Prepare (once), and a run no worker can take waits, saying why.
#[test]
fn placing_offers_then_prepares_and_a_pin_elsewhere_waits() {
    let mut core = crate::control::admit::tests::core();
    let w = crate::control::admit::tests::worker();
    let acc = accept::submit_in(&mut core, &crate::control::admit::tests::submission(crate::control::admit::tests::spec_a(), REQ)).unwrap();
    place(&mut core, acc.run).unwrap();
    let c = core.store.conn();
    let r = cs::run(c, acc.run).unwrap().unwrap();
    assert_eq!((r.status, r.revision, r.current_n), (RunStatus::Placing, 2, Some(1)));
    let a = cs::attempt(c, AttemptRef { run: acc.run, n: 1 }).unwrap().unwrap();
    assert_eq!((a.kind, a.phase, a.revision), (AttemptKind::Embedded, AttemptPhase::Offered, 1));
    assert_eq!(a.workspace_key.as_deref(), Some(format!("folder:{w}:/Users/you/git/api").as_str()));
    let alloc: String = c.query_row("SELECT state FROM exec_allocations WHERE run_id = ?1", [acc.run.hex()], |x| x.get(0)).unwrap();
    assert_eq!(alloc, "provisional");
    let offer = match &commands(&core)[..] {
        [c] => match &c.body {
            Command::Offer(o) => o.clone(),
            b => panic!("{b:?}"),
        },
        cs => panic!("{cs:?}"),
    };
    assert_eq!((offer.offer, offer.attempt.n, offer.docket.as_str()), (a.offer_id.unwrap(), 1, acc.docket.as_str()));
    // Placing again does nothing: it has an attempt.
    place(&mut core, acc.run).unwrap();
    assert_eq!(commands(&core).len(), 1);
    // Reserved (A2): the dispatcher prepares it, once.
    crate::control::admit::tests::send(&mut core, a.attempt_ref(), &[crate::execution::wire::EventBody::Reserved { offer: offer.offer, workspace: None }]);
    assert!(drive(&mut core).unwrap());
    assert!(!drive(&mut core).unwrap());
    assert_eq!(commands(&core).iter().filter(|c| matches!(c.body, Command::Prepare(_))).count(), 1);
    // A run pinned to a worker this control plane doesn't know waits, saying so.
    let mut pinned = crate::control::admit::tests::spec_a();
    pinned.placement = Placement::Pin { worker: WorkerId::parse("a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3").unwrap(), requires: Default::default() };
    let acc = accept::submit_in(&mut core, &crate::control::admit::tests::submission(pinned, "2c3d4e5f60718293a4b5c6d7e8f90a1b")).unwrap();
    place(&mut core, acc.run).unwrap();
    let r = cs::run(core.store.conn(), acc.run).unwrap().unwrap();
    assert_eq!((r.status, r.queue.map(|q| q.code)), (RunStatus::Queued, Some(ReasonCode::PinnedWorkerOffline)));
    assert!(cs::attempts(core.store.conn(), acc.run).unwrap().is_empty());
}

/// `until_bound` answers from the run's watch: Running with its pane once
/// the attempt runs, Ended once it ended, and Waiting when time's up.
#[tokio::test]
async fn until_bound_answers_running_ended_or_waiting() {
    let mut core = crate::control::admit::tests::core();
    let (acc, _, _) = running(&mut core, REQ, "block:91");
    let queued = accept::submit_in(&mut core, &crate::control::admit::tests::submission(crate::control::admit::tests::spec_a(), "2c3d4e5f60718293a4b5c6d7e8f90a1b")).unwrap();
    let shared = Shared::new(core);
    match until_bound(&shared, acc.run, Duration::from_secs(1)).await {
        Bound::Running { binding, created } => assert_eq!((created.block_id.as_str(), binding.label.as_str()), ("block:91", acc.docket.as_str())),
        b => panic!("{b:?}"),
    }
    match until_bound(&shared, queued.run, Duration::from_millis(300)).await {
        Bound::Waiting { status: RunStatus::Queued, .. } => {}
        b => panic!("{b:?}"),
    }
    // A cancel while it waits ends it, and the waiter hears it at once.
    let waiter = tokio::spawn({
        let shared = shared.clone();
        async move { until_bound(&shared, queued.run, Duration::from_secs(30)).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let t = std::time::Instant::now();
    cancel(&shared, &Submitter::Owner, queued.run, Cancel { expected_revision: None, expected_attempt: None, pane: Pane::Close, reason: None, command: None }).unwrap();
    match waiter.await.unwrap() {
        Bound::Ended(end) => assert_eq!(end.outcome, Outcome::Canceled),
        b => panic!("{b:?}"),
    }
    assert!(t.elapsed() < Duration::from_secs(1), "woken by the watch: {:?}", t.elapsed());
}

// ---- cancels (N3, §7.3, §4.4, T12) ---------------------------------------------------

fn cancel_req(rev: Option<u64>, pane: Pane) -> Cancel {
    Cancel { expected_revision: rev, expected_attempt: None, pane, reason: None, command: None }
}

/// canceled.json's `in_queue` (R2): a run still queued ends at once,
/// canceled, at revision 2, with `cancel-requested` then `ended`, and no
/// runtime call. Then: a second cancel is `already_ended`.
#[test]
fn a_cancel_in_the_queue_ends_the_run() {
    let mut core = crate::control::admit::tests::core();
    let acc = accept::submit_in(&mut core, &crate::control::admit::tests::submission(crate::control::admit::tests::spec_a(), REQ)).unwrap();
    let shared = Shared::new(core);
    let st = cancel(&shared, &Submitter::Owner, acc.run, cancel_req(Some(1), Pane::Close)).unwrap();
    assert_eq!((st.status, st.desired, st.revision, st.outcome), (RunStatus::Ended, Desired::Cancel, 2, Some(Outcome::Canceled)));
    let core = shared.lock();
    let e = entries(&core, &acc.docket);
    let tail: Vec<&str> = e.iter().rev().take(2).rev().map(|x| x.data["event"].as_str().unwrap_or_default()).collect();
    assert_eq!(tail, ["cancel-requested", "ended"]);
    assert_eq!(e[e.len() - 2].data["by"], "you");
    assert!(commands(&core).is_empty());
    drop(core);
    let e = cancel(&shared, &Submitter::Owner, acc.run, cancel_req(None, Pane::Close)).unwrap_err();
    assert_eq!(e.code, ErrorCode::AlreadyEnded);
}

/// stale.json (T12): a cancel against an old revision is refused with the
/// current one, and nothing changes.
#[test]
fn a_stale_cancel_is_refused_with_the_current_revision() {
    let mut core = crate::control::admit::tests::core();
    let (acc, _, _) = running(&mut core, REQ, "block:91");
    let shared = Shared::new(core);
    let e = cancel(&shared, &Submitter::Owner, acc.run, cancel_req(Some(3), Pane::Close)).unwrap_err();
    assert_eq!((e.code, e.revision, e.run), (ErrorCode::StaleRevision, Some(5), Some(acc.run)));
    assert_eq!(e.message, format!("{}/r1 changed since revision 3: it's running now. Look again before canceling.", acc.docket));
    let core = shared.lock();
    let r = cs::run(core.store.conn(), acc.run).unwrap().unwrap();
    assert_eq!((r.desired, r.revision), (Desired::Run, 5));
}

/// canceled.json's embedded attempt (A20): the cancel commits first, the
/// attempt Stopping and the run at revision 6, `cancel-requested` on the
/// record, and a Cancel for its worker on the control lane. A second
/// cancel is a no-op; a command ID replays its first answer, and the same
/// ID for another command conflicts.
#[test]
fn a_cancel_of_an_embedded_run_goes_stopping_and_tells_its_worker() {
    let mut core = crate::control::admit::tests::core();
    let (acc, me, _) = running(&mut core, REQ, "block:91");
    let shared = Shared::new(core);
    let id = crate::execution::ids::CommandId::parse("1f2e3d4c5b6a79880a9b8c7d6e5f4a3b").unwrap();
    let cmd = crate::control::api::OwnerCommand { id, digest: crate::execution::ids::Digest::of(b"cancel, close") };
    let other = crate::control::api::OwnerCommand { id, digest: crate::execution::ids::Digest::of(b"cancel, keep") };
    let st =
        cancel(&shared, &Submitter::Owner, acc.run, Cancel { expected_revision: Some(5), expected_attempt: None, pane: Pane::Close, reason: None, command: Some(cmd.clone()) })
            .unwrap();
    assert_eq!((st.status, st.desired, st.revision), (RunStatus::Stopping, Desired::Cancel, 6));
    {
        let core = shared.lock();
        assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Stopping);
        let last = entries(&core, &acc.docket).pop().unwrap();
        assert_eq!((last.data["event"].as_str(), last.data["by"].as_str()), (Some("cancel-requested"), Some("you")));
        let c = commands(&core).into_iter().find(|c| matches!(c.body, Command::Cancel(_))).expect("a Cancel");
        assert_eq!(c.lane, Lane::Control);
        let Command::Cancel(x) = c.body else { unreachable!() };
        assert!(x.close_pane && x.attempt == me && x.reason == ReasonCode::CanceledByOwner);
    }
    // The same command: its first answer. A second cancel: a no-op.
    let again =
        cancel(&shared, &Submitter::Owner, acc.run, Cancel { expected_revision: Some(5), expected_attempt: None, pane: Pane::Close, reason: None, command: Some(cmd) }).unwrap();
    assert_eq!(again.revision, 6);
    let e = cancel(&shared, &Submitter::Owner, acc.run, Cancel { expected_revision: Some(5), expected_attempt: None, pane: Pane::Keep, reason: None, command: Some(other) })
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RequestConflict);
    let noop = cancel_locked(&mut shared.lock(), &Submitter::Owner, acc.run, cancel_req(None, Pane::Close)).unwrap();
    assert_eq!(noop.revision, 6, "a second cancel on Stopping changes nothing");
    // V13a: but it asks the worker to close the pane again.
    let cancels: Vec<_> = commands(&shared.lock()).into_iter().filter_map(|c| if let Command::Cancel(x) = c.body { Some(x) } else { None }).collect();
    assert_eq!(cancels.len(), 2);
    assert!(cancels[1].close_pane && cancels[1].attempt == me);
}

/// A Quarantined attempt is resolved (A27) or marked lost (A28), never
/// canceled: 409 `invalid_state` (M1-E r2), and nothing changes.
#[test]
fn a_quarantined_attempt_isnt_canceled() {
    let mut core = crate::control::admit::tests::core();
    let (acc, me, _) = running(&mut core, REQ, "block:91");
    core.commit(&[Who::Hub], |tx, s| {
        let r = cs::run(tx.conn(), acc.run)?.unwrap();
        let a = cs::attempt(tx.conn(), me)?.unwrap();
        let step = tr::step(&a.attempt(), &Event::Conflict, Actor::Observer).unwrap();
        admit::apply(tx, s, &r, &a, step, Effects { reason: Some(ReasonCode::StreamConflict), ..Default::default() })
    })
    .unwrap();
    let rev = cs::run(core.store.conn(), acc.run).unwrap().unwrap().revision;
    let shared = Shared::new(core);
    let e = cancel(&shared, &Submitter::Owner, acc.run, cancel_req(None, Pane::Close)).unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidState, "{e:?}");
    assert!(e.message.contains("is quarantined"), "{}", e.message);
    let core = shared.lock();
    assert_eq!(cs::run(core.store.conn(), acc.run).unwrap().unwrap().revision, rev, "nothing changed");
}

/// N3: a cancel with `keep_pane` of a tracker-owned attempt that runs ends
/// it in the cancel's own commit (A19t, `canceled`): `cancel-requested`,
/// the release, `run ended`, in that order, once; Settle for its worker;
/// the tracker forgets the pane. It never enters Stopping.
#[tokio::test]
async fn a_cancel_keeping_the_pane_ends_a_tracker_owned_attempt_in_its_commit() {
    let mut core = crate::control::admit::tests::core();
    let (acc, me, _) = running(&mut core, REQ, "block:91");
    assert!(core.agents.by_block.contains_key("block:91"));
    let shared = Shared::new(core);
    let st = cancel(&shared, &Submitter::Owner, acc.run, cancel_req(Some(5), Pane::Keep)).unwrap();
    assert_eq!((st.status, st.outcome), (RunStatus::Ended, Some(Outcome::Canceled)));
    let core = shared.lock();
    let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
    assert_eq!((a.phase, a.outcome, a.end_reason), (AttemptPhase::Ended, Some(Outcome::Canceled), Some(ReasonCode::CanceledByOwner)));
    let e = entries(&core, &acc.docket);
    let tail: Vec<String> = e.iter().rev().take(3).rev().map(|x| format!("{} {}", x.kind, x.data["event"].as_str().unwrap_or_default())).collect();
    assert_eq!(tail, ["observed cancel-requested", "release ", "observed ended"]);
    assert_eq!(e.iter().filter(|x| x.kind == "release").count(), 1);
    assert!(commands(&core).iter().any(|c| matches!(&c.body, Command::Settle(s) if s.attempt == me && s.outcome == Outcome::Canceled)));
    assert!(!commands(&core).iter().any(|c| matches!(c.body, Command::Cancel(_))), "the worker isn't asked to stop it");
    assert!(!core.agents.by_block.contains_key("block:91"), "the tracker let it go");
}

/// N3: a cancel with `close_pane` of an attached run goes to Stopping, and
/// the control plane closes its pane after the commit; the tracker ends it.
#[tokio::test]
async fn a_cancel_closing_an_attached_runs_pane_closes_it_after_the_commit() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Scratch::new("attach", json!({ "exec_argv": false, "sessions": [{ "session_id": "session:wh", "label": "wheelhouse", "windows": [{ "window_id": "window:1", "label": "D-1", "blocks": [{ "block_id": "block:7", "label": "D-1", "cwd": "/tmp", "process": "claude", "records": [] }] }] }] })).await;
    let run = {
        let mut core = h.shared.lock();
        let d = core.open(&Who::Owner, "Joined", json!({ "protocol": "agent" })).unwrap();
        let x = agent_tx::Attach {
            docket: &d,
            origin: "join",
            principal: "owner",
            role: crate::execution::spec::RoleSpec { kind: crate::execution::spec::RoleKind::Agent, instance: None, label: None, round: None },
            app: crate::execution::spec::AgentApp::ClaudeCode,
            cwd: "/tmp",
            instance: "host-here",
            session: "session:wh",
            window: None,
            block: "block:7",
            label: "D-1",
            agent_session: None,
        };
        let (a, _) = core.commit(&[Who::Hub], |tx, s| agent_tx::attach(tx, s, &x)).unwrap();
        a.unwrap().run.run_id
    };
    let st = cancel(&h.shared, &Submitter::Owner, run, cancel_req(None, Pane::Close)).unwrap();
    assert_eq!(st.status, RunStatus::Stopping);
    h.until("the pane is closed", || h.world.blocks(None).is_empty()).await;
}

/// §7.4's last sentence: a forced pen move cancels the attempts that block
/// it (A20), and names them for its reply.
#[test]
fn a_forced_pen_move_cancels_what_blocks_it() {
    let mut core = crate::control::admit::tests::core();
    let acc = accept::submit_in(&mut core, &crate::control::admit::tests::submission(crate::control::admit::tests::spec_a(), REQ)).unwrap();
    place(&mut core, acc.run).unwrap();
    assert_eq!(cs::blocking_pen(core.store.conn(), &acc.docket).unwrap(), [format!("{}.1", acc.alias)]);
    let done = cancel_blocking(&mut core, &acc.docket).unwrap();
    assert_eq!(done, [format!("{}.1", acc.alias)]);
    let a = cs::attempt(core.store.conn(), AttemptRef { run: acc.run, n: 1 }).unwrap().unwrap();
    assert_eq!(a.phase, AttemptPhase::Stopping);
    assert!(commands(&core).iter().any(|c| matches!(&c.body, Command::Cancel(x) if x.close_pane)));
    assert!(cs::blocking_pen(core.store.conn(), &acc.docket).unwrap().is_empty(), "Stopping doesn't block the pen");
}

// ---- §7.2's grep ----------------------------------------------------------------------

/// WH-FLEET §9's search, as §7.2 gives it: on this head, `rt.open(`,
/// `panes::open`, `open_in(` and `open_role(` are found only in the
/// dispatcher's basic path and the Herdr legacy branch (both through
/// `start::open`), Review's unchanged launch sites (`review::panes`,
/// `review::rounds`), and Build's (`build::steps`, `address`, `prereview`).
/// The worker path creates through `worker::rex::RexAdapter` only.
#[test]
fn the_launch_sites_are_only_the_ones_section_7_2_names() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let patterns = ["rt.open(", "panes::open", "open_in(", "open_role("];
    let mut found: Vec<String> = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
                continue;
            }
            let rel = p.strip_prefix(&root).unwrap().to_string_lossy().into_owned();
            if !rel.ends_with(".rs") || rel.ends_with("tests.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap();
            // Code only: a module's tests are below its `#[cfg(test)]`.
            let code = text.split("\n#[cfg(test)]").next().unwrap_or_default();
            for l in code.lines() {
                let t = l.trim_start();
                if t.starts_with("//") {
                    continue;
                }
                if patterns.iter().any(|p| t.contains(p)) {
                    found.push(rel.clone());
                }
            }
        }
    }
    found.sort();
    let allowed = ["build/address.rs", "build/prereview.rs", "build/steps.rs", "review/panes.rs", "review/rounds.rs", "start.rs"];
    let unexpected: Vec<&String> = found.iter().filter(|f| !allowed.contains(&f.as_str())).collect();
    assert!(unexpected.is_empty(), "a launch outside the dispatcher, Review, Build and Herdr's legacy branch: {unexpected:?}");
    // start.rs opens a pane in one place: `start::open`, for the basic path and the Herdr legacy branch.
    assert_eq!(found.iter().filter(|f| f.as_str() == "start.rs").count(), 1, "{found:?}");
    let start = std::fs::read_to_string(root.join("start.rs")).unwrap();
    assert!(start.contains("let opened = open(&plan.host,") && start.contains("let opened = open(&host, bin, app,"), "both through start::open");
    // The worker creates through its adapter, never a runtime's open.
    let worker = std::fs::read_to_string(root.join("worker/commands.rs")).unwrap();
    assert!(worker.contains("w.rex.create(&req)"), "the worker creates through its adapter");
}

/// M1-D2's open item, the lead's option (b) (review m1-d1 r1 §4): a run
/// on a docket whose pane isn't tracked yet (here placed, its offer out)
/// is canceled before the docket is shared, on its own record, so it never
/// reaches an admission the alias would refuse.
#[tokio::test]
async fn a_share_cancels_the_runs_not_yet_on_a_pane() {
    let mut core = crate::control::admit::tests::core();
    let d = core.open(&crate::hub::Who::Owner, "Retry webhooks", json!({ "protocol": "none" })).unwrap();
    let mut spec = crate::control::admit::tests::spec_a();
    spec.target = Target::Docket { docket: d.clone() };
    let acc = submit_in(&mut core, &Submitter::Owner, rid(REQ), spec, None, Origin::Start, PolicyInput::start(), &BTreeMap::new()).unwrap();
    assert_eq!(cs::run(core.store.conn(), acc.run).unwrap().unwrap().status, RunStatus::Placing);
    // The share's cancel is `clear_for_share`'s (V13d); here no worker
    // ends the run, so the wait refuses, and the cancel stands.
    let shared = Shared::new(core);
    assert!(clear_for_share(&shared, &d, Duration::from_millis(300)).await.is_err());
    let core = shared.lock();
    let r = cs::run(core.store.conn(), acc.run).unwrap().unwrap();
    assert_eq!(r.desired, Desired::Cancel, "canceled before the share");
    let e = entries(&core, &d);
    assert!(e.iter().any(|x| x.data["event"] == "cancel-requested" && x.data["run"] == acc.run.hex()), "on {d}'s own record");
}

/// R2-1, path 2 (V11a): a cancel of a run already at `desired = cancel` is a
/// no-op 200 in every phase. Here A31us's state (Unknown, from Stopping):
/// before V11 a second cancel took A20 again, a second `cancel-requested`,
/// back to Stopping.
#[test]
fn r3_v11a_a_second_cancel_of_a_canceled_run_writes_nothing() {
    let mut core = crate::control::admit::tests::core();
    let (acc, me) = crate::agents::run_tests::basic_unknown_run(&mut core, "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdce", "rex:mini");
    let first = cancel_locked(&mut core, &Submitter::Owner, acc.run, Cancel::plain(Pane::Close, None)).unwrap();
    let n = entries(&core, &acc.docket).len();
    let again = cancel_locked(&mut core, &Submitter::Owner, acc.run, Cancel::plain(Pane::Close, None)).unwrap();
    assert_eq!(again.revision, first.revision, "nothing written");
    assert_eq!(entries(&core, &acc.docket).len(), n, "one cancel-requested");
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Unknown);
}

// ==== Review m1-d1 r2: V11d, the share ====

/// A local start, accepted and placed through the dispatcher (no route).
fn start_here(h: &Scratch, prompt: &str) -> (RunId, String) {
    let b = crate::control::normalize::Legacy { app: "claude".into(), cwd: h.work.to_string_lossy().into(), prompt: Some(prompt.into()), ..Default::default() };
    let worker = h.shared.lock().runs.embedded();
    let spec = crate::control::normalize::legacy(&b, &crate::control::normalize::Ctx::here(worker)).unwrap();
    let acc = submit_spec(&h.shared, &Submitter::Owner, RequestId(cs::new_id()), spec, None, Origin::Start, PolicyInput::start(), &BTreeMap::new()).unwrap();
    (acc.run, acc.docket)
}

fn current(h: &Scratch, run: RunId) -> cs::AttemptRow {
    let c = h.shared.lock();
    let r = cs::run(c.store.conn(), run).unwrap().unwrap();
    cs::attempt(c.store.conn(), AttemptRef { run, n: r.current_n.unwrap() }).unwrap().unwrap()
}

/// R2-2 (V11d): a share with an embedded run starting on the docket (Rex
/// slow to open its pane). The share cancels it and waits, without the
/// lock, for it to end: it ends `canceled`, once, before the alias, and no
/// pane is left in Rex.
#[tokio::test]
async fn r3_v11d_a_share_cancels_a_starting_run_and_waits_for_it_to_end() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Scratch::new("v11dstart", json!({ "open_delay": 2 })).await;
    let (run, d) = start_here(&h, "Started as it's shared");
    h.until("it's starting", || current(&h, run).phase == AttemptPhase::Starting).await;
    clear_for_share(&h.shared, &d, Duration::from_secs(30)).await.unwrap();
    let a = current(&h, run);
    assert_eq!((a.phase, a.outcome), (AttemptPhase::Ended, Some(crate::execution::codes::Outcome::Canceled)));
    let ended = entries(&h.shared.lock(), &d).into_iter().filter(|e| e.data["event"] == "ended").count();
    assert_eq!(ended, 1, "one run ended, on its own record");
    h.until("no pane left in Rex", || h.world.blocks(None).is_empty()).await;
}

/// V11d: a run canceled for the share that doesn't end within the wait
/// refuses the share, naming it and what to do.
#[tokio::test]
async fn r3_v11d_a_run_that_wont_end_refuses_the_share() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Scratch::new("v11dslow", json!({ "open_delay": 6 })).await;
    let (run, d) = start_here(&h, "Slow to stop");
    h.until("it's starting", || current(&h, run).phase == AttemptPhase::Starting).await;
    let alias = cs::run(h.shared.lock().store.conn(), run).unwrap().unwrap().alias();
    let e = clear_for_share(&h.shared, &d, Duration::from_millis(500)).await.unwrap_err();
    assert!(e.starts_with(&format!("{d} wasn't shared: ")) && e.contains(&format!("{alias} (stopping)")) && e.contains(&format!("wh run show {alias}")), "{e}");
    h.until("it ends after all", || current(&h, run).phase == AttemptPhase::Ended).await;
}

/// R2-1 by the share (V11d): a basic run whose create's outcome is unknown
/// is canceled (A20u: it stays Unknown); its pane doesn't turn up within
/// the wait, so it's marked lost (A28), `via: share`, held until absence
/// proof, and audited `shared`. One `run ended`.
#[tokio::test]
async fn r3_v11d_a_basic_unknown_run_is_marked_lost_by_the_share() {
    let mut core = crate::control::admit::tests::core();
    let (acc, me) = crate::agents::run_tests::basic_unknown_run(&mut core, "abababababababababababababababac", "rex:mini");
    let shared = Shared::new(core);
    clear_for_share(&shared, &acc.docket, Duration::from_millis(300)).await.unwrap();
    // V13d: marked lost in the hold that makes the alias.
    settle_for_share(&mut shared.lock(), &acc.docket).unwrap();
    let core = shared.lock();
    let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
    assert_eq!((a.phase, a.outcome, a.held), (AttemptPhase::Ended, Some(crate::execution::codes::Outcome::Lost), true));
    let ends: Vec<_> = entries(&core, &acc.docket).into_iter().filter(|e| e.data["event"] == "ended").collect();
    assert_eq!(ends.len(), 1);
    assert_eq!((ends[0].data["outcome"].as_str(), ends[0].data["via"].as_str()), (Some("lost"), Some("share")));
    let why: String = core.store.conn().query_row("SELECT reason FROM exec_audit WHERE action = 'mark_lost'", [], |r| r.get(0)).unwrap();
    assert_eq!(why, "shared");
}

// ==== Review m1-d1 r2: R2-8 ====

/// R2-8: a replay by request ID is found before every check in the route,
/// the legacy routing included. After a restart, inside the window before
/// the worker's link registers, the same request gets its first run's
/// answer, and no second agent starts.
#[tokio::test]
async fn r3_r2_8_a_replay_in_the_unlinked_window_starts_no_second_agent() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Scratch::new("r28replay", json!({})).await;
    let id = "e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0";
    let (status, first) = h.post_start(json!({ "app": "claude", "cwd": h.work, "prompt": "Once" }), Some(id)).await;
    assert_eq!(status, 200, "{first}");
    h.shared.lock().runs.unlink();
    let (status, again) = h.post_start(json!({ "app": "claude", "cwd": h.work, "prompt": "Once" }), Some(id)).await;
    assert_eq!(status, 200, "{again}");
    assert_eq!((again["run"].as_str(), again["block"].as_str()), (first["run"].as_str(), first["block"].as_str()), "its first answer");
    assert_eq!(h.world.blocks(None).len(), 1, "no second agent");
    assert_eq!(h.runs(), 1);
}

/// R2-8: what a route is told of a run (`why`, `uncertain`) is kept only
/// while a route waits on it, and goes once the run ended with none
/// waiting: the dispatcher's pass prunes it.
#[test]
fn r3_r2_8_what_a_route_is_told_goes_once_its_run_ended() {
    let mut core = crate::control::admit::tests::core();
    let acc = crate::control::accept::submit_in(&mut core, &crate::control::admit::tests::submission(crate::control::admit::tests::spec_a(), REQ)).unwrap();
    core.runs.why_for_route(acc.run, "no route waits".into());
    assert!(core.runs.take_why(acc.run).is_none(), "nothing kept with no route waiting");
    core.runs.set_why(acc.run, "kept for a route".into());
    core.runs.set_uncertain(acc.run);
    cancel_locked(&mut core, &Submitter::Owner, acc.run, Cancel::plain(Pane::Close, None)).unwrap();
    assert_eq!(cs::run(core.store.conn(), acc.run).unwrap().unwrap().status, RunStatus::Ended, "R2: ended in the queue");
    let shared = Shared::new(core);
    let _ = pass(&shared);
    let mut core = shared.lock();
    assert!(core.runs.take_why(acc.run).is_none() && !core.runs.take_uncertain(acc.run), "pruned once it ended");
}

// ==== M1-F: T12, a cancel at every phase ====

/// The phases T12 cancels at (M1-F's brief, item 4).
#[derive(Clone, Copy, Debug, PartialEq)]
enum T12 {
    Queued,
    Offered,
    Reserved,
    Preparing,
    /// Starting, the wrapper registered and waiting: its Activate withheld
    /// while the docket is held (A10).
    Waiting,
    /// Starting after its Activate was issued, before the exec.
    Activated,
    Running,
    /// Unknown: the create's outcome uncertain (A9).
    Unknown,
    Quarantined,
}

/// T12 (§14.2): a cancel at every phase, with `keep_pane` and `close_pane`,
/// against the control plane, the embedded worker's answers played as §8
/// gives them. Each run ends exactly once, `canceled`, and the pane is
/// asked for as §7.3 says:
/// - queued: R2, at once, with no runtime call;
/// - offered to activated, and unknown: A20, then the worker's
///   `Stopped {never_started}` (A21). An agent that never ran has nothing
///   to keep, so its Cancel says `close_pane` either way, but for an
///   unknown one, whose agent may run;
/// - running, `keep_pane`: ended in the cancel's own commit (A19t, N3),
///   the worker told to settle, never to close; `close_pane`: the worker
///   closes it, and the tracker ends it as it goes (A19t);
/// - quarantined: refused (A27 and A28 resolve it), and the owner's
///   mark-lost then ends it once, `lost`.
///
/// A second cancel of the ended run is `already_ended`. Only an agent that
/// ran has a claim and a release, one each.
#[test]
fn t12_a_cancel_at_every_phase_ends_once() {
    use crate::control::admit::tests::{bound, core, offer, registered, reserved_and_prepared, send, spec_a, submission};
    use crate::execution::wire::{EventBody, WorkspaceDisposition};
    let phases = [T12::Queued, T12::Offered, T12::Reserved, T12::Preparing, T12::Waiting, T12::Activated, T12::Running, T12::Unknown, T12::Quarantined];
    let mut i = 0;
    for at in phases {
        for pane in [Pane::Keep, Pane::Close] {
            i += 1;
            let what = format!("T12 {at:?}, {pane:?}");
            let req = format!("{:032x}", 0x7120_0000_u64 + i);
            let block = format!("block:t12-{i}");
            let mut core = core();
            let (acc, me) = match at {
                T12::Queued => (accept::submit_in(&mut core, &submission(spec_a(), &req)).unwrap(), None),
                T12::Offered | T12::Reserved | T12::Preparing => {
                    let acc = accept::submit_in(&mut core, &submission(spec_a(), &req)).unwrap();
                    let a = offer(&mut core, acc.run);
                    let me = a.attempt_ref();
                    if at != T12::Offered {
                        send(&mut core, me, &[EventBody::Reserved { offer: a.offer_id.unwrap(), workspace: None }]);
                    }
                    if at == T12::Preparing {
                        send(&mut core, me, &[EventBody::Preparing { lease_ms: 60_000 }]);
                    }
                    (acc, Some(me))
                }
                T12::Waiting => {
                    let (acc, me, bind) = reserved_and_prepared(&mut core, &req);
                    core.append(&acc.docket, "set", &Who::Owner, None, json!({ "hold": "T12" })).unwrap();
                    send(&mut core, me, &[bound(&bind, &block), EventBody::Registered { binding: bind.binding, block: block.clone() }]);
                    assert!(!commands(&core).iter().any(|c| matches!(c.body, Command::Activate(_))), "{what}: withheld");
                    (acc, Some(me))
                }
                T12::Activated => {
                    let (acc, me, _, _) = registered(&mut core, &req, &block);
                    (acc, Some(me))
                }
                T12::Running => {
                    let (acc, me, _) = running(&mut core, &req, &block);
                    (acc, Some(me))
                }
                T12::Unknown => {
                    let (acc, me, bind) = reserved_and_prepared(&mut core, &req);
                    send(&mut core, me, &[EventBody::CreateUncertain { binding: bind.binding, why: "the reply was lost".into() }]);
                    (acc, Some(me))
                }
                T12::Quarantined => {
                    let (acc, me) = crate::control::api::tests::quarantined(&mut core, &req, &block);
                    (acc, Some(me))
                }
            };
            let want = match (at, me) {
                (T12::Queued, _) => AttemptPhase::Ended,
                (_, Some(me)) => cs::attempt(core.store.conn(), me).unwrap().unwrap().phase,
                _ => unreachable!(),
            };
            let expected = match at {
                T12::Queued => AttemptPhase::Ended,
                T12::Offered => AttemptPhase::Offered,
                T12::Reserved => AttemptPhase::Reserved,
                T12::Preparing => AttemptPhase::Preparing,
                T12::Waiting | T12::Activated => AttemptPhase::Starting,
                T12::Running => AttemptPhase::Running,
                T12::Unknown => AttemptPhase::Unknown,
                T12::Quarantined => AttemptPhase::Quarantined,
            };
            assert_eq!(want, expected, "{what}: at its phase");
            let before = commands(&core).len();
            let res = cancel_locked(&mut core, &Submitter::Owner, acc.run, cancel_req(None, pane));
            let sent: Vec<Command> = commands(&core).into_iter().skip(before).map(|c| c.body).collect();
            let cancels: Vec<&wire::Cancel> = sent.iter().filter_map(|c| if let Command::Cancel(x) = c { Some(x) } else { None }).collect();
            let mut outcome = Outcome::Canceled;
            match at {
                T12::Queued => {
                    assert_eq!(res.unwrap().status, RunStatus::Ended, "{what}: R2");
                    assert!(sent.is_empty(), "{what}: no runtime call");
                }
                T12::Running if pane == Pane::Keep => {
                    assert_eq!(res.unwrap().status, RunStatus::Ended, "{what}: ended in its commit (N3)");
                    assert!(cancels.is_empty(), "{what}: the worker isn't asked to stop it");
                    assert!(sent.iter().any(|c| matches!(c, Command::Settle(s) if s.outcome == Outcome::Canceled)), "{what}: Settle");
                    assert!(!core.agents.by_block.contains_key(&block), "{what}: the tracker let it go, the pane kept");
                }
                T12::Running => {
                    assert_eq!(res.unwrap().status, RunStatus::Stopping, "{what}: A20");
                    assert!(cancels.len() == 1 && cancels[0].close_pane, "{what}: {cancels:?}");
                    // The worker closes it; the tracker ends it as it goes.
                    crate::agents::gone_for_good(&mut core, &block);
                }
                T12::Quarantined => {
                    let e = res.unwrap_err();
                    assert_eq!(e.code, ErrorCode::InvalidState, "{what}: {e:?}");
                    assert!(sent.is_empty(), "{what}");
                    assert_ne!(cs::run(core.store.conn(), acc.run).unwrap().unwrap().status, RunStatus::Ended, "{what}: not by a cancel");
                    // The owner marks it lost (A28), as the refusal says.
                    let me = me.unwrap();
                    core.commit(&[Who::Hub, Who::Owner], |tx, s| {
                        let (r, a) = (cs::run(tx.conn(), acc.run)?.unwrap(), cs::attempt(tx.conn(), me)?.unwrap());
                        let step = tr::step(&a.attempt(), &Event::MarkLost, Actor::Owner).unwrap();
                        let fx = Effects {
                            end: Some(admit::End::new(Outcome::Lost, ReasonCode::Lost)),
                            by: Some(s.owner().to_string()),
                            hold: true,
                            release: Some(json!({ "reason": "marked lost", "block": block })),
                            ..Default::default()
                        };
                        admit::apply(tx, s, &r, &a, step, fx)
                    })
                    .unwrap();
                    outcome = Outcome::Lost;
                }
                _ => {
                    assert_eq!(res.unwrap().status, RunStatus::Stopping, "{what}: A20");
                    let close = pane == Pane::Close || at != T12::Unknown;
                    assert!(cancels.len() == 1 && cancels[0].close_pane == close, "{what}: close_pane {close}: {cancels:?}");
                    send(&mut core, me.unwrap(), &[EventBody::Stopped { never_started: true, process_gone: false, workspace: WorkspaceDisposition::Released }]);
                }
            }
            let r = cs::run(core.store.conn(), acc.run).unwrap().unwrap();
            assert_eq!((r.status, r.outcome), (RunStatus::Ended, Some(outcome)), "{what}: the run");
            if let Some(me) = me {
                let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
                assert_eq!((a.phase, a.outcome), (AttemptPhase::Ended, Some(outcome)), "{what}: the attempt");
            }
            let e = entries(&core, &acc.docket);
            assert_eq!(e.iter().filter(|x| x.kind == "observed" && x.data["event"] == "ended").count(), 1, "{what}: one run ended");
            let ran = at == T12::Running || at == T12::Quarantined;
            let n = |k: &str| e.iter().filter(|x| x.kind == k).count();
            assert_eq!((n("claim"), n("release")), if ran { (1, 1) } else { (0, 0) }, "{what}: claims and releases");
            let again = cancel_locked(&mut core, &Submitter::Owner, acc.run, cancel_req(None, pane)).unwrap_err();
            assert_eq!(again.code, ErrorCode::AlreadyEnded, "{what}: ended once");
        }
    }
}

/// R3-2, S3, N2 (M1-F): `kill_pane_pid` checks both the pid's command and
/// test ownership in one `ps` call before signaling it, so a reused pid never
/// kills an unrelated process, a real `claude`, or another test's stand-in.
#[test]
fn r3_2_kill_pane_pid_checks_the_command_before_killing() {
    let owner = Path::new("/tmp/wh-test-own");
    assert!(is_pane_program("sleep /tmp/wh-test-own/bin/sleep 600", owner));
    assert!(is_pane_program("sleep /tmp/wh-test-own/real/claude 3600", owner));
    assert!(is_pane_program("wh /tmp/wh __activate --correlation c1 --socket /tmp/wh-test-own/w.sock", owner));
    assert!(is_pane_program("sh /bin/sh -c exec /tmp/wh-test-own/bin/sleep 30", owner));
    assert!(is_pane_program("sh /bin/sh /tmp/wh-test-own/bin/claude --arg", owner));
    assert!(!is_pane_program("sleep /bin/sleep 600", owner), "unowned sleep");
    assert!(!is_pane_program("claude /usr/local/bin/claude --resume x", owner), "real claude");
    assert!(!is_pane_program("wh /tmp/wh __activate --correlation c1 --socket /tmp/wh-other/w.sock", owner), "other test wrapper");
    assert!(!is_pane_program("sleep /tmp/wh-test-owner/bin/sleep 600", owner), "prefix collision");
    assert!(!is_pane_program("bash /bin/bash scripts/fake-rex run /tmp/wh-test-own/world.json", owner));
    assert!(!is_pane_program("jq jq -c . /tmp/wh-test-own/world.json", owner));
    assert!(!is_pane_program("wh /tmp/wh serve /tmp/wh-test-own", owner));
    assert!(!is_pane_program("cat /bin/cat /tmp/wh-test-own/f", owner));

    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-killown-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();

    // An unrelated live process isn't killed.
    let mut unrelated = std::process::Command::new("/bin/cat").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).spawn().unwrap();
    kill_pane_pid(u64::from(unrelated.id()), &dir.0);
    std::thread::sleep(Duration::from_millis(50));
    assert!(unrelated.try_wait().unwrap().is_none(), "unrelated process must not be killed");
    let _ = unrelated.kill();
    let _ = unrelated.wait();

    // Even a bare `/bin/sleep` outside this test's dir isn't killed (S3).
    let mut outsider = std::process::Command::new("/bin/sleep").arg("60").spawn().unwrap();
    kill_pane_pid(u64::from(outsider.id()), &dir.0);
    std::thread::sleep(Duration::from_millis(50));
    let alive = outsider.try_wait().unwrap().is_none();
    let _ = outsider.kill();
    let _ = outsider.wait();
    assert!(alive, "unowned /bin/sleep must not be killed");

    // A stand-in pane program owned by this test dir IS killed.
    let owned_sleep = dir.0.join("sleep");
    std::os::unix::fs::symlink("/bin/sleep", &owned_sleep).unwrap();
    let mut standin = std::process::Command::new(&owned_sleep).arg("60").spawn().unwrap();
    kill_pane_pid(u64::from(standin.id()), &dir.0);
    let status = standin.wait().unwrap();
    assert!(!status.success(), "owned stand-in sleep should be killed");
}
