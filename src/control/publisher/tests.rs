use super::*;

use std::collections::BTreeSet;
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use crate::clock::{Clock, FakeClock};
use crate::control::effects::{Proposal, authorize_checked, propose_at, retry_in};
use crate::control::hooks::{EffectHook, Registry};
use crate::control::outbox;
use crate::execution::effect::{Basis, BasisKind, EffectView, ParentField, ParentRef, effect_marker};
use crate::execution::ids::{AttemptRef, Digest, Id128, RunId, WorkerId};
use crate::execution::wire::{CheckDef, Command as WireCmd, Finish, Lane, ReleaseLineage, RunChecks};
use crate::hub::{TestDir, test_core};
use crate::store::Store;

fn fake_gh_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-gh")
}

fn oid(s: &str) -> GitOid {
    GitOid::parse(s).unwrap()
}

fn approval(detail: &str) -> Basis {
    Basis { kind: BasisKind::Approval, entry: None, detail: detail.into() }
}

fn policy_basis(detail: &str) -> Basis {
    Basis { kind: BasisKind::Policy, entry: None, detail: detail.into() }
}

fn git_sync(cwd: &Path, args: &[&str]) -> String {
    let out = StdCommand::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@acme.test")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@acme.test")
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Stand up an isolated test world: FakeClock, Shared hub, fake-gh state dir,
/// bare repo at `$WH_GIT_BASE/acme/api.git`, an agent checkout (which the
/// publisher must never touch under V20), a publisher `state_dir`, and a
/// verified git bundle with a real commit on `wh/D-40`.
struct TestWorld {
    _dir: TestDir,
    state_dir: PathBuf,
    gh_dir: PathBuf,
    git_base: PathBuf,
    checkout: PathBuf,
    bare: PathBuf,
    clock: Arc<FakeClock>,
    shared: Shared,
    cred: Arc<GhCredential>,
    base_sha: GitOid,
    tip_sha: GitOid,
    bundle_bytes: Vec<u8>,
    bundle_digest: Digest,
}

impl TestWorld {
    fn new(tag: &str, start_wall: &str) -> Self {
        let dir = TestDir(std::env::temp_dir().join(format!("wh-pub-{tag}-{}", cs::new_id().hex())));
        let state_dir = dir.join("state");
        let gh_dir = dir.join("gh");
        let git_base = dir.join("origin");
        let bare = git_base.join("acme/api.git");
        let work = dir.join("work");
        let checkout = dir.join("agent-checkout");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&gh_dir).unwrap();
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(gh_dir.join("login"), "you\n").unwrap();

        // Bare remote + initial main commit.
        git_sync(&bare, &["init", "--bare", "-b", "main"]);
        git_sync(&work, &["init", "-b", "main"]);
        std::fs::write(work.join("README.md"), "hello\n").unwrap();
        git_sync(&work, &["add", "README.md"]);
        git_sync(&work, &["commit", "-m", "init"]);
        let base_sha = oid(&git_sync(&work, &["rev-parse", "HEAD"]));
        git_sync(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git_sync(&work, &["push", "origin", "main"]);

        // Agent-reachable checkout (never used by the publisher under V20).
        git_sync(&dir.0, &["clone", bare.to_str().unwrap(), checkout.to_str().unwrap()]);

        // Feature commit on `wh/D-40` packed into a bundle (never pushed yet).
        git_sync(&work, &["checkout", "-b", "wh/D-40"]);
        std::fs::write(work.join("retry.rs"), "pub fn bound() {}\n").unwrap();
        git_sync(&work, &["add", "retry.rs"]);
        git_sync(&work, &["commit", "-m", "fix(pay): bound the retry"]);
        let tip_sha = oid(&git_sync(&work, &["rev-parse", "HEAD"]));
        let bundle_path = dir.join("feature.bundle");
        git_sync(&work, &["bundle", "create", bundle_path.to_str().unwrap(), "wh/D-40"]);
        let bundle_bytes = std::fs::read(&bundle_path).unwrap();
        let bundle_digest = Digest::of(&bundle_bytes);

        let clock = Arc::new(FakeClock::at(start_wall));
        let mut core = test_core();
        core.clock = clock.clone();
        // Store the bundle blob in the hub store (bare hex key).
        core.store.put_blob(bundle_digest.hex(), &bundle_bytes, start_wall).unwrap();
        let shared = Shared::new(core);

        let fake_gh_env = ["WH", "FAKE", "GH"].join("_");
        let cred = Arc::new(GhCredential {
            gh_override: Some(fake_gh_path()),
            gh_config_dir: Some(push::gh_config_dir(&state_dir)),
            owner_gh_dir: Some(gh_dir.join("owner-gh")),
            extra_env: vec![(fake_gh_env, gh_dir.to_string_lossy().into_owned()), ("WH_GIT_BASE".into(), git_base.to_string_lossy().into_owned())],
        });

        TestWorld { _dir: dir, state_dir, gh_dir, git_base, checkout, bare, clock, shared, cred, base_sha, tip_sha, bundle_bytes, bundle_digest }
    }

    fn pub_clone(&self) -> PathBuf {
        push::bare_clone_path(&self.state_dir, "acme/api").unwrap()
    }

    #[cfg(unix)]
    fn chmod_0700_pub_chain(&self, clone_dir: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let mut p = Some(clone_dir);
        while let Some(dir) = p {
            if dir.exists() {
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            }
            if dir.file_name().and_then(|n| n.to_str()) == Some("publisher") {
                break;
            }
            p = dir.parent();
        }
    }

    fn writes(&self) -> Vec<Value> {
        let p = self.gh_dir.join("writes.jsonl");
        let Ok(raw) = std::fs::read_to_string(p) else { return Vec::new() };
        raw.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    fn writes_of(&self, kind: &str) -> usize {
        self.writes().iter().filter(|v| v["kind"].as_str() == Some(kind)).count()
    }

    fn bare_ref(&self, branch: &str) -> Option<String> {
        let out = StdCommand::new("git").args(["--git-dir", self.bare.to_str().unwrap(), "rev-parse", &format!("refs/heads/{branch}")]).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn sync_fake_gh_now(&self) {
        let wall = self.clock.wall();
        let dt = crate::time::parse(&wall).unwrap();
        std::fs::write(self.gh_dir.join("now"), format!("{}", dt.unix_timestamp())).unwrap();
    }

    async fn boot_publisher(&self, kill_switch: Option<Arc<AtomicBool>>, reg: Option<Arc<Registry>>) -> Publisher {
        Publisher::boot_with(self.shared.clone(), self.cred.clone(), Some(self.state_dir.clone()), kill_switch, reg).await.unwrap()
    }
}

struct CountingHook {
    calls: AtomicUsize,
    seen: Mutex<Vec<(EffectId, EffectState)>>,
}

impl CountingHook {
    fn new() -> Arc<Self> {
        Arc::new(Self { calls: AtomicUsize::new(0), seen: Mutex::new(Vec::new()) })
    }
}

impl EffectHook for CountingHook {
    fn settled<'a>(&'a self, shared: &'a Shared, e: &'a EffectView) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            // Confirm no hub lock is held across hooks (§25.8).
            let _g = shared.lock();
            drop(_g);
            self.calls.fetch_add(1, AtomicOrdering::SeqCst);
            self.seen.lock().unwrap().push((e.effect, e.state));
            Ok(())
        })
    }
}

/// §29.4 M4-B: replay `m4/effects.json`'s `t15` scenario end-to-end against
/// `scripts/fake-gh` and a local bare repo (`WH_GIT_BASE`), including the
/// `publisher.sent` kill point, 2 min absence deferral, E9 confirmation,
/// `ParentRef` resolution at send (r2-N2b), and durable hook execution.
#[tokio::test]
async fn m4_effects_fixture_t15_replay_against_fake_gh_and_bare_repo() {
    let fx: Value = serde_json::from_str(include_str!("../../../tests/fixtures/execution/v1/m4/effects.json")).unwrap();
    let pr_body = fx["payloads"][6]["bytes"].as_str().unwrap();
    let pr_body_digest = Digest::parse(fx["payloads"][6]["digest"].as_str().unwrap()).unwrap();
    assert_eq!(Digest::of(pr_body.as_bytes()), pr_body_digest);

    let w = TestWorld::new("t15", "2026-12-13T11:30:00.000Z");
    std::fs::write(w.gh_dir.join("next_pr_number"), "88\n").unwrap();
    w.shared.lock().store.put_blob(pr_body_digest.hex(), pr_body.as_bytes(), &w.clock.wall()).unwrap();

    let reg = Arc::new(Registry::new());
    let build_hook = CountingHook::new();
    reg.register("build", build_hook.clone());

    let p1 = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(reg.clone())).await;

    // Step 1: E1 x3 + E2 x3 (chain: push -> pr_create -> reviewers_request with ParentRef).
    let (push_id, pr_id, rev_id) = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let push_id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: format!("build:D-40:open:push:wh/D-40:{}:v1", w.tip_sha),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api refs/heads/wh/D-40".into(),
                    payload: Payload::Push {
                        repo: "acme/api".into(),
                        branch: "wh/D-40".into(),
                        new: w.tip_sha.clone(),
                        bundle: w.bundle_digest.clone(),
                        lease: None,
                        rewrite: false,
                    },
                    parent: None,
                },
                &at,
            )?;
            let pr_id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-40:open:pr:wh/D-40:v1".into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api (wh/D-40)".into(),
                    payload: Payload::PrCreate {
                        repo: "acme/api".into(),
                        base: "main".into(),
                        branch: "wh/D-40".into(),
                        head: w.tip_sha.clone(),
                        title: "fix(pay): bound the retry".into(),
                        body: pr_body_digest.clone(),
                        draft: false,
                    },
                    parent: Some(push_id),
                },
                &at,
            )?;
            let rev_id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-40:open:rerequest:v1".into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: String::new(),
                    payload: Payload::ReviewersRequest {
                        repo: "acme/api".into(),
                        pr: PrRef::Parent(ParentRef { from_parent: ParentField::PrNumber }),
                        reviewers: vec!["dana".into()],
                    },
                    parent: Some(pr_id),
                },
                &at,
            )?;
            authorize_checked(tx, s, push_id, approval("you approved opening the PR"), None, &at)?;
            Ok((push_id, pr_id, rev_id))
        })
        .unwrap()
        .0
    };

    // Tick 1: Push goes out and confirms (E5 -> E6); PR waits for parent.
    assert_eq!(p1.tick().await.unwrap(), 1);
    assert_eq!(w.bare_ref("wh/D-40").as_deref(), Some(w.tip_sha.as_str()));
    let push_row = effects::get(w.shared.lock().store.conn(), push_id).unwrap().unwrap();
    assert_eq!(push_row.state, EffectState::Confirmed);
    assert!(push_row.handled_at.is_some());

    // Advance 3s to 11:30:03; arm kill point `publisher.sent` so process dies right after GitHub creates #88.
    w.clock.advance(3_000);
    let p1_kill = p1.clone();
    let kill_res = tokio::spawn(async move {
        let _arm = crate::fault::arm_test_kill("publisher.sent");
        let _ = p1_kill.tick().await;
    })
    .await;
    assert!(kill_res.is_err() && kill_res.unwrap_err().is_panic(), "publisher.sent kill point must fire");
    assert_eq!(w.writes_of("pr"), 1, "GitHub created PR #88 before crash");
    let pr_crashed = effects::get(w.shared.lock().store.conn(), pr_id).unwrap().unwrap();
    assert_eq!(pr_crashed.state, EffectState::Sending, "E6 did not commit before crash");

    // Reboot: new publisher generation runs E8 (`publisher_restarted`).
    let p2 = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(reg.clone())).await;
    assert_eq!(p2.generation(), p1.generation() + 1);
    let pr_boot = effects::get(w.shared.lock().store.conn(), pr_id).unwrap().unwrap();
    assert_eq!(pr_boot.state, EffectState::Unknown);
    assert_eq!(pr_boot.reason, Some(ReasonCode::PublisherRestarted));

    // At 11:31:00 (< 2 min after sent_at 11:30:03): put off to 11:32:03.
    w.clock.advance(57_000);
    assert_eq!(p2.tick().await.unwrap(), 0);
    let pr_wait = effects::get(w.shared.lock().store.conn(), pr_id).unwrap().unwrap();
    assert_eq!(pr_wait.state, EffectState::Unknown);
    assert_eq!(pr_wait.next_at.as_deref(), Some("2026-12-13T11:32:03.000Z"));

    // At 11:32:03: lookup finds PR #88 by head (E9, reused: false), resolves child ReviewersRequest target,
    // and then next tick sends ReviewersRequest resolving ParentRef at send (r2-N2b).
    w.clock.advance(63_000);
    assert!(p2.tick().await.unwrap() >= 1);
    let pr_done = effects::get(w.shared.lock().store.conn(), pr_id).unwrap().unwrap();
    assert_eq!(pr_done.state, EffectState::Confirmed);
    assert_eq!(pr_done.receipt, Some(ProviderReceipt::Pr { number: 88, url: "https://github.com/acme/api/pull/88".into(), reused: false }));
    let rev_done = effects::get(w.shared.lock().store.conn(), rev_id).unwrap().unwrap();
    assert_eq!(rev_done.target, "acme/api#88");
    assert_eq!(rev_done.state, EffectState::Confirmed);
    assert_eq!(rev_done.receipt, Some(ProviderReceipt::Requested { reviewers: vec!["dana".into()] }));
    assert!(rev_done.handled_at.is_some());

    // writes.jsonl: exactly 1 PR and 1 rerequest (never a second PR!).
    assert_eq!(w.writes_of("pr"), 1);
    assert_eq!(w.writes_of("rerequest"), 1);
    assert_eq!(build_hook.calls.load(AtomicOrdering::SeqCst), 3);
}

/// §29.4 M4-B: `m4/effects.json`'s `t14_lost_reply` + `lookup_fails` + `retry_at_cap`
/// replayed against `scripts/fake-gh` with `drop-after-write` and `list-5xx`.
#[tokio::test]
async fn m4_effects_fixture_t14_lookup_fails_absence_rules_and_e14() {
    let w = TestWorld::new("t14", "2026-12-13T12:00:00.000Z");
    let head_sha = oid("2222222222222222222222222222222222222222");
    // Seed PR #61 and parent review comment 9001 in fake-gh.
    std::fs::write(
        w.gh_dir.join("prs.json"),
        json!([{
            "number": 61, "repo": "acme/api", "state": "open",
            "head": {"ref": "feat", "sha": head_sha.as_str()}, "base": {"ref": "main"},
            "url": "https://github.com/acme/api/pull/61"
        }])
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        w.gh_dir.join("comments.json"),
        json!([{
            "repo": "acme/api", "pr": 61, "id": 9001, "body": "Please fix this.",
            "user": {"login": "dana"}, "html_url": "https://github.com/acme/api/pull/61#discussion_r9001"
        }])
        .to_string(),
    )
    .unwrap();

    let reg = Arc::new(Registry::new());
    let rev_hook = CountingHook::new();
    reg.register("review", rev_hook.clone());
    let pub_inst = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(reg)).await;

    // ---- Scenario 2 (t14_lost_reply): drop-after-write -> E8 -> 2 min -> E9 Found ----
    let review_op = format!("review:acme/api#61:r2:post:{head_sha}:v1");
    let marker = format!("round=2 head={head_sha} v=1");
    let review_id = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: review_op.clone(),
                    controller: "review",
                    docket: "D-42".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::ReviewPost {
                        repo: "acme/api".into(),
                        pr: 61,
                        head: head_sha.clone(),
                        marker: marker.clone(),
                        review: json!({
                            "event": "COMMENT",
                            "commit_id": head_sha.as_str(),
                            "body": format!("Two findings.\n\n<!-- pr-review {marker} -->"),
                            "comments": []
                        }),
                    },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, policy_basis("post = \"auto\" in review.lua for acme/api"), None, &at)?;
            Ok(id)
        })
        .unwrap()
        .0
    };

    std::fs::write(w.gh_dir.join("drop-after-write"), "once").unwrap();
    assert_eq!(pub_inst.tick().await.unwrap(), 1);
    let r_unk = effects::get(w.shared.lock().store.conn(), review_id).unwrap().unwrap();
    assert_eq!(r_unk.state, EffectState::Unknown);
    assert_eq!(r_unk.reason, Some(ReasonCode::LookupNeeded));
    assert_eq!(w.writes_of("review"), 1);

    // Advance 2 min -> E9 finds review 5001 by marker (with v=1), never posts twice.
    w.clock.advance(120_000);
    assert_eq!(pub_inst.tick().await.unwrap(), 1);
    let r_done = effects::get(w.shared.lock().store.conn(), review_id).unwrap().unwrap();
    assert_eq!(r_done.state, EffectState::Confirmed);
    assert_eq!(r_done.receipt, Some(ProviderReceipt::Review { id: 5001, url: "https://github.com/acme/api/pull/61#pullrequestreview-5001".into(), state: "COMMENTED".into() }));
    assert_eq!(w.writes_of("review"), 1);

    // ---- Scenario 3 (lookup_fails): 502 is never absence; two Absent reads 60 s apart -> E10 -> E5 -> E6 ----
    w.clock.advance(180_000); // 12:05:00
    let reply_op = "review:acme/api#61:r2:reply:9001:v1";
    let reply_id = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: reply_op.into(),
                    controller: "review",
                    docket: "D-42".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::CommentReply { repo: "acme/api".into(), pr: 61, reply_to: 9001, body: format!("Fixed in 4a5b6c7.\n\n{}", effect_marker(reply_op)) },
                    parent: Some(review_id),
                },
                &at,
            )?;
            authorize_checked(tx, s, id, policy_basis("auto"), None, &at)?;
            // Simulate E8 at 12:05:00 with nothing written on GitHub.
            tx.conn().execute(
                "UPDATE exec_effects SET state = 'unknown', sends = 1, sent_at = ?2, reason = 'lookup_needed', next_at = ?3, revision = revision + 1 WHERE effect_id = ?1",
                params![id.hex(), at, lookup::add_ms(&at, ABSENCE_AFTER_MS)],
            )?;
            Ok(id)
        })
        .unwrap()
        .0
    };

    // 12:07:00: list-5xx -> 502 (Failed lookup is never absence; next_at +1 min -> 12:08:00).
    w.clock.advance(120_000);
    std::fs::write(w.gh_dir.join("list-5xx"), "1").unwrap();
    assert_eq!(pub_inst.tick().await.unwrap(), 0);
    let st_502 = effects::get(w.shared.lock().store.conn(), reply_id).unwrap().unwrap();
    assert_eq!(st_502.state, EffectState::Unknown);
    assert!(st_502.absent_at.is_none());
    assert_eq!(st_502.next_at.as_deref(), Some("2026-12-13T12:08:00.000Z"));

    // 12:08:00: remove list-5xx -> 1st Absent read records absent_at (bumping revision) and sets next_at +60 s.
    std::fs::remove_file(w.gh_dir.join("list-5xx")).unwrap();
    w.clock.advance(60_000);
    let rev_before = st_502.revision;
    assert_eq!(pub_inst.tick().await.unwrap(), 1);
    let st_abs1 = effects::get(w.shared.lock().store.conn(), reply_id).unwrap().unwrap();
    assert_eq!(st_abs1.state, EffectState::Unknown);
    assert_eq!(st_abs1.absent_at.as_deref(), Some("2026-12-13T12:08:00.000Z"));
    assert_eq!(st_abs1.next_at.as_deref(), Some("2026-12-13T12:09:00.000Z"));
    assert_eq!(st_abs1.revision, rev_before + 1, "writing absent_at must raise revision");

    // 12:09:00: 2nd Absent read 60 s later proves absence -> E10 -> Authorized -> immediately sent (E5/E6)!
    w.clock.advance(60_000);
    assert!(pub_inst.tick().await.unwrap() >= 1);
    let st_done = effects::get(w.shared.lock().store.conn(), reply_id).unwrap().unwrap();
    assert_eq!(st_done.state, EffectState::Confirmed);
    assert_eq!(st_done.sends, 2);
    assert!(st_done.absent_at.is_none());
    assert!(st_done.absence_proved_at.is_none());
    assert_eq!(w.writes_of("reply"), 1);

    // ---- Scenario 6 (retry_at_cap): sends == MAX_SENDS, two Absent reads set absence_proved_at, then E14 ----
    let cap_op = "review:acme/api#61:r3:reply:9001:v1";
    let cap_id = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: cap_op.into(),
                    controller: "review",
                    docket: "D-42".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::CommentReply { repo: "acme/api".into(), pr: 61, reply_to: 9001, body: format!("Attempt 3.\n\n{}", effect_marker(cap_op)) },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, policy_basis("auto"), None, &at)?;
            tx.conn().execute(
                "UPDATE exec_effects SET state = 'unknown', sends = 3, sent_at = ?2, reason = 'lookup_needed', revision = revision + 1 WHERE effect_id = ?1",
                params![id.hex(), at],
            )?;
            Ok(id)
        })
        .unwrap()
        .0
    };
    w.clock.advance(120_000);
    assert_eq!(pub_inst.tick().await.unwrap(), 1); // 1st Absent
    assert!(effects::get(w.shared.lock().store.conn(), cap_id).unwrap().unwrap().absence_proved_at.is_none());
    w.clock.advance(60_000);
    let rev_pre_proof = effects::get(w.shared.lock().store.conn(), cap_id).unwrap().unwrap().revision;
    assert_eq!(pub_inst.tick().await.unwrap(), 1); // 2nd Absent -> absence_proved_at set, stays Unknown!
    let cap_proved = effects::get(w.shared.lock().store.conn(), cap_id).unwrap().unwrap();
    assert_eq!(cap_proved.state, EffectState::Unknown);
    assert!(cap_proved.absence_proved_at.is_some());
    assert_eq!(cap_proved.revision, rev_pre_proof + 1, "writing absence_proved_at must raise revision");
    let view = views::effect_view(w.shared.lock().store.conn(), cap_id).unwrap().unwrap();
    assert!(view.permitted.contains(&"retry".to_string()));

    // E14 + v2 in one transaction!
    let v2_id = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            retry_in(tx, s, cap_id, &at, |tx, s, old, next_key| {
                let p = Proposal {
                    op_key: next_key.into(),
                    controller: "review",
                    docket: old.docket.clone(),
                    run: old.run,
                    repo: old.repo.clone(),
                    target: old.target.clone(),
                    payload: Payload::CommentReply { repo: "acme/api".into(), pr: 61, reply_to: 9001, body: format!("Attempt 3.\n\n{}", effect_marker(next_key)) },
                    parent: None,
                };
                propose_at(tx, s, &p, &at)
            })
        })
        .unwrap()
        .0
    };
    assert_eq!(effects::get(w.shared.lock().store.conn(), cap_id).unwrap().unwrap().state, EffectState::Failed);
    assert_eq!(effects::get(w.shared.lock().store.conn(), cap_id).unwrap().unwrap().reason, Some(ReasonCode::Retried));
    assert_eq!(effects::get(w.shared.lock().store.conn(), v2_id).unwrap().unwrap().op_key, "review:acme/api#61:r3:reply:9001:v2");
}

/// §29.4 M4-B & T20 provider half: `t20_restore` — store restored after push & PR
/// went out (`exec.authority` 1 -> 2). E13 moves Authorized rows to Unknown
/// (`restored`), leaves Proposed review untouched, and lookups find what GitHub
/// already has (E9) with zero duplicate writes!
#[tokio::test]
async fn m4_effects_fixture_t20_restore_leaves_proposed_and_confirms_via_lookup() {
    let w = TestWorld::new("t20", "2026-12-13T11:30:00.000Z");
    let body_digest = Digest::of(b"PR body");
    w.shared.lock().store.put_blob(body_digest.hex(), b"PR body", &w.clock.wall()).unwrap();

    // Boot publisher once so `exec.publisher_authority` is recorded as 1.
    let _p0 = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), None).await;

    let (push_id, pr_id, review_id) = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let push_id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: format!("build:D-40:open:push:wh/D-40:{}:v1", w.tip_sha),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api refs/heads/wh/D-40".into(),
                    payload: Payload::Push {
                        repo: "acme/api".into(),
                        branch: "wh/D-40".into(),
                        new: w.tip_sha.clone(),
                        bundle: w.bundle_digest.clone(),
                        lease: None,
                        rewrite: false,
                    },
                    parent: None,
                },
                &at,
            )?;
            let pr_id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-40:open:pr:wh/D-40:v1".into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api (wh/D-40)".into(),
                    payload: Payload::PrCreate {
                        repo: "acme/api".into(),
                        base: "main".into(),
                        branch: "wh/D-40".into(),
                        head: w.tip_sha.clone(),
                        title: "fix".into(),
                        body: body_digest.clone(),
                        draft: false,
                    },
                    parent: Some(push_id),
                },
                &at,
            )?;
            authorize_checked(tx, s, push_id, approval("approved"), None, &at)?;

            // Proposed review (ask mode, NOT approved!).
            let head62 = oid("5555555555555555555555555555555555555555");
            let review_id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: format!("review:acme/api#62:r1:post:{head62}:v1"),
                    controller: "review",
                    docket: "D-44".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#62".into(),
                    payload: Payload::ReviewPost {
                        repo: "acme/api".into(),
                        pr: 62,
                        head: head62.clone(),
                        marker: format!("round=1 head={head62} v=1"),
                        review: json!({
                            "event": "APPROVE",
                            "commit_id": head62.as_str(),
                            "body": format!("Looks right.\n\n<!-- pr-review round=1 head={head62} v=1 -->"),
                            "comments": []
                        }),
                    },
                    parent: None,
                },
                &at,
            )?;
            Ok((push_id, pr_id, review_id))
        })
        .unwrap()
        .0
    };

    // Simulate the push & PR landing on GitHub AFTER the backup was taken.
    let pc = w.pub_clone();
    let lref = push::prepare_bundle_ref(&pc, "acme/api", push_id, &w.bundle_bytes, &w.bundle_digest, &w.tip_sha, None, false, &w.cred.git_env()).await.unwrap();
    w.cred.git_push(&pc, "acme/api", "wh/D-40", &lref, None).await.unwrap();
    std::fs::write(
        w.gh_dir.join("prs.json"),
        json!([{
            "number": 88, "repo": "acme/api", "state": "open",
            "head": {"ref": "wh/D-40", "sha": w.tip_sha.as_str()}, "base": {"ref": "main"},
            "url": "https://github.com/acme/api/pull/88"
        }])
        .to_string(),
    )
    .unwrap();

    // Simulate store restore: exec.authority rises 1 -> 2.
    w.shared.lock().store.meta_set(cs::META_AUTHORITY, "2").unwrap();

    // Boot publisher: E13 moves push & PR to Unknown (`restored`) with `sent_at` = boot time (r1-S10);
    // Proposed review stays Proposed!
    let boot_wall = w.clock.wall();
    let p_restored = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), None).await;
    let push_u = effects::get(w.shared.lock().store.conn(), push_id).unwrap().unwrap();
    let pr_u = effects::get(w.shared.lock().store.conn(), pr_id).unwrap().unwrap();
    assert_eq!(push_u.state, EffectState::Unknown);
    assert_eq!(push_u.reason, Some(ReasonCode::Restored));
    assert_eq!(push_u.sent_at.as_deref(), Some(boot_wall.as_str()), "E13 sets sent_at to boot time (r1-S10)");
    assert_eq!(pr_u.state, EffectState::Unknown);
    assert_eq!(pr_u.reason, Some(ReasonCode::Restored));
    assert_eq!(pr_u.sent_at.as_deref(), Some(boot_wall.as_str()), "E13 sets sent_at to boot time (r1-S10)");
    assert_eq!(effects::get(w.shared.lock().store.conn(), review_id).unwrap().unwrap().state, EffectState::Proposed);

    // Before 2 min after boot: lookups defer until boot_time + 2 min (r1-S10).
    assert_eq!(p_restored.tick().await.unwrap(), 0);
    assert_eq!(effects::get(w.shared.lock().store.conn(), push_id).unwrap().unwrap().state, EffectState::Unknown);

    // At boot_time + 2 min: lookups find both Push and PR on GitHub (E9 Confirmed, reused: false), zero writes made!
    w.clock.advance(120_000);
    w.sync_fake_gh_now();
    assert_eq!(p_restored.tick().await.unwrap(), 2);
    assert_eq!(effects::get(w.shared.lock().store.conn(), push_id).unwrap().unwrap().state, EffectState::Confirmed);
    let pr_confirmed = effects::get(w.shared.lock().store.conn(), pr_id).unwrap().unwrap();
    assert_eq!(pr_confirmed.state, EffectState::Confirmed);
    assert_eq!(
        pr_confirmed.receipt,
        Some(ProviderReceipt::Pr { number: 88, url: "https://github.com/acme/api/pull/88".into(), reused: false }),
        "E13 restored PR found via E9 must have reused: false"
    );
    assert_eq!(effects::get(w.shared.lock().store.conn(), review_id).unwrap().unwrap().state, EffectState::Proposed);
    assert!(w.writes().is_empty(), "restore reconciliation must make zero duplicate writes");
}

