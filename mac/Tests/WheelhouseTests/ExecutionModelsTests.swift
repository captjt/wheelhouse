import Foundation
import Testing
@testable import Wheelhouse

// Typed Swift models decoding tests/fixtures/execution/v1/ (api/, wire/, m3/)
// and matching the CLI's and web's words (docs/fleet-v2.md §24.3, §29 M3-H).

private func fixtureRoot() -> URL {
    URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent()
        .appendingPathComponent("../../../tests/fixtures/execution/v1")
        .standardized
}

private func loadFixtureObject(_ relative: String) throws -> [String: Any] {
    let url = fixtureRoot().appendingPathComponent(relative)
    let data = try Data(contentsOf: url)
    let obj = try JSONSerialization.jsonObject(with: data)
    return try #require(obj as? [String: Any], "expected JSON object in \(relative)")
}

private func decode<T: Decodable>(_ type: T.Type, from any: Any?) throws -> T {
    let value = try #require(any, "missing JSON value for \(T.self)")
    let data = try JSONSerialization.data(withJSONObject: value)
    return try JSONDecoder().decode(T.self, from: data)
}

@Test func decodesApiFixtures() throws {
    // api/success.json: accepted RunState from body_bytes + bindings
    let success = try loadFixtureObject("api/success.json")
    let successBytes = try #require((success["response"] as? [String: Any])?["body_bytes"] as? String)
    struct AcceptedEnvelope: Decodable { let run: RunState }
    let accepted = try JSONDecoder().decode(AcceptedEnvelope.self, from: Data(successBytes.utf8))
    #expect(accepted.run.alias == "D-57/r1")
    #expect(accepted.run.status == .queued)
    #expect(accepted.run.priority == .interactive)
    #expect(accepted.run.project == "folder:/Users/you/git/api")
    let bindings = try decode([RunBinding].self, from: (success["then"] as? [String: Any])?["exec_bindings_final"])
    #expect(bindings.count == 1)
    #expect(bindings[0].state == .live)
    #expect(bindings[0].block == "block:91")

    // api/queued.json: queued run with queue reason
    let queued = try loadFixtureObject("api/queued.json")
    let queuedRun = try decode(RunState.self, from: ((queued["response"] as? [String: Any])?["body"] as? [String: Any])?["run"])
    #expect(queuedRun.status == .queued)
    #expect(queuedRun.queue?.code == "pinned_worker_offline")
    #expect(queuedRun.queueWords == "Waiting · pinned to mbp, which hasn't reported for 2 min")

    // api/stalled.json: AttemptState, quarantined RunState, FleetAttentionItem, AttemptEnd
    let stalled = try loadFixtureObject("api/stalled.json")
    let stalledAttempt = try decode(AttemptState.self, from: (stalled["given"] as? [String: Any])?["attempt"])
    #expect(stalledAttempt.phase == .unknown)
    #expect(stalledAttempt.priorPhase == .running)
    #expect(stalledAttempt.whyWords == "coverage failed (was running)")
    #expect(stalledAttempt.seenWords == "unknown: coverage failed")
    #expect(stalledAttempt.seenNote == nil)

    let steps = try #require(stalled["steps"] as? [[String: Any]])
    let step1 = steps[1]
    let quarantinedRun = try decode(RunState.self, from: step1["run"])
    #expect(quarantinedRun.status == .uncertain)
    #expect(quarantinedRun.currentAttempt?.phase == .quarantined)
    #expect(quarantinedRun.tone == .error)
    #expect(quarantinedRun.uncertainNow)

    let attention = try decode(FleetAttentionItem.self, from: step1["attention"])
    #expect(attention.docket == "D-61")
    #expect(attention.kind == "quarantined")
    #expect(attention.targetRunId == "6f8a0c2e4a6c8e0a2c4e6a8c0e2a4c6f")
    #expect(attention.actions.count == 3)

    let markLostEnd = try decode(AttemptEnd.self, from: (stalled["mark_lost"] as? [String: Any])?["final_attempt_end"])
    #expect(markLostEnd.outcome == .lost)

    // api/canceled.json: canceled RunState with permitted: [] and AttemptEnd
    let canceled = try loadFixtureObject("api/canceled.json")
    let canceledRun = try decode(RunState.self, from: (((canceled["in_queue"] as? [String: Any])?["response"] as? [String: Any])?["body"] as? [String: Any])?["run"])
    #expect(canceledRun.status == .ended)
    #expect(canceledRun.outcome == .canceled)
    #expect(canceledRun.statusWord == "ended: canceled")
    #expect(canceledRun.permitted == [])
    let canceledEnd = try decode(AttemptEnd.self, from: (canceled["embedded_after_activation"] as? [String: Any])?["final_attempt_end"])
    #expect(canceledEnd.outcome == .canceled)

    // api/stale.json, api/denied.json, api/replayed.json: ApiErrorEnvelope
    let stale = try loadFixtureObject("api/stale.json")
    let staleErr = try decode(ApiErrorEnvelope.self, from: (stale["response"] as? [String: Any])?["body"])
    #expect(staleErr.error.code == "stale_revision")
    #expect(staleErr.error.revision == 5)
    #expect(staleErr.error.run == "7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c")

    let denied = try loadFixtureObject("api/denied.json")
    let deniedErr = try decode(ApiErrorEnvelope.self, from: (denied["response"] as? [String: Any])?["body"])
    #expect(deniedErr.error.code == "docket_held")
    #expect(deniedErr.error.docket == "D-42")

    let replayed = try loadFixtureObject("api/replayed.json")
    let conflictErr = try decode(ApiErrorEnvelope.self, from: (replayed["replay_other_intent"] as? [String: Any])?["body"])
    #expect(conflictErr.error.code == "request_conflict")

    // api/basic.json: AttemptState + RunBinding
    let basic = try loadFixtureObject("api/basic.json")
    let basicSteps = try #require(basic["steps"] as? [[String: Any]])
    let basicAttempt0 = try decode(AttemptState.self, from: basicSteps[0]["attempt"])
    #expect(basicAttempt0.alias == "D-60/r1.1")
    #expect(basicAttempt0.activation == .notRequired)
    let basicAttempt1 = try decode(AttemptState.self, from: basicSteps[1]["attempt"])
    #expect(basicAttempt1.phase == .unknown)
    #expect(basicAttempt1.whyWords == "create unknown (was starting)")
    let basicBinding = try decode(RunBinding.self, from: basicSteps[2]["binding"])
    #expect(basicBinding.state == .live)

    // api/pen-away.json: AttemptState in given.attempt
    let penAway = try loadFixtureObject("api/pen-away.json")
    let penAttempt = try decode(AttemptState.self, from: (penAway["given"] as? [String: Any])?["attempt"])
    #expect(penAttempt.alias == "D-62/r1.1")
    #expect(penAttempt.phase == .running)

    // api/not-admitted.json: AttemptState transitions including AttemptEnd
    let notAdmitted = try loadFixtureObject("api/not-admitted.json")
    let naSteps = try #require(notAdmitted["steps"] as? [[String: Any]])
    let naUnknown = try decode(AttemptState.self, from: naSteps[2]["attempt"])
    #expect(naUnknown.phase == .unknown)
    let naEnded = try decode(AttemptState.self, from: naSteps[3]["attempt"])
    #expect(naEnded.phase == .ended)
    #expect(naEnded.end != nil)

    // api/unknown.json: AttemptPhase assertions across steps
    let unknown = try loadFixtureObject("api/unknown.json")
    let unknownSteps = try #require(unknown["steps"] as? [[String: Any]])
    struct StepPhase: Decodable { let phase: AttemptPhase; let prior_phase: AttemptPhase? }
    let u1 = try decode(StepPhase.self, from: unknownSteps[1]["attempt"])
    #expect(u1.phase == .unknown)
    #expect(u1.prior_phase == .starting)
}