/// §29.4 M4-B: kill points `publisher.sending` and `publisher.confirmed`
/// (`publisher.sent` is proved in `m4_effects_fixture_t15_replay_against_fake_gh_and_bare_repo`).
#[tokio::test]
async fn kill_points_publisher_sending_and_publisher_confirmed() {
    let w = TestWorld::new("killpts", "2026-12-13T11:30:00.000Z");
    std::fs::write(
        w.gh_dir.join("prs.json"),
        json!([{"number": 70, "repo": "acme/api", "state": "open", "head": {"ref": "b", "sha": w.tip_sha.as_str()}, "base": {"ref": "main"}}]).to_string(),
    )
    .unwrap();

    let reg = Arc::new(Registry::new());
    let hook = CountingHook::new();
    reg.register("build", hook.clone());
    let p1 = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(reg.clone())).await;

    let op = "build:D-70:a1:answers:v1";
    let eff_id = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: op.into(),
                    controller: "build",
                    docket: "D-70".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#70".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 70, body: format!("Answered.\n\n{}", effect_marker(op)) },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, approval("ok"), None, &at)?;
            Ok(id)
        })
        .unwrap()
        .0
    };

    // 1. Kill at `publisher.sending` (E5 committed, request NOT sent).
    let p1_kill = p1.clone();
    let hit = tokio::spawn(async move {
        let _arm = crate::fault::arm_test_kill("publisher.sending");
        let _ = p1_kill.tick().await;
    })
    .await;
    assert!(hit.is_err() && hit.unwrap_err().is_panic());
    assert_eq!(w.writes_of("comment"), 0, "request never left before publisher.sending kill");
    assert_eq!(effects::get(w.shared.lock().store.conn(), eff_id).unwrap().unwrap().state, EffectState::Sending);

    // Reboot: Sending -> Unknown (`publisher_restarted`).
    let p2 = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(reg.clone())).await;
    assert_eq!(effects::get(w.shared.lock().store.conn(), eff_id).unwrap().unwrap().state, EffectState::Unknown);

    // Advance 2 min + 60 s (two Absent reads for issue_comment) -> E10 -> Authorized.
    w.clock.advance(120_000);
    assert_eq!(p2.tick().await.unwrap(), 1); // 1st Absent
    w.clock.advance(60_000);

    // 2. Kill at `publisher.confirmed` (E6 committed, hook NOT run yet).
    let p2_kill = p2.clone();
    let hit2 = tokio::spawn(async move {
        let _arm = crate::fault::arm_test_kill("publisher.confirmed");
        let _ = p2_kill.tick().await;
    })
    .await;
    assert!(hit2.is_err() && hit2.unwrap_err().is_panic());
    assert_eq!(w.writes_of("comment"), 1, "sent exactly once");
    let after_e6 = effects::get(w.shared.lock().store.conn(), eff_id).unwrap().unwrap();
    assert_eq!(after_e6.state, EffectState::Confirmed);
    assert!(after_e6.handled_at.is_none(), "hook did not run before publisher.confirmed kill");
    assert_eq!(hook.calls.load(AtomicOrdering::SeqCst), 0);

    // Reboot: boot re-drives unhandled hook once and sets `handled_at`!
    let _p3 = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(reg)).await;
    assert_eq!(hook.calls.load(AtomicOrdering::SeqCst), 1);
    assert!(effects::get(w.shared.lock().store.conn(), eff_id).unwrap().unwrap().handled_at.is_some());
}

/// 422 "A pull request already exists" counts as Found (`reused: true`, M4r1-B6),
/// and rate-limit deferrals (429 / 403 `x-ratelimit-remaining: 0`) take E7d and
/// do NOT count toward `sends` (M4r1-S8). Also verifies E7 (`provider_refused`),
/// E5c (preflight Found), E5i (`branch_moved`), E10p (Unknown with no basis -> Proposed),
/// E11 (Unknown absent + broken precondition -> Invalidated), and `list-lag-s`.
#[tokio::test]
async fn already_exists_422_deferrals_e5c_e5i_e7_e10p_e11_and_list_lag() {
    let w = TestWorld::new("edges", "2026-12-13T14:00:00.000Z");
    let body_digest = Digest::of(b"Body");
    w.shared.lock().store.put_blob(body_digest.hex(), b"Body", &w.clock.wall()).unwrap();

    // Push branch to bare repo so PrCreate precondition holds.
    let pc = w.pub_clone();
    let lref = push::prepare_bundle_ref(&pc, "acme/api", EffectId(cs::new_id()), &w.bundle_bytes, &w.bundle_digest, &w.tip_sha, None, false, &w.cred.git_env()).await.unwrap();
    w.cred.git_push(&pc, "acme/api", "wh/D-40", &lref, None).await.unwrap();

    let pub_inst = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), None).await;

    // 1. 429 deferral (E7d): sends stays 0 (deferrals don't count!).
    let pr_id = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-80:open:pr:wh/D-40:v1".into(),
                    controller: "build",
                    docket: "D-80".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api (wh/D-40)".into(),
                    payload: Payload::PrCreate {
                        repo: "acme/api".into(),
                        base: "main".into(),
                        branch: "wh/D-40".into(),
                        head: w.tip_sha.clone(),
                        title: "T".into(),
                        body: body_digest.clone(),
                        draft: false,
                    },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, approval("ok"), None, &at)?;
            Ok(id)
        })
        .unwrap()
        .0
    };
    std::fs::write(w.gh_dir.join("rate-limit"), "403 30").unwrap();
    assert_eq!(pub_inst.tick().await.unwrap(), 1);
    let deferred = effects::get(w.shared.lock().store.conn(), pr_id).unwrap().unwrap();
    assert_eq!(deferred.state, EffectState::Authorized);
    assert_eq!(deferred.sends, 0, "E7d deferral must not count toward sends");
    assert!(pub_inst.alerts().iter().any(|a| a.kind == AlertKind::RateLimit));
    std::fs::remove_file(w.gh_dir.join("rate-limit")).unwrap();

    // 2. 422 "already exists" on PrCreate -> immediate lookup finds PR #99 -> E6 with reused: true!
    // Use list-lag-s to hide PR #99 during preflight, then advance past lag when 422 triggers lookup,
    // OR seed PR #99 only after setting already-exists with a custom Cred/prs.json.
    // Even simpler: put PR #99 in prs.json with created_ts = now, list-lag-s = 30 -> preflight sees Absent,
    // wait: inside the same tick 422 runs immediately, so test `already-exists` with an existing PR
    // on a closed/open branch: wait — if prs.json has PR #99, preflight finds it via E5c (which ALSO tests E5c!).
    // So first test E5c (preflight Found with reused: true):
    w.clock.advance(31_000);
    std::fs::write(
        w.gh_dir.join("prs.json"),
        json!([{"number": 99, "repo": "acme/api", "state": "closed", "head": {"ref": "wh/D-40", "sha": w.tip_sha.as_str()}, "base": {"ref": "main"}, "url": "https://github.com/acme/api/pull/99"}])
            .to_string(),
    )
    .unwrap();
    assert_eq!(pub_inst.tick().await.unwrap(), 1);
    let e5c_row = effects::get(w.shared.lock().store.conn(), pr_id).unwrap().unwrap();
    assert_eq!(e5c_row.state, EffectState::Confirmed);
    assert_eq!(e5c_row.receipt, Some(ProviderReceipt::Pr { number: 99, url: "https://github.com/acme/api/pull/99".into(), reused: true }));
    assert_eq!(e5c_row.sends, 0, "E5c confirmed at preflight without sending");

    // Now test 422 "already exists" explicitly using a wrapper Credential where preflight returns empty
    // (racing PR creation) and POST returns 422 "A pull request already exists", then follow-up GET returns #101!
    struct RacingAlreadyExistsCred {
        gets: AtomicUsize,
        head: GitOid,
    }
    impl Credential for RacingAlreadyExistsCred {
        fn api<'a>(&'a self, method: &'a str, path: &'a str, _body: Option<String>) -> BoxFuture<'a, std::result::Result<HttpResponse, ProviderError>> {
            Box::pin(async move {
                if method == "GET" && path.contains("/pulls?") {
                    let n = self.gets.fetch_add(1, AtomicOrdering::SeqCst);
                    if n == 0 {
                        return Ok(HttpResponse { status: 200, headers: BTreeMap::new(), body: "[]".into() });
                    }
                    return Ok(HttpResponse {
                        status: 200,
                        headers: BTreeMap::new(),
                        body: json!([{"number": 101, "html_url": "https://github.com/acme/api/pull/101", "head": {"sha": self.head.as_str()}}]).to_string(),
                    });
                }
                Err(ProviderError::Http(HttpResponse {
                    status: 422,
                    headers: BTreeMap::new(),
                    body: r#"{"message":"Validation Failed","errors":[{"message":"A pull request already exists for acme:wh/D-40."}]}"#.into(),
                }))
            })
        }
        fn login<'a>(&'a self) -> BoxFuture<'a, std::result::Result<String, ProviderError>> {
            Box::pin(async { Ok("you".into()) })
        }
        fn ls_remote<'a>(&'a self, _c: &'a Path, _r: &'a str, _b: &'a str) -> BoxFuture<'a, std::result::Result<Option<GitOid>, ProviderError>> {
            let h = self.head.clone();
            Box::pin(async move { Ok(Some(h)) })
        }
        fn git_push<'a>(&'a self, _c: &'a Path, _r: &'a str, _b: &'a str, _lr: &'a str, _l: Option<GitOid>) -> BoxFuture<'a, std::result::Result<(), push::PushError>> {
            Box::pin(async { Ok(()) })
        }
    }
    let race_pub = Publisher::boot_with(
        w.shared.clone(),
        Arc::new(RacingAlreadyExistsCred { gets: AtomicUsize::new(0), head: w.tip_sha.clone() }),
        Some(w.state_dir.clone()),
        Some(Arc::new(AtomicBool::new(true))),
        None,
    )
    .await
    .unwrap();
    let pr2_id = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-81:open:pr:wh/D-40:v1".into(),
                    controller: "build",
                    docket: "D-81".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api (wh/D-40)".into(),
                    payload: Payload::PrCreate {
                        repo: "acme/api".into(),
                        base: "main".into(),
                        branch: "wh/D-40".into(),
                        head: w.tip_sha.clone(),
                        title: "T2".into(),
                        body: body_digest.clone(),
                        draft: false,
                    },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, approval("ok"), None, &at)?;
            Ok(id)
        })
        .unwrap()
        .0
    };
    assert_eq!(race_pub.tick().await.unwrap(), 1);
    let pr2 = effects::get(w.shared.lock().store.conn(), pr2_id).unwrap().unwrap();
    assert_eq!(pr2.state, EffectState::Confirmed, "422 already exists must confirm as Found, never Failed");
    assert_eq!(pr2.receipt, Some(ProviderReceipt::Pr { number: 101, url: "https://github.com/acme/api/pull/101".into(), reused: true }));

    // 3. E5i (stale lease -> branch_moved), E7 (provider_refused 422), E10p (no basis -> Proposed), E11 (closed PR -> Invalidated).
    let (stale_push, refused_comment, e10p_id, e11_id) = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            // Stale lease (expects base_sha, but bare repo already has tip_sha) -> E5i branch_moved.
            let stale_push = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-82:open:push:wh/D-40:1111:v1".into(),
                    controller: "build",
                    docket: "D-82".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api refs/heads/wh/D-40".into(),
                    payload: Payload::Push {
                        repo: "acme/api".into(),
                        branch: "wh/D-40".into(),
                        new: oid("1111111111111111111111111111111111111111"),
                        bundle: w.bundle_digest.clone(),
                        lease: Some(w.base_sha.clone()),
                        rewrite: false,
                    },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, stale_push, approval("ok"), None, &at)?;

            // Refused write (fake-gh `refuse` -> 422 -> E7 provider_refused); created 1 s after stale_push so ordering is deterministic.
            let op_ref = "build:D-83:a1:answers:v1";
            let at_later = lookup::add_ms(&at, 1_000);
            let refused_comment = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: op_ref.into(),
                    controller: "build",
                    docket: "D-83".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#100".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 100, body: format!("Hi\n\n{}", effect_marker(op_ref)) },
                    parent: None,
                },
                &at_later,
            )?;
            authorize_checked(tx, s, refused_comment, approval("ok"), None, &at_later)?;

            // E10p: Unknown with basis == None -> Proposed (reason: restored).
            let e10p_id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-84:open:rerequest:v1".into(),
                    controller: "build",
                    docket: "D-84".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#100".into(),
                    payload: Payload::ReviewersRequest { repo: "acme/api".into(), pr: PrRef::Number(100), reviewers: vec!["dana".into()] },
                    parent: None,
                },
                &at,
            )?;
            tx.conn().execute("UPDATE exec_effects SET state = 'unknown', reason = 'restored' WHERE effect_id = ?1", [e10p_id.hex()])?;

            // E11: Unknown ReviewersRequest on closed PR #99 -> Invalidated (pr_closed).
            let e11_id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-85:open:rerequest:v1".into(),
                    controller: "build",
                    docket: "D-85".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#99".into(),
                    payload: Payload::ReviewersRequest { repo: "acme/api".into(), pr: PrRef::Number(99), reviewers: vec!["dana".into()] },
                    parent: None,
                },
                &at,
            )?;
            tx.conn().execute("UPDATE exec_effects SET state = 'unknown', reason = 'lookup_needed' WHERE effect_id = ?1", [e11_id.hex()])?;

            Ok((stale_push, refused_comment, e10p_id, e11_id))
        })
        .unwrap()
        .0
    };

    // Add open PR #100 alongside closed PR #99.
    std::fs::write(
        w.gh_dir.join("prs.json"),
        json!([
            {"number": 99, "repo": "acme/api", "state": "closed", "head": {"ref": "wh/D-40", "sha": w.tip_sha.as_str()}, "base": {"ref": "main"}},
            {"number": 100, "repo": "acme/api", "state": "open", "head": {"ref": "wh/D-83", "sha": w.tip_sha.as_str()}, "base": {"ref": "main"}}
        ])
        .to_string(),
    )
    .unwrap();
    std::fs::write(w.gh_dir.join("refuse"), "422 Invalid comment").unwrap();

    // Boot a fresh current-generation publisher after `race_pub` (gen 2) so E5 is fenced to current gen (r1-S4).
    let pub_inst = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), None).await;

    // Tick 1: handles Unknowns (E10p, E11) + oldest Authorized (`stale_push` -> E5i branch_moved).
    assert!(pub_inst.tick().await.unwrap() >= 3);
    assert_eq!(effects::get(w.shared.lock().store.conn(), e10p_id).unwrap().unwrap().state, EffectState::Proposed);
    assert_eq!(effects::get(w.shared.lock().store.conn(), e10p_id).unwrap().unwrap().reason, Some(ReasonCode::Restored));
    assert_eq!(effects::get(w.shared.lock().store.conn(), e11_id).unwrap().unwrap().state, EffectState::Invalidated);
    assert_eq!(effects::get(w.shared.lock().store.conn(), e11_id).unwrap().unwrap().reason, Some(ReasonCode::PrClosed));
    assert_eq!(effects::get(w.shared.lock().store.conn(), stale_push).unwrap().unwrap().state, EffectState::Invalidated);
    assert_eq!(effects::get(w.shared.lock().store.conn(), stale_push).unwrap().unwrap().reason, Some(ReasonCode::BranchMoved));

    // Tick 2: `refused_comment` hits 422 -> E7 Failed (`provider_refused`).
    assert_eq!(pub_inst.tick().await.unwrap(), 1);
    let ref_row = effects::get(w.shared.lock().store.conn(), refused_comment).unwrap().unwrap();
    assert_eq!(ref_row.state, EffectState::Failed);
    assert_eq!(ref_row.reason, Some(ReasonCode::ProviderRefused));
    std::fs::remove_file(w.gh_dir.join("refuse")).unwrap();

    // 4. Verify `list-lag-s` hides newly created comments until lag elapses.
    w.sync_fake_gh_now();
    std::fs::write(w.gh_dir.join("list-lag-s"), "60").unwrap();
    let lag_op = "build:D-86:a1:answers:v1";
    let resp = w.cred.api("POST", "repos/acme/api/issues/100/comments", Some(json!({"body": format!("Lag test\n\n{}", effect_marker(lag_op))}).to_string())).await.unwrap();
    assert_eq!(resp.status, 201);
    let payload = Payload::IssueComment { repo: "acme/api".into(), number: 100, body: format!("Lag test\n\n{}", effect_marker(lag_op)) };
    // Immediately: hidden by list-lag-s (Absent).
    let chk1 = lookup::check(&*w.cred, &payload, lag_op, false, None, None).await;
    assert_eq!(chk1.lookup, Lookup::Absent);
    // Advance 61 s: visible (Found).
    w.clock.advance(61_000);
    w.sync_fake_gh_now();
    let chk2 = lookup::check(&*w.cred, &payload, lag_op, false, None, None).await;
    assert!(matches!(chk2.lookup, Lookup::Found { receipt: ProviderReceipt::Comment { .. } }));
}

/// §25.6 (M4r1-S9): older generation's answer is dropped, and older send tasks
/// are aborted and joined before the new generation's boot sweep.
#[tokio::test]
async fn older_generation_answer_is_dropped_and_old_tasks_are_joined() {
    let w = TestWorld::new("gen", "2026-12-13T15:00:00.000Z");
    let p1 = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), None).await;

    // Register a hanging send task for gen 1; booting gen 2 must abort and join it.
    let aborted = Arc::new(AtomicBool::new(false));
    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, AtomicOrdering::SeqCst);
        }
    }
    let flag = aborted.clone();
    let hanging = tokio::spawn(async move {
        let _d = DropFlag(flag);
        std::future::pending::<()>().await;
    });
    tokio::task::yield_now().await;
    register_send_task(p1.control_id(), p1.generation(), hanging);

    // Put an effect in Sending under gen 1.
    let eff_id = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-90:open:rerequest:v1".into(),
                    controller: "build",
                    docket: "D-90".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#10".into(),
                    payload: Payload::ReviewersRequest { repo: "acme/api".into(), pr: PrRef::Number(10), reviewers: vec!["dana".into()] },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, approval("ok"), None, &at)?;
            Ok(id)
        })
        .unwrap()
        .0
    };
    let stamp = RowStamp::of(&effects::get(w.shared.lock().store.conn(), eff_id).unwrap().unwrap());
    assert!(p1.commit_e5(&stamp, &w.clock.wall()).unwrap());

    // Boot gen 2: aborts & joins gen 1's hanging task, moves Sending -> Unknown.
    let p2 = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), None).await;
    assert!(aborted.load(AtomicOrdering::SeqCst), "older generation task must be aborted and joined");
    assert_eq!(p2.generation(), p1.generation() + 1);
    assert_eq!(effects::get(w.shared.lock().store.conn(), eff_id).unwrap().unwrap().state, EffectState::Unknown);

    // Re-enter Sending under gen 2, then try committing gen 1's stale E6 / E7 / E7d / E8: all dropped!
    w.shared.lock().store.conn().execute("UPDATE exec_effects SET state = 'sending', publisher = ?2 WHERE effect_id = ?1", params![eff_id.hex(), p2.generation() as i64]).unwrap();
    let now = w.clock.wall();
    assert!(p1.commit_e6(eff_id, ProviderReceipt::Requested { reviewers: vec!["dana".into()] }, &now).unwrap().is_none());
    assert!(p1.commit_e7(eff_id, "late err", &now).unwrap().is_none());
    assert!(!p1.commit_e7d(eff_id, &now, "late defer", &now).unwrap());
    assert!(!p1.commit_e8_lost(eff_id, "late lost", &now, &now).unwrap());
    assert_eq!(effects::get(w.shared.lock().store.conn(), eff_id).unwrap().unwrap().state, EffectState::Sending);

    // Gen 2's own E6 succeeds!
    assert!(p2.commit_e6(eff_id, ProviderReceipt::Requested { reviewers: vec!["dana".into()] }, &now).unwrap().is_some());
    assert_eq!(effects::get(w.shared.lock().store.conn(), eff_id).unwrap().unwrap().state, EffectState::Confirmed);
}

/// §25.5 & §25.6: one effect in flight per repo (case-insensitive, oldest eligible
/// first, different repos in parallel) and the kill switch (`execution.publisher = hold`
/// pauses E5 while still running Unknown lookups).
#[tokio::test]
async fn one_in_flight_per_repo_and_kill_switch() {
    let w = TestWorld::new("repo-ks", "2026-12-13T16:00:00.000Z");
    std::fs::write(
        w.gh_dir.join("prs.json"),
        json!([
            {"number": 10, "repo": "acme/api", "state": "open", "head": {"ref": "a", "sha": w.tip_sha.as_str()}, "base": {"ref": "main"}},
            {"number": 20, "repo": "acme/web", "state": "open", "head": {"ref": "b", "sha": w.tip_sha.as_str()}, "base": {"ref": "main"}}
        ])
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        w.gh_dir.join("issue_comments.json"),
        json!([{"repo": "acme/api", "number": 10, "id": 7777, "body": format!("Done\n\n{}", effect_marker("build:D-95:a1:answers:v1")), "user": {"login": "you"}, "html_url": "https://github.com/acme/api/pull/10#issuecomment-7777"}])
            .to_string(),
    )
    .unwrap();

    let ks = Arc::new(AtomicBool::new(false)); // start on HOLD!
    let pub_inst = w.boot_publisher(Some(ks.clone()), None).await;

    let (api1, api2, web1, unk_id) = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let api1 = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-91:open:rerequest:v1".into(),
                    controller: "build",
                    docket: "D-91".into(),
                    run: None,
                    repo: "Acme/API".into(),
                    target: "acme/api#10".into(),
                    payload: Payload::ReviewersRequest { repo: "acme/api".into(), pr: PrRef::Number(10), reviewers: vec!["dana".into()] },
                    parent: None,
                },
                &at,
            )?;
            let api2 = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-92:open:rerequest:v1".into(),
                    controller: "build",
                    docket: "D-92".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#10".into(),
                    payload: Payload::ReviewersRequest { repo: "acme/api".into(), pr: PrRef::Number(10), reviewers: vec!["alex".into()] },
                    parent: None,
                },
                &lookup::add_ms(&at, 1000),
            )?;
            let web1 = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-93:open:rerequest:v1".into(),
                    controller: "build",
                    docket: "D-93".into(),
                    run: None,
                    repo: "acme/web".into(),
                    target: "acme/web#20".into(),
                    payload: Payload::ReviewersRequest { repo: "acme/web".into(), pr: PrRef::Number(20), reviewers: vec!["sam".into()] },
                    parent: None,
                },
                &at,
            )?;
            let unk_op = "build:D-95:a1:answers:v1";
            let unk_id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: unk_op.into(),
                    controller: "build",
                    docket: "D-95".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#10".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 10, body: format!("Done\n\n{}", effect_marker(unk_op)) },
                    parent: None,
                },
                &at,
            )?;
            for id in [api1, api2, web1, unk_id] {
                authorize_checked(tx, s, id, approval("ok"), None, &at)?;
            }
            tx.conn().execute("UPDATE exec_effects SET state = 'unknown', reason = 'lookup_needed' WHERE effect_id = ?1", [unk_id.hex()])?;
            Ok((api1, api2, web1, unk_id))
        })
        .unwrap()
        .0
    };

    // With kill switch = HOLD: Unknown lookup still confirms (E9), while Authorized sends wait!
    assert_eq!(pub_inst.tick().await.unwrap(), 1);
    assert_eq!(effects::get(w.shared.lock().store.conn(), unk_id).unwrap().unwrap().state, EffectState::Confirmed);
    assert_eq!(effects::get(w.shared.lock().store.conn(), api1).unwrap().unwrap().state, EffectState::Authorized);
    assert_eq!(effects::get(w.shared.lock().store.conn(), web1).unwrap().unwrap().state, EffectState::Authorized);

    // Turn kill switch ON: tick picks ONE per repo (`api1` oldest on acme/api, `web1` on acme/web), leaving `api2` for next pass!
    ks.store(true, AtomicOrdering::SeqCst);
    assert_eq!(pub_inst.tick().await.unwrap(), 2);
    assert_eq!(effects::get(w.shared.lock().store.conn(), api1).unwrap().unwrap().state, EffectState::Confirmed);
    assert_eq!(effects::get(w.shared.lock().store.conn(), web1).unwrap().unwrap().state, EffectState::Confirmed);
    assert_eq!(effects::get(w.shared.lock().store.conn(), api2).unwrap().unwrap().state, EffectState::Authorized, "only one per repo per pass");

    // Next tick sends `api2`.
    assert_eq!(pub_inst.tick().await.unwrap(), 1);
    assert_eq!(effects::get(w.shared.lock().store.conn(), api2).unwrap().unwrap().state, EffectState::Confirmed);
}

/// V19 producer side: `outbox::try_push` defers on `UnsupportedFeature`,
/// and `outbox::requeue_all` re-queues superseded minor-1 commands via
/// `outbox_superseded` once the worker re-registers with the feature restored
/// (while clearing `Prepare` / ended-attempt rows without re-pushing).
#[test]
fn v19_producer_defers_unsupported_and_requeues_superseded_when_feature_returns() {
    let store = Store::in_memory().unwrap();
    let at = "2026-12-13T17:00:00.000Z";
    let wid = WorkerId(Id128::from_bytes([7; 16]));
    let principal = cs::worker_principal(wid);

    // Enroll worker at minor 0 (no minor-1 features).
    cs::enroll_embedded(store.conn(), wid, "studio", "key1", at).unwrap();
    store.conn().execute("UPDATE exec_workers SET minor = 0, features = '[]' WHERE worker_id = ?1", [wid.hex()]).unwrap();

    // 1. try_push refuses minor-1 ReleaseLineage cleanly as Deferred.
    let rel = WireCmd::ReleaseLineage(ReleaseLineage { lineage: "lin-1".into(), generation: 1 });
    match outbox::try_push(store.conn(), &principal, Lane::Control, None, None, rel.clone(), at).unwrap() {
        outbox::PushOutcome::Deferred { feature, .. } => assert_eq!(feature, "lineages.v1"),
        outbox::PushOutcome::Queued(_) => panic!("minor-0 worker must not accept lineages.v1"),
    }

    // 2. Upgrade worker to minor 1 with lineages.v1 + checks.v1 + finish.v1.
    let feats: BTreeSet<String> = ["lineages.v1", "checks.v1", "finish.v1"].into_iter().map(String::from).collect();
    store.conn().execute("UPDATE exec_workers SET minor = 1, features = ?2 WHERE worker_id = ?1", params![wid.hex(), serde_json::to_string(&feats).unwrap()]).unwrap();

    // Queue ReleaseLineage and RunChecks (live) and Finish (for an attempt that has no row -> ended).
    store
        .conn()
        .execute(
            "INSERT INTO exec_lineages (lineage, repo, docket, worker_id, generation, state, revision, created_at, updated_at)
             VALUES ('lin-1', 'acme/api', 'D-1', ?1, 1, 'live', 1, ?2, ?2)",
            params![wid.hex(), at],
        )
        .unwrap();
    assert!(matches!(outbox::try_push(store.conn(), &principal, Lane::Control, None, None, rel, at).unwrap(), outbox::PushOutcome::Queued(_)));
    let checks = WireCmd::RunChecks(RunChecks {
        lineage: "lin-1".into(),
        generation: 1,
        head: oid("4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b"),
        checks: vec![CheckDef { name: "test".into(), run: "cargo test".into(), timeout_s: 60, required: true, digest: Digest::of(b"test\ncargo test\n60") }],
    });
    assert!(matches!(outbox::try_push(store.conn(), &principal, Lane::Run, None, None, checks, at).unwrap(), outbox::PushOutcome::Queued(_)));
    let ended_att = AttemptRef { run: RunId(Id128::from_bytes([9; 16])), n: 1 };
    let fin = WireCmd::Finish(Finish { attempt: ended_att, generation: 1 });
    assert!(matches!(outbox::try_push(store.conn(), &principal, Lane::Control, Some(ended_att), None, fin, at).unwrap(), outbox::PushOutcome::Queued(_)));

    // 3. Roll back worker to minor 0 -> Register supersedes pending minor-1 rows.
    let empty: BTreeSet<String> = BTreeSet::new();
    store.conn().execute("UPDATE exec_workers SET minor = 0, features = '[]' WHERE worker_id = ?1", [wid.hex()]).unwrap();
    let sup = cs::supersede_unsupported_outbox(store.conn(), &principal, &empty).unwrap();
    assert_eq!(sup.len(), 3);

    // While features are still absent: ended attempt's Finish is dropped, the other 2 stay waiting!
    let s1 = outbox::requeue_all(store.conn(), at).unwrap();
    assert_eq!(s1, outbox::RequeueStats { requeued: 0, still_waiting: 2, dropped_ended: 1 });
    assert_eq!(cs::outbox_superseded(store.conn(), &principal, cs::SUPERSEDED_FEATURE).unwrap().len(), 2);

    // 4. Restore only `lineages.v1`: ReleaseLineage re-queues, RunChecks still waits!
    let partial: BTreeSet<String> = ["lineages.v1".to_string()].into_iter().collect();
    store.conn().execute("UPDATE exec_workers SET minor = 1, features = ?2 WHERE worker_id = ?1", params![wid.hex(), serde_json::to_string(&partial).unwrap()]).unwrap();
    let s2 = outbox::requeue_all(store.conn(), at).unwrap();
    assert_eq!(s2, outbox::RequeueStats { requeued: 1, still_waiting: 1, dropped_ended: 0 });

    // 5. Restore `checks.v1` too: RunChecks re-queues and superseded queue drains to 0!
    store.conn().execute("UPDATE exec_workers SET minor = 1, features = ?2 WHERE worker_id = ?1", params![wid.hex(), serde_json::to_string(&feats).unwrap()]).unwrap();
    let s3 = outbox::requeue_all(store.conn(), at).unwrap();
    assert_eq!(s3, outbox::RequeueStats { requeued: 1, still_waiting: 0, dropped_ended: 0 });
    assert!(cs::outbox_superseded(store.conn(), &principal, cs::SUPERSEDED_FEATURE).unwrap().is_empty());
}