@Test func decodesWireFixturesWhereAppReadsThem() throws {
    // wire/register-welcome.json: Capabilities, CapacityNow, RuntimeCoverage, WorkerGrant, AttemptRef
    let rw = try loadFixtureObject("wire/register-welcome.json")
    let reg = try #require(rw["register"] as? [String: Any])
    let caps = try decode(Capabilities.self, from: reg["capabilities"])
    #expect(caps.os == "macos")
    #expect(caps.arch == "aarch64")
    #expect(caps.agents.map(\.app) == ["claude-code", "codex"])
    #expect(caps.agents[0].displayText == "Claude Code 2.1.341")
    #expect(caps.limits.slots == 4)

    let inv = try #require(reg["inventory"] as? [String: Any])
    let capNow = try decode(CapacityNow.self, from: inv["capacity"])
    #expect(capNow.slotsFree == 3)
    #expect(capNow.slotsTotal == 4)
    #expect(capNow.unmanagedAgents == 3)
    #expect(!capNow.draining)

    let runtimes = try #require(inv["runtimes"] as? [[String: Any]])
    let cov = try decode(RuntimeCoverage.self, from: runtimes[0]["coverage"])
    #expect(cov == .complete)

    let welcome = try #require(rw["welcome"] as? [String: Any])
    let grant = try decode(WorkerGrant.self, from: welcome["grant"])
    #expect(grant.maxSlots == 4)
    #expect(grant.trust == "owner")
    #expect(grant.roles == ["agent", "reviewer"])

    let resume = try #require(welcome["resume"] as? [[String: Any]])
    let ref = try decode(AttemptRef.self, from: resume[0]["attempt"])
    #expect(ref.n == 1)

    // wire/exchange.json: Offer's RoleSpec & AttemptRef inside response_bytes
    let ex = try loadFixtureObject("wire/exchange.json")
    let exchanges = try #require(ex["exchanges"] as? [[String: Any]])
    let respBytes = try #require(exchanges[0]["response_bytes"] as? String)
    let respObj = try #require(try JSONSerialization.jsonObject(with: Data(respBytes.utf8)) as? [String: Any])
    let cmds = try #require(respObj["commands"] as? [[String: Any]])
    let cmdRef = try decode(AttemptRef.self, from: cmds[0]["attempt"])
    #expect(cmdRef.run == "3d5f7a9c1e2b4d6f8a0c2e4b6d8f0a1c")
    #expect(cmdRef.n == 1)
}