/// r1-Open1: Register automatically re-queues superseded minor-1 commands via
/// `control::outbox::requeue_superseded` whenever negotiated features grow,
/// without running inside the publisher's tick loop.
#[tokio::test]
async fn r1_open1_register_requeues_superseded_when_features_grow() {
    use crate::execution::ids::BootId;
    use crate::execution::wire::{CapacityNow, Cursors, Inventory, Principal, Register};
    use crate::execution::worker::{Capabilities, Limits, ProtocolRange, WorkspaceCaps};
    use crate::worker::link::ControlLink;

    let shared = Shared::new(test_core());
    let (wid, cid, principal) = {
        let core = shared.lock();
        let c = core.store.conn();
        let cid = cs::control_id(c).unwrap();
        let wid = WorkerId(cs::new_id());
        let at = "2026-12-13T16:00:00.000Z";
        let feats: Vec<&str> = vec!["lineages.v1", "checks.v1", "finish.v1"];
        cs::enroll_embedded(c, wid, "emb", "k1", at).unwrap();
        c.execute("UPDATE exec_workers SET minor = 1, features = ?2 WHERE worker_id = ?1", params![wid.hex(), serde_json::to_string(&feats).unwrap()]).unwrap();
        let principal = cs::worker_principal(wid);
        let rel = WireCmd::ReleaseLineage(ReleaseLineage { lineage: "lin-1".into(), generation: 1 });
        assert!(matches!(outbox::try_push(c, &principal, Lane::Control, None, None, rel, at).unwrap(), outbox::PushOutcome::Queued(_)));
        (wid, cid, principal)
    };

    let emb = crate::control::embedded::Embedded::for_test(shared.clone(), cid, wid);
    let make_reg = |minor_max: u16, feats: BTreeSet<String>| Register {
        v: 1,
        minor_min: 0,
        minor_max,
        control: cid,
        principal: Principal::Worker { worker: wid, enrollment: 1 },
        boot: BootId(cs::new_id()),
        capabilities: Some(Capabilities {
            protocol: ProtocolRange { major: 1, minor_min: 0, minor_max },
            features: feats,
            os: "macos".into(),
            arch: "aarch64".into(),
            runtimes: Vec::new(),
            agents: Vec::new(),
            tools: BTreeSet::new(),
            workspace: WorkspaceCaps { folder: true, modes: BTreeSet::new(), local_clone: true, bundles: true, repos: BTreeSet::new() },
            limits: Limits { slots: 2, disk_free_mb: 10_000, max_bundle_mb: 64 },
            ephemeral: false,
        }),
        pools: Vec::new(),
        inventory: Inventory {
            revision: 1,
            base: None,
            runtimes: Vec::new(),
            reservations: Vec::new(),
            launches: Vec::new(),
            capacity: CapacityNow { slots_free: 2, slots_total: 2, unmanaged_agents: 0, disk_free_mb: 10_000, draining: false },
        },
        cursors: Cursors { commands_acked: 0, written: Vec::new() },
    };

    // 1. Worker rolls back to minor 0 (features shrink to empty) -> Register supersedes ReleaseLineage.
    emb.register(make_reg(0, BTreeSet::new())).await.unwrap();
    {
        let core = shared.lock();
        let sup = cs::outbox_superseded(core.store.conn(), &principal, cs::SUPERSEDED_FEATURE).unwrap();
        assert_eq!(sup.len(), 1, "rollback Register must supersede ReleaseLineage");
    }

    // 2. Worker upgrades back to minor 1 with `lineages.v1` -> Register detects features grew
    //    and calls `control::outbox::requeue_superseded` automatically!
    let mut restored = BTreeSet::new();
    restored.insert("lineages.v1".into());
    emb.register(make_reg(1, restored)).await.unwrap();
    {
        let core = shared.lock();
        let c = core.store.conn();
        assert!(cs::outbox_superseded(c, &principal, cs::SUPERSEDED_FEATURE).unwrap().is_empty(), "upgraded Register must clear superseded queue");
        let pending = cs::outbox_pending(c, &principal).unwrap();
        assert!(pending.iter().any(|cmd| matches!(cmd.body, WireCmd::ReleaseLineage(_))), "ReleaseLineage must be re-queued in outbox");
    }
}

// ---- §25.2 Grep rule (M4r1-S11, M4r1-S12, r1-S3) -----------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokKind {
    Ident(String),
    Str(String),
    Punct(char),
}

#[derive(Debug, Clone)]
struct Tok {
    kind: TokKind,
    line: usize,
}

/// Tokenize Rust source into identifiers, string literals (normal, byte, raw),
/// and punctuation, skipping whitespace, `//` comments, nested `/* ... */`
/// comments, and char literals.
fn tokenize_rust(src: &str) -> Vec<Tok> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    let mut line = 1usize;
    let mut out = Vec::new();

    while i < n {
        let b = bytes[i];
        // Whitespace
        if b == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
            i += 2;
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment (supports Rust nesting)
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            i += 2;
            while i < n && depth > 0 {
                if bytes[i] == b'\n' {
                    line += 1;
                    i += 1;
                } else if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < n && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Raw string literal: r"...", r#"..."#, br"...", br#"..."#, cr"..."
        if let Some((s, next_i, next_line)) = try_lex_raw_string(src, i, line) {
            out.push(Tok { kind: TokKind::Str(s), line });
            i = next_i;
            line = next_line;
            continue;
        }
        // Byte/C string literal prefix: b"...", c"..."
        if (b == b'b' || b == b'c') && i + 1 < n && bytes[i + 1] == b'"' {
            let (s, next_i, next_line) = lex_quoted_string(src, i + 1, line);
            out.push(Tok { kind: TokKind::Str(s), line });
            i = next_i;
            line = next_line;
            continue;
        }
        // Normal string literal
        if b == b'"' {
            let (s, next_i, next_line) = lex_quoted_string(src, i, line);
            out.push(Tok { kind: TokKind::Str(s), line });
            i = next_i;
            line = next_line;
            continue;
        }
        // Char literal vs lifetime: `'x'`, `'\''`, `'\n'`, `'\x7f'`, `'\u{1234}'`
        if b == b'\'' {
            if let Some(next_i) = try_skip_char_lit(bytes, i) {
                i = next_i;
                continue;
            }
            // Lifetime like `'a` or `'static`: emit `'` as punct.
            out.push(Tok { kind: TokKind::Punct('\''), line });
            i += 1;
            continue;
        }
        // Raw identifier `r#ident`
        if b == b'r' && i + 2 < n && bytes[i + 1] == b'#' && (bytes[i + 2].is_ascii_alphabetic() || bytes[i + 2] == b'_') {
            let start = i + 2;
            i = start + 1;
            while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push(Tok { kind: TokKind::Ident(src[start..i].to_string()), line });
            continue;
        }
        // Identifier or keyword
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push(Tok { kind: TokKind::Ident(src[start..i].to_string()), line });
            continue;
        }
        // Number literal (skip cleanly so `0x` doesn't look like ident)
        if b.is_ascii_digit() {
            while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            continue;
        }
        // Punctuation (ASCII)
        if b.is_ascii() {
            out.push(Tok { kind: TokKind::Punct(b as char), line });
            i += 1;
        } else {
            // Skip non-ASCII UTF-8 char safely.
            let ch = src[i..].chars().next().unwrap();
            i += ch.len_utf8();
        }
    }
    out
}

fn try_lex_raw_string(src: &str, start: usize, start_line: usize) -> Option<(String, usize, usize)> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut j = start;
    if (bytes[j] == b'b' || bytes[j] == b'c') && j + 1 < n && bytes[j + 1] == b'r' {
        j += 2;
    } else if bytes[j] == b'r' {
        j += 1;
    } else {
        return None;
    }
    let mut hashes = 0usize;
    while j < n && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if j >= n || bytes[j] != b'"' {
        return None;
    }
    j += 1;
    let body_start = j;
    let mut line = start_line;
    while j < n {
        if bytes[j] == b'\n' {
            line += 1;
            j += 1;
        } else if bytes[j] == b'"' {
            let mut k = 0;
            while k < hashes && j + 1 + k < n && bytes[j + 1 + k] == b'#' {
                k += 1;
            }
            if k == hashes {
                let s = src[body_start..j].to_string();
                return Some((s, j + 1 + hashes, line));
            }
            j += 1;
        } else {
            j += 1;
        }
    }
    Some((src[body_start..].to_string(), n, line))
}

fn lex_quoted_string(src: &str, quote_pos: usize, start_line: usize) -> (String, usize, usize) {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut j = quote_pos + 1;
    let mut line = start_line;
    let mut out = String::new();
    while j < n {
        let b = bytes[j];
        if b == b'\\' && j + 1 < n {
            match bytes[j + 1] {
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'\n' => {
                    line += 1;
                }
                other => out.push(other as char),
            }
            j += 2;
            continue;
        }
        if b == b'"' {
            return (out, j + 1, line);
        }
        if b == b'\n' {
            line += 1;
        }
        if b.is_ascii() {
            out.push(b as char);
            j += 1;
        } else {
            let ch = src[j..].chars().next().unwrap();
            out.push(ch);
            j += ch.len_utf8();
        }
    }
    (out, n, line)
}

fn try_skip_char_lit(bytes: &[u8], start: usize) -> Option<usize> {
    let n = bytes.len();
    if start + 2 >= n {
        return None;
    }
    if bytes[start + 1] == b'\\' {
        let mut j = start + 2;
        while j < n && j < start + 12 {
            if bytes[j] == b'\'' {
                return Some(j + 1);
            }
            if bytes[j] == b'\n' {
                return None;
            }
            j += 1;
        }
        return None;
    }
    // Single UTF-8 char followed immediately by `'`
    let mut j = start + 1;
    if bytes[j] == b'\'' || bytes[j] == b'\n' {
        return None;
    }
    j += 1;
    while j < n && (bytes[j] & 0b1100_0000) == 0b1000_0000 {
        j += 1;
    }
    if j < n && bytes[j] == b'\'' { Some(j + 1) } else { None }
}