@Test func decodesM3Fixtures() throws {
    // m3/feed.json: SnapshotPage (2 pages), ChangesPage (2 pages), 3x 410 ApiErrorEnvelope
    let feed = try loadFixtureObject("m3/feed.json")
    let snapPages = try #require(feed["snapshot"] as? [[String: Any]])
    #expect(snapPages.count == 2)
    let page1 = try decode(FeedSnapshotPage.self, from: (snapPages[0]["response"] as? [String: Any])?["body"])
    let page2 = try decode(FeedSnapshotPage.self, from: (snapPages[1]["response"] as? [String: Any])?["body"])
    #expect(page1.cursor == "c1.3f9a2c4e5b6d7081.1342")
    #expect(page1.page != nil)
    #expect(page2.page == nil)

    let allSnapItems = page1.items + page2.items
    let runs = allSnapItems.compactMap { item -> RunState? in
        if case let .run(r) = item.object { return r }
        return nil
    }
    let workers = allSnapItems.compactMap { item -> WorkerView? in
        if case let .worker(w) = item.object { return w }
        return nil
    }
    let pools = allSnapItems.compactMap { item -> PoolView? in
        if case let .pool(p) = item.object { return p }
        return nil
    }
    let dockets = allSnapItems.compactMap { item -> DocketHint? in
        if case let .docket(d) = item.object { return d }
        return nil
    }
    #expect(runs.count == 1)
    #expect(runs[0].alias == "D-12/r2")
    #expect(runs[0].permitted == [.cancel])
    #expect(workers.count == 3)
    #expect(workers.map(\.label) == ["studio", "mbp", "mini"])
    #expect(workers[0].kind == .embedded)
    #expect(workers[0].capabilities?.agents.count == 2)
    #expect(workers[1].link?.connection == 3)
    #expect(workers[1].attempts.count == 1)
    #expect(pools.count == 1)
    #expect(pools[0].name == "mac")
    #expect(dockets.count == 1)
    #expect(dockets[0].docket == "D-12")

    let changeReqs = try #require(feed["changes"] as? [[String: Any]])
    let ch1 = try decode(FeedChangesPage.self, from: (changeReqs[0]["response"] as? [String: Any])?["body"])
    #expect(ch1.changes.count == 4)
    #expect(ch1.next == "c1.3f9a2c4e5b6d7081.1348")
    #expect(!ch1.more)
    if case let .worker(mbp) = ch1.changes[1].object {
        #expect(mbp.state == .draining)
        #expect(mbp.observation.isUnreachable)
        #expect(mbp.link?.inventoryRev == 41)
    } else {
        Issue.record("expected mbp WorkerView in changes[1]")
    }
    #expect(ch1.changes[3].op == .remove)
    #expect(ch1.changes[3].object == nil)

    let ch2 = try decode(FeedChangesPage.self, from: (changeReqs[1]["response"] as? [String: Any])?["body"])
    #expect(ch2.changes.isEmpty)
    for i in 2 ... 4 {
        let err = try decode(ApiErrorEnvelope.self, from: (changeReqs[i]["response"] as? [String: Any])?["body"])
        #expect(err.error.code == "cursor_expired")
    }

    // m3/placement.json: Explanation, preview Explanation, held Explanation
    let placement = try loadFixtureObject("m3/placement.json")
    let exp = try decode(Explanation.self, from: placement["explanation"])
    #expect(exp.run == "4051d2823e1702dd9c7ca6d0e8d1b08d")
    #expect(exp.stage == .queue)
    #expect(exp.code == "fair_share")
    #expect(exp.queue?.priority == .normal)
    #expect(exp.queue?.effective == .interactive)
    #expect(exp.queue?.waitedText == "11m")
    #expect(exp.candidates.count == 3)
    #expect(exp.candidates[0].slots == SlotPair(used: 8, total: 8))
    #expect(exp.permits.count == 2)
    #expect(exp.permits[0].atLimit)

    let previewExp = try decode(Explanation.self, from: ((placement["preview"] as? [String: Any])?["response"] as? [String: Any])?["body"])
    #expect(previewExp.run == nil)
    #expect(previewExp.stage == .permits)
    #expect(previewExp.code == "permit_exhausted")

    let heldExp = try decode(Explanation.self, from: (placement["held"] as? [String: Any])?["explanation"])
    #expect(heldExp.stage == .held)
    #expect(heldExp.code == "pen_away")

    // m3/targets.json: PlacementTargets
    let targets = try loadFixtureObject("m3/targets.json")
    let pt = try decode(PlacementTargets.self, from: (targets["response"] as? [String: Any])?["body"])
    #expect(pt.targets.count == 5)
    #expect(pt.default == .auto)

    // m3/admission.json: 429 ApiErrorEnvelope cases (excluding legacy string-error case)
    let admission = try loadFixtureObject("m3/admission.json")
    let cases = try #require(admission["cases"] as? [[String: Any]])
    for c in cases where ["bucket", "queue", "register"].contains(c["name"] as? String ?? "") {
        let err = try decode(ApiErrorEnvelope.self, from: (c["response"] as? [String: Any])?["body"])
        #expect(err.error.code == "admission_pressure")
        #expect((err.error.retryAfterMs ?? 0) > 0)
    }

    // m3/rotate.json: Grant + ApiErrorEnvelope
    let rotate = try loadFixtureObject("m3/rotate.json")
    if let refused = rotate["refused"] as? [[String: Any]] {
        for r in refused {
            if let body = (r["response"] as? [String: Any])?["body"] as? [String: Any], body["error"] is [String: Any] {
                let err = try decode(ApiErrorEnvelope.self, from: body)
                #expect(!err.error.code.isEmpty)
            }
        }
    }
}

@Test func unknownEnumValuesAndFutureSubjectsDecodeGracefully() throws {
    let futureChange = Data("""
    {
      "seq": 99,
      "subject": { "kind": "sandbox_policy", "sandbox_policy": "abcd" },
      "op": "upsert",
      "revision": 1,
      "object": { "anything": true },
      "extra_field": 42
    }
    """.utf8)
    let change = try JSONDecoder().decode(FeedChange.self, from: futureChange)
    #expect(change.subject == .other("sandbox_policy"))
    #expect(change.subject.key == nil)
    #expect(change.object == .ignored)

    let futureRun = Data("""
    {
      "run": "aaaa",
      "alias": "D-1/r1",
      "docket": "D-1",
      "role": { "kind": "agent" },
      "desired": "run",
      "status": "migrating",
      "revision": 2,
      "created_at": "2026-12-13T10:00:00Z",
      "updated_at": "2026-12-13T10:00:00Z",
      "permitted": ["cancel", "teleport"],
      "future_key": "ignored"
    }
    """.utf8)
    let run = try JSONDecoder().decode(RunState.self, from: futureRun)
    #expect(run.status == .other("migrating"))
    #expect(run.permitted == [.cancel])
}

@Test func runAndWorkerDisplayWordsAndCommandsMatchContract() {
    let attempt = AttemptState(
        attempt: AttemptRef(run: "r1", n: 1),
        alias: "D-12/r1.1",
        worker: "w1",
        workerLabel: "mbp",
        activation: .required,
        phase: .quarantined,
        priorPhase: nil,
        observation: .stale(ageMs: 4000, reason: "coverage_partial"),
        revision: 3,
        reason: "stalled",
        placement: nil,
        binding: nil,
        end: nil,
        createdAt: "2026-12-13T10:00:00Z"
    )
    #expect(attempt.shortAlias == "r1.1")
    #expect(attempt.seenNote == "stale: coverage partial")
    #expect(attempt.summaryLine == "r1.1 quarantined · stalled · seen: stale: coverage partial")

    let run = RunState(
        run: "r1",
        alias: "D-12/r1",
        docket: "D-12",
        role: RoleSpec(kind: "agent"),
        desired: .run,
        status: .uncertain,
        revision: 9,
        current: 1,
        createdAt: "2026-12-13T10:00:00Z",
        updatedAt: "2026-12-13T10:00:00Z",
        attempts: [attempt],
        permitted: [.retry, .resolve, .markLost]
    )
    #expect(run.permittedActions.map(\.label) == ["Supersede and retry", "Resolve", "Mark lost"])

    // Resolve requires both `as` and a reason; mark_lost requires a reason.
    var resolveDraft = RunCommandDraft.initial(for: run, action: .resolve)
    #expect(!resolveDraft.isReady)
    resolveDraft.resolveAs = .canceled
    #expect(!resolveDraft.isReady)
    resolveDraft.reason = "Pane closed"
    #expect(resolveDraft.isReady)

    var markLostDraft = RunCommandDraft.initial(for: run, action: .markLost)
    #expect(!markLostDraft.isReady)
    markLostDraft.reason = "Machine wiped"
    #expect(markLostDraft.isReady)

    // StableCommandId reuses the same ID until inputs change.
    var seq = 0
    let ids = StableCommandId {
        seq += 1
        return "cmd-\(seq)"
    }
    let a = ids.id(runRevision: 9, attempt: 1, draft: markLostDraft)
    let b = ids.id(runRevision: 9, attempt: 1, draft: markLostDraft)
    #expect(a == b)
    markLostDraft.reason = "Different reason"
    let c = ids.id(runRevision: 9, attempt: 1, draft: markLostDraft)
    #expect(c != a)

    // Worker actions and revoke readiness
    #expect(!WorkerAction.revoke.isReady(reason: "   "))
    #expect(WorkerAction.revoke.isReady(reason: "Sold Mac"))
    #expect(WorkerAction.drain.isReady(reason: ""))
    #expect(WorkerAction.undrain.doneWords(label: "mbp") == "mbp takes runs again.")
}