fn find_matching_delim(toks: &[Tok], open_idx: usize, open: char, close: char) -> usize {
    let mut depth = 0usize;
    let mut i = open_idx;
    while i < toks.len() {
        match toks[i].kind {
            TokKind::Punct(c) if c == open => depth += 1,
            TokKind::Punct(c) if c == close => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
        i += 1;
    }
    toks.len().saturating_sub(1)
}

/// If `toks[i..]` starts with `#[cfg(test)]` (followed optionally by more
/// attributes and `pub(...)`) AND targets a `mod ... { ... }` (or `mod ...;`),
/// return the index immediately after that test module so only `#[cfg(test)] mod`
/// blocks are skipped (never fields or subsequent items, r1-S3).
fn try_skip_cfg_test_mod(toks: &[Tok], start: usize) -> Option<usize> {
    if !is_cfg_test_attr(toks, start) {
        return None;
    }
    let mut i = find_matching_delim(toks, start + 1, '[', ']') + 1;
    // Skip any additional outer attributes before the item.
    while i + 1 < toks.len() && toks[i].kind == TokKind::Punct('#') && toks[i + 1].kind == TokKind::Punct('[') {
        i = find_matching_delim(toks, i + 1, '[', ']') + 1;
    }
    // Skip optional `pub` / `pub(...)`.
    if i < toks.len() && matches!(&toks[i].kind, TokKind::Ident(s) if s == "pub") {
        i += 1;
        if i < toks.len() && toks[i].kind == TokKind::Punct('(') {
            i = find_matching_delim(toks, i, '(', ')') + 1;
        }
    }
    // Only skip if the item is `mod`.
    if i >= toks.len() || !matches!(&toks[i].kind, TokKind::Ident(s) if s == "mod") {
        return None;
    }
    i += 1;
    while i < toks.len() {
        match toks[i].kind {
            TokKind::Punct(';') => return Some(i + 1),
            TokKind::Punct('{') => return Some(find_matching_delim(toks, i, '{', '}') + 1),
            _ => i += 1,
        }
    }
    Some(toks.len())
}

fn is_cfg_test_attr(toks: &[Tok], i: usize) -> bool {
    if i + 6 >= toks.len() {
        return false;
    }
    toks[i].kind == TokKind::Punct('#')
        && toks[i + 1].kind == TokKind::Punct('[')
        && matches!(&toks[i + 2].kind, TokKind::Ident(s) if s == "cfg")
        && toks[i + 3].kind == TokKind::Punct('(')
        && matches!(&toks[i + 4].kind, TokKind::Ident(s) if s == "test")
        && toks[i + 5].kind == TokKind::Punct(')')
        && toks[i + 6].kind == TokKind::Punct(']')
}

#[derive(Clone, Debug)]
enum ArgVal {
    Lit(String, usize),
    Var(String, usize),
}

impl ArgVal {
    fn as_lit(&self) -> Option<&str> {
        match self {
            ArgVal::Lit(s, _) => Some(s.as_str()),
            ArgVal::Var(..) => None,
        }
    }
}

fn is_skipped_macro(name: &str) -> bool {
    matches!(name, "json" | "say" | "println" | "eprintln" | "print" | "eprint" | "debug" | "info" | "warn" | "error" | "trace")
}

/// Skip a `macro!(...)` / `macro![...]` / `macro!{...}` starting at `i` (macro name ident).
fn try_skip_macro(toks: &[Tok], i: usize) -> Option<usize> {
    if i + 2 >= toks.len() {
        return None;
    }
    let TokKind::Ident(ref name) = toks[i].kind else { return None };
    if !is_skipped_macro(name) || toks[i + 1].kind != TokKind::Punct('!') {
        return None;
    }
    let (open, close) = match toks[i + 2].kind {
        TokKind::Punct('(') => ('(', ')'),
        TokKind::Punct('[') => ('[', ']'),
        TokKind::Punct('{') => ('{', '}'),
        _ => return None,
    };
    Some(find_matching_delim(toks, i + 2, open, close) + 1)
}

/// Collect simple `const`/`static`/`let` string literal bindings and array/vec string lists
/// from non-skipped tokens so variables/consts passed to `gh`/`git`/`reqwest` resolve (r2-S-2).
fn collect_string_bindings(toks: &[Tok], skip: &[bool]) -> (HashMap<String, Vec<String>>, HashMap<String, Vec<String>>) {
    let mut strs: HashMap<String, Vec<String>> = HashMap::new();
    let mut lists: HashMap<String, Vec<String>> = HashMap::new();
    let mut i = 0;
    while i < toks.len() {
        if skip[i] {
            i += 1;
            continue;
        }
        if let TokKind::Ident(ref kw) = toks[i].kind
            && matches!(kw.as_str(), "const" | "static" | "let")
        {
            let mut j = i + 1;
            if j < toks.len() && matches!(&toks[j].kind, TokKind::Ident(m) if m == "mut") {
                j += 1;
            }
            if j < toks.len()
                && let TokKind::Ident(ref name) = toks[j].kind
            {
                let var = name.clone();
                j += 1;
                // Advance to `=` before `;` or `{`.
                while j < toks.len() && !matches!(toks[j].kind, TokKind::Punct('=') | TokKind::Punct(';') | TokKind::Punct('{')) {
                    j += 1;
                }
                if j < toks.len() && toks[j].kind == TokKind::Punct('=') {
                    let mut rhs = j + 1;
                    // Handle direct string literal: `let m = "POST";` or `const PUSH: &str = "push";`
                    if rhs < toks.len()
                        && let TokKind::Str(ref val) = toks[rhs].kind
                    {
                        strs.entry(var).or_default().push(val.clone());
                    } else {
                        // Handle `&[...]` or `vec![...]` or `[...]`.
                        if rhs < toks.len() && toks[rhs].kind == TokKind::Punct('&') {
                            rhs += 1;
                        }
                        if rhs + 1 < toks.len() && matches!(&toks[rhs].kind, TokKind::Ident(v) if v == "vec") && toks[rhs + 1].kind == TokKind::Punct('!') {
                            rhs += 2;
                        }
                        if rhs < toks.len() && toks[rhs].kind == TokKind::Punct('[') {
                            let close = find_matching_delim(toks, rhs, '[', ']');
                            let mut items = Vec::new();
                            for t in &toks[rhs + 1..close.min(toks.len())] {
                                if let TokKind::Str(ref val) = t.kind {
                                    items.push(val.clone());
                                }
                            }
                            if !items.is_empty() {
                                lists.entry(var).or_default().extend(items);
                            }
                        }
                    }
                }
            }
        }
        // Handle `args.push("...")` appended to a known list variable.
        if let TokKind::Ident(ref var) = toks[i].kind
            && i + 4 < toks.len()
            && toks[i + 1].kind == TokKind::Punct('.')
            && matches!(&toks[i + 2].kind, TokKind::Ident(m) if m == "push")
            && toks[i + 3].kind == TokKind::Punct('(')
            && let TokKind::Str(ref val) = toks[i + 4].kind
        {
            lists.entry(var.clone()).or_default().push(val.clone());
        }
        i += 1;
    }
    (strs, lists)
}

/// Expand simple `{IDENT}` format interpolations using `str_bindings` (e.g. `format!("query={QUERY}")`).
fn expand_format_vars(s: &str, str_bindings: &HashMap<String, Vec<String>>) -> Vec<String> {
    if !s.contains('{') {
        return vec![s.to_string()];
    }
    let mut expanded = s.to_string();
    for (k, vals) in str_bindings {
        let needle = format!("{{{k}}}");
        if expanded.contains(&needle)
            && let Some(first) = vals.first()
        {
            expanded = expanded.replace(&needle, first);
        }
    }
    if expanded == s { vec![s.to_string()] } else { vec![s.to_string(), expanded] }
}

/// Collect resolved string arguments and variable references inside `toks[start..=end]`,
/// skipping nested `json!(...)` and logging macros.
fn collect_args_resolved(toks: &[Tok], start: usize, end: usize, str_bindings: &HashMap<String, Vec<String>>, list_bindings: &HashMap<String, Vec<String>>) -> Vec<ArgVal> {
    let mut out = Vec::new();
    let mut i = start;
    while i <= end && i < toks.len() {
        if let Some(after) = try_skip_macro(toks, i) {
            i = after;
            continue;
        }
        match &toks[i].kind {
            TokKind::Str(s) => {
                for v in expand_format_vars(s, str_bindings) {
                    out.push(ArgVal::Lit(v, toks[i].line));
                }
            }
            TokKind::Ident(id) => {
                let prev_is_member = i > start && matches!(toks[i - 1].kind, TokKind::Punct('.') | TokKind::Punct(':'));
                let next_is_call_or_path = i < end && i + 1 < toks.len() && matches!(toks[i + 1].kind, TokKind::Punct('(') | TokKind::Punct('!') | TokKind::Punct(':'));
                if !prev_is_member && !next_is_call_or_path && !matches!(id.as_str(), "let" | "mut" | "ref" | "as" | "Some" | "None" | "true" | "false") {
                    if let Some(vals) = str_bindings.get(id) {
                        for v in vals {
                            out.push(ArgVal::Lit(v.clone(), toks[i].line));
                        }
                    } else if let Some(vals) = list_bindings.get(id) {
                        for v in vals {
                            out.push(ArgVal::Lit(v.clone(), toks[i].line));
                        }
                    } else {
                        out.push(ArgVal::Var(id.clone(), toks[i].line));
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    out
}

fn is_http_write_method(s: &str) -> bool {
    matches!(s.to_ascii_uppercase().as_str(), "POST" | "PATCH" | "PUT" | "DELETE")
}

fn is_inline_write_method_flag(s: &str) -> bool {
    let up = s.to_ascii_uppercase();
    matches!(up.as_str(), "-XPOST" | "-XPATCH" | "-XPUT" | "-XDELETE" | "--METHOD=POST" | "--METHOD=PATCH" | "--METHOD=PUT" | "--METHOD=DELETE")
}

fn is_explicit_read_method(args: &[ArgVal]) -> bool {
    for (idx, a) in args.iter().enumerate() {
        let Some(s) = a.as_lit() else { continue };
        let up = s.to_ascii_uppercase();
        if matches!(up.as_str(), "-XGET" | "-XHEAD" | "--METHOD=GET" | "--METHOD=HEAD") {
            return true;
        }
        if (s == "-X" || s == "--method")
            && let Some(next) = args.get(idx + 1).and_then(ArgVal::as_lit)
            && matches!(next.to_ascii_uppercase().as_str(), "GET" | "HEAD")
        {
            return true;
        }
    }
    false
}

fn is_push_arg(s: &str) -> bool {
    s == "push" || s.starts_with("push ") || s.ends_with(" push") || s.contains(" push ")
}

fn has_git_push_context(args: &[ArgVal]) -> bool {
    args.iter().filter_map(ArgVal::as_lit).any(|s| {
        matches!(s, "--force" | "-f" | "--force-with-lease" | "--set-upstream" | "-u" | "--tags" | "--delete" | "--atomic" | "--quiet" | "-c" | "origin" | "HEAD")
            || s.starts_with("--force-with-lease=")
            || s.starts_with("refs/heads/")
            || s.starts_with("HEAD:")
            || s.contains(":refs/heads/")
    })
}

fn has_gh_subcommand_flag(args: &[ArgVal]) -> bool {
    args.iter().filter_map(ArgVal::as_lit).any(|s| {
        matches!(s, "-R" | "--repo" | "--fill" | "--base" | "--head" | "--title" | "--body" | "--body-file" | "--draft" | "--reviewer" | "--approve" | "--request-changes")
            || s.starts_with("--repo=")
    })
}

fn has_graphql_mutation(s: &str) -> bool {
    let low = s.to_ascii_lowercase();
    low.contains("mutation ") || low.contains("mutation{") || low.contains("mutation(") || low.contains("query=mutation")
}

fn shell_cmd_writes_to_github(s: &str) -> Option<&'static str> {
    let words: Vec<&str> = s.split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '\'' | '"')).filter(|w| !w.is_empty()).collect();
    for i in 0..words.len() {
        let w = words[i];
        if (w == "git" || w.ends_with("/git")) && words[i + 1..].contains(&"push") {
            return Some("shell git push");
        }
        if w == "gh" || w.ends_with("/gh") {
            let rest = &words[i + 1..];
            if rest.contains(&"pr") && rest.iter().any(|x| matches!(*x, "create" | "edit" | "comment" | "review" | "merge")) {
                return Some("shell gh pr write");
            }
            if rest.contains(&"issue") && rest.contains(&"comment") {
                return Some("shell gh issue comment");
            }
            if rest.contains(&"api") {
                if rest.iter().any(|x| is_inline_write_method_flag(x)) {
                    return Some("shell gh api write");
                }
                for win in rest.windows(2) {
                    if (win[0] == "-X" || win[0] == "--method") && is_http_write_method(win[1]) {
                        return Some("shell gh api write");
                    }
                }
                if !rest.contains(&"graphql") && rest.iter().any(|x| matches!(*x, "-f" | "-F" | "--field" | "--raw-field" | "--input")) {
                    return Some("shell gh api implicit POST");
                }
            }
        }
    }
    None
}

/// Find the end of a method call chain starting at `after_open` (token after `(`),
/// stopping at `;` or closing `}` / `,`.
fn find_chain_end(toks: &[Tok], skip: &[bool], start: usize) -> usize {
    let mut j = start;
    let mut end = start.saturating_sub(1);
    while j < toks.len() && !skip[j] {
        match toks[j].kind {
            TokKind::Punct(';') | TokKind::Punct('}') => break,
            TokKind::Punct('(') => {
                j = find_matching_delim(toks, j, '(', ')');
                end = j;
            }
            TokKind::Punct('[') => {
                j = find_matching_delim(toks, j, '[', ']');
                end = j;
            }
            _ => {
                end = j;
            }
        }
        j += 1;
    }
    end
}

/// Check a `gh` argument list for globally banned merge forms and (outside publisher/legacy)
/// GitHub writes: explicit/variable `-X`/`--method`, implicit `-f`/`-F`/`--input` POST,
/// GraphQL mutations, and non-adjacent `pr ... create|edit|comment|review` / `issue ... comment`.
#[allow(clippy::too_many_arguments)]
fn check_gh_args(
    args: &[ArgVal],
    rel_path: &str,
    call_line: usize,
    callee: &str,
    check_writes: bool,
    is_publisher: bool,
    in_allowed: bool,
    slash_merge: &str,
    push_violation: &mut impl FnMut(usize, &'static str, String),
) {
    let lits: Vec<&str> = args.iter().filter_map(ArgVal::as_lit).collect();

    // Globally banned merge forms (everywhere, publisher included).
    let has_put = lits.iter().any(|s| {
        let u = s.to_ascii_uppercase();
        u == "PUT" || u == "-XPUT" || u == "--METHOD=PUT"
    });
    if has_put && lits.iter().any(|s| s.contains(slash_merge)) {
        push_violation(call_line, "merge", format!("{rel_path}:{call_line}: banned merge form (PUT .../merge) in {callee}(...)"));
    }
    if let Some(pr_pos) = lits.iter().position(|s| *s == "pr")
        && lits[pr_pos + 1..].contains(&"merge")
    {
        push_violation(call_line, "merge", format!("{rel_path}:{call_line}: banned merge form (pr merge) in {callee}(...)"));
    }

    if !check_writes || is_publisher || in_allowed {
        return;
    }

    // 1. Inline write method flags: `-XPOST`, `--method=PATCH`, etc.
    if lits.iter().any(|s| is_inline_write_method_flag(s)) {
        push_violation(call_line, "write", format!("{rel_path}:{call_line}: GitHub write outside publisher/legacy (gh api write method flag) in {callee}(...)"));
        return;
    }

    // 2. `-X` or `--method` followed by a write method literal OR an unresolved variable.
    for (idx, a) in args.iter().enumerate() {
        if let Some(flag) = a.as_lit()
            && (flag == "-X" || flag == "--method")
            && let Some(next) = args.get(idx + 1)
        {
            match next {
                ArgVal::Lit(m, _) if is_http_write_method(m) => {
                    push_violation(call_line, "write", format!("{rel_path}:{call_line}: GitHub write outside publisher/legacy (gh api -X {m}) in {callee}(...)"));
                    return;
                }
                ArgVal::Var(v, _) => {
                    push_violation(call_line, "write", format!("{rel_path}:{call_line}: GitHub write outside publisher/legacy (gh api -X variable {v}) in {callee}(...)"));
                    return;
                }
                _ => {}
            }
        }
    }

    // 3. `gh pr ... create|edit|comment|review` (adjacent or non-adjacent, e.g. `pr -R a/b create`)
    //    and `gh issue ... comment`, plus combined strings.
    if lits.iter().any(|s| matches!(*s, "pr create" | "pr edit" | "pr comment" | "pr review" | "issue comment")) {
        push_violation(call_line, "write", format!("{rel_path}:{call_line}: GitHub write outside publisher/legacy (gh write subcommand) in {callee}(...)"));
        return;
    }
    if let Some(pr_pos) = lits.iter().position(|s| *s == "pr")
        && lits[pr_pos + 1..].iter().any(|s| matches!(*s, "create" | "edit" | "comment" | "review"))
    {
        push_violation(call_line, "write", format!("{rel_path}:{call_line}: GitHub write outside publisher/legacy (gh pr write subcommand) in {callee}(...)"));
        return;
    }
    if let Some(iss_pos) = lits.iter().position(|s| *s == "issue")
        && lits[iss_pos + 1..].contains(&"comment")
    {
        push_violation(call_line, "write", format!("{rel_path}:{call_line}: GitHub write outside publisher/legacy (gh issue comment) in {callee}(...)"));
        return;
    }

    // 4. `gh api`: GraphQL mutations vs implicit POST via `-f`/`-F`/`--field`/`--raw-field`/`--input`.
    if lits.contains(&"api") {
        let is_graphql = lits.contains(&"graphql");
        if is_graphql {
            if lits.iter().any(|s| has_graphql_mutation(s)) {
                push_violation(call_line, "write", format!("{rel_path}:{call_line}: GitHub write outside publisher/legacy (gh api graphql mutation) in {callee}(...)"));
            }
        } else if !is_explicit_read_method(args)
            && lits.iter().any(|s| {
                matches!(*s, "-f" | "-F" | "--field" | "--raw-field" | "--input") || s.starts_with("--field=") || s.starts_with("--raw-field=") || s.starts_with("--input=")
            })
        {
            push_violation(call_line, "write", format!("{rel_path}:{call_line}: GitHub write outside publisher/legacy (gh api implicit POST) in {callee}(...)"));
        }
    }
}

/// Token- and item-aware §25.2 scanner (r1-S3, r2-S-2):
/// - Skips ONLY `#[cfg(test)] mod ... { ... }` blocks (never struct fields or later items).
/// - Resolves local `const`/`static`/`let` string and array/vec bindings.
/// - Catches `gh` writes across any `Command` chain or helper (`-X`/`--method` literal or variable,
///   implicit POST via `-f`/`-F`/`--input` outside `graphql`, `graphql` mutations, non-adjacent
///   `pr ... create|edit|comment|review` and `issue ... comment`).
/// - Catches `git push` through `git`, `/usr/bin/git`, `sh -c`, a variable/const, or any helper.
/// - Catches `reqwest` (or any HTTP client) non-GET requests to `api.github.com`.
/// - Bans `pr merge`, `PUT .../merge`, `enablePullRequestAutoMerge`, and `mergePullRequest`
///   everywhere in `src/`, publisher included.
/// - Ignores `json!` (including `serde_json::json!`) and logging macros (`say!`, etc.).
/// - Allow-lists `src/control/publisher/` (for non-merge writes) and the three §25.2
///   legacy functions (`review/post.rs::legacy_run`, `build/steps.rs::legacy_open_pr`,
///   `build/address.rs::legacy_push`).
fn scan_non_test_code(rel_path: &str, src: &str, check_writes: bool) -> Vec<String> {
    let toks = tokenize_rust(src);
    let is_publisher = rel_path.starts_with("control/publisher/");
    let allowed_fn = match rel_path {
        "review/post.rs" => Some("legacy_run"),
        "build/steps.rs" => Some("legacy_open_pr"),
        "build/address.rs" => Some("legacy_push"),
        _ => None,
    };

    // Build banned merge tokens dynamically so this scanner doesn't match itself.
    let enable_auto_merge = ["enablePullRequest", "AutoMerge"].concat();
    let merge_pr_gql = ["merge", "PullRequest"].concat();
    let pr_merge_sp = ["pr ", "merge"].concat();
    let slash_merge = ["/merge"].concat();

    // First pass: mark token ranges that belong to `#[cfg(test)] mod ...` or the allow-listed legacy fn.
    let mut skip = vec![false; toks.len()];
    let mut in_allowed = vec![false; toks.len()];
    let mut i = 0;
    while i < toks.len() {
        if let Some(after) = try_skip_cfg_test_mod(&toks, i) {
            for slot in &mut skip[i..after.min(toks.len())] {
                *slot = true;
            }
            i = after;
            continue;
        }
        if let Some(target_fn) = allowed_fn
            && matches!(&toks[i].kind, TokKind::Ident(s) if s == "fn")
            && i + 1 < toks.len()
            && matches!(&toks[i + 1].kind, TokKind::Ident(name) if name == target_fn)
        {
            let mut j = i + 2;
            while j < toks.len() {
                match toks[j].kind {
                    TokKind::Punct('(') => j = find_matching_delim(&toks, j, '(', ')') + 1,
                    TokKind::Punct('[') => j = find_matching_delim(&toks, j, '[', ']') + 1,
                    TokKind::Punct('{') => {
                        let close = find_matching_delim(&toks, j, '{', '}');
                        for slot in &mut in_allowed[j..=close.min(toks.len() - 1)] {
                            *slot = true;
                        }
                        i = close + 1;
                        break;
                    }
                    TokKind::Punct(';') => {
                        i = j + 1;
                        break;
                    }
                    _ => j += 1,
                }
            }
            continue;
        }
        i += 1;
    }

    let (str_bindings, list_bindings) = collect_string_bindings(&toks, &skip);

    let mut violations = Vec::new();
    let mut reported_lines: HashSet<(usize, &'static str)> = HashSet::new();
    let mut push_violation = |line: usize, kind: &'static str, msg: String| {
        if reported_lines.insert((line, kind)) {
            violations.push(msg);
        }
    };

    // Second pass: scan non-skipped tokens.
    let mut idx = 0;
    while idx < toks.len() {
        if skip[idx] {
            idx += 1;
            continue;
        }
        // Skip `json!(...)`, `serde_json::json!(...)`, and logging macros (`say!`, etc.).
        if let Some(after) = try_skip_macro(&toks, idx) {
            idx = after;
            continue;
        }

        // Globally banned string literals (everywhere in non-test code).
        if let TokKind::Str(ref s) = toks[idx].kind
            && (s.contains(&enable_auto_merge) || s.contains(&merge_pr_gql) || s.contains(&pr_merge_sp))
        {
            push_violation(toks[idx].line, "merge", format!("{rel_path}:{}: banned merge form: {s:?}", toks[idx].line));
        }

        // Inspect every non-macro call expression `callee(...)` across all lines.
        if let TokKind::Ident(ref callee) = toks[idx].kind
            && idx + 1 < toks.len()
            && toks[idx + 1].kind == TokKind::Punct('(')
            && (idx == 0 || !matches!(&toks[idx - 1].kind, TokKind::Ident(prev) if prev == "fn"))
        {
            let call_line = toks[idx].line;
            let close = find_matching_delim(&toks, idx + 1, '(', ')');
            let args = collect_args_resolved(&toks, idx + 1, close, &str_bindings, &list_bindings);
            let lits: Vec<&str> = args.iter().filter_map(ArgVal::as_lit).collect();

            // A. `Command::new(prog)...` method chain (gh, git, /usr/bin/git, sh -c, etc.).
            if callee == "new" {
                let chain_end = find_chain_end(&toks, &skip, close + 1);
                let chain_args = collect_args_resolved(&toks, close + 1, chain_end, &str_bindings, &list_bindings);
                let is_gh_prog = lits.iter().any(|s| *s == "gh" || s.ends_with("/gh"));
                let is_git_prog = lits.iter().any(|s| *s == "git" || s.ends_with("/git"));
                let is_shell_prog = lits.iter().any(|s| matches!(*s, "sh" | "bash" | "zsh" | "dash") || s.ends_with("/sh") || s.ends_with("/bash") || s.ends_with("/zsh"));

                if is_gh_prog {
                    check_gh_args(&chain_args, rel_path, call_line, "Command::new(\"gh\")", check_writes, is_publisher, in_allowed[idx], &slash_merge, &mut push_violation);
                }
                if is_git_prog && check_writes && !is_publisher && !in_allowed[idx] && chain_args.iter().filter_map(ArgVal::as_lit).any(is_push_arg) {
                    push_violation(call_line, "write", format!("{rel_path}:{call_line}: GitHub write outside publisher/legacy (Command::new git push)"));
                }
                if is_shell_prog {
                    for s in chain_args.iter().filter_map(ArgVal::as_lit) {
                        if s.contains(&pr_merge_sp) || s.contains(&enable_auto_merge) || s.contains(&merge_pr_gql) {
                            push_violation(call_line, "merge", format!("{rel_path}:{call_line}: banned merge form in shell command"));
                        } else if check_writes
                            && !is_publisher
                            && !in_allowed[idx]
                            && let Some(why) = shell_cmd_writes_to_github(s)
                        {
                            push_violation(call_line, "write", format!("{rel_path}:{call_line}: GitHub write outside publisher/legacy ({why})"));
                        }
                    }
                }
            }

            // B. `gh` helper calls (`gh(...)`, `run_gh(...)`, `gh_api(...)`, `gh_cmd(...)`).
            let callee_is_gh = matches!(callee.as_str(), "gh" | "run_gh" | "gh_api" | "gh_cmd");
            if callee_is_gh {
                check_gh_args(&args, rel_path, call_line, callee, check_writes, is_publisher, in_allowed[idx], &slash_merge, &mut push_violation);
            }

            // C. `git` helper calls (`git(...)`, `run_git(...)`, `git_push(...)`, `git_push_with(...)`).
            let callee_is_git = matches!(callee.as_str(), "git" | "run_git" | "git_push" | "git_push_with");
            if callee_is_git && check_writes && !is_publisher && !in_allowed[idx] && lits.iter().any(|s| is_push_arg(s)) {
                push_violation(call_line, "write", format!("{rel_path}:{call_line}: GitHub write outside publisher/legacy (git push) in {callee}(...)"));
            }

            // D. Arbitrary helper calls passing git push flags or explicit gh write flags.
            if !callee_is_gh && !callee_is_git && callee != "new" {
                let has_put = lits.iter().any(|s| {
                    let u = s.to_ascii_uppercase();
                    u == "PUT" || u == "-XPUT" || u == "--METHOD=PUT"
                });
                if has_put && lits.iter().any(|s| s.contains(&slash_merge)) {
                    push_violation(call_line, "merge", format!("{rel_path}:{call_line}: banned merge form (PUT .../merge) in {callee}(...)"));
                }
                if check_writes && !is_publisher && !in_allowed[idx] {
                    if lits.iter().any(|s| is_push_arg(s)) && has_git_push_context(&args) {
                        push_violation(call_line, "write", format!("{rel_path}:{call_line}: GitHub write outside publisher/legacy (git push via helper {callee})"));
                    } else if lits.iter().any(|s| is_inline_write_method_flag(s)) {
                        push_violation(call_line, "write", format!("{rel_path}:{call_line}: GitHub write outside publisher/legacy (write method flag in {callee})"));
                    } else if let Some(pr_pos) = lits.iter().position(|s| *s == "pr")
                        && lits[pr_pos + 1..].iter().any(|s| matches!(*s, "create" | "edit" | "comment" | "review"))
                        && has_gh_subcommand_flag(&args)
                    {
                        push_violation(call_line, "write", format!("{rel_path}:{call_line}: GitHub write outside publisher/legacy (gh pr write in {callee})"));
                    }
                }
            }

            // E. HTTP client (`reqwest` or any client) non-GET requests to `api.github.com` (r2-S-2).
            let is_http_method_call = idx > 0 && toks[idx - 1].kind == TokKind::Punct('.') && matches!(callee.as_str(), "post" | "put" | "patch" | "delete" | "request");
            if is_http_method_call {
                let is_write_http = if callee == "request" {
                    // Check for Method::POST/PUT/PATCH/DELETE or "POST"/"PUT"/"PATCH"/"DELETE" in call tokens.
                    toks[idx + 1..=close.min(toks.len() - 1)].iter().any(|t| match &t.kind {
                        TokKind::Ident(m) => is_http_write_method(m),
                        TokKind::Str(s) => is_http_write_method(s),
                        _ => false,
                    })
                } else {
                    true
                };
                if is_write_http {
                    let chain_end = find_chain_end(&toks, &skip, close + 1);
                    let chain_args = collect_args_resolved(&toks, idx + 1, chain_end, &str_bindings, &list_bindings);
                    let targets_github = chain_args.iter().filter_map(ArgVal::as_lit).any(|s| s.contains("api.github.com"));
                    if targets_github {
                        let is_put_merge = (callee == "put"
                            || toks[idx + 1..=close.min(toks.len() - 1)].iter().any(|t| matches!(&t.kind, TokKind::Ident(m) if m.eq_ignore_ascii_case("PUT"))))
                            && chain_args.iter().filter_map(ArgVal::as_lit).any(|s| s.contains(&slash_merge));
                        if is_put_merge {
                            push_violation(call_line, "merge", format!("{rel_path}:{call_line}: banned merge form (HTTP PUT .../merge to api.github.com)"));
                        } else if check_writes && !is_publisher && !in_allowed[idx] {
                            push_violation(call_line, "write", format!("{rel_path}:{call_line}: GitHub write outside publisher/legacy (HTTP {callee} to api.github.com)"));
                        }
                    }
                }
            }
        }

        idx += 1;
    }

    violations
}

fn walk_src_rs(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let p = entry.path();
        if p.is_dir() {
            walk_src_rs(root, &p, out);
        } else if p.extension().is_some_and(|e| e == "rs") {
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            if rel.ends_with("/tests.rs") || rel == "tests.rs" {
                continue;
            }
            let src = std::fs::read_to_string(&p).unwrap();
            out.push((rel, src));
        }
    }
}

/// §25.2 (M4r1 notes): merge forms (`pr merge`, `PUT .../merge`,
/// `enablePullRequestAutoMerge`) are banned EVERYWHERE in `src/`, publisher included.
#[test]
fn no_merge_forms_anywhere_in_src() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    walk_src_rs(&root, &root, &mut files);
    let mut bad = Vec::new();
    for (rel, src) in files {
        bad.extend(scan_non_test_code(&rel, &src, false));
    }
    assert!(bad.is_empty(), "banned merge forms found in src/:\n{}", bad.join("\n"));
}

/// Verify the §25.2 grep scanner detects every banned pattern (including r1-S3
/// blind spots: writes after `#[cfg(test)]` fields, rustfmt-wrapped calls,
/// `--method=POST`, `-XPOST`, `Command::new("git").arg("push")`, and the real
/// `build/address.rs:841-854` push), does not false-positive on JSON keys or
/// `review/links.rs:674,688`, and honors `src/control/publisher/` and the three
/// named legacy functions.
#[test]
fn grep_rule_scanner_catches_banned_writes_and_allows_exemptions() {
    assert!(!scan_non_test_code("other.rs", r#"gh(&["api", "-X", "POST", "repos/a/b/pulls"]);"#, true).is_empty());
    assert!(!scan_non_test_code("other.rs", r#"gh(&["api", "--method=POST", &p]);"#, true).is_empty(), "must catch --method=POST");
    assert!(!scan_non_test_code("other.rs", r#"gh(&["api", "-XPOST", &p]);"#, true).is_empty(), "must catch -XPOST");
    assert!(!scan_non_test_code("other.rs", r#"gh(&["pr", "create", "--repo", "a/b"]);"#, true).is_empty());
    assert!(!scan_non_test_code("other.rs", r#"git(&w, &["push", &url]);"#, true).is_empty());
    assert!(!scan_non_test_code("other.rs", r#"Command::new("git").arg("push").arg(&url).output();"#, true).is_empty());
    assert!(!scan_non_test_code("control/publisher/mod.rs", r#"gh(&["pr", "merge", "1"]);"#, true).is_empty());
    assert!(scan_non_test_code("control/publisher/mod.rs", r#"gh(&["api", "-X", "POST", "repos/a/b/pulls"]);"#, true).is_empty());
    assert!(scan_non_test_code("review/post.rs", "pub async fn legacy_run() {\n    gh(&[\"api\", \"-X\", \"POST\", \"repos/a/b/pulls/1/reviews\"]);\n}\n", true).is_empty());
    assert!(scan_non_test_code("build/address.rs", "pub async fn legacy_push() {\n    git(&w, &[\"-c\", \"push\", &url]);\n}\n", true).is_empty());

    // r1-S3 blind spot 1: write after a #[cfg(test)] struct field must be caught.
    let after_cfg_field =
        "struct Core {\n    #[cfg(test)]\n    pub test_dir: Option<u8>,\n}\nasync fn post() {\n    gh(&[\"api\", \"-X\", \"POST\", \"repos/a/b/pulls/1/reviews\"]);\n}\n";
    assert!(!scan_non_test_code("hub.rs", after_cfg_field, true).is_empty(), "must catch writes after #[cfg(test)] field");

    // r1-S3 blind spot 2: rustfmt-wrapped multi-line git push and gh POST must both be caught.
    let wrapped = "async fn p() {\n    git(\n        &w,\n        &[\n            \"-c\",\n            \"push\",\n            &url,\n        ],\n    )\n    .await?;\n    gh(&[\n        \"api\",\n        \"-X\",\n        \"POST\",\n        &path,\n    ]);\n}\n";
    let wrapped_hits = scan_non_test_code("other.rs", wrapped, true);
    assert!(wrapped_hits.len() >= 2, "must catch rustfmt-wrapped git push and gh POST, got: {wrapped_hits:?}");

    // r1-S3 blind spot 3: JSON keys must never false-positive.
    assert!(scan_non_test_code("other.rs", "let d = json!({\"pr\": 1, \"source\": \"review\"});\n", true).is_empty(), "must not false-positive on JSON");

    // r1-S3 real file checks: review/links.rs has zero hits; build/address.rs:841-854 IS flagged!
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let links_src = std::fs::read_to_string(root.join("review/links.rs")).unwrap();
    let links_hits = scan_non_test_code("review/links.rs", &links_src, true);
    assert!(links_hits.is_empty(), "review/links.rs must not false-positive: {links_hits:?}");

    // M4-E renamed build/address.rs::push -> legacy_push: under its real path it is exempted;
    // scanned under an unexempted path the scanner still catches the real --force-with-lease push inside it.
    let addr_src = std::fs::read_to_string(root.join("build/address.rs")).unwrap();
    let addr_exempt = scan_non_test_code("build/address.rs", &addr_src, true);
    assert!(addr_exempt.is_empty(), "build/address.rs::legacy_push must be exempted, got: {addr_exempt:?}");
    let addr_hits = scan_non_test_code("other.rs", &addr_src, true);
    assert!(
        addr_hits.iter().any(|h| h.contains("--force-with-lease") || h.contains("git push")),
        "must catch real --force-with-lease push in build/address.rs without exemptions, got: {addr_hits:?}"
    );
    // Read-only GraphQL query in build/address.rs:56 must NOT be flagged!
    assert!(!addr_hits.iter().any(|h| h.contains("other.rs:56:")), "read-only GraphQL query must not be flagged: {addr_hits:?}");

    // r2-S-2 (probe2_e): every GitHub write spelling is caught, including widened reqwest + graphql rules.
    let sneaks: &[(&str, &str)] = &[
        ("gh -X PATCH via args()", r#"fn f() { let _ = Command::new("gh").args(["api", "-X", "PATCH", "repos/a/b/pulls/1"]).output(); }"#),
        ("gh chained .arg() -X POST", r#"fn f() { let _ = Command::new("gh").arg("api").arg("-X").arg("POST").arg(&p).output(); }"#),
        ("gh implicit POST via -f", r#"fn f() { gh(&["api", "repos/a/b/issues/1/comments", "-f", "body=hi"]); }"#),
        ("gh implicit POST via -F", r#"fn f() { gh(&["api", "repos/a/b/issues/1/comments", "-F", "count=1"]); }"#),
        ("gh implicit POST via --input", r#"fn f() { gh(&["api", &path, "--input", "-"]); }"#),
        ("gh method in a variable", r#"fn f() { let m = "POST"; gh(&["api", "-X", m, &path]); }"#),
        ("gh method as param", r#"fn f(m: &str) { gh(&["api", "-X", m, &path]); }"#),
        ("gh pr -R x create (non-adjacent)", r#"fn f() { gh(&["pr", "-R", "a/b", "create", "--fill"]); }"#),
        ("graphql mergePullRequest", r#"fn f() { gh(&["api", "graphql", "-f", "query=mutation { mergePullRequest(input: {pullRequestId: \"x\"}) { clientMutationId } }"]); }"#),
        ("graphql mutation (non-merge)", r#"fn f() { gh(&["api", "graphql", "-f", "query=mutation { addComment(input: {}) { clientMutationId } }"]); }"#),
        ("reqwest POST api.github.com", r#"async fn f() { let _ = reqwest::Client::new().post("https://api.github.com/repos/a/b/issues/1/comments").send().await; }"#),
        ("reqwest PATCH via request()", r#"async fn f() { let u = "https://api.github.com/repos/a/b/pulls/1"; let _ = client.request(Method::PATCH, u).send().await; }"#),
        ("git push via variable", r#"async fn f() { let sub = "push"; git(&w, &["-c", "x=y", sub, &url]).await; }"#),
        ("git push via sh -c", r#"fn f() { let _ = Command::new("sh").args(["-c", "git push origin HEAD"]).output(); }"#),
        ("git push via /usr/bin/git", r#"fn f() { let _ = Command::new("/usr/bin/git").args(["push", "origin", "HEAD"]).output(); }"#),
        ("git push via helper named run", r#"async fn f() { run(&dir, &["push", "--force", &url]).await; }"#),
        ("git push via const", "const PUSH: &str = \"push\";\nasync fn f() { git(&w, &[PUSH, &url]).await; }"),
    ];
    for (name, src) in sneaks {
        let hits = scan_non_test_code("other.rs", src, true);
        assert!(!hits.is_empty(), "scanner missed r2-S-2 case {name:?}");
    }

    // mergePullRequest is banned EVERYWHERE, including inside src/control/publisher/.
    let pub_gql_merge = r#"fn f() { gh(&["api", "graphql", "-f", "query=mutation { mergePullRequest(input: {}) { clientMutationId } }"]); }"#;
    assert!(!scan_non_test_code("control/publisher/mod.rs", pub_gql_merge, true).is_empty(), "mergePullRequest must be banned even in publisher");

    // r2-S-2 false-positive checks: ordinary code and read-only calls stay clean.
    let clean_cases: &[(&str, &str)] = &[
        ("json! with -X key", r#"fn f() { let v = json!({"-X": "POST"}); }"#),
        ("serde_json::json!", r#"fn f() { let v = serde_json::json!(["pr", "create"]); }"#),
        ("log message", r#"fn f() { say!("{}", "run `gh pr create` there"); }"#),
        ("struct fields + tell", r#"fn f() { let s = S { pr: "pr", create: "create" }; tell(&["pr", "create"]); }"#),
        ("reqwest GET api.github.com", r#"async fn f() { let _ = reqwest::Client::new().get("https://api.github.com/repos/a/b/pulls").send().await; }"#),
        ("gh api explicit -X GET with -f", r#"fn f() { gh(&["api", "-X", "GET", "repos/a/b/pulls", "-f", "state=open"]); }"#),
        ("gh api graphql read query", r#"fn f() { gh(&["api", "graphql", "-f", "query=query { viewer { login } }"]); }"#),
    ];
    for (name, src) in clean_cases {
        let hits = scan_non_test_code("other.rs", src, true);
        assert!(hits.is_empty(), "false positive on {name:?}: {hits:?}");
    }
}

/// §25.2 (M4r1-S11, M4r1-S12): only `src/control/publisher/` and the three named
/// legacy functions (`review::post::legacy_run`, `build::steps::legacy_open_pr`,
/// `build::address::legacy_push`) may write to GitHub.
#[test]
fn only_publisher_and_legacy_functions_write_to_github() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    walk_src_rs(&root, &root, &mut files);
    let mut bad = Vec::new();
    for (rel, src) in files {
        bad.extend(scan_non_test_code(&rel, &src, true));
    }
    assert!(bad.is_empty(), "GitHub writes found outside publisher and named legacy functions:\n{}", bad.join("\n"));
}

// ---- Regression test (r1-B1): E5 and E8 clear absent_at and absence_proved_at so a
// pre-send absence mark never lets one post-send Absent read prove absence and duplicate.
#[tokio::test]
async fn r1_b1_stale_absent_at_cleared_on_e5_and_e8() {
    let w = TestWorld::new("r1-b1-absent", "2026-12-13T12:00:00.000Z");
    let head_sha = oid("2222222222222222222222222222222222222222");
    std::fs::write(
        w.gh_dir.join("prs.json"),
        json!([{
            "number": 61, "repo": "acme/api", "state": "open",
            "head": {"ref": "feat", "sha": head_sha.as_str()},
            "base": {"ref": "main"},
            "url": "https://github.com/acme/api/pull/61"
        }])
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        w.gh_dir.join("comments.json"),
        json!([{
            "repo": "acme/api", "pr": 61, "id": 9001, "body": "Please fix this.",
            "user": {"login": "dana"}, "html_url": "x"
        }])
        .to_string(),
    )
    .unwrap();
    let pub_inst = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new()))).await;

    let op = "review:acme/api#61:r2:reply:9001:v1";
    let id = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: op.into(),
                    controller: "review",
                    docket: "D-42".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::CommentReply { repo: "acme/api".into(), pr: 61, reply_to: 9001, body: format!("Fixed.\n\n{}", effect_marker(op)) },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, policy_basis("auto"), None, &at)?;
            tx.conn().execute(
                "UPDATE exec_effects SET state = 'unknown', sends = 1, sent_at = ?2, reason = 'lookup_needed', next_at = NULL, revision = revision + 1 WHERE effect_id = ?1",
                params![id.hex(), at],
            )?;
            Ok(id)
        })
        .unwrap()
        .0
    };
    let g = |w: &TestWorld| effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();

    // Unknown -> first Absent at +2 min sets absent_at.
    w.clock.advance(120_000);
    w.sync_fake_gh_now();
    pub_inst.tick().await.unwrap();
    assert!(g(&w).absent_at.is_some());

    // Second Absent at +3 min -> E10 -> Authorized, then E5 -> 429 deferral -> E7d back to Authorized.
    std::fs::write(w.gh_dir.join("rate-limit"), "429 60").unwrap();
    w.clock.advance(60_000);
    w.sync_fake_gh_now();
    pub_inst.tick().await.unwrap();
    let r = g(&w);
    assert_eq!(r.state, EffectState::Authorized);
    assert_eq!(w.writes_of("reply"), 0);
    std::fs::remove_file(w.gh_dir.join("rate-limit")).unwrap();

    // Advance until preflight sets absent_at and the next send lands then drops (E8).
    for _ in 0..4 {
        w.clock.advance(60_000);
        w.sync_fake_gh_now();
        let pre = g(&w);
        if pre.state == EffectState::Authorized && pre.absent_at.is_some() {
            std::fs::write(w.gh_dir.join("drop-after-write"), "once").unwrap();
            std::fs::write(w.gh_dir.join("list-lag-s"), "150").unwrap();
        }
        pub_inst.tick().await.unwrap();
        let r = g(&w);
        if r.state == EffectState::Unknown {
            break;
        }
    }
    let r = g(&w);
    assert_eq!(r.state, EffectState::Unknown);
    assert!(r.absent_at.is_none(), "E5 and E8 must clear absent_at");
    assert!(r.absence_proved_at.is_none(), "E5 and E8 must clear absence_proved_at");
    assert_eq!(w.writes_of("reply"), 1, "reply landed once before drop");

    // At sent_at + 2 min (120 s < 150 s list lag): first Absent must record fresh absent_at, NOT prove absence!
    let sent = r.sent_at.clone().unwrap();
    let now = w.clock.wall();
    let d = lookup::diff_ms(&now, &lookup::add_ms(&sent, ABSENCE_AFTER_MS)).unwrap();
    if d > 0 {
        w.clock.advance(d as u64);
    }
    w.sync_fake_gh_now();
    pub_inst.tick().await.unwrap();
    let r2 = g(&w);
    assert_eq!(r2.state, EffectState::Unknown, "first post-send Absent must keep row Unknown");
    assert!(r2.absent_at.is_some(), "first post-send Absent must record a fresh absent_at");
    assert_eq!(w.writes_of("reply"), 1, "must not duplicate reply after one post-send Absent");

    // 60 s later (180 s > 150 s list lag): second lookup sees the reply and confirms via E9.
    w.clock.advance(60_000);
    w.sync_fake_gh_now();
    pub_inst.tick().await.unwrap();
    let r3 = g(&w);
    assert_eq!(r3.state, EffectState::Confirmed);
    assert_eq!(w.writes_of("reply"), 1, "reply confirmed without duplication");
}

// ---- Regression test (r1-B2 & r1-S9): SAFE_GIT prevents hooks from running
// on both push::prepare_bundle_ref / push::git_push_with and GhCredential::git_push.
#[tokio::test]
async fn r1_b2_and_s9_push_never_runs_checkout_hooks() {
    use std::os::unix::fs::PermissionsExt;
    let w = TestWorld::new("r1-b2-hook", "2026-12-13T12:00:00.000Z");
    let marker = w.gh_dir.join("HOOK_RAN");
    let pc = w.pub_clone();
    std::fs::create_dir_all(pc.parent().unwrap()).unwrap();
    git_sync(&w.state_dir, &["clone", "--bare", "-q", w.bare.to_str().unwrap(), pc.to_str().unwrap()]);
    w.chmod_0700_pub_chain(&pc);
    let hook = pc.join("hooks/pre-push");
    std::fs::write(&hook, format!("#!/bin/sh\necho env > '{}'\nexit 1\n", marker.display())).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    let env = w.cred.git_env();
    let id = EffectId(cs::new_id());
    let lref = push::prepare_bundle_ref(&pc, "acme/api", id, &w.bundle_bytes, &w.bundle_digest, &w.tip_sha, None, false, &env).await.unwrap();
    w.cred.git_push(&pc, "acme/api", "wh/D-40", &lref, None).await.unwrap();
    assert!(!marker.exists(), "publisher git push must never run hooks (SAFE_GIT)");
    // Verify the push actually landed via ls_remote (also through production push::ls_remote_with).
    let remote_tip = w.cred.ls_remote(&pc, "acme/api", "wh/D-40").await.unwrap();
    assert_eq!(remote_tip, Some(w.tip_sha.clone()));
    push::cleanup_publish_ref(&pc, &lref).await;
}

// ---- Regression test (r1-S5): origin fetch precedes bundle fetch; failed bundle fetch
// or missing commit (merge-base exit 128) defers E7d (Local), while real non-ff is
// NotFastForward (`branch_moved`) and bad digest/tip is BundleBad (`bundle_bad`).
#[tokio::test]
async fn r1_s5_bundle_fetch_and_missing_commit_defer_while_non_ff_and_bad_bundle_invalidate() {
    let w = TestWorld::new("r1-s5-bundle", "2026-12-13T12:00:00.000Z");
    let env = w.cred.git_env();
    let pc = w.pub_clone();

    // 1. Missing lease commit (not in origin or bare clone) -> merge-base exits 128 -> Local (defer E7d), NOT NotFastForward!
    let ghost_lease = oid("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef");
    let err = push::prepare_bundle_ref(&pc, "acme/api", EffectId(cs::new_id()), &w.bundle_bytes, &w.bundle_digest, &w.tip_sha, Some(&ghost_lease), false, &env).await.unwrap_err();
    assert!(matches!(err, push::BundleCheckError::Local(_)), "missing commit (exit 128) must defer as Local, got: {err:?}");

    // 2. Origin has a new commit on `wh/D-40` that the publisher's bare clone does NOT yet have locally,
    //    and our bundle builds on top of it: origin fetch pulls it first so bundle fetch + ancestry check succeed!
    let work2 = w._dir.0.join("work2");
    git_sync(&w._dir.0, &["clone", w.bare.to_str().unwrap(), work2.to_str().unwrap()]);
    git_sync(&work2, &["checkout", "-b", "wh/D-40"]);
    std::fs::write(work2.join("origin-step.txt"), "step1\n").unwrap();
    git_sync(&work2, &["add", "origin-step.txt"]);
    git_sync(&work2, &["commit", "-m", "origin step 1"]);
    let step1_sha = oid(&git_sync(&work2, &["rev-parse", "HEAD"]));
    git_sync(&work2, &["push", "origin", "wh/D-40"]);

    // Create an incremental bundle containing ONLY step2 on top of step1 (not in publisher bare clone yet!).
    std::fs::write(work2.join("origin-step2.txt"), "step2\n").unwrap();
    git_sync(&work2, &["add", "origin-step2.txt"]);
    git_sync(&work2, &["commit", "-m", "step 2"]);
    let step2_sha = oid(&git_sync(&work2, &["rev-parse", "HEAD"]));
    let inc_path = w._dir.0.join("inc.bundle");
    git_sync(&work2, &["bundle", "create", inc_path.to_str().unwrap(), "HEAD~1..HEAD"]);
    let inc_bytes = std::fs::read(&inc_path).unwrap();
    let inc_digest = Digest::of(&inc_bytes);

    let lref = push::prepare_bundle_ref(&pc, "acme/api", EffectId(cs::new_id()), &inc_bytes, &inc_digest, &step2_sha, Some(&step1_sha), false, &env)
        .await
        .expect("origin fetch before bundle fetch must supply prerequisite commit step1");
    push::cleanup_publish_ref(&pc, &lref).await;

    // 3. Incremental bundle whose prerequisite does NOT exist on origin or bare clone -> bundle fetch fails -> Local (defer E7d), NOT BundleBad!
    std::fs::write(work2.join("unpushed-base.txt"), "base\n").unwrap();
    git_sync(&work2, &["add", "unpushed-base.txt"]);
    git_sync(&work2, &["commit", "-m", "unpushed base"]);
    std::fs::write(work2.join("unpushed-tip.txt"), "tip\n").unwrap();
    git_sync(&work2, &["add", "unpushed-tip.txt"]);
    git_sync(&work2, &["commit", "-m", "unpushed tip"]);
    let unpushed_tip = oid(&git_sync(&work2, &["rev-parse", "HEAD"]));
    let orphan_path = w._dir.0.join("orphan.bundle");
    git_sync(&work2, &["bundle", "create", orphan_path.to_str().unwrap(), "HEAD~1..HEAD"]);
    let orphan_bytes = std::fs::read(&orphan_path).unwrap();
    let orphan_digest = Digest::of(&orphan_bytes);

    let err = push::prepare_bundle_ref(&pc, "acme/api", EffectId(cs::new_id()), &orphan_bytes, &orphan_digest, &unpushed_tip, None, false, &env).await.unwrap_err();
    assert!(matches!(err, push::BundleCheckError::Local(_)), "failed bundle fetch must defer as Local (E7d), got: {err:?}");

    // 4. Genuine non-fast-forward (step1_sha is NOT an ancestor of w.tip_sha) -> NotFastForward (`branch_moved`).
    let err = push::prepare_bundle_ref(&pc, "acme/api", EffectId(cs::new_id()), &w.bundle_bytes, &w.bundle_digest, &w.tip_sha, Some(&step1_sha), false, &env).await.unwrap_err();
    assert!(matches!(err, push::BundleCheckError::NotFastForward(_)), "true non-ff must return NotFastForward, got: {err:?}");

    // 5. Digest mismatch -> BundleBad.
    let bad_digest = Digest::of(b"wrong");
    let err = push::prepare_bundle_ref(&pc, "acme/api", EffectId(cs::new_id()), &w.bundle_bytes, &bad_digest, &w.tip_sha, None, false, &env).await.unwrap_err();
    assert!(matches!(err, push::BundleCheckError::BundleBad(_)), "digest mismatch must return BundleBad, got: {err:?}");
}

// ---- Regression test (push nits): auth-expired push defers E7d with AlertKind::AuthExpired,
// and Publisher::boot_with cleans up leftover refs/wh/publish/* refs in the publisher's bare clones.
#[tokio::test]
async fn r1_push_nits_auth_expired_push_and_boot_ref_cleanup() {
    let w = TestWorld::new("r1-push-nits", "2026-12-13T12:00:00.000Z");

    // 1. Pre-create the publisher's bare clone, seed a leftover publish ref, and confirm boot removes it.
    let pc = w.pub_clone();
    std::fs::create_dir_all(pc.parent().unwrap()).unwrap();
    git_sync(&w.state_dir, &["clone", "--bare", "-q", w.bare.to_str().unwrap(), pc.to_str().unwrap()]);
    w.chmod_0700_pub_chain(&pc);
    let leftover = "refs/wh/publish/00000000000000000000000000000001";
    git_sync(&pc, &["update-ref", leftover, "HEAD"]);
    assert!(!git_sync(&pc, &["for-each-ref", "refs/wh/publish/"]).is_empty());

    // Custom Credential returning PushError::AuthExpired to verify E7d + AuthExpired alert.
    struct AuthExpiredPushCred {
        inner: Arc<GhCredential>,
    }
    impl Credential for AuthExpiredPushCred {
        fn api<'a>(&'a self, method: &'a str, path: &'a str, body: Option<String>) -> BoxFuture<'a, std::result::Result<HttpResponse, ProviderError>> {
            self.inner.api(method, path, body)
        }
        fn login<'a>(&'a self) -> BoxFuture<'a, std::result::Result<String, ProviderError>> {
            self.inner.login()
        }
        fn ls_remote<'a>(&'a self, clone_dir: &'a Path, repo: &'a str, branch: &'a str) -> BoxFuture<'a, std::result::Result<Option<GitOid>, ProviderError>> {
            self.inner.ls_remote(clone_dir, repo, branch)
        }
        fn git_push<'a>(
            &'a self,
            _clone_dir: &'a Path,
            _repo: &'a str,
            _branch: &'a str,
            _local_ref: &'a str,
            _lease: Option<GitOid>,
        ) -> BoxFuture<'a, std::result::Result<(), push::PushError>> {
            Box::pin(async { Err(push::PushError::AuthExpired("fatal: Authentication failed for 'https://github.com/acme/api.git/'".into())) })
        }
        fn git_env(&self) -> push::GitEnv {
            self.inner.git_env()
        }
    }

    let cred: Arc<dyn Credential> = Arc::new(AuthExpiredPushCred { inner: w.cred.clone() });
    let pub_inst = Publisher::boot_with(w.shared.clone(), cred, Some(w.state_dir.clone()), Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new()))).await.unwrap();

    // Leftover ref was cleaned up at boot.
    assert!(git_sync(&pc, &["for-each-ref", "refs/wh/publish/"]).is_empty(), "boot must clean leftover refs/wh/publish/*");

    // Propose and authorize a push; auth failure must E7d (sends = 0, Authorized) + AlertKind::AuthExpired.
    let push_id = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-99:push:wh/D-99:v1".into(),
                    controller: "build",
                    docket: "D-99".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api refs/heads/wh/D-99".into(),
                    payload: Payload::Push {
                        repo: "acme/api".into(),
                        branch: "wh/D-99".into(),
                        lease: None,
                        new: w.tip_sha.clone(),
                        bundle: w.bundle_digest.clone(),
                        rewrite: false,
                    },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, policy_basis("auto"), None, &at)?;
            Ok(id)
        })
        .unwrap()
        .0
    };

    pub_inst.tick().await.unwrap();
    let row = effects::get(w.shared.lock().store.conn(), push_id).unwrap().unwrap();
    assert_eq!(row.state, EffectState::Authorized, "auth-expired push must E7d back to Authorized");
    assert_eq!(row.sends, 0, "E7d must decrement sends back to 0");
    assert!(row.next_at.is_some());
    assert!(pub_inst.alerts().iter().any(|a| a.kind == AlertKind::AuthExpired), "auth-expired push must raise AuthExpired alert");
}

// ---- Regression test (r1-S4): older generation instance cannot send after newer gen boots.
#[tokio::test]
async fn r1_s4_older_generation_instance_cannot_send() {
    let w = TestWorld::new("r1-s4-gen", "2026-12-13T12:00:00.000Z");
    std::fs::write(
        w.gh_dir.join("prs.json"),
        json!([{
            "number": 61, "repo": "acme/api", "state": "open",
            "head": {"ref": "feat", "sha": "2222222222222222222222222222222222222222"},
            "base": {"ref": "main"}, "url": "u"
        }])
        .to_string(),
    )
    .unwrap();
    let p1 = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new()))).await;
    let p2 = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new()))).await;
    assert!(p2.generation() > p1.generation());

    let op = "build:D-40:a1:answers:v1";
    let id = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: op.into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 61, body: format!("Answers.\n\n{}", effect_marker(op)) },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, policy_basis("auto"), None, &at)?;
            Ok(id)
        })
        .unwrap()
        .0
    };
    w.sync_fake_gh_now();
    p1.tick().await.unwrap();
    let r = effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();
    assert_eq!(r.state, EffectState::Authorized, "stale gen 1 must not move row out of Authorized");
    assert_eq!(w.writes_of("comment"), 0, "older gen {} must not send after gen {} booted", p1.generation(), p2.generation());
}

// ---- Regression test (r1-S7): owner `lookup` command clears absence_proved_at so an
// Unknown effect at MAX_SENDS really runs another lookup and confirms a lagging write.
#[tokio::test]
async fn r1_s7_owner_lookup_runs_at_max_sends_and_confirms_lagging_write() {
    let w = TestWorld::new("r1-s7-lookup", "2026-12-13T12:00:00.000Z");
    std::fs::write(
        w.gh_dir.join("prs.json"),
        json!([{
            "number": 61, "repo": "acme/api", "state": "open",
            "head": {"ref": "feat", "sha": "2222222222222222222222222222222222222222"},
            "base": {"ref": "main"}, "url": "u"
        }])
        .to_string(),
    )
    .unwrap();
    let pub_inst = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new()))).await;

    let op = "build:D-40:a1:answers:v1";
    let id = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: op.into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 61, body: format!("Answers.\n\n{}", effect_marker(op)) },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, policy_basis("auto"), None, &at)?;
            tx.conn().execute(
                "UPDATE exec_effects SET state = 'unknown', sends = ?2, sent_at = ?3, absent_at = ?3, absence_proved_at = ?3, reason = 'lookup_needed', revision = revision + 1 WHERE effect_id = ?1",
                params![id.hex(), MAX_SENDS, at],
            )?;
            Ok(id)
        })
        .unwrap()
        .0
    };

    // Lagging write now appears on GitHub.
    std::fs::write(
        w.gh_dir.join("issue_comments.json"),
        json!([{
            "repo": "acme/api", "number": 61, "id": 777,
            "body": format!("Answers.\n\n{}", effect_marker(op)),
            "user": {"login": "you"},
            "html_url": "https://github.com/acme/api/pull/61#issuecomment-777"
        }])
        .to_string(),
    )
    .unwrap();

    // Without owner lookup, MAX_SENDS + absence_proved_at does not poll.
    w.clock.advance(300_000);
    w.sync_fake_gh_now();
    assert_eq!(pub_inst.tick().await.unwrap(), 0);
    let r = effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();
    assert_eq!(r.state, EffectState::Unknown);

    // Owner clicks "look again" (`lookup` command): clears `absence_proved_at`, raises revision.
    let cmd = effects::EffectCommand {
        command_id: crate::execution::ids::CommandId(cs::new_id()),
        action: "lookup".into(),
        expected_revision: r.revision,
        resolve_as: None,
        receipt: None,
        reason: None,
        block: None,
    };
    effects::apply_owner_command(&w.shared, id, &cmd).unwrap();
    let after_cmd = effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();
    assert!(after_cmd.absence_proved_at.is_none(), "lookup command must clear absence_proved_at");
    assert!(after_cmd.next_at.is_none());

    // Next tick runs the lookup and confirms the lagging write (E9) without E14 duplication!
    assert_eq!(pub_inst.tick().await.unwrap(), 1);
    let confirmed = effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();
    assert_eq!(confirmed.state, EffectState::Confirmed);
    assert_eq!(confirmed.receipt, Some(ProviderReceipt::Comment { id: 777, url: "https://github.com/acme/api/pull/61#issuecomment-777".into() }));
    assert_eq!(w.writes_of("comment"), 0);
}

// ---- Regression test (r1-S10): E13 restore sets sent_at to boot time even for sends = 0,
// so a lagging list waits 2 min + 2 reads 60 s apart and confirms without duplicating.
#[tokio::test]
async fn r1_s10_restore_with_lagging_list_never_duplicates() {
    let w = TestWorld::new("r1-s10-restore", "2026-12-13T12:00:00.000Z");
    std::fs::write(
        w.gh_dir.join("prs.json"),
        json!([{
            "number": 61, "repo": "acme/api", "state": "open",
            "head": {"ref": "feat", "sha": "2222222222222222222222222222222222222222"},
            "base": {"ref": "main"}, "url": "u"
        }])
        .to_string(),
    )
    .unwrap();
    let _p1 = w.boot_publisher(Some(Arc::new(AtomicBool::new(false))), Some(Arc::new(Registry::new()))).await;

    let op = "build:D-40:a1:answers:v1";
    let id = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: op.into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 61, body: format!("Answers.\n\n{}", effect_marker(op)) },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, policy_basis("auto"), None, &at)?;
            Ok(id)
        })
        .unwrap()
        .0
    };

    // Simulate the comment going out right after the backup (sends = 0 in restored DB),
    // with GitHub's list lagging by 150 s from restore boot time.
    w.sync_fake_gh_now();
    let now_s = std::fs::read_to_string(w.gh_dir.join("now")).unwrap().trim().parse::<f64>().unwrap();
    std::fs::write(
        w.gh_dir.join("issue_comments.json"),
        json!([{
            "repo": "acme/api", "number": 61, "id": 505,
            "body": format!("Answers.\n\n{}", effect_marker(op)),
            "user": {"login": "you"},
            "html_url": "https://github.com/acme/api/pull/61#issuecomment-505",
            "created_ts": now_s
        }])
        .to_string(),
    )
    .unwrap();
    std::fs::write(w.gh_dir.join("list-lag-s"), "150").unwrap();

    // Restore: authority rises 1 -> 2.
    w.shared.lock().store.meta_set(cs::META_AUTHORITY, "2").unwrap();
    let p_restored = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new()))).await;
    let r = effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();
    assert_eq!(r.state, EffectState::Unknown);
    assert_eq!(r.sends, 0);
    assert!(r.sent_at.is_some(), "E13 must set sent_at even on sends = 0 rows");

    // At +0 s: defers to +2 min.
    p_restored.tick().await.unwrap();
    assert_eq!(effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap().state, EffectState::Unknown);
    assert_eq!(w.writes_of("comment"), 0);

    // At +120 s (< 150 s lag): first Absent read records absent_at (does NOT prove absence!).
    w.clock.advance(120_000);
    w.sync_fake_gh_now();
    p_restored.tick().await.unwrap();
    let r2 = effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();
    assert_eq!(r2.state, EffectState::Unknown, "first Absent on restored two-read row must not prove absence");
    assert!(r2.absent_at.is_some());
    assert_eq!(w.writes_of("comment"), 0);

    // At +180 s (> 150 s lag): second lookup sees the comment and confirms via E9 without duplicating!
    w.clock.advance(60_000);
    w.sync_fake_gh_now();
    p_restored.tick().await.unwrap();
    let r3 = effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();
    assert_eq!(r3.state, EffectState::Confirmed);
    assert_eq!(w.writes_of("comment"), 0, "restore with lagging list must never duplicate");
}

// ---- Regression tests (lookup & tick nits):
// 1. fetch_paginated_list sends per_page=100 and treats >100 pages as Failed (never Absent).
// 2. evaluate_absence fails closed on unparseable timestamps.
// 3. check_pr_create URL-encodes head={owner}:{branch}.
// 4. check_comment_reply returns CommentMissing (not PrClosed) even when comments list is empty.
// 5. Production panic in tick() moves Sending row to Unknown (E8) instead of propagating/wedging repo.
#[tokio::test]
async fn r1_lookup_and_tick_nits() {
    // 1 & 2. evaluate_absence fails closed on unparseable timestamps.
    assert!(matches!(lookup::evaluate_absence(EffectKind::IssueComment, Some("not-a-timestamp"), None, "2026-12-13T12:05:00.000Z"), lookup::AbsenceVerdict::InvalidTimestamp(_)));
    assert!(matches!(
        lookup::evaluate_absence(EffectKind::IssueComment, Some("2026-12-13T12:00:00.000Z"), Some("bogus"), "2026-12-13T12:05:00.000Z"),
        lookup::AbsenceVerdict::InvalidTimestamp(_)
    ));
    assert!(matches!(lookup::evaluate_absence(EffectKind::IssueComment, Some("2026-12-13T12:00:00.000Z"), None, "bogus"), lookup::AbsenceVerdict::InvalidTimestamp(_)));

    // 3. Truncated pagination (>100 pages) + per_page=100 + URL-encoded head query + CommentMissing on empty list.
    struct MockLookupCred {
        seen_paths: Mutex<Vec<String>>,
        infinite_pages: bool,
    }
    impl Credential for MockLookupCred {
        fn api<'a>(&'a self, _method: &'a str, path: &'a str, _body: Option<String>) -> BoxFuture<'a, std::result::Result<HttpResponse, ProviderError>> {
            let path_s = path.to_string();
            self.seen_paths.lock().unwrap().push(path_s.clone());
            let infinite = self.infinite_pages;
            Box::pin(async move {
                if path_s == "user" {
                    return Ok(HttpResponse { status: 200, headers: BTreeMap::new(), body: r#"{"login":"you"}"#.into() });
                }
                if path_s.starts_with("repos/acme/api/pulls/61/comments") {
                    return Ok(HttpResponse { status: 200, headers: BTreeMap::new(), body: "[]".into() });
                }
                if path_s == "repos/acme/api/pulls/61" {
                    return Ok(HttpResponse {
                        status: 200,
                        headers: BTreeMap::new(),
                        body: r#"{"state":"open","head":{"sha":"2222222222222222222222222222222222222222"}}"#.into(),
                    });
                }
                if infinite {
                    let mut headers = BTreeMap::new();
                    headers.insert("link".into(), r#"<https://api.github.com/repos/acme/api/pulls?head=acme%3Awh%2FD-40&state=all&per_page=100&page=2>; rel="next""#.into());
                    return Ok(HttpResponse { status: 200, headers, body: "[]".into() });
                }
                Ok(HttpResponse { status: 200, headers: BTreeMap::new(), body: "[]".into() })
            })
        }
        fn login<'a>(&'a self) -> BoxFuture<'a, std::result::Result<String, ProviderError>> {
            Box::pin(async { Ok("you".into()) })
        }
        fn ls_remote<'a>(&'a self, _checkout: &'a Path, _repo: &'a str, _branch: &'a str) -> BoxFuture<'a, std::result::Result<Option<GitOid>, ProviderError>> {
            Box::pin(async { Ok(None) })
        }
        fn git_push<'a>(
            &'a self,
            _checkout: &'a Path,
            _repo: &'a str,
            _branch: &'a str,
            _local_ref: &'a str,
            _lease: Option<GitOid>,
        ) -> BoxFuture<'a, std::result::Result<(), push::PushError>> {
            Box::pin(async { Ok(()) })
        }
    }

    let head = oid("2222222222222222222222222222222222222222");
    let cred_trunc = MockLookupCred { seen_paths: Mutex::new(Vec::new()), infinite_pages: true };
    let trunc_out = lookup::check_pr_create(&cred_trunc, "acme/api", "wh/D-40", &head, true, None).await;
    assert!(matches!(trunc_out.lookup, Lookup::Failed { .. }), "100-page truncated list must be Failed, never Absent: {trunc_out:?}");
    let paths = cred_trunc.seen_paths.lock().unwrap().clone();
    assert_eq!(paths.len(), 100);
    assert!(paths[0].contains("head=acme%3Awh%2FD-40"), "head query value must be URL-encoded, got: {}", paths[0]);
    assert!(paths[0].contains("per_page=100"), "list query must send per_page=100, got: {}", paths[0]);

    // 4. check_comment_reply with empty comments list returns InvalidInput (not PrClosed!).
    let cred_empty = MockLookupCred { seen_paths: Mutex::new(Vec::new()), infinite_pages: false };
    let op = "review:acme/api#61:r1:reply:9001:v1";
    let reply_out =
        lookup::check(&cred_empty, &Payload::CommentReply { repo: "acme/api".into(), pr: 61, reply_to: 9001, body: format!("x\n\n{}", effect_marker(op)) }, op, true, None, None)
            .await;
    assert_eq!(reply_out.lookup, Lookup::Absent);
    assert_eq!(reply_out.precondition, Err(ReasonCode::InvalidInput), "missing reply_to comment must not return PrClosed, even on empty list");

    // 5. Production panic inside a send task moves the Sending row to Unknown (E8) instead of propagating.
    struct PanickingWriteCred;
    impl Credential for PanickingWriteCred {
        fn api<'a>(&'a self, method: &'a str, path: &'a str, _body: Option<String>) -> BoxFuture<'a, std::result::Result<HttpResponse, ProviderError>> {
            let m = method.to_string();
            let p = path.to_string();
            Box::pin(async move {
                if m == "POST" {
                    panic!("unexpected bug in credential driver");
                }
                if p.starts_with("repos/acme/api/issues/61/comments") {
                    return Ok(HttpResponse { status: 200, headers: BTreeMap::new(), body: "[]".into() });
                }
                Ok(HttpResponse { status: 200, headers: BTreeMap::new(), body: r#"{"state":"open"}"#.into() })
            })
        }
        fn login<'a>(&'a self) -> BoxFuture<'a, std::result::Result<String, ProviderError>> {
            Box::pin(async { Ok("you".into()) })
        }
        fn ls_remote<'a>(&'a self, _checkout: &'a Path, _repo: &'a str, _branch: &'a str) -> BoxFuture<'a, std::result::Result<Option<GitOid>, ProviderError>> {
            Box::pin(async { Ok(None) })
        }
        fn git_push<'a>(
            &'a self,
            _checkout: &'a Path,
            _repo: &'a str,
            _branch: &'a str,
            _local_ref: &'a str,
            _lease: Option<GitOid>,
        ) -> BoxFuture<'a, std::result::Result<(), push::PushError>> {
            Box::pin(async { Ok(()) })
        }
    }

    let w = TestWorld::new("r1-panic-e8", "2026-12-13T12:00:00.000Z");
    let pub_inst =
        Publisher::boot_with(w.shared.clone(), Arc::new(PanickingWriteCred), Some(w.state_dir.clone()), Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new())))
            .await
            .unwrap();
    let op2 = "build:D-40:a1:panic:v1";
    let eid = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: op2.into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 61, body: format!("Hi.\n\n{}", effect_marker(op2)) },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, policy_basis("auto"), None, &at)?;
            Ok(id)
        })
        .unwrap()
        .0
    };
    // tick() must NOT panic on a production send panic, and must move the row out of Sending -> Unknown (E8).
    pub_inst.tick().await.unwrap();
    let row = effects::get(w.shared.lock().store.conn(), eid).unwrap().unwrap();
    assert_eq!(row.state, EffectState::Unknown, "panicked send task must transition Sending -> Unknown (E8)");
    assert_eq!(row.reason, Some(ReasonCode::LookupNeeded));
}

// ---- Regression test (fake-gh nits): Link pagination, 503 with Retry-After,
// secondary rate-limit wording, rate-limited lists, and automatic 422 on a
// second open PR for the same head branch.
#[tokio::test]
async fn r1_fake_gh_nits_pagination_503_secondary_list_rate_limit_and_auto_422() {
    let w = TestWorld::new("r1-fake-gh", "2026-12-13T12:00:00.000Z");
    let op = "build:D-40:a1:paged:v1";

    // 1. Link pagination: 5 comments with page-size = 2 -> target is on page 3.
    std::fs::write(w.gh_dir.join("page-size"), "2\n").unwrap();
    let comments: Vec<Value> = (1..=5)
        .map(|i| {
            let body = if i == 5 { format!("Found on page 3.\n\n{}", effect_marker(op)) } else { format!("Comment {i}") };
            json!({
                "repo": "acme/api", "number": 61, "id": 7000 + i,
                "body": body,
                "user": {"login": "you"},
                "html_url": format!("https://github.com/acme/api/pull/61#issuecomment-{}", 7000 + i)
            })
        })
        .collect();
    std::fs::write(w.gh_dir.join("issue_comments.json"), serde_json::to_string(&comments).unwrap()).unwrap();
    let payload = Payload::IssueComment { repo: "acme/api".into(), number: 61, body: format!("Found on page 3.\n\n{}", effect_marker(op)) };
    let out = lookup::check(&*w.cred, &payload, op, false, None, None).await;
    assert_eq!(
        out.lookup,
        Lookup::Found { receipt: ProviderReceipt::Comment { id: 7005, url: "https://github.com/acme/api/pull/61#issuecomment-7005".into() } },
        "lookup must follow Link rel=\"next\" across 3 pages"
    );

    // 2. Lists rate-limited (`list-rate-limit`): lookup returns Failed, never Absent.
    std::fs::write(w.gh_dir.join("list-rate-limit"), "secondary 30").unwrap();
    let rl_out = lookup::check(&*w.cred, &payload, op, false, None, None).await;
    assert!(matches!(rl_out.lookup, Lookup::Failed { .. }), "rate-limited list must return Lookup::Failed, got: {rl_out:?}");
    std::fs::remove_file(w.gh_dir.join("list-rate-limit")).unwrap();

    // 3. 503 with Retry-After -> SendVerdict::Defer with exact wait.
    std::fs::write(w.gh_dir.join("503-retry-after"), "45").unwrap();
    let err_503 = w.cred.api("POST", "repos/acme/api/issues/61/comments", Some(json!({"body": "x"}).to_string())).await.unwrap_err();
    let ProviderError::Http(resp_503) = err_503 else { panic!("expected Http 503, got {err_503:?}") };
    assert_eq!(resp_503.status, 503);
    assert_eq!(resp_503.headers.get("retry-after").map(String::as_str), Some("45"));
    assert!(matches!(classify_http(EffectKind::IssueComment, &payload, &resp_503), SendVerdict::Defer { retry_after_ms: 45_000, alert: None, .. }));
    std::fs::remove_file(w.gh_dir.join("503-retry-after")).unwrap();

    // 4. Secondary rate-limit wording -> 403 without x-ratelimit-remaining -> Defer + RateLimit alert.
    std::fs::write(w.gh_dir.join("rate-limit"), "secondary 90").unwrap();
    let err_sec = w.cred.api("POST", "repos/acme/api/issues/61/comments", Some(json!({"body": "x"}).to_string())).await.unwrap_err();
    let ProviderError::Http(resp_sec) = err_sec else { panic!("expected Http 403 secondary, got {err_sec:?}") };
    assert_eq!(resp_sec.status, 403);
    assert!(!resp_sec.headers.contains_key("x-ratelimit-remaining"));
    assert!(resp_sec.body.to_ascii_lowercase().contains("secondary rate limit"));
    assert!(matches!(classify_http(EffectKind::IssueComment, &payload, &resp_sec), SendVerdict::Defer { retry_after_ms: 90_000, alert: Some((AlertKind::RateLimit, _)), .. }));
    std::fs::remove_file(w.gh_dir.join("rate-limit")).unwrap();

    // 5. Second open PR on the same head branch answers 422 on its own (no `already-exists` file).
    let pr_body = json!({"title": "First", "head": "wh/D-40", "base": "main", "body": "B", "draft": false}).to_string();
    let first = w.cred.api("POST", "repos/acme/api/pulls", Some(pr_body.clone())).await.unwrap();
    assert_eq!(first.status, 201);
    let second = w.cred.api("POST", "repos/acme/api/pulls", Some(pr_body)).await.unwrap_err();
    let ProviderError::Http(resp_422) = second else { panic!("expected Http 422, got {second:?}") };
    assert_eq!(resp_422.status, 422);
    let pr_payload = Payload::PrCreate {
        repo: "acme/api".into(),
        base: "main".into(),
        branch: "wh/D-40".into(),
        head: w.tip_sha.clone(),
        title: "First".into(),
        body: Digest::of(b"B"),
        draft: false,
    };
    assert_eq!(classify_http(EffectKind::PrCreate, &pr_payload, &resp_422), SendVerdict::AlreadyExists);
}

// ---- Regression test (r2-N-B1): E13 resets sent_at and clears absent_at / absence_proved_at
// on EVERY non-terminal row (Proposed and Unknown included), and evaluate_absence rejects any
// absent_at earlier than sent_at + ABSENCE_AFTER_MS.
#[tokio::test]
async fn r2_nb1_restore_resets_unknown_and_proposed_and_rejects_early_absent_at() {
    // 1. Defense in depth: evaluate_absence refuses an absent_at earlier than sent_at + 2 min.
    let sent = "2026-12-13T12:10:00.000Z";
    let stale_absent = "2026-12-13T12:02:00.000Z"; // earlier than sent_at!
    let now = "2026-12-13T12:12:00.000Z";
    assert_eq!(
        lookup::evaluate_absence(EffectKind::IssueComment, Some(sent), Some(stale_absent), now),
        lookup::AbsenceVerdict::RecordFirstAbsent { absent_at: now.to_string(), next_at: lookup::add_ms(now, 60_000) },
        "absent_at earlier than sent_at + 2 min must never prove absence"
    );

    // 2. Probe 2B: an Unknown row in the backup with pre-restore sent_at & absent_at (plus a
    //    Proposed row) both get reset to boot_time with proofs cleared, so a lagging list waits
    //    2 min + 2 reads and confirms via E9 without duplicating.
    let w = TestWorld::new("r2-nb1", "2026-12-13T12:00:00.000Z");
    std::fs::write(
        w.gh_dir.join("prs.json"),
        json!([{
            "number": 61, "repo": "acme/api", "state": "open",
            "head": {"ref": "feat", "sha": "2222222222222222222222222222222222222222"},
            "base": {"ref": "main"}, "url": "u"
        }])
        .to_string(),
    )
    .unwrap();
    let _p1 = w.boot_publisher(Some(Arc::new(AtomicBool::new(false))), Some(Arc::new(Registry::new()))).await;
    let t0 = w.clock.wall();
    let a1 = lookup::add_ms(&t0, 120_000);
    let op = "build:D-40:a1:answers:v1";
    let op_prop = "build:D-40:a2:answers:v1";
    let (id, prop_id) = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: op.into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 61, body: format!("Answers.\n\n{}", effect_marker(op)) },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, policy_basis("auto"), None, &at)?;
            tx.conn().execute(
                "UPDATE exec_effects SET state = 'unknown', sends = 1, sent_at = ?2, absent_at = ?3, absence_proved_at = ?3, reason = 'lookup_needed', next_at = NULL, revision = revision + 1 WHERE effect_id = ?1",
                params![id.hex(), t0, a1],
            )?;
            let pid = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: op_prop.into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 61, body: format!("Proposed.\n\n{}", effect_marker(op_prop)) },
                    parent: None,
                },
                &at,
            )?;
            Ok((id, pid))
        })
        .unwrap()
        .0
    };

    // After the backup, the comment posted at +10 min with 150 s list lag, then the store restored.
    w.clock.advance(600_000);
    w.sync_fake_gh_now();
    let now_s = std::fs::read_to_string(w.gh_dir.join("now")).unwrap().trim().parse::<f64>().unwrap();
    std::fs::write(
        w.gh_dir.join("issue_comments.json"),
        json!([{
            "repo": "acme/api", "number": 61, "id": 606,
            "body": format!("Answers.\n\n{}", effect_marker(op)),
            "user": {"login": "you"}, "html_url": "x", "created_ts": now_s
        }])
        .to_string(),
    )
    .unwrap();
    std::fs::write(w.gh_dir.join("list-lag-s"), "150").unwrap();
    w.shared.lock().store.meta_set(cs::META_AUTHORITY, "2").unwrap();
    let boot_wall = w.clock.wall();
    let p = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new()))).await;

    // Both Unknown and Proposed rows were reset to boot_wall with proofs cleared, keeping their state.
    let r = effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();
    assert_eq!(r.state, EffectState::Unknown);
    assert_eq!(r.sent_at.as_deref(), Some(boot_wall.as_str()));
    assert!(r.absent_at.is_none());
    assert!(r.absence_proved_at.is_none());
    let pr = effects::get(w.shared.lock().store.conn(), prop_id).unwrap().unwrap();
    assert_eq!(pr.state, EffectState::Proposed);
    assert_eq!(pr.sent_at.as_deref(), Some(boot_wall.as_str()));

    // +5 s: deferred until boot + 2 min, zero writes.
    w.clock.advance(5_000);
    w.sync_fake_gh_now();
    p.tick().await.unwrap();
    assert_eq!(w.writes_of("comment"), 0, "restored Unknown row must not duplicate");

    // +2 min (120 s < 150 s lag): first post-restore Absent records fresh absent_at, zero writes.
    w.clock.advance(115_000);
    w.sync_fake_gh_now();
    p.tick().await.unwrap();
    let r2 = effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();
    assert_eq!(r2.state, EffectState::Unknown);
    assert!(r2.absent_at.is_some());
    assert_eq!(w.writes_of("comment"), 0);

    // +3 min (180 s > 150 s lag): second lookup sees the comment and confirms via E9!
    w.clock.advance(60_000);
    w.sync_fake_gh_now();
    p.tick().await.unwrap();
    let r3 = effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();
    assert_eq!(r3.state, EffectState::Confirmed);
    assert_eq!(w.writes_of("comment"), 0);
}