@Test func decodesPartialRuntimeCoverageWithMissingList() throws {
    let raw = Data("""
    {"coverage": "partial", "missing": ["session:wh-1", "block:91"]}
    """.utf8)
    let cov = try JSONDecoder().decode(RuntimeCoverage.self, from: raw)
    #expect(cov == .partial(missing: ["session:wh-1", "block:91"]))
    #expect(cov.label == "partial: missing session:wh-1, block:91")
    let roundTrip = try JSONDecoder().decode(RuntimeCoverage.self, from: try JSONEncoder().encode(cov))
    #expect(roundTrip == cov)
}

@Test func runStateShortProjectFormatsFolderAndRepoKeys() {
    let base = { (project: String?) in
        RunState(
            run: "r1",
            alias: "D-1/r1",
            docket: "D-1",
            role: RoleSpec(kind: "agent"),
            desired: .run,
            status: .queued,
            revision: 1,
            project: project,
            createdAt: "2026-12-13T10:00:00Z",
            updatedAt: "2026-12-13T10:00:00Z"
        )
    }
    #expect(base("folder:/private/var/folders/ab/cd/T/tmp.123/work").shortProject == "work")
    #expect(base("folder:/Users/you/git/api/").shortProject == "api")
    #expect(base("repo:acme/api").shortProject == "acme/api")
    #expect(base(nil).shortProject == nil)
}

@Test func whyWordsDropsOtherOnlyAndKeepsEmptyReasonNil() {
    let mk = { (reason: String?, prior: AttemptPhase?) in
        AttemptState(
            attempt: AttemptRef(run: "r1", n: 1),
            alias: "D-2/r1.1",
            worker: "w1",
            provider: nil,
            workerLabel: "this-mac",
            activation: .required,
            phase: .unknown,
            priorPhase: prior,
            observation: .current(ageMs: 0),
            revision: 2,
            reason: reason,
            placement: nil,
            binding: nil,
            end: nil,
            createdAt: "2026-12-16T11:55:00Z"
        )
    }
    #expect(mk(nil, .starting).whyWords == nil)
    #expect(mk("", .starting).whyWords == nil)
    #expect(mk("other", .starting).whyWords == "(was starting)")
    #expect(mk("other", nil).whyWords == nil)
    #expect(mk("create_unknown", .starting).whyWords == "create unknown (was starting)")
}