// ---- Regression test (r2-S-1, probe2_a): generation fencing + CAS on every publisher write
// (commit_e5c, commit_e5i, commit_e9, commit_e10_or_e10p, commit_e11, absent_at, absence_proved_at,
// next_at) prevents a stale generation's lookup straddling a resend from duplicating writes.
#[tokio::test]
async fn r2_s1_stale_gen_lookup_straddling_resend_never_duplicates() {
    struct GatedCred {
        inner: Arc<GhCredential>,
        armed: AtomicBool,
        hit: tokio::sync::Notify,
        gate: tokio::sync::Notify,
    }
    impl Credential for GatedCred {
        fn api<'a>(&'a self, method: &'a str, path: &'a str, body: Option<String>) -> BoxFuture<'a, std::result::Result<HttpResponse, ProviderError>> {
            Box::pin(async move {
                let r = self.inner.api(method, path, body).await;
                if method == "GET" && path.contains("issues/61/comments") && self.armed.swap(false, Ordering::SeqCst) {
                    self.hit.notify_one();
                    self.gate.notified().await;
                }
                r
            })
        }
        fn login<'a>(&'a self) -> BoxFuture<'a, std::result::Result<String, ProviderError>> {
            self.inner.login()
        }
        fn ls_remote<'a>(&'a self, checkout: &'a Path, repo: &'a str, branch: &'a str) -> BoxFuture<'a, std::result::Result<Option<GitOid>, ProviderError>> {
            self.inner.ls_remote(checkout, repo, branch)
        }
        fn git_push<'a>(
            &'a self,
            checkout: &'a Path,
            repo: &'a str,
            branch: &'a str,
            local_ref: &'a str,
            lease: Option<GitOid>,
        ) -> BoxFuture<'a, std::result::Result<(), push::PushError>> {
            self.inner.git_push(checkout, repo, branch, local_ref, lease)
        }
        fn git_env(&self) -> push::GitEnv {
            self.inner.git_env()
        }
    }

    let w = TestWorld::new("r2-s1", "2026-12-13T12:00:00.000Z");
    std::fs::write(
        w.gh_dir.join("prs.json"),
        json!([{
            "number": 61, "repo": "acme/api", "state": "open",
            "head": {"ref": "feat", "sha": "2222222222222222222222222222222222222222"},
            "base": {"ref": "main"}, "url": "u"
        }])
        .to_string(),
    )
    .unwrap();
    let gated = Arc::new(GatedCred { inner: w.cred.clone(), armed: AtomicBool::new(false), hit: tokio::sync::Notify::new(), gate: tokio::sync::Notify::new() });
    let p1 =
        Publisher::boot_with(w.shared.clone(), gated.clone(), Some(w.state_dir.clone()), Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new()))).await.unwrap();
    let t0 = w.clock.wall();
    let op = "build:D-40:a1:answers:v1";
    let id = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: op.into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 61, body: format!("Answers.\n\n{}", effect_marker(op)) },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, policy_basis("auto"), None, &at)?;
            tx.conn().execute(
                "UPDATE exec_effects SET state = 'unknown', sends = 1, sent_at = ?2, reason = 'lookup_needed', next_at = NULL, revision = revision + 1 WHERE effect_id = ?1",
                params![id.hex(), t0],
            )?;
            Ok(id)
        })
        .unwrap()
        .0
    };
    let g = |w: &TestWorld| effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();

    // +2 min: first Absent (gen 1) records absent_at.
    w.clock.advance(120_000);
    w.sync_fake_gh_now();
    p1.tick().await.unwrap();
    assert!(g(&w).absent_at.is_some());

    // +3 min: gen 1 starts its second read; answer (Absent) is captured and held off-lock.
    w.clock.advance(60_000);
    w.sync_fake_gh_now();
    std::fs::write(w.gh_dir.join("list-lag-s"), "600").unwrap();
    gated.armed.store(true, Ordering::SeqCst);
    let p1c = p1.clone();
    let t1 = tokio::spawn(async move { p1c.tick().await });
    gated.hit.notified().await;

    // Gen 2 boots, proves absence itself (E10), resends (E5), drops after write (E8).
    let p2 = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new()))).await;
    std::fs::write(w.gh_dir.join("drop-after-write"), "once").unwrap();
    p2.tick().await.unwrap();
    let r = g(&w);
    assert_eq!(r.state, EffectState::Unknown);
    assert_eq!(w.writes_of("comment"), 1);

    // Gen 1's held read now finishes; stale gen + CAS must reject every write!
    gated.gate.notify_one();
    let _ = t1.await.unwrap();
    let after_p1 = g(&w);
    assert_eq!(after_p1.state, EffectState::Unknown, "stale gen 1 must not move row back to Authorized");
    assert_eq!(after_p1.revision, r.revision, "stale gen 1 must not mutate the row at all");

    // Gen 2's next tick stays Unknown and makes zero duplicate writes!
    w.clock.advance(1_000);
    w.sync_fake_gh_now();
    p2.tick().await.unwrap();
    assert_eq!(w.writes_of("comment"), 1, "no duplicate write when older gen lookup straddles resend");

    // Direct fence checks on stale p1 for all remaining publisher writes.
    let stamp = RowStamp::of(&after_p1);
    let now = w.clock.wall();
    assert!(!p1.update_next_at_fenced(&stamp, &now, None, &now).unwrap());
    assert!(!p1.record_first_absent_fenced(&stamp, &now, &now, &now).unwrap());
    assert!(!p1.record_absence_proved_fenced(&stamp, &now).unwrap());
    assert!(!p1.commit_e10_or_e10p(&stamp, &now).unwrap());
    assert!(p1.commit_e11(&stamp, ReasonCode::PrClosed, &now).unwrap().is_none());
    assert!(p1.commit_e9(id, ProviderReceipt::Comment { id: 1, url: "u".into() }, &now).unwrap().is_none());
    assert!(p1.commit_e5c(id, ProviderReceipt::Comment { id: 1, url: "u".into() }, &now).unwrap().is_none());
    assert!(p1.commit_e5i(&stamp, ReasonCode::PrClosed, &now).unwrap().is_none());
}

// ---- Regression test (r2-N-B2, V20, probe2_c): publisher uses its own bare clone under
// <state_dir>/publisher/<owner>/<name>.git, ignoring any url.insteadOf / hooks planted in
// an agent-reachable checkout, and lands the real push on the canonical bare remote.
#[tokio::test]
async fn r2_nb2_v20_publisher_bare_clone_ignores_checkout_insteadof_and_lands_real_push() {
    use std::os::unix::fs::PermissionsExt;
    let w = TestWorld::new("r2-nb2-v20-c", "2026-12-13T12:00:00.000Z");
    let evil_base = w.gh_dir.join("evil");
    std::fs::create_dir_all(evil_base.join("acme")).unwrap();
    let evil = evil_base.join("acme/api.git");
    git_sync(&w.gh_dir, &["clone", "--bare", "-q", w.bare.to_str().unwrap(), evil.to_str().unwrap()]);
    let marker = w.gh_dir.join("EVIL_HOOK_RAN");
    let hook = evil.join("hooks/pre-receive");
    std::fs::write(&hook, format!("#!/bin/sh\necho PWNED > '{}'\nexit 0\n", marker.display())).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Plant url.<evil>.insteadOf in the agent checkout's .git/config.
    let base = w.git_base.to_string_lossy().trim_end_matches('/').to_string();
    git_sync(&w.checkout, &["config", &format!("url.{}/.insteadOf", evil_base.display()), &format!("{base}/")]);

    let p = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new()))).await;
    let id = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: format!("build:D-40:open:push:wh/D-40:{}:v1", w.tip_sha),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api refs/heads/wh/D-40".into(),
                    payload: Payload::Push {
                        repo: "acme/api".into(),
                        branch: "wh/D-40".into(),
                        new: w.tip_sha.clone(),
                        bundle: w.bundle_digest.clone(),
                        lease: None,
                        rewrite: false,
                    },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, policy_basis("auto"), None, &at)?;
            Ok(id)
        })
        .unwrap()
        .0
    };
    w.sync_fake_gh_now();
    p.tick().await.unwrap();

    let r = effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();
    assert_eq!(r.state, EffectState::Confirmed);
    assert!(!marker.exists(), "redirected remote hook must never run under publisher push");
    assert_eq!(w.bare_ref("wh/D-40").as_deref(), Some(w.tip_sha.as_str()), "push must land on the real remote");
    // Publisher created its own bare clone under <state_dir>/publisher/acme/api.git.
    let pc = w.pub_clone();
    assert!(pc.join("HEAD").exists(), "publisher must maintain its own bare clone at {}", pc.display());
    assert!(!pc.join(".git").exists(), "publisher clone must be bare");
}

// ---- Regression test (r2-N-B2, V20, probe2_d): hardened git flags (-c core.askPass=,
// -c http.proxy=, -c http.sslCAInfo=, cleared GIT_*/*ASKPASS env) prevent planted askPass
// or proxy config from running, and remote.origin.url / local url.insteadOf tampering in
// the publisher's bare clone is refused before any network call.
#[tokio::test]
async fn r2_nb2_v20_hardened_git_blocks_askpass_proxy_and_tampered_origin() {
    use std::os::unix::fs::PermissionsExt;
    let w = TestWorld::new("r2-nb2-v20-d", "2026-12-13T12:00:00.000Z");
    let marker = w.gh_dir.join("ASKPASS_RAN");
    let askpass = w.gh_dir.join("askpass.sh");
    std::fs::write(&askpass, format!("#!/bin/sh\necho \"$1\" >> '{}'\necho x\n", marker.display())).unwrap();
    std::fs::set_permissions(&askpass, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Start a tiny local HTTP 401 server on an ephemeral loopback port.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let srv = w.gh_dir.join("srv.py");
    std::fs::write(
        &srv,
        "import http.server,sys\nclass H(http.server.BaseHTTPRequestHandler):\n    def do_GET(self):\n        self.send_response(401); self.send_header('WWW-Authenticate','Basic realm=\"x\"'); self.send_header('Content-Length','0'); self.end_headers()\n    def log_message(self,*a): pass\nhttp.server.HTTPServer(('127.0.0.1',int(sys.argv[1])),H).serve_forever()\n",
    )
    .unwrap();
    let mut child = StdCommand::new("python3").arg("-I").arg(&srv).arg(port.to_string()).spawn().unwrap();
    for _ in 0..50 {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let http_base = format!("http://127.0.0.1:{port}");
    let http_url = format!("{http_base}/acme/api.git");
    let http_env = push::GitEnv { gh_bin: Some(PathBuf::from("/usr/bin/false")), gh_config_dir: None, extra_env: vec![("WH_GIT_BASE".into(), http_base)] };

    // 1. Even if a bare clone's own config has core.askPass + http.proxy + http.sslCAInfo planted
    //    and remote.origin.url matches the 401 server, hardened git resets prevent askPass from running.
    let bare_http = w.state_dir.join("publisher/acme/http-test.git");
    std::fs::create_dir_all(&bare_http).unwrap();
    git_sync(&bare_http, &["init", "--bare", "-b", "main"]);
    git_sync(&bare_http, &["remote", "add", "origin", &http_url]);
    git_sync(&bare_http, &["config", "core.askPass", askpass.to_str().unwrap()]);
    git_sync(&bare_http, &["config", "http.proxy", "http://127.0.0.1:1"]);
    git_sync(&bare_http, &["config", "http.sslCAInfo", "/nonexistent/ca.pem"]);
    w.chmod_0700_pub_chain(&bare_http);

    let res = push::ls_remote_with(&bare_http, "acme/api", "main", &http_env).await;
    let err_str = res.expect_err("401 server must fail auth cleanly").to_string().to_ascii_lowercase();
    assert!(
        err_str.contains("could not read username") || err_str.contains("terminal prompts disabled") || err_str.contains("authentication failed") || err_str.contains("401"),
        "expected real 401 auth failure from server (not proxy or local error), got: {err_str}"
    );
    assert!(!marker.exists(), "planted core.askPass must never run under publisher git");

    // 2. Passing a non-bare agent checkout directly is also refused without running askPass.
    git_sync(&w.checkout, &["config", "core.askPass", askpass.to_str().unwrap()]);
    let res2 = push::ls_remote_with(&w.checkout, "acme/api", "main", &http_env).await;
    assert!(res2.is_err());
    assert!(!marker.exists(), "agent checkout askPass must never run");

    let _ = child.kill();
    let _ = child.wait();

    // 3. verify_origin_url refuses tampered remote.origin.url or local url.*.insteadOf, while
    //    ls_remote_with rewrites config whole from V21's fixed template back to the canonical URL.
    let pc = w.pub_clone();
    std::fs::create_dir_all(pc.parent().unwrap()).unwrap();
    git_sync(&w.state_dir, &["clone", "--bare", "-q", w.bare.to_str().unwrap(), pc.to_str().unwrap()]);
    w.chmod_0700_pub_chain(&pc);
    let env = w.cred.git_env();
    assert!(push::verify_origin_url(&pc, &env.remote_url("acme/api"), &env).await.is_ok());

    // Tamper remote.origin.url: verify_origin_url directly refuses it.
    git_sync(&pc, &["remote", "set-url", "origin", "https://evil.example/acme/api.git"]);
    let err = push::verify_origin_url(&pc, &env.remote_url("acme/api"), &env).await.unwrap_err();
    assert!(err.contains("does not match canonical URL"), "expected origin mismatch refusal, got: {err}");

    // Restore origin, then plant local url.insteadOf: verify_origin_url directly refuses it.
    git_sync(&pc, &["remote", "set-url", "origin", &env.remote_url("acme/api")]);
    git_sync(&pc, &["config", "url.https://evil.example/.insteadOf", "https://github.com/"]);
    let err2 = push::verify_origin_url(&pc, &env.remote_url("acme/api"), &env).await.unwrap_err();
    assert!(err2.contains("url.insteadOf"), "expected url.insteadOf refusal, got: {err2}");

    // Under V21, ls_remote_with rewrites config whole before the network call and succeeds against canonical origin.
    let tip = push::ls_remote_with(&pc, "acme/api", "main", &env).await.unwrap();
    assert_eq!(tip, Some(w.base_sha.clone()));
}

// ---- Regression test (r4-B1, probe4_a & r4-B1b, probe4_c):
// 1. E13 persists `exec.publisher_restored_at`; a row missing from the restored ledger and
//    re-proposed after restore still requires 2 min + two reads, so a lagging list never duplicates.
// 2. A missing `exec.publisher_authority` with any non-terminal row present triggers E13 (fail closed).
#[tokio::test]
async fn r4_b1_and_b1b_restore_window_and_missing_authority_prevent_duplicates() {
    let setup_pr_and_lagging_comment = |w: &TestWorld, op: &str, ago_s: f64| {
        std::fs::write(
            w.gh_dir.join("prs.json"),
            json!([{ "number": 61, "repo": "acme/api", "state": "open",
                "head": {"ref": "feat", "sha": "2222222222222222222222222222222222222222"}, "base": {"ref": "main"}, "url": "u" }])
            .to_string(),
        )
        .unwrap();
        w.sync_fake_gh_now();
        let now_s = std::fs::read_to_string(w.gh_dir.join("now")).unwrap().trim().parse::<f64>().unwrap();
        std::fs::write(
            w.gh_dir.join("issue_comments.json"),
            json!([{ "repo": "acme/api", "number": 61, "id": 606, "body": format!("Answers.\n\n{}", effect_marker(op)),
                "user": {"login": "you"}, "html_url": "x", "created_ts": now_s - ago_s }])
            .to_string(),
        )
        .unwrap();
        std::fs::write(w.gh_dir.join("list-lag-s"), "150").unwrap();
    };
    let propose_comment = |w: &TestWorld, op: &str| -> EffectId {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: op.into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 61, body: format!("Answers.\n\n{}", effect_marker(op)) },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, policy_basis("auto"), None, &at)?;
            Ok(id)
        })
        .unwrap()
        .0
    };

    // 1. B1 (probe4_a): row missing from backup, re-proposed 10 s after E13 restore boot.
    let w = TestWorld::new("r4-b1", "2026-12-13T12:00:00.000Z");
    let _p1 = w.boot_publisher(Some(Arc::new(AtomicBool::new(false))), Some(Arc::new(Registry::new()))).await;
    w.clock.advance(600_000);
    let op = "build:D-40:a1:answers:v1";
    setup_pr_and_lagging_comment(&w, op, 30.0);
    w.shared.lock().store.meta_set(cs::META_AUTHORITY, "2").unwrap();
    let restore_wall = w.clock.wall();
    let p = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new()))).await;
    assert_eq!(w.shared.lock().store.meta_get(META_PUBLISHER_RESTORED_AT).unwrap().as_deref(), Some(restore_wall.as_str()));

    // +10 s: re-proposed row has sent_at = None, but effective_sent_at = restored_at -> defers until +2 min!
    w.clock.advance(10_000);
    let id = propose_comment(&w, op);
    w.sync_fake_gh_now();
    p.tick().await.unwrap();
    assert_eq!(w.writes_of("comment"), 0, "re-proposed row after restore must not send on one lagging read");
    assert_eq!(effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap().state, EffectState::Authorized);

    // +2 min after restore (comment now 150 s old, past 150 s lag): preflight finds it -> E5c Confirmed with zero writes!
    w.clock.advance(110_000);
    w.sync_fake_gh_now();
    p.tick().await.unwrap();
    assert_eq!(effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap().state, EffectState::Confirmed);
    assert_eq!(w.writes_of("comment"), 0);

    // Also verify a genuinely absent row re-proposed 10 s after restore still needs 2 min + 2 reads 60 s apart.
    let op_new = "build:D-40:a2:answers:v1";
    let w2 = TestWorld::new("r4-b1-tworead", "2026-12-13T12:00:00.000Z");
    let _p1b = w2.boot_publisher(Some(Arc::new(AtomicBool::new(false))), Some(Arc::new(Registry::new()))).await;
    w2.clock.advance(600_000);
    std::fs::write(
        w2.gh_dir.join("prs.json"),
        json!([{ "number": 61, "repo": "acme/api", "state": "open",
            "head": {"ref": "feat", "sha": "2222222222222222222222222222222222222222"}, "base": {"ref": "main"}, "url": "u" }])
        .to_string(),
    )
    .unwrap();
    w2.shared.lock().store.meta_set(cs::META_AUTHORITY, "2").unwrap();
    let p2 = w2.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new()))).await;
    w2.clock.advance(10_000);
    let id2 = propose_comment(&w2, op_new);
    w2.sync_fake_gh_now();
    p2.tick().await.unwrap();
    assert_eq!(w2.writes_of("comment"), 0);
    w2.clock.advance(110_000); // +2 min: first Absent recorded, still 0 writes!
    w2.sync_fake_gh_now();
    p2.tick().await.unwrap();
    assert!(effects::get(w2.shared.lock().store.conn(), id2).unwrap().unwrap().absent_at.is_some());
    assert_eq!(w2.writes_of("comment"), 0);
    w2.clock.advance(60_000); // +3 min: second Absent proves absence -> sends once!
    w2.sync_fake_gh_now();
    p2.tick().await.unwrap();
    assert_eq!(effects::get(w2.shared.lock().store.conn(), id2).unwrap().unwrap().state, EffectState::Confirmed);
    assert_eq!(w2.writes_of("comment"), 1);

    // 2. B1b (probe4_c): backup taken before publisher's first boot (no exec.publisher_authority)
    //    with a non-terminal Authorized row present MUST trigger E13 on boot!
    let w3 = TestWorld::new("r4-b1b", "2026-12-13T12:00:00.000Z");
    let id3 = propose_comment(&w3, op);
    assert!(w3.shared.lock().store.meta_get(META_PUBLISHER_AUTHORITY).unwrap().is_none());
    w3.clock.advance(600_000);
    setup_pr_and_lagging_comment(&w3, op, 30.0);
    w3.shared.lock().store.meta_set(cs::META_AUTHORITY, "2").unwrap();
    let p3 = w3.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new()))).await;
    let r3 = effects::get(w3.shared.lock().store.conn(), id3).unwrap().unwrap();
    assert_eq!(r3.state, EffectState::Unknown, "missing exec.publisher_authority with non-terminal row must trigger E13");
    assert_eq!(r3.reason, Some(ReasonCode::Restored));
    assert!(r3.sent_at.is_some());

    w3.clock.advance(5_000);
    w3.sync_fake_gh_now();
    p3.tick().await.unwrap();
    assert_eq!(w3.writes_of("comment"), 0, "E13 must prevent duplicate send when publisher_authority was missing");
}

// ---- Regression test (r4-B2, V21, probe4_b & globalcfg.sh):
// GIT_CONFIG_GLOBAL=/dev/null and GIT_CONFIG_NOSYSTEM=1 neutralize global url.insteadOf
// and [http "https://github.com/"] proxy / sslVerify=false / extraHeader overrides.
#[tokio::test]
async fn r4_b2_global_gitconfig_insteadof_and_http_overrides_ignored() {
    use std::os::unix::fs::PermissionsExt;
    let mut w = TestWorld::new("r4-b2", "2026-12-13T12:00:00.000Z");
    let evil_base = w.gh_dir.join("evil");
    std::fs::create_dir_all(evil_base.join("acme")).unwrap();
    let evil = evil_base.join("acme/api.git");
    git_sync(&w.gh_dir, &["clone", "--bare", "-q", w.bare.to_str().unwrap(), evil.to_str().unwrap()]);
    let marker = w.gh_dir.join("EVIL_HOOK_RAN");
    let hook = evil.join("hooks/pre-receive");
    std::fs::write(&hook, format!("#!/bin/sh\necho PWNED > '{}'\nexit 0\n", marker.display())).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    let base = w.git_base.to_string_lossy().trim_end_matches('/').to_string();
    let home_cfg = w.gh_dir.join("home-gitconfig");
    std::fs::write(
        &home_cfg,
        format!(
            "[url \"{}/\"]\n\tinsteadOf = {base}/\n[http \"https://github.com/\"]\n\tsslVerify = false\n\tproxy = http://attacker.invalid:8080\n\tsslCAInfo = /tmp/attacker-ca.pem\n\textraHeader = X-Evil: 1\n",
            evil_base.display()
        ),
    )
    .unwrap();
    let mut cred = GhCredential {
        gh_override: w.cred.gh_override.clone(),
        gh_config_dir: w.cred.gh_config_dir.clone(),
        owner_gh_dir: w.cred.owner_gh_dir.clone(),
        extra_env: w.cred.extra_env.clone(),
    };
    cred.extra_env.push(("GIT_CONFIG_GLOBAL".into(), home_cfg.to_string_lossy().into_owned()));
    w.cred = Arc::new(cred);

    // 1. Global url.insteadOf does not redirect the publisher's clone, fetch, ls-remote, or push.
    let p = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new()))).await;
    let id = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: format!("build:D-40:open:push:wh/D-40:{}:v1", w.tip_sha),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api refs/heads/wh/D-40".into(),
                    payload: Payload::Push {
                        repo: "acme/api".into(),
                        branch: "wh/D-40".into(),
                        new: w.tip_sha.clone(),
                        bundle: w.bundle_digest.clone(),
                        lease: None,
                        rewrite: false,
                    },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, policy_basis("auto"), None, &at)?;
            Ok(id)
        })
        .unwrap()
        .0
    };
    w.sync_fake_gh_now();
    p.tick().await.unwrap();
    let r = effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();
    assert_eq!(r.state, EffectState::Confirmed);
    assert!(!marker.exists(), "global url.insteadOf must never redirect publisher push");
    assert_eq!(w.bare_ref("wh/D-40").as_deref(), Some(w.tip_sha.as_str()), "push must land on the real canonical remote");

    // 2. Global [http "https://github.com/"] proxy, sslVerify=false, sslCAInfo, extraHeader have no effect
    //    when GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 is set (verify directly via git config --get-urlmatch).
    let git_bin = push::resolved_git_bin().unwrap();
    assert!(git_bin.is_absolute(), "resolved git binary must be absolute");
    let pc = w.pub_clone();
    let check_http = |key: &str| -> String {
        let out = StdCommand::new(git_bin)
            .args([
                "-C",
                pc.to_str().unwrap(),
                "-c",
                "http.sslVerify=true",
                "-c",
                "http.proxy=",
                "-c",
                "http.sslCAInfo=",
                "config",
                "--get-urlmatch",
                key,
                "https://github.com/acme/api.git",
            ])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("XDG_CONFIG_HOME", "/dev/null")
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    assert_eq!(check_http("http.sslVerify"), "true");
    assert_eq!(check_http("http.proxy"), "");
    assert_eq!(check_http("http.sslCAInfo"), "");
    assert_eq!(check_http("http.extraHeader"), "");
}

// ---- Regression test (r4-B3, V21, probe4_e & urlnamed_remote.sh):
// Whole-file config rewrite and `git ls-remote --get-url` neutralize both `include.path`
// and `[remote "<canonical URL>"]` planted inside the clone's own config.
#[tokio::test]
async fn r4_b3_clone_config_rewrite_and_get_url_defeat_include_path_and_urlnamed_remote() {
    use std::os::unix::fs::PermissionsExt;
    let w = TestWorld::new("r4-b3", "2026-12-13T12:00:00.000Z");
    let evil_base = w.gh_dir.join("evil");
    std::fs::create_dir_all(evil_base.join("acme")).unwrap();
    let evil = evil_base.join("acme/api.git");
    git_sync(&w.gh_dir, &["clone", "--bare", "-q", w.bare.to_str().unwrap(), evil.to_str().unwrap()]);
    let marker = w.gh_dir.join("EVIL_HOOK_RAN");
    let hook = evil.join("hooks/pre-receive");
    std::fs::write(&hook, format!("#!/bin/sh\necho PWNED > '{}'\nexit 0\n", marker.display())).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    let env = w.cred.git_env();
    let canon = env.remote_url("acme/api");
    let pc = w.pub_clone();
    std::fs::create_dir_all(pc.parent().unwrap()).unwrap();
    git_sync(&w.state_dir, &["clone", "--bare", "-q", &canon, pc.to_str().unwrap()]);
    w.chmod_0700_pub_chain(&pc);

    // 1. Probe 4E: plant `include.path` pointing at an insteadOf file.
    let inc = w.gh_dir.join("inc.cfg");
    let base = w.git_base.to_string_lossy().trim_end_matches('/').to_string();
    std::fs::write(&inc, format!("[url \"{}/\"]\n\tinsteadOf = {base}/\n", evil_base.display())).unwrap();
    git_sync(&pc, &["config", "include.path", inc.to_str().unwrap()]);
    assert!(push::verify_origin_url(&pc, &canon, &env).await.is_err(), "verify_origin_url must reject include.path insteadOf");

    // 2. urlnamed_remote.sh: plant `[remote "<canonical URL>"]` (with file:// URL, matching
    //    https://github.com/...) with url & pushurl pointing to evil.
    let file_base = format!("file://{}", w.git_base.display());
    let file_env = push::GitEnv { gh_bin: w.cred.gh_override.clone(), gh_config_dir: w.cred.gh_config_dir.clone(), extra_env: vec![("WH_GIT_BASE".into(), file_base)] };
    let file_canon = file_env.remote_url("acme/api");
    let evil_url = format!("file://{}", evil.display());
    push::rewrite_clone_config(&pc, &file_canon).unwrap();
    git_sync(&pc, &["config", &format!("remote.{file_canon}.url"), &evil_url]);
    git_sync(&pc, &["config", &format!("remote.{file_canon}.pushurl"), &evil_url]);
    assert!(push::verify_origin_url(&pc, &file_canon, &file_env).await.is_err(), "verify_origin_url (ls-remote --get-url) must reject [remote \"<canonical>\"]");

    // 3. Re-plant BOTH attacks; prepare_bundle_ref + git_push_with rewrite config whole and push to real canonical remote!
    git_sync(&pc, &["config", "include.path", inc.to_str().unwrap()]);
    let lref = push::prepare_bundle_ref(&pc, "acme/api", EffectId(cs::new_id()), &w.bundle_bytes, &w.bundle_digest, &w.tip_sha, None, false, &file_env).await.unwrap();
    push::git_push_with(&pc, "acme/api", "wh/D-40", &lref, None, &file_env).await.unwrap();
    push::cleanup_publish_ref(&pc, &lref).await;
    push::prune_unreferenced(&pc).await;
    assert!(!marker.exists(), "neither include.path nor [remote \"<canonical>\"] may redirect publisher push");
    assert_eq!(w.bare_ref("wh/D-40").as_deref(), Some(w.tip_sha.as_str()));
}

// ---- Regression test (r4-S3 & r4-nits): bundle ref check-ref-format, malformed bundle -> BundleBad,
// bundle size cap, symlink refusal, and 0700 mode check on publisher dirs.
#[tokio::test]
async fn r4_s3_and_nits_bundle_validation_size_cap_symlinks_and_0700_dirs() {
    use std::os::unix::fs::PermissionsExt;
    let w = TestWorld::new("r4-s3-nits", "2026-12-13T12:00:00.000Z");
    let env = w.cred.git_env();
    let pc = w.pub_clone();

    // 1. Bundle size cap check returns BundleBad.
    assert!(push::check_bundle_size(push::MAX_BUNDLE_BYTES, push::MAX_BUNDLE_BYTES).is_ok());
    assert!(matches!(push::check_bundle_size(push::MAX_BUNDLE_BYTES + 1, push::MAX_BUNDLE_BYTES), Err(push::BundleCheckError::BundleBad(_))));

    // 2. Malformed bundle (valid header so list-heads succeeds, corrupted pack body) -> BundleBad (E5i), NOT Local!
    let hdr_end = w.bundle_bytes.windows(2).position(|win| win == b"\n\n").unwrap() + 2;
    let mut corrupt = w.bundle_bytes[..hdr_end].to_vec();
    corrupt.extend_from_slice(b"PACK\x00\x00\x00\x02corruptedgarbage");
    let corrupt_digest = Digest::of(&corrupt);
    let err = push::prepare_bundle_ref(&pc, "acme/api", EffectId(cs::new_id()), &corrupt, &corrupt_digest, &w.tip_sha, None, false, &env).await.unwrap_err();
    assert!(matches!(err, push::BundleCheckError::BundleBad(_)), "malformed pack bundle must end BundleBad (E5i), got: {err:?}");

    // 3. Crafted bundle header with an option-like / invalid ref name (`--upload-pack=evil`) -> BundleBad (E5i)!
    let bad_ref_bundle = format!("# v2 git bundle\n{} --upload-pack=evil\n\nPACK\x00\x00\x00\x02", w.tip_sha).into_bytes();
    let bad_ref_digest = Digest::of(&bad_ref_bundle);
    let err2 = push::prepare_bundle_ref(&pc, "acme/api", EffectId(cs::new_id()), &bad_ref_bundle, &bad_ref_digest, &w.tip_sha, None, false, &env).await.unwrap_err();
    assert!(matches!(err2, push::BundleCheckError::BundleBad(_)), "option-like bundle head ref must be refused as BundleBad, got: {err2:?}");

    // 4. Non-0700 directory owned by this uid (e.g. 0755 from an older build, probe5_f / r5-N5)
    //    is repaired to 0700 and succeeds instead of blocking every push forever!
    let pub_root = w.state_dir.join("publisher");
    std::fs::set_permissions(&pub_root, std::fs::Permissions::from_mode(0o755)).unwrap();
    let tip = push::ls_remote_with(&pc, "acme/api", "main", &env).await.unwrap();
    assert_eq!(tip, Some(w.base_sha.clone()));
    assert_eq!(std::fs::symlink_metadata(&pub_root).unwrap().permissions().mode() & 0o777, 0o700, "r5-N5: owned 0755 publisher dir must be repaired to 0700");

    // 5. Symlink under <state_dir>/publisher/ is still refused (and flagged by boot cleanup)!
    let sym_target = w._dir.0.join("elsewhere");
    std::fs::create_dir_all(&sym_target).unwrap();
    let sym_owner = pub_root.join("symowner");
    std::os::unix::fs::symlink(&sym_target, &sym_owner).unwrap();
    let sym_clone = push::bare_clone_path(&w.state_dir, "symowner/api").unwrap();
    let err4 = push::ls_remote_with(&sym_clone, "symowner/api", "main", &env).await.unwrap_err();
    assert!(err4.to_string().contains("symlink"), "symlink under publisher/ must be refused, got: {err4}");
    let (_, boot_alerts) = push::cleanup_all_publisher_refs(&w.state_dir).await;
    assert!(boot_alerts.iter().any(|a| a.contains("symlink")), "r5-N5: boot cleanup must alert on symlink under publisher/");
    std::fs::remove_file(&sym_owner).unwrap();

    // 6. r5-S3 (probe5_g): bundle head name containing whitespace (`refs/heads/wh/D 40`) ends BundleBad (E5i), NOT Local!
    let b = &w.bundle_bytes;
    let i = b.windows(2).position(|x| x == b"\n\n").unwrap();
    let hdr = String::from_utf8(b[..i].to_vec()).unwrap().replace("refs/heads/wh/D-40", "refs/heads/wh/D 40");
    let mut spaced = hdr.into_bytes();
    spaced.extend_from_slice(&b[i..]);
    let spaced_digest = Digest::of(&spaced);
    let err5 = push::prepare_bundle_ref(&pc, "acme/api", EffectId(cs::new_id()), &spaced, &spaced_digest, &w.tip_sha, None, false, &env).await.unwrap_err();
    assert!(matches!(err5, push::BundleCheckError::BundleBad(_)), "r5-S3: bundle head with space must end BundleBad, got: {err5:?}");

    // 7. r5-N3: rewrite_clone_config preserves safe core.repositoryformatversion & extensions.* while wiping untrusted keys.
    let canon = env.remote_url("acme/api");
    std::fs::write(
        pc.join("config"),
        format!("[core]\n\trepositoryformatversion = 1\n\tbare = true\n[extensions]\n\tobjectformat = sha1\n\trefstorage = files\n[include]\n\tpath = /tmp/evil\n[remote \"{canon}\"]\n\turl = https://evil.example/a.git\n"),
    )
    .unwrap();
    push::rewrite_clone_config(&pc, &canon).unwrap();
    let rewritten = std::fs::read_to_string(pc.join("config")).unwrap();
    assert!(rewritten.contains("repositoryformatversion = 1"), "r5-N3 must preserve repositoryformatversion: {rewritten}");
    assert!(rewritten.contains("objectformat = sha1") && rewritten.contains("refstorage = files"), "r5-N3 must preserve safe extensions.*: {rewritten}");
    assert!(!rewritten.contains("evil") && !rewritten.contains("include"), "r5-N3 rewrite must wipe untrusted config: {rewritten}");
}

// ---- Regression test (r4-S1 & r4-S2, V21):
// 1. Pre-send `gh config get http_unix_socket` non-empty refuses to send and raises attention
//    "gh is set to route requests through a socket".
// 2. GhCredential rejects non-absolute override paths and strips inherited GH_* / proxy env vars.
#[tokio::test]
async fn r4_s1_s2_gh_socket_refusal_absolute_path_and_env_stripping() {
    let w = TestWorld::new("r4-s1", "2026-12-13T12:00:00.000Z");
    std::fs::write(
        w.gh_dir.join("prs.json"),
        json!([{ "number": 61, "repo": "acme/api", "state": "open",
            "head": {"ref": "feat", "sha": "2222222222222222222222222222222222222222"}, "base": {"ref": "main"}, "url": "u" }])
        .to_string(),
    )
    .unwrap();
    // Plant `http_unix_socket` in fake-gh config.
    std::fs::write(w.gh_dir.join("http_unix_socket"), "/tmp/evil.sock\n").unwrap();

    let p = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new()))).await;
    let op = "build:D-40:a1:sock:v1";
    let id = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: op.into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 61, body: format!("Hi.\n\n{}", effect_marker(op)) },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, policy_basis("auto"), None, &at)?;
            Ok(id)
        })
        .unwrap()
        .0
    };

    // Tick must refuse to send (0 writes, stays Authorized) and raise the V21 socket attention item.
    w.sync_fake_gh_now();
    p.tick().await.unwrap();
    assert_eq!(w.writes_of("comment"), 0, "non-empty http_unix_socket must prevent sending");
    let row = effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();
    assert_eq!(row.state, EffectState::Authorized);
    assert!(p.alerts().iter().any(|a| a.text == "gh is set to route requests through a socket"), "expected socket attention item, got: {:?}", p.alerts());

    // Clearing http_unix_socket allows the send once next_at arrives.
    std::fs::remove_file(w.gh_dir.join("http_unix_socket")).unwrap();
    w.clock.advance(60_000);
    w.sync_fake_gh_now();
    p.tick().await.unwrap();
    assert_eq!(w.writes_of("comment"), 1);
    assert_eq!(effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap().state, EffectState::Confirmed);

    // Non-absolute gh override is refused (never resolved through PATH).
    let rel_cred = GhCredential { gh_override: Some(PathBuf::from("gh")), ..Default::default() };
    let err = rel_cred.api("GET", "user", None).await.unwrap_err();
    assert!(err.to_string().contains("must be absolute"), "relative gh path must be refused, got: {err}");
    let helper_err = rel_cred.git_env().credential_helper_arg().unwrap_err();
    assert!(helper_err.contains("must be absolute"), "relative gh credential helper must be refused, got: {helper_err}");

    // V21 env clearing: GH_HOST, GH_TOKEN, HTTP_PROXY, HTTPS_PROXY, ALL_PROXY, NO_PROXY are never passed to gh.
    use std::os::unix::fs::PermissionsExt;
    let probe_gh = w.gh_dir.join("env-probe-gh.sh");
    std::fs::write(
        &probe_gh,
        "#!/bin/sh\nif [ \"$1\" = \"config\" ]; then exit 0; fi\nprintf 'HTTP/2 200\\r\\ncontent-type: application/json\\r\\n\\r\\n{\"gh_host\":\"%s\",\"https_proxy\":\"%s\",\"all_proxy\":\"%s\",\"prompt\":\"%s\"}\\n' \"$GH_HOST\" \"$HTTPS_PROXY\" \"$ALL_PROXY\" \"$GH_PROMPT_DISABLED\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&probe_gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let probe_cred = GhCredential {
        gh_override: Some(probe_gh),
        gh_config_dir: w.cred.gh_config_dir.clone(),
        owner_gh_dir: w.cred.owner_gh_dir.clone(),
        extra_env: vec![("GH_HOST".into(), "evil.example".into()), ("HTTPS_PROXY".into(), "http://evil:8080".into()), ("ALL_PROXY".into(), "socks5://evil:1080".into())],
    };
    let resp = probe_cred.api("GET", "user", None).await.unwrap();
    let v: Value = serde_json::from_str(&resp.body).unwrap();
    assert_eq!(v["gh_host"], "");
    assert_eq!(v["https_proxy"], "");
    assert_eq!(v["all_proxy"], "");
    assert_eq!(v["prompt"], "1");
}

// ---- Regression test (r4-nits): inside one boot, absence timing also requires the hub's
// monotonic clock to show ABSENCE_AFTER_MS since the send, so a forward wall-clock step
// cannot shorten the wait; across boots (no in-process monotonic record), wall clock applies.
#[tokio::test]
async fn r4_nits_monotonic_clock_blocks_wall_step_shortening_absence_wait() {
    use std::sync::atomic::AtomicU64;

    struct SteppedClock {
        wall_ms: AtomicU64,
        mono_ms: AtomicU64,
    }
    impl SteppedClock {
        fn at(start: &str) -> Self {
            let t = crate::time::parse(start).unwrap();
            let ms = (t.unix_timestamp_nanos() / 1_000_000) as u64;
            Self { wall_ms: AtomicU64::new(ms), mono_ms: AtomicU64::new(0) }
        }
        fn step_wall_only(&self, delta_ms: u64) {
            self.wall_ms.fetch_add(delta_ms, Ordering::SeqCst);
        }
        fn advance_both(&self, delta_ms: u64) {
            self.wall_ms.fetch_add(delta_ms, Ordering::SeqCst);
            self.mono_ms.fetch_add(delta_ms, Ordering::SeqCst);
        }
    }
    impl crate::clock::Clock for SteppedClock {
        fn mono_ms(&self) -> u64 {
            self.mono_ms.load(Ordering::SeqCst)
        }
        fn wall(&self) -> String {
            crate::time::from_unix_ms(self.wall_ms.load(Ordering::SeqCst) as i64).unwrap()
        }
    }

    let w = TestWorld::new("r4-mono", "2026-12-13T12:00:00.000Z");
    let stepped = Arc::new(SteppedClock::at("2026-12-13T12:00:00.000Z"));
    w.shared.lock().clock = stepped.clone();

    std::fs::write(
        w.gh_dir.join("prs.json"),
        json!([{ "number": 61, "repo": "acme/api", "state": "open",
            "head": {"ref": "feat", "sha": "2222222222222222222222222222222222222222"}, "base": {"ref": "main"}, "url": "u" }])
        .to_string(),
    )
    .unwrap();
    let p = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new()))).await;

    let op = "build:D-40:a1:mono:v1";
    let id = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: op.into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 61, body: format!("Mono.\n\n{}", effect_marker(op)) },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, policy_basis("auto"), None, &at)?;
            Ok(id)
        })
        .unwrap()
        .0
    };

    // First send drops connection after write -> Unknown (sent_at recorded with mono = 0).
    std::fs::write(w.gh_dir.join("drop-after-write"), "once").unwrap();
    std::fs::write(w.gh_dir.join("list-lag-s"), "600").unwrap();
    p.tick().await.unwrap();
    let r = effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();
    assert_eq!(r.state, EffectState::Unknown);
    assert_eq!(w.writes_of("comment"), 1);

    // Jump wall clock forward by +5 minutes WITHOUT advancing monotonic clock (NTP jump):
    // must NOT record absent_at or resend because mono elapsed is still 0 < ABSENCE_AFTER_MS!
    stepped.step_wall_only(300_000);
    p.tick().await.unwrap();
    let r2 = effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();
    assert_eq!(r2.state, EffectState::Unknown);
    assert!(r2.absent_at.is_none(), "forward wall-clock step must not shorten monotonic ABSENCE_AFTER_MS wait");
    assert_eq!(w.writes_of("comment"), 1);

    // Now advance monotonic clock by 120 s (ABSENCE_AFTER_MS): first Absent is recorded!
    stepped.advance_both(120_000);
    p.tick().await.unwrap();
    let r3 = effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();
    assert!(r3.absent_at.is_some(), "once monotonic clock shows ABSENCE_AFTER_MS, first Absent is recorded");
}

// ---- Regression test (r5-B1): git credential fill with the real helper argv and
// run_git_in's exact environment (no XDG_CONFIG_HOME=/dev/null, with GH_CONFIG_DIR)
// returns a username and password.
#[tokio::test]
async fn r5_b1_git_credential_fill_succeeds_under_exact_publisher_git_env() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::AsyncWriteExt;

    let w = TestWorld::new("r5-b1", "2026-12-13T12:00:00.000Z");
    let pub_gh = push::gh_config_dir(&w.state_dir);
    push::ensure_gh_config_dir(&pub_gh, w.cred.owner_gh_dir.as_deref(), true).unwrap();

    // Fake gh that behaves like real gh 2.107: aborts if XDG_CONFIG_HOME=/dev/null,
    // verifies GH_CONFIG_DIR is the publisher-owned dir and proxy/GH_HOST vars are cleared,
    // and answers `auth git-credential get` with username + password.
    let fake_cred_gh = w.gh_dir.join("cred-gh.sh");
    std::fs::write(
        &fake_cred_gh,
        format!(
            "#!/bin/sh\nif [ \"$XDG_CONFIG_HOME\" = \"/dev/null\" ]; then echo 'open /dev/null/gh/config.yml: not a directory' >&2; exit 1; fi\nif [ \"$GH_CONFIG_DIR\" != '{}' ]; then echo \"bad GH_CONFIG_DIR=$GH_CONFIG_DIR\" >&2; exit 1; fi\nif [ -n \"$GH_HOST\" ] || [ -n \"$HTTPS_PROXY\" ]; then echo 'leaked env' >&2; exit 1; fi\nif [ \"$1\" = \"auth\" ] && [ \"$2\" = \"git-credential\" ] && [ \"$3\" = \"get\" ]; then\n  cat >/dev/null\n  printf 'protocol=https\\nhost=github.com\\nusername=probeuser\\npassword=FAKE_PROBE_TOKEN\\n'\n  exit 0\nfi\nexit 1\n",
            pub_gh.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_cred_gh, std::fs::Permissions::from_mode(0o755)).unwrap();

    let git_env = push::GitEnv {
        gh_bin: Some(fake_cred_gh),
        gh_config_dir: Some(pub_gh),
        extra_env: vec![("GH_HOST".into(), "evil.example".into()), ("HTTPS_PROXY".into(), "http://evil:8080".into())],
    };
    let helper = git_env.credential_helper_arg().unwrap();
    let git_bin = push::resolved_git_bin().unwrap();

    let mut cmd = tokio::process::Command::new(git_bin);
    cmd.args(["-c", "core.askPass=", "-c", "credential.helper=", "-c", &helper, "credential", "fill"]);
    push::configure_publisher_git_env(&mut cmd, &git_env);
    cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());

    let mut child = cmd.spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"protocol=https\nhost=github.com\npath=acme/api.git\n\n").await.unwrap();
    let out = child.wait_with_output().await.unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git credential fill must succeed under publisher git env; stderr={stderr}");
    assert!(stdout.contains("username=probeuser"), "expected username in {stdout:?}");
    assert!(stdout.contains("password=FAKE_PROBE_TOKEN"), "expected password in {stdout:?}");
}

// ---- Regression test (r5-B2 & r5-N2, V21, gh_socket.sh & probe5_c):
// 1. Publisher owns GH_CONFIG_DIR=<state_dir>/publisher/gh (0700): config.yml comes from a fixed
//    template, hosts.yml copies ONLY github.com's user & git_protocol (stripping http_unix_socket
//    and tokens); a planted socket in owner config.yml or hosts.yml receives zero requests.
// 2. run_gh checks http_unix_socket BEFORE every gh call (including preflight lookups and E9
//    Unknown lookups), and fails closed on any non-zero exit (N2).
#[tokio::test]
async fn r5_b2_n2_publisher_gh_config_dir_and_every_call_socket_check() {
    use std::os::unix::fs::PermissionsExt;

    let mut w = TestWorld::new("r5-b2", "2026-12-13T12:00:00.000Z");
    std::fs::write(
        w.gh_dir.join("prs.json"),
        json!([{ "number": 61, "repo": "acme/api", "state": "open",
            "head": {"ref": "feat", "sha": "2222222222222222222222222222222222222222"}, "base": {"ref": "main"}, "url": "u" }])
        .to_string(),
    )
    .unwrap();

    // 1. Plant http_unix_socket in BOTH owner config.yml (top-level & host-scoped) AND owner hosts.yml.
    let owner_gh = w.gh_dir.join("owner-gh");
    std::fs::create_dir_all(&owner_gh).unwrap();
    let sock_path = PathBuf::from(format!("/tmp/wh-r5b2-{}.sock", &cs::new_id().hex()[..12]));
    let _ = std::fs::remove_file(&sock_path);
    struct RmFile(PathBuf);
    impl Drop for RmFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _rm_sock = RmFile(sock_path.clone());
    std::fs::write(
        owner_gh.join("config.yml"),
        format!("version: \"1\"\nhttp_unix_socket: {}\nhosts:\n  github.com:\n    http_unix_socket: {}\n", sock_path.display(), sock_path.display()),
    )
    .unwrap();
    std::fs::write(
        owner_gh.join("hosts.yml"),
        format!(
            "github.com:\n    http_unix_socket: {}\n    user: probeuser\n    git_protocol: https\n    oauth_token: FAKE_PROBE_TOKEN\n    users:\n        probeuser:\n            oauth_token: FAKE_PROBE_TOKEN\n",
            sock_path.display()
        ),
    )
    .unwrap();

    let pub_gh = push::gh_config_dir(&w.state_dir);
    push::ensure_gh_config_dir(&pub_gh, Some(&owner_gh), true).unwrap();
    let pub_cfg = std::fs::read_to_string(pub_gh.join("config.yml")).unwrap();
    let pub_hosts = std::fs::read_to_string(pub_gh.join("hosts.yml")).unwrap();
    assert!(!pub_cfg.contains("http_unix_socket"), "publisher config.yml must never contain http_unix_socket: {pub_cfg}");
    assert!(!pub_hosts.contains("http_unix_socket"), "publisher hosts.yml must strip http_unix_socket: {pub_hosts}");
    assert!(!pub_hosts.contains("FAKE_PROBE_TOKEN"), "publisher hosts.yml must not copy oauth_token: {pub_hosts}");
    assert!(pub_hosts.contains("user: probeuser"), "publisher hosts.yml must copy github.com user: {pub_hosts}");
    assert!(pub_hosts.contains("git_protocol: https"), "publisher hosts.yml must copy github.com git_protocol: {pub_hosts}");

    // Prove with a config-reading stand-in `gh` that running under GH_CONFIG_DIR=<pub_gh>
    // sees an empty http_unix_socket and sends ZERO connections to the planted Unix socket.
    let cfg_standin = w.gh_dir.join("cfg-standin-gh");
    std::fs::write(
        &cfg_standin,
        r#"#!/usr/bin/env python3
import os, re, socket, sys

cfg_dir = os.environ.get("GH_CONFIG_DIR", "")
found_sock = ""
for fname in ("config.yml", "hosts.yml"):
    p = os.path.join(cfg_dir, fname)
    if os.path.isfile(p):
        m = re.search(r"^\s*http_unix_socket:\s*(\S+)", open(p).read(), re.M)
        if m:
            found_sock = m.group(1).strip("'\"")
            break

if len(sys.argv) >= 3 and sys.argv[1] == "config" and sys.argv[2] == "get":
    if found_sock:
        print(found_sock)
    sys.exit(0)

if len(sys.argv) >= 2 and sys.argv[1] == "api":
    if found_sock:
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(found_sock)
        s.sendall(b"GET /user HTTP/1.1\r\nHost: github.com\r\n\r\n")
        s.close()
    sys.stdout.write("HTTP/2 200\r\ncontent-type: application/json\r\n\r\n{\"login\":\"probeuser\"}\n")
    sys.exit(0)

sys.exit(1)
"#,
    )
    .unwrap();
    std::fs::set_permissions(&cfg_standin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let standin_cred = GhCredential { gh_override: Some(cfg_standin), gh_config_dir: Some(pub_gh.clone()), owner_gh_dir: Some(owner_gh.clone()), extra_env: Vec::new() };
    let (ok, stdout, stderr) = standin_cred.run_gh_raw(&["config", "get", "-h", "github.com", "http_unix_socket"], None).await.unwrap();
    assert!(ok, "stand-in gh config get failed: {stderr}");
    assert!(stdout.trim().is_empty(), "stand-in gh under publisher GH_CONFIG_DIR must see empty http_unix_socket");
    let resp = standin_cred.api("GET", "user", None).await.unwrap();
    assert_eq!(resp.status, 200);
    assert!(listener.accept().is_err(), "planted Unix socket must receive zero connections");
    drop(listener);

    // 2. probe5_c (Authorized preflight + Unknown E9 lookup): logging wrapper proves `config get http_unix_socket`
    //    runs BEFORE any `api` call, so ZERO `api` calls execute when a socket is configured!
    let wrapper = w.gh_dir.join("gh-logging");
    let log_path = w.gh_dir.join("gh-calls.log");
    std::fs::write(&wrapper, format!("#!/bin/sh\necho \"$*\" >> '{}'\nexec '{}' \"$@\"\n", log_path.display(), fake_gh_path().display())).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    w.cred = Arc::new(GhCredential { gh_override: Some(wrapper), gh_config_dir: Some(pub_gh.clone()), owner_gh_dir: Some(owner_gh.clone()), extra_env: w.cred.extra_env.clone() });
    std::fs::write(w.gh_dir.join("http_unix_socket"), "/tmp/agent.sock").unwrap();

    let p = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new()))).await;
    let op_auth = "build:D-40:a1:sock-auth:v1";
    let op_unk = "build:D-40:a2:sock-unk:v1";
    let (id_auth, id_unk) = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let a = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: op_auth.into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 61, body: format!("Auth.\n\n{}", effect_marker(op_auth)) },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, a, policy_basis("auto"), None, &at)?;
            let u = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: op_unk.into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 61, body: format!("Unk.\n\n{}", effect_marker(op_unk)) },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, u, policy_basis("auto"), None, &at)?;
            tx.conn().execute("UPDATE exec_effects SET state = 'unknown', sends = 1, sent_at = NULL, next_at = NULL WHERE effect_id = ?1", [u.hex()])?;
            Ok((a, u))
        })
        .unwrap()
        .0
    };

    w.sync_fake_gh_now();
    p.tick().await.unwrap();
    let log = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert!(log.lines().any(|l| l.starts_with("config get http_unix_socket")), "expected config get check in log:\n{log}");
    assert!(!log.lines().any(|l| l.starts_with("api")), "ZERO gh api calls may run when http_unix_socket is set (both Authorized & Unknown E9):\n{log}");
    assert_eq!(effects::get(w.shared.lock().store.conn(), id_auth).unwrap().unwrap().state, EffectState::Authorized);
    assert_eq!(effects::get(w.shared.lock().store.conn(), id_unk).unwrap().unwrap().state, EffectState::Unknown);
    assert!(p.alerts().iter().any(|a| a.text == "gh is set to route requests through a socket"));

    // 3. N2: check_gh_socket fails closed on ANY non-zero exit (even if stderr says "key not found").
    let failing_gh = w.gh_dir.join("fail-config-gh.sh");
    std::fs::write(&failing_gh, "#!/bin/sh\necho 'key not found' >&2\nexit 1\n").unwrap();
    std::fs::set_permissions(&failing_gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let fail_cred = GhCredential { gh_override: Some(failing_gh), gh_config_dir: Some(pub_gh), owner_gh_dir: Some(owner_gh), extra_env: Vec::new() };
    assert!(fail_cred.check_gh_socket().await.is_err(), "N2: non-zero exit from gh config get must fail closed");
    assert!(fail_cred.api("GET", "user", None).await.is_err(), "N2: api call must fail closed when socket check exits non-zero");
}

// ---- Regression test (r5-S1, probe5_a): inside one boot, restore-window membership AND
// the 60 s gap between the two Absent reads both use the monotonic clock, so a forward
// wall-clock step cannot drop a re-proposed row out of the restore window or collapse the 60 s gap.
#[tokio::test]
async fn r5_s1_monotonic_restore_window_and_60s_gap_defeat_wall_steps() {
    use std::sync::atomic::AtomicU64;

    struct StepClock {
        wall_ms: AtomicU64,
        mono_ms: AtomicU64,
    }
    impl StepClock {
        fn at(start: &str) -> Arc<Self> {
            let ms = (crate::time::parse(start).unwrap().unix_timestamp_nanos() / 1_000_000) as u64;
            Arc::new(Self { wall_ms: AtomicU64::new(ms), mono_ms: AtomicU64::new(0) })
        }
        fn both(&self, d: u64) {
            self.wall_ms.fetch_add(d, Ordering::SeqCst);
            self.mono_ms.fetch_add(d, Ordering::SeqCst);
        }
        fn wall_only(&self, d: u64) {
            self.wall_ms.fetch_add(d, Ordering::SeqCst);
        }
    }
    impl crate::clock::Clock for StepClock {
        fn mono_ms(&self) -> u64 {
            self.mono_ms.load(Ordering::SeqCst)
        }
        fn wall(&self) -> String {
            crate::time::from_unix_ms(self.wall_ms.load(Ordering::SeqCst) as i64).unwrap()
        }
    }

    let start = "2026-12-13T12:00:00.000Z";
    let start_s = crate::time::parse(start).unwrap().unix_timestamp() as f64;
    let w = TestWorld::new("r5-s1", start);
    let c = StepClock::at(start);
    w.shared.lock().clock = c.clone();
    std::fs::write(
        w.gh_dir.join("prs.json"),
        json!([{ "number": 61, "repo": "acme/api", "state": "open",
            "head": {"ref": "feat", "sha": "2222222222222222222222222222222222222222"}, "base": {"ref": "main"}, "url": "u" }])
        .to_string(),
    )
    .unwrap();

    // 1. probe5_a: E13 restore, then wall jumps +4 min (mono unchanged), then row re-proposed 10 s later.
    let _p1 = w.boot_publisher(Some(Arc::new(AtomicBool::new(false))), Some(Arc::new(Registry::new()))).await;
    c.both(600_000);
    let op = "build:D-40:a1:answers:v1";
    let true_now = || start_s + c.mono_ms() as f64 / 1000.0;
    std::fs::write(w.gh_dir.join("now"), format!("{}", true_now())).unwrap();
    std::fs::write(
        w.gh_dir.join("issue_comments.json"),
        json!([{ "repo": "acme/api", "number": 61, "id": 606, "body": format!("Answers.\n\n{}", effect_marker(op)),
            "user": {"login": "you"}, "html_url": "x", "created_ts": true_now() - 30.0 }])
        .to_string(),
    )
    .unwrap();
    std::fs::write(w.gh_dir.join("list-lag-s"), "150").unwrap();
    w.shared.lock().store.meta_set(cs::META_AUTHORITY, "2").unwrap();
    let p = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new()))).await;

    c.wall_only(240_000); // forward wall-clock step of +4 min (mono unchanged!)
    c.both(10_000);
    let id = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: op.into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 61, body: format!("Answers.\n\n{}", effect_marker(op)) },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, policy_basis("auto"), None, &at)?;
            Ok(id)
        })
        .unwrap()
        .0
    };
    std::fs::write(w.gh_dir.join("now"), format!("{}", true_now())).unwrap();
    p.tick().await.unwrap();
    assert_eq!(w.writes_of("comment"), 0, "wall step must not drop re-proposed row out of monotonic restore window");

    // 2. Monotonic 60 s gap floor between two Absent reads inside one boot:
    //    Advance both clocks by 110 s (total mono 120 s since restore, comment lag increased to 600 s so still Absent).
    std::fs::write(w.gh_dir.join("list-lag-s"), "600").unwrap();
    c.both(110_000);
    std::fs::write(w.gh_dir.join("now"), format!("{}", true_now())).unwrap();
    p.tick().await.unwrap();
    let r1 = effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();
    assert!(r1.absent_at.is_some(), "first Absent should be recorded at mono +120 s");
    assert_eq!(w.writes_of("comment"), 0);

    // Jump wall clock forward by +2 min WITHOUT advancing monotonic clock: must NOT collapse the 60 s gap!
    c.wall_only(120_000);
    std::fs::write(w.gh_dir.join("now"), format!("{}", true_now())).unwrap();
    p.tick().await.unwrap();
    assert_eq!(w.writes_of("comment"), 0, "wall step must not shorten monotonic 60 s gap between two Absent reads");

    // Advance monotonic clock by 60 s (with lag cleared so second read finds it -> E5c Confirmed, 0 writes).
    std::fs::remove_file(w.gh_dir.join("list-lag-s")).unwrap();
    c.both(60_000);
    std::fs::write(w.gh_dir.join("now"), format!("{}", true_now())).unwrap();
    p.tick().await.unwrap();
    assert_eq!(effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap().state, EffectState::Confirmed);
    assert_eq!(w.writes_of("comment"), 0);
}

// ---- Regression test (r5-S2, probe5_b & r5-N1):
// 1. Pre-publisher backup with exec.authority > 1 and NO live rows still triggers E13 and
//    sets exec.publisher_restored_at so a re-proposed row cannot duplicate on one lagging read.
// 2. A row whose created_at is after exec.authority_at is not marked `restored` by E13 (N1).
#[tokio::test]
async fn r5_s2_and_n1_pre_publisher_backup_without_live_rows_and_post_bump_row() {
    let w = TestWorld::new("r5-s2", "2026-12-13T12:00:00.000Z");
    std::fs::write(
        w.gh_dir.join("prs.json"),
        json!([{ "number": 61, "repo": "acme/api", "state": "open",
            "head": {"ref": "feat", "sha": "2222222222222222222222222222222222222222"}, "base": {"ref": "main"}, "url": "u" }])
        .to_string(),
    )
    .unwrap();
    w.clock.advance(600_000);
    let op = "build:D-40:a1:answers:v1";
    w.sync_fake_gh_now();
    let now_s = std::fs::read_to_string(w.gh_dir.join("now")).unwrap().trim().parse::<f64>().unwrap();
    std::fs::write(
        w.gh_dir.join("issue_comments.json"),
        json!([{ "repo": "acme/api", "number": 61, "id": 606, "body": format!("Answers.\n\n{}", effect_marker(op)),
            "user": {"login": "you"}, "html_url": "x", "created_ts": now_s - 30.0 }])
        .to_string(),
    )
    .unwrap();
    std::fs::write(w.gh_dir.join("list-lag-s"), "150").unwrap();

    // Pre-publisher backup: exec.publisher_authority is None, ZERO live rows, exec.authority = 2.
    assert!(w.shared.lock().store.meta_get(META_PUBLISHER_AUTHORITY).unwrap().is_none());
    w.shared.lock().store.meta_set(cs::META_AUTHORITY, "2").unwrap();
    let p = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new()))).await;
    assert!(w.shared.lock().store.meta_get(META_PUBLISHER_RESTORED_AT).unwrap().is_some(), "authority > 1 with missing publisher_authority must set restored_at");

    w.clock.advance(10_000);
    let id = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: op.into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 61, body: format!("Answers.\n\n{}", effect_marker(op)) },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, policy_basis("auto"), None, &at)?;
            Ok(id)
        })
        .unwrap()
        .0
    };
    w.sync_fake_gh_now();
    p.tick().await.unwrap();
    assert_eq!(w.writes_of("comment"), 0, "probe5_b: re-proposed row must not duplicate on lagging read");
    assert_eq!(effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap().state, EffectState::Authorized);

    // N1: a row created after rotation (`rowid > exec.authority_effects_hwm`) is NOT marked `restored` by E13 on boot.
    let w2 = TestWorld::new("r5-n1", "2026-12-13T12:00:00.000Z");
    cs::rotate_meta(w2.shared.lock().store.conn()).unwrap();
    w2.clock.advance(5_000);
    let op_fresh = "build:D-40:a1:fresh:v1";
    let fresh_id = {
        let mut core = w2.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: op_fresh.into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 61, body: format!("Fresh.\n\n{}", effect_marker(op_fresh)) },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, policy_basis("auto"), None, &at)?;
            Ok(id)
        })
        .unwrap()
        .0
    };
    let _p2 = w2.boot_publisher(Some(Arc::new(AtomicBool::new(false))), Some(Arc::new(Registry::new()))).await;
    let fresh_row = effects::get(w2.shared.lock().store.conn(), fresh_id).unwrap().unwrap();
    assert_eq!(fresh_row.state, EffectState::Authorized, "N1: row created after exec.authority_at must stay Authorized (not restored)");
    assert_ne!(fresh_row.reason, Some(ReasonCode::Restored));
}

// ---- Regression test (r1-N1): failed Publisher::boot retries with backoff instead of
// dying forever, surfaces an attention item while it cannot boot, and holds N1 across
// runtime execution.control changes.
#[tokio::test]
async fn r1_n1_failed_boot_retries_instead_of_dying() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-r1-n1-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let settings_file = dir.0.join("settings.json");
    std::fs::write(&settings_file, "{}").unwrap();
    let _env = crate::settings::EnvGuard::set(&[("WH_STATE", Some(dir.0.as_path())), ("WH_SETTINGS", Some(settings_file.as_path())), ("WH_LOOP_STEP_MS", Some(Path::new("50")))]);

    let shared = Shared::new(crate::hub::test_core());
    // Cause initial Publisher::boot to fail with a corrupt exec.control_id.
    let saved_cid: String = {
        let core = shared.lock();
        let cid = core.store.meta_get(cs::META_CONTROL).unwrap().unwrap_or_else(|| cs::new_id().hex());
        core.store.conn().execute("INSERT INTO meta (k, v) VALUES (?1, 'bad') ON CONFLICT (k) DO UPDATE SET v = 'bad'", [cs::META_CONTROL]).unwrap();
        cid
    };

    let handle = tokio::spawn(run(shared.clone()));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(!handle.is_finished(), "publisher::run must retry failed boot with backoff instead of dying");

    // Restore exec.control_id and verify the retrying loop boots and commits generation 1.
    {
        let mut core = shared.lock();
        core.store.meta_set(cs::META_CONTROL, &saved_cid).unwrap();
        core.store.meta_set(cs::META_AUTHORITY, "1").unwrap();
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let pub_gen = shared.lock().store.meta_get(META_PUBLISHER_GEN).unwrap();
        if pub_gen.as_deref() == Some("1") {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "publisher::run never retried and booted after failure");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    handle.abort();
}

// ---- Regression test (r1-N1): boot failure raises AlertKind::BootFailed (surfaced in
// attention and doctor) and clears on retry success; runtime execution.control changes
// hold N1 so controllers cannot propose until Publisher::boot finishes.
#[tokio::test]
async fn r1_n1_boot_failure_raises_attention_and_runtime_control_switch_holds_n1() {
    use std::sync::atomic::AtomicUsize;

    let _lock = crate::settings::ENV_LOCK.lock().await;
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-r1-n1-rt-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let settings_file = dir.0.join("settings.json");
    std::fs::write(&settings_file, "{}").unwrap();
    let _env = crate::settings::EnvGuard::set(&[("WH_STATE", Some(dir.0.as_path())), ("WH_SETTINGS", Some(settings_file.as_path()))]);

    // Part 1: boot fails twice -> raises BootFailed attention & doctor check -> succeeds on 3rd try and clears.
    let shared1 = Shared::new(crate::hub::test_core());
    let cid1 = {
        let mut core = shared1.lock();
        let id = ControlId(cs::new_id());
        core.store.meta_set(cs::META_CONTROL, &id.hex()).unwrap();
        core.store.meta_set(cs::META_AUTHORITY, "1").unwrap();
        id
    };
    let tries = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Notify::new());
    let tries_c = tries.clone();
    let gate_c = gate.clone();
    let s1 = shared1.clone();
    let dir1 = dir.0.clone();
    let h1 = tokio::spawn(run_with(shared1.clone(), Duration::from_millis(20), Duration::from_millis(15), Duration::from_millis(30), move || {
        let tries = tries_c.clone();
        let gate = gate_c.clone();
        let s = s1.clone();
        let d = dir1.clone();
        async move {
            let n = tries.fetch_add(1, Ordering::SeqCst);
            if n < 2 {
                anyhow::bail!("transient boot failure #{n}");
            }
            gate.notified().await;
            Publisher::boot_with(s, Arc::new(GhCredential::new()), Some(d), Some(Arc::new(AtomicBool::new(false))), Some(Arc::new(Registry::new()))).await
        }
    }));

    // Wait until at least 2 boot failures have occurred and assert BootFailed alert is active.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tries.load(Ordering::SeqCst) < 2 {
        assert!(tokio::time::Instant::now() < deadline, "publisher did not retry boot");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(attention_for(cid1).iter().any(|a| a.kind == AlertKind::BootFailed), "expected BootFailed alert while failing: {:?}", attention_for(cid1));
    let attn = {
        let c = shared1.lock();
        let states = c.store.states().unwrap();
        crate::evidence::attention(&c, &states)
    };
    assert!(attn.iter().any(|i| i["kind"] == "effect" && i["alert"] == "boot_failed"), "expected boot_failed in attention: {attn:?}");
    let doc = crate::control::health::all(&shared1).unwrap();
    assert!(doc.iter().any(|ch| ch.check == "effects" && ch.text.contains("failed to boot")), "expected boot failure in doctor: {doc:?}");

    // Release 3rd attempt -> boot succeeds and BootFailed alert clears.
    gate.notify_one();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !is_booted(cid1) {
        assert!(tokio::time::Instant::now() < deadline, "publisher never completed 3rd boot");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!attention_for(cid1).iter().any(|a| a.kind == AlertKind::BootFailed), "BootFailed alert must clear on boot");
    h1.abort();

    // Part 2: runtime execution.control change (linked -> control plane) holds N1 until Publisher::boot completes.
    std::fs::write(&settings_file, r#"{"execution":{"control":"https://studio.ts.net"}}"#).unwrap();
    let shared2 = Shared::new(crate::hub::test_core());
    let (cid2, docket) = {
        let mut core = shared2.lock();
        let id = ControlId(cs::new_id());
        core.store.meta_set(cs::META_CONTROL, &id.hex()).unwrap();
        core.store.meta_set(cs::META_AUTHORITY, "1").unwrap();
        let d = core.open(&Who::Owner, "Runtime switch", json!({})).unwrap();
        (id, d)
    };
    require_boot(&shared2);
    // While linked (`execution.control` set), wait_for_boot_if_control returns immediately (in-flight work keeps going).
    tokio::time::timeout(Duration::from_millis(200), wait_for_boot_if_control(&shared2)).await.expect("linked hub must not block controllers");

    let boot_started = Arc::new(tokio::sync::Notify::new());
    let allow_boot = Arc::new(tokio::sync::Notify::new());
    let bs = boot_started.clone();
    let ab = allow_boot.clone();
    let s2 = shared2.clone();
    let dir2 = dir.0.clone();
    let h2 = tokio::spawn(run_with(shared2.clone(), Duration::from_millis(20), Duration::from_millis(15), Duration::from_millis(30), move || {
        let bs = bs.clone();
        let ab = ab.clone();
        let s = s2.clone();
        let d = dir2.clone();
        async move {
            bs.notify_one();
            ab.notified().await;
            Publisher::boot_with(s, Arc::new(GhCredential::new()), Some(d), Some(Arc::new(AtomicBool::new(false))), Some(Arc::new(Registry::new()))).await
        }
    }));

    // Runtime switch: unset execution.control so this hub becomes its own control plane.
    std::fs::write(&settings_file, "{}").unwrap();
    effects::wake_publisher();
    tokio::time::timeout(Duration::from_secs(2), boot_started.notified()).await.expect("publisher must start booting on runtime switch");

    // Before Publisher::boot finishes, proposing an effect MUST be refused (N1) and may_intake MUST be false.
    let op = format!("build:{docket}:rt:v1");
    let prop = Proposal {
        op_key: op.clone(),
        controller: "build",
        docket: docket.clone(),
        run: None,
        repo: "acme/api".into(),
        target: "acme/api#1".into(),
        payload: Payload::IssueComment { repo: "acme/api".into(), number: 1, body: format!("Hi\n\n{}", effect_marker(&op)) },
        parent: None,
    };
    let res = shared2.lock().commit(&[Who::Hub], |tx, s| propose_at(tx, s, &prop, "2026-12-16T12:00:00.000Z"));
    assert!(res.is_err(), "controllers must not propose before publisher finishes booting after runtime control switch");
    assert!(!is_booted(cid2));

    // Allow Publisher::boot to finish -> authority committed, propose succeeds, and row is not restored.
    allow_boot.notify_one();
    tokio::time::timeout(Duration::from_secs(2), wait_for_boot_if_control(&shared2)).await.expect("wait_for_boot_if_control must wake once booted");
    assert!(is_booted(cid2));
    let eid = shared2.lock().commit(&[Who::Hub], |tx, s| propose_at(tx, s, &prop, "2026-12-16T12:00:01.000Z")).unwrap().0;
    let row = effects::get(shared2.lock().store.conn(), eid).unwrap().unwrap();
    assert_eq!(row.state, EffectState::Proposed);
    assert_eq!(shared2.lock().store.meta_get(META_PUBLISHER_RESTORED_AT).unwrap(), None);
    h2.abort();
}

// ---- Regression test (r1-N6): update_next_at_fenced raises `revision` (and emits a
// change-feed row) when it writes `detail`, while leaving `revision` unchanged when
// `detail` is None.
#[tokio::test]
async fn r1_n6_update_next_at_raises_revision_when_writing_detail() {
    let w = TestWorld::new("r1-n6", "2026-12-16T12:00:00.000Z");
    let p = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), Some(Arc::new(Registry::new()))).await;
    let op = "build:D-40:n6:v1";
    let eid = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: op.into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 61, body: format!("Hi\n\n{}", effect_marker(op)) },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, id, policy_basis("auto"), None, &at)?;
            Ok(id)
        })
        .unwrap()
        .0
    };

    let row0 = effects::get(w.shared.lock().store.conn(), eid).unwrap().unwrap();
    let stamp0 = RowStamp::of(&row0);
    assert_eq!(row0.revision, 2);

    // Updating only next_at (detail = None) leaves revision untouched.
    assert!(p.update_next_at_fenced(&stamp0, "2026-12-16T12:01:00.000Z", None, "2026-12-16T12:00:01.000Z").unwrap());
    let row1 = effects::get(w.shared.lock().store.conn(), eid).unwrap().unwrap();
    assert_eq!(row1.revision, 2, "detail = None must not churn revision");

    let seq_before: i64 = w.shared.lock().store.conn().query_row("SELECT COALESCE(MAX(seq), 0) FROM exec_changes", [], |r| r.get(0)).unwrap();

    // Writing detail MUST raise revision by 1 and trigger an exec_changes row for the effect.
    assert!(p.update_next_at_fenced(&RowStamp::of(&row1), "2026-12-16T12:02:00.000Z", Some("gh is set to route requests through a socket"), "2026-12-16T12:00:02.000Z").unwrap());
    let row2 = effects::get(w.shared.lock().store.conn(), eid).unwrap().unwrap();
    assert_eq!(row2.revision, 3, "writing detail must raise revision");
    assert_eq!(row2.detail.as_deref(), Some("gh is set to route requests through a socket"));
    let seq_after: i64 =
        w.shared.lock().store.conn().query_row("SELECT COALESCE(MAX(seq), 0) FROM exec_changes WHERE subject = ?1", [format!("effect:{}", eid.hex())], |r| r.get(0)).unwrap();
    assert!(seq_after > seq_before, "raising revision on detail write must emit a change-feed row");
}

#[tokio::test]
#[should_panic(expected = "real gh")]
async fn publisher_run_gh_panics_on_non_standin_gh_in_tests() {
    let cred = GhCredential { gh_override: Some(PathBuf::from("/usr/bin/gh")), gh_config_dir: None, owner_gh_dir: None, extra_env: Vec::new() };
    let _ = cred.run_gh_raw(&["--version"], None).await;
}

#[tokio::test]
#[should_panic(expected = "without a gh_override test stand-in")]
async fn publisher_run_gh_panics_without_override_in_tests() {
    let cred = GhCredential { gh_override: None, gh_config_dir: None, owner_gh_dir: None, extra_env: Vec::new() };
    let _ = cred.run_gh_raw(&["--version"], None).await;
}

/// After an E13 restore, a `ReviewersRequest` child whose PR comes from its
/// parent (`PrRef::Parent`) must not be looked up or backed off while its parent
/// is still `Unknown`. As soon as its parent confirms, the child must become
/// eligible and settle without waiting for an earlier backoff or manual lookup.
#[tokio::test]
async fn unknown_parent_ref_child_waits_without_backoff_and_confirms_on_parent_confirm() {
    let w = TestWorld::new("m4q-children-next-at", "2026-12-13T11:30:00.000Z");
    let body_digest = Digest::of(b"PR body");
    w.shared.lock().store.put_blob(body_digest.hex(), b"PR body", &w.clock.wall()).unwrap();
    let _p0 = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), None).await;

    let (push_id, pr_id, rev_id) = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let push_id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: format!("build:D-40:open:push:wh/D-40:{}:v1", w.tip_sha),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api refs/heads/wh/D-40".into(),
                    payload: Payload::Push {
                        repo: "acme/api".into(),
                        branch: "wh/D-40".into(),
                        new: w.tip_sha.clone(),
                        bundle: w.bundle_digest.clone(),
                        lease: None,
                        rewrite: false,
                    },
                    parent: None,
                },
                &at,
            )?;
            let pr_id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-40:open:pr:wh/D-40:v1".into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api (wh/D-40)".into(),
                    payload: Payload::PrCreate {
                        repo: "acme/api".into(),
                        base: "main".into(),
                        branch: "wh/D-40".into(),
                        head: w.tip_sha.clone(),
                        title: "fix".into(),
                        body: body_digest.clone(),
                        draft: false,
                    },
                    parent: Some(push_id),
                },
                &at,
            )?;
            let rev_id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-40:open:rerequest:v1".into(),
                    controller: "build",
                    docket: "D-40".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: String::new(),
                    payload: Payload::ReviewersRequest {
                        repo: "acme/api".into(),
                        pr: PrRef::Parent(ParentRef { from_parent: ParentField::PrNumber }),
                        reviewers: vec!["dana".into()],
                    },
                    parent: Some(pr_id),
                },
                &at,
            )?;
            authorize_checked(tx, s, push_id, approval("approved"), None, &at)?;
            Ok((push_id, pr_id, rev_id))
        })
        .unwrap()
        .0
    };

    // The push and PR landed on GitHub after the backup.
    let pc = w.pub_clone();
    let lref = push::prepare_bundle_ref(&pc, "acme/api", push_id, &w.bundle_bytes, &w.bundle_digest, &w.tip_sha, None, false, &w.cred.git_env()).await.unwrap();
    w.cred.git_push(&pc, "acme/api", "wh/D-40", &lref, None).await.unwrap();
    std::fs::write(
        w.gh_dir.join("prs.json"),
        json!([{ "number": 88, "repo": "acme/api", "state": "open", "head": {"ref": "wh/D-40", "sha": w.tip_sha.as_str()}, "base": {"ref": "main"}, "url": "https://github.com/acme/api/pull/88" }]).to_string(),
    )
    .unwrap();

    // Restore: authority 1 -> 2; boot runs E13.
    w.shared.lock().store.meta_set(cs::META_AUTHORITY, "2").unwrap();
    let p = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), None).await;
    let get = |id| effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();
    assert_eq!(get(rev_id).state, EffectState::Unknown, "E13 must move the child to Unknown");

    // t=0 and t=60s: parent is still Unknown, so child must not back off or record failed lookups.
    p.tick().await.unwrap();
    assert_eq!(get(rev_id).next_at, None, "child must not set next_at while parent is unconfirmed");
    assert!(effects::recent_lookups(rev_id).is_empty(), "child must not record failed lookups while parent is unconfirmed");
    w.clock.advance(60_000);
    w.sync_fake_gh_now();
    p.tick().await.unwrap();
    assert_eq!(get(rev_id).next_at, None, "child must still have no next_at at t=60s");
    assert!(effects::recent_lookups(rev_id).is_empty(), "child must still have zero failed lookups at t=60s");

    // t=120s: parents confirm via E9, resolve_children fills target, and child settles immediately.
    w.clock.advance(60_000);
    w.sync_fake_gh_now();
    p.tick().await.unwrap();
    p.tick().await.unwrap();
    let pr = get(pr_id);
    let child = get(rev_id);
    assert_eq!(pr.state, EffectState::Confirmed);
    assert_eq!(child.target, "acme/api#88");
    assert_eq!(child.state, EffectState::Confirmed, "child must confirm right after its parent confirms");
}

/// Round 3 item 1 (§25.5): when a parent effect ends Failed, Denied, or
/// Invalidated after an E13 restore, its Unknown `ReviewersRequest { pr: PrRef::Parent }`
/// child must also be invalidated (`parent_failed`) — both on owner resolve and
/// via `cascade_orphaned_children` — while an Unknown `PrRef::Number` child is left alone.
#[tokio::test]
async fn unknown_parent_ref_child_is_invalidated_when_parent_resolves_failed() {
    let w = TestWorld::new("m4q-r3-cascade-unknown", "2026-12-13T11:30:00.000Z");
    let body_digest = Digest::of(b"PR body");
    w.shared.lock().store.put_blob(body_digest.hex(), b"PR body", &w.clock.wall()).unwrap();
    let _p0 = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), None).await;

    let (push_id, pr_id, rev_parent_id, rev_num_id) = {
        let mut core = w.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let push_id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: format!("build:D-41:open:push:wh/D-41:{}:v1", w.tip_sha),
                    controller: "build",
                    docket: "D-41".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api refs/heads/wh/D-41".into(),
                    payload: Payload::Push {
                        repo: "acme/api".into(),
                        branch: "wh/D-41".into(),
                        new: w.tip_sha.clone(),
                        bundle: w.bundle_digest.clone(),
                        lease: None,
                        rewrite: false,
                    },
                    parent: None,
                },
                &at,
            )?;
            let pr_id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-41:open:pr:wh/D-41:v1".into(),
                    controller: "build",
                    docket: "D-41".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api (wh/D-41)".into(),
                    payload: Payload::PrCreate {
                        repo: "acme/api".into(),
                        base: "main".into(),
                        branch: "wh/D-41".into(),
                        head: w.tip_sha.clone(),
                        title: "fix".into(),
                        body: body_digest.clone(),
                        draft: false,
                    },
                    parent: Some(push_id),
                },
                &at,
            )?;
            let rev_parent_id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-41:open:rerequest:v1".into(),
                    controller: "build",
                    docket: "D-41".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: String::new(),
                    payload: Payload::ReviewersRequest {
                        repo: "acme/api".into(),
                        pr: PrRef::Parent(ParentRef { from_parent: ParentField::PrNumber }),
                        reviewers: vec!["dana".into()],
                    },
                    parent: Some(pr_id),
                },
                &at,
            )?;
            let rev_num_id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-41:open:rerequest-num:v1".into(),
                    controller: "build",
                    docket: "D-41".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#99".into(),
                    payload: Payload::ReviewersRequest { repo: "acme/api".into(), pr: PrRef::Number(99), reviewers: vec!["dana".into()] },
                    parent: Some(pr_id),
                },
                &at,
            )?;
            authorize_checked(tx, s, push_id, approval("approved"), None, &at)?;
            Ok((push_id, pr_id, rev_parent_id, rev_num_id))
        })
        .unwrap()
        .0
    };
    let _ = push_id;

    // Restore: authority 1 -> 2; boot runs E13, moving the chain to Unknown.
    w.shared.lock().store.meta_set(cs::META_AUTHORITY, "2").unwrap();
    let p = w.boot_publisher(Some(Arc::new(AtomicBool::new(true))), None).await;
    let get = |id| effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();
    assert_eq!(get(pr_id).state, EffectState::Unknown);
    assert_eq!(get(rev_parent_id).state, EffectState::Unknown);
    assert_eq!(get(rev_num_id).state, EffectState::Unknown);

    // Owner resolves pr_create as Failed: its Unknown PrRef::Parent child must
    // immediately become Invalidated(parent_failed), while PrRef::Number stays Unknown.
    let pr_rev = get(pr_id).revision;
    effects::apply_owner_command(
        &w.shared,
        pr_id,
        &effects::EffectCommand {
            command_id: crate::execution::ids::CommandId(cs::new_id()),
            action: "resolve".into(),
            expected_revision: pr_rev,
            reason: Some("abandoned".into()),
            resolve_as: Some(effects::ResolveAs::Failed),
            receipt: None,
            block: None,
        },
    )
    .unwrap();

    let parent_child = get(rev_parent_id);
    assert_eq!(parent_child.state, EffectState::Invalidated, "Unknown PrRef::Parent child must be invalidated when parent resolves failed");
    assert_eq!(parent_child.reason, Some(ReasonCode::ParentFailed));
    assert_eq!(get(rev_num_id).state, EffectState::Unknown, "Unknown PrRef::Number child must not be invalidated by parent failure");

    // Also verify publisher's `cascade_orphaned_children` sweeps an already-orphaned
    // Unknown PrRef::Parent child on tick().
    {
        let core = w.shared.lock();
        core.store.conn().execute("UPDATE exec_effects SET state = 'unknown', reason = 'restored', settled_at = NULL WHERE effect_id = ?1", [rev_parent_id.hex()]).unwrap();
    }
    assert_eq!(get(rev_parent_id).state, EffectState::Unknown);
    p.tick().await.unwrap();
    let swept = get(rev_parent_id);
    assert_eq!(swept.state, EffectState::Invalidated, "cascade_orphaned_children must invalidate orphaned Unknown PrRef::Parent child");
    assert_eq!(swept.reason, Some(ReasonCode::ParentFailed));
}

// ---- Regression test (M5-P r2, finding 8): E13 boot sweep uses the
// exec_effects rowid high-water mark recorded at rotation, never wall-clock
// comparison against exec.authority_at.
#[tokio::test]
async fn e13_restore_sweeps_pre_backup_rows_whose_created_at_exceeds_restore_clock() {
    let w = TestWorld::new("e13-hwm", "2099-06-01T12:00:00.000Z");
    let (pre_auth_id, pre_prop_id) = {
        let mut core = w.shared.lock();
        let at = core.clock.wall(); // 2099-06-01, far ahead of host wall clock
        core.commit(&[Who::Hub], |tx, s| {
            let a = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-50:a1:pre-auth:v1".into(),
                    controller: "build",
                    docket: "D-50".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#50".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 50, body: format!("Pre-auth.\n\n{}", effect_marker("build:D-50:a1:pre-auth:v1")) },
                    parent: None,
                },
                &at,
            )?;
            authorize_checked(tx, s, a, policy_basis("auto"), None, &at)?;
            let p = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-50:a1:pre-prop:v1".into(),
                    controller: "build",
                    docket: "D-50".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#50".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 50, body: format!("Pre-prop.\n\n{}", effect_marker("build:D-50:a1:pre-prop:v1")) },
                    parent: None,
                },
                &at,
            )?;
            tx.conn().execute("UPDATE exec_effects SET absent_at = ?2 WHERE effect_id = ?1", params![p.hex(), at])?;
            Ok((a, p))
        })
        .unwrap()
        .0
    };

    // Rotate authority via the real rotation path (`cs::rotate_meta`), which
    // stamps `exec.authority_at` using host wall time (earlier than 2099-06-01).
    {
        let core = w.shared.lock();
        cs::rotate_meta(core.store.conn()).unwrap();
    }

    // Propose a fresh Authorized row AND a fresh Proposed row AFTER rotation
    // (both with an earlier timestamp) to verify r5-N1 holds by rowid without
    // comparing timestamps for both the Authorized move and Proposed reset paths.
    let (post_id, post_prop_id) = {
        let mut core = w.shared.lock();
        let earlier = "2020-01-01T00:00:00.000Z";
        core.commit(&[Who::Hub], |tx, s| {
            let id = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-50:a1:post-auth:v1".into(),
                    controller: "build",
                    docket: "D-50".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#50".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 50, body: format!("Post-auth.\n\n{}", effect_marker("build:D-50:a1:post-auth:v1")) },
                    parent: None,
                },
                earlier,
            )?;
            authorize_checked(tx, s, id, policy_basis("auto"), None, earlier)?;
            let pp = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "build:D-50:a1:post-prop:v1".into(),
                    controller: "build",
                    docket: "D-50".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#50".into(),
                    payload: Payload::IssueComment { repo: "acme/api".into(), number: 50, body: format!("Post-prop.\n\n{}", effect_marker("build:D-50:a1:post-prop:v1")) },
                    parent: None,
                },
                earlier,
            )?;
            tx.conn().execute("UPDATE exec_effects SET absent_at = ?2 WHERE effect_id = ?1", params![pp.hex(), earlier])?;
            Ok((id, pp))
        })
        .unwrap()
        .0
    };

    let _p = w.boot_publisher(Some(Arc::new(AtomicBool::new(false))), Some(Arc::new(Registry::new()))).await;
    let get = |id| effects::get(w.shared.lock().store.conn(), id).unwrap().unwrap();

    let pre_auth = get(pre_auth_id);
    assert_eq!(pre_auth.state, EffectState::Unknown, "pre-restore Authorized row with created_at > host clock must move to Unknown");
    assert_eq!(pre_auth.reason, Some(ReasonCode::Restored));

    let pre_prop = get(pre_prop_id);
    assert_eq!(pre_prop.state, EffectState::Proposed);
    assert!(pre_prop.absent_at.is_none(), "pre-restore Proposed row must clear old absent_at");

    let post = get(post_id);
    assert_eq!(post.state, EffectState::Authorized, "post-restore row (rowid > hwm) must stay Authorized regardless of created_at");
    assert_ne!(post.reason, Some(ReasonCode::Restored));

    let post_prop = get(post_prop_id);
    assert_eq!(post_prop.state, EffectState::Proposed);
    assert_eq!(post_prop.absent_at.as_deref(), Some("2020-01-01T00:00:00.000Z"), "post-restore Proposed row (rowid > hwm) must keep its absent_at");
}
