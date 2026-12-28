import Foundation
import Testing
@testable import Wheelhouse

// M4 Mac client tests: M4 fixture decoding, effect & lineage feed sync in RunBook,
// effect guidance & commands, lineage preview/move/accept_loss/restore, round grouping,
// M3 parity (pools, grants, placement targets/preview), and Concern IDs.

private func m4FixtureRoot() -> URL {
    URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent()
        .appendingPathComponent("../../../tests/fixtures/execution/v1/m4")
        .standardized
}

private func loadM4Fixture(_ name: String) throws -> [String: Any] {
    let data = try Data(contentsOf: m4FixtureRoot().appendingPathComponent(name))
    let obj = try JSONSerialization.jsonObject(with: data)
    return try #require(obj as? [String: Any], "expected JSON object in m4/\(name)")
}

private func decodeValue<T: Decodable>(_ type: T.Type, from any: Any?) throws -> T {
    let value = try #require(any, "missing JSON value for \(T.self)")
    let data = try JSONSerialization.data(withJSONObject: value)
    return try JSONDecoder().decode(T.self, from: data)
}

private actor M4MockTransport: RunFeedTransport {
    var requests: [(method: String, path: String, body: [String: Any]?)] = []
    private var handler: @Sendable (String, String, [String: Any]?) async throws -> HubClient.RawResponse

    init(handler: @escaping @Sendable (String, String, [String: Any]?) async throws -> HubClient.RawResponse) {
        self.handler = handler
    }

    func get(_ path: String, longPoll: Bool) async throws -> HubClient.RawResponse {
        requests.append(("GET", path, nil))
        return try await handler("GET", path, nil)
    }

    func post(_ path: String, body: [String: Any], timeout: TimeInterval) async throws -> HubClient.RawResponse {
        requests.append(("POST", path, body))
        return try await handler("POST", path, body)
    }

    func put(_ path: String, body: [String: Any], timeout: TimeInterval) async throws -> HubClient.RawResponse {
        requests.append(("PUT", path, body))
        return try await handler("PUT", path, body)
    }

    func delete(_ path: String, body: [String: Any]?, timeout: TimeInterval) async throws -> HubClient.RawResponse {
        requests.append(("DELETE", path, body))
        return try await handler("DELETE", path, body)
    }
}

private func jsonResponse(_ status: Int, _ obj: Any) throws -> HubClient.RawResponse {
    let data = try JSONSerialization.data(withJSONObject: obj)
    return HubClient.RawResponse(status: status, data: data, etag: nil)
}

private func sampleEffectDict(
    effect: String = "5f2af97c7f55e80de20289756831369b",
    kind: String = "pr_create",
    state: String = "unknown",
    sends: Int = 1,
    revision: Int = 3,
    permitted: [String] = ["resolve", "lookup"]
) -> [String: Any] {
    [
        "effect": effect,
        "op_key": "build:D-40:open:pr:wh/D-40:v1",
        "kind": kind,
        "controller": "build",
        "docket": "D-40",
        "run": "f94c9a505f809e136adb174d89c121f0",
        "repo": "acme/api",
        "target": "acme/api wh/D-40",
        "payload": "sha256:fec2b2151c6e1d02eb51d310fcd29a0f6ffa209a7bbb1cf0b454c0c9c0099986",
        "state": state,
        "sends": sends,
        "reason": "publisher_restarted",
        "revision": revision,
        "permitted": permitted,
        "created_at": "2026-12-13T11:30:00.000Z",
        "updated_at": "2026-12-13T11:31:00.000Z",
    ]
}

private func sampleLineageDict(
    state: String = "live",
    generation: Int = 1,
    revision: Int = 4,
    worker: String? = "a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3",
    label: String? = "mbp"
) -> [String: Any] {
    var d: [String: Any] = [
        "lineage": "build:D-40",
        "repo": "acme/api",
        "docket": "D-40",
        "generation": generation,
        "state": state,
        "last_writer": ["run": "f94c9a505f809e136adb174d89c121f0", "n": 1],
        "checkpoint": [
            "digest": "sha256:150cebf5db8c8231611ee762c5fce3631f5ae2ec391ff8163a421167299186b7",
            "tip": "4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b",
            "tree": "sha256:0cd120a171e486595579241a10d135cdc6c730d2d959e7908883ebc4aac0bb92",
            "excluded": [
                ["path": ".env", "why": "ignored"],
                ["path": "vendor/model.bin", "why": "oversized"],
            ],
            "creator": ["run": "f94c9a505f809e136adb174d89c121f0", "n": 1],
            "at": "2026-12-13T11:20:00.000Z",
        ],
        "revision": revision,
    ]
    if let worker { d["worker"] = worker }
    if let label { d["label"] = label }
    return d
}

@Test func decodesM4FixturesIntoTypedSwiftModels() throws {
    // effects.json
    let effects = try loadM4Fixture("effects.json")
    let t15 = try #require(effects["t15"] as? [[String: Any]])
    let e9 = try #require(t15.first { ($0["step"] as? String) == "E9" })
    let receipt = try decodeValue(ProviderReceipt.self, from: (e9["lookup"] as? [String: Any])?["receipt"])
    #expect(receipt == .pr(number: 88, url: "https://github.com/acme/api/pull/88", reused: false))
    #expect(receipt.summaryText == "PR #88")

    let e2 = try #require(t15.first { ($0["step"] as? String) == "E2 ×3" })
    let basis = try decodeValue(EffectBasis.self, from: e2["basis"])
    #expect(basis.kind == "approval")
    #expect(basis.detail.contains("4a5b6c7"))

    // checkpoint.json
    let cp = try loadM4Fixture("checkpoint.json")
    let previewResp = ((cp["preview"] as? [String: Any])?["response"] as? [String: Any])?["body"]
    let preview = try decodeValue(PreviewMove.self, from: previewResp)
    #expect(preview.checkpoint == cp["checkpoint_digest"] as? String)
    #expect(preview.excluded.count == 2)
    #expect(preview.excluded[0].isNonIgnored == false)
    #expect(preview.excluded[1].isNonIgnored == true)
    #expect(preview.excluded[1].whyLabel == "over 25 MiB limit")

    // results.json
    let results = try loadM4Fixture("results.json")
    let rows = try #require(results["exec_results"] as? [[String: Any]])
    let files = try decodeValue([FileRef].self, from: rows[1]["files"])
    #expect(files.count == 2)
    #expect(files[0].formattedBytes == "34 B")
}

@MainActor
@Test func runBookFollowsM4EffectAndLineageSubjectsAndResnapshotsOn410() async throws {
    let eff1 = sampleEffectDict(state: "unknown", revision: 3)
    let eff1Confirmed = sampleEffectDict(state: "confirmed", revision: 4, permitted: [])
    let lin1 = sampleLineageDict(state: "live", generation: 1, revision: 4)
    let lin1Moving = sampleLineageDict(state: "moving", generation: 2, revision: 5, worker: nil, label: nil)

    actor StepBox {
        var step = 0
        func next() -> Int {
            let cur = step
            step += 1
            return cur
        }
    }
    let steps = StepBox()

    let transport = M4MockTransport { _, path, _ in
        if path.hasPrefix("/api/v1/snapshot") {
            let s = await steps.next()
            if s == 0 {
                return try jsonResponse(200, [
                    "cursor": "c1.aaaa000011112222.10",
                    "items": [
                        ["seq": 10, "subject": ["kind": "effect", "effect": "5f2af97c7f55e80de20289756831369b"], "op": "upsert", "revision": 3, "object": eff1],
                        ["seq": 10, "subject": ["kind": "lineage", "lineage": "build:D-40"], "op": "upsert", "revision": 4, "object": lin1],
                    ],
                ])
            }
            return try jsonResponse(200, [
                "cursor": "c1.bbbb000011112222.2",
                "items": [
                    ["seq": 2, "subject": ["kind": "effect", "effect": "5f2af97c7f55e80de20289756831369b"], "op": "upsert", "revision": 4, "object": eff1Confirmed],
                ],
            ])
        }
        if path.hasPrefix("/api/v1/changes") {
            let s = await steps.next()
            if s == 1 {
                return try jsonResponse(200, [
                    "changes": [
                        ["seq": 10, "subject": ["kind": "effect", "effect": "5f2af97c7f55e80de20289756831369b"], "op": "upsert", "revision": 99, "object": sampleEffectDict(state: "denied", revision: 99)],
                        ["seq": 11, "subject": ["kind": "effect", "effect": "5f2af97c7f55e80de20289756831369b"], "op": "upsert", "revision": 4, "object": eff1Confirmed],
                        ["seq": 12, "subject": ["kind": "lineage", "lineage": "build:D-40"], "op": "upsert", "revision": 5, "object": lin1Moving],
                    ],
                    "next": "c1.aaaa000011112222.12",
                    "more": false,
                ])
            }
            return try jsonResponse(410, ["error": ["code": "cursor_expired", "message": "Cursor expired"]])
        }
        return try jsonResponse(404, ["error": ["code": "not_found", "message": "Not found"]])
    }

    let book = RunBook(transport: transport, longPollWaitMs: 0)
    try await book.syncStep()
    let reqs = await transport.requests
    #expect(reqs[0].path.contains("kinds=run,worker,provider,pool,effect,lineage"))
    #expect(book.effect("5f2af97c7f55e80de20289756831369b")?.state == .unknown)
    #expect(book.lineage("build:D-40")?.state == .live)

    // Changes update effect + lineage while ignoring repeated seq 10
    try await book.syncStep()
    #expect(book.effect("5f2af97c7f55e80de20289756831369b")?.state == .confirmed)
    #expect(book.lineage("build:D-40")?.state == .moving)
    #expect(book.lineage("build:D-40")?.generation == 2)

    // 410 drops stale lineage and resnapshots
    try await book.syncStep()
    #expect(book.cursor == "c1.bbbb000011112222.2")
    #expect(book.lineage("build:D-40") == nil)
    #expect(book.effect("5f2af97c7f55e80de20289756831369b")?.state == .confirmed)
}

@MainActor
@Test func effectAndLineageCommandsAndLostAttemptOwnerDescription() async throws {
    let eff = try decodeValue(EffectView.self, from: sampleEffectDict(state: "unknown", sends: 3, revision: 3, permitted: ["resolve", "lookup", "retry"]))
    #expect(eff.guidance?.headline == "Outcome unknown")
    #expect(eff.guidance?.next.contains("Retry") == true)

    var resolveDraft = EffectCommandDraft(action: .resolve)
    #expect(!resolveDraft.isReady)
    resolveDraft.resolveAs = .confirmed
    resolveDraft.reason = "Confirmed PR on GitHub"
    resolveDraft.prNumber = "88"
    #expect(resolveDraft.isReady)

    let lin = try decodeValue(LineageView.self, from: sampleLineageDict(state: "parked"))
    let run = RunState(
        run: "f94c9a505f809e136adb174d89c121f0",
        alias: "D-40/r1",
        docket: "D-40",
        role: RoleSpec(kind: "builder", instance: nil, label: "builder", round: nil),
        desired: .run,
        status: .ended,
        revision: 4,
        outcome: .exited,
        createdAt: "2026-12-13T11:00:00.000Z",
        updatedAt: "2026-12-13T11:20:00.000Z",
        attempts: [
            AttemptState(
                attempt: AttemptRef(run: "f94c9a505f809e136adb174d89c121f0", n: 1),
                alias: "D-40/r1.1",
                worker: "a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3",
                provider: nil,
                workerLabel: "mbp",
                activation: .required,
                phase: .ended,
                priorPhase: nil,
                observation: .unreachable(since: "2026-12-13T11:25:00.000Z"),
                revision: 2,
                reason: nil,
                placement: nil,
                binding: nil,
                end: nil,
                createdAt: "2026-12-13T11:00:00.000Z"
            ),
        ]
    )
    let lost = LostAttemptInfo.describe(AttemptRef(run: run.run, n: 1), lineage: lin, runs: [run])
    #expect(lost.alias == "D-40/r1.1")
    #expect(lost.owner == "builder on mbp")
    #expect(lost.summary == "Attempt D-40/r1.1 (builder on mbp)")

    let transport = M4MockTransport { method, path, body in
        if method == "POST", path.hasSuffix("/commands"), path.contains("/effects/") {
            return try jsonResponse(200, sampleEffectDict(state: "confirmed", revision: 4, permitted: []))
        }
        if method == "POST", path.contains("/lineages/"), (body?["action"] as? String) == "preview_move" {
            #expect(body?["to"] == nil)
            return try jsonResponse(200, [
                "checkpoint": "sha256:150cebf5db8c8231611ee762c5fce3631f5ae2ec391ff8163a421167299186b7",
                "tip": "4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b",
                "excluded": [["path": "vendor/model.bin", "why": "oversized"]],
                "lost_attempt": ["run": run.run, "n": 1],
                "expected_checkpoint": "sha256:150cebf5db8c8231611ee762c5fce3631f5ae2ec391ff8163a421167299186b7",
            ])
        }
        if method == "POST", path.contains("/lineages/") {
            return try jsonResponse(200, sampleLineageDict(state: "moving", generation: 2, revision: 5, worker: nil, label: nil))
        }
        return try jsonResponse(404, ["error": ["code": "not_found", "message": "Not found"]])
    }

    let book = RunBook(transport: transport, longPollWaitMs: 0)
    let effOut = await book.sendEffectCommand(effect: eff, draft: resolveDraft, commandId: String(repeating: "a", count: 32))
    if case let .done(updated) = effOut {
        #expect(updated.state == .confirmed)
    } else {
        Issue.record("expected .done, got \(effOut)")
    }

    let prev = await book.previewLineageMove(lineage: lin, commandId: String(repeating: "b", count: 32))
    if case let .ok(p) = prev {
        #expect(p.lostAttempt == AttemptRef(run: run.run, n: 1))
        let moved = await book.sendLineageMove(
            lineage: lin,
            expectedCheckpoint: p.expectedCheckpoint,
            acceptLoss: AcceptLoss(checkpoint: p.checkpoint, lostAttempt: AttemptRef(run: run.run, n: 1)),
            reason: "mbp offline",
            commandId: String(repeating: "c", count: 32)
        )
        if case let .done(movedLin) = moved {
            #expect(movedLin.state == .moving)
            #expect(movedLin.generation == 2)
        } else {
            Issue.record("expected .done, got \(moved)")
        }
    } else {
        Issue.record("expected preview .ok, got \(prev)")
    }
}

@Test func roundGroupingAndM4ConcernIdsAndPoolGrantValidation() throws {
    let r1 = RunState(
        run: "r1",
        alias: "D-42/r1",
        docket: "D-42",
        role: RoleSpec(kind: "reviewer", instance: nil, label: "claude reviewer", round: 1),
        desired: .run,
        status: .ended,
        revision: 1,
        createdAt: "2026-12-13T11:00:00.000Z",
        updatedAt: "2026-12-13T11:05:00.000Z"
    )
    let r2 = RunState(
        run: "r2",
        alias: "D-42/r2",
        docket: "D-42",
        role: RoleSpec(kind: "checker", instance: nil, label: "checker", round: 2),
        desired: .run,
        status: .running,
        revision: 1,
        createdAt: "2026-12-13T12:00:00.000Z",
        updatedAt: "2026-12-13T12:05:00.000Z"
    )
    let r3 = RunState(
        run: "r3",
        alias: "D-42/r3",
        docket: "D-42",
        role: RoleSpec(kind: "reviewer", instance: nil, label: "codex reviewer", round: 2),
        desired: .run,
        status: .ended,
        revision: 1,
        createdAt: "2026-12-13T12:00:00.000Z",
        updatedAt: "2026-12-13T12:04:00.000Z"
    )
    let groups = RunState.groupedByRound([r1, r2, r3])
    #expect(groups.map(\.label) == ["Round 2", "Round 1"])
    #expect(groups[0].runs.map(\.alias) == ["D-42/r3", "D-42/r2"])

    // Distinct Concern IDs for M4 effect alerts, effects, and lineages
    let c1 = Concern(j: try JSON.parse(Data(#"{"kind":"effect","alert":"auth_expired","title":"Publisher","text":"Sign-in expired"}"#.utf8)))
    let c2 = Concern(j: try JSON.parse(Data(#"{"kind":"effect","docket":"D-40","effect":"eff1","title":"D-40","text":"PR unknown","permitted":["lookup","resolve"]}"#.utf8)))
    let c3 = Concern(j: try JSON.parse(Data(#"{"kind":"effect","docket":"D-40","effect":"eff2","title":"D-40","text":"Reply failed","permitted":["retry"]}"#.utf8)))
    let c4 = Concern(j: try JSON.parse(Data(#"{"kind":"lineage","docket":"D-40","lineage":"build:D-40","state":"parked","title":"D-40","text":"Lineage parked"}"#.utf8)))
    #expect(Set([c1.id, c2.id, c3.id, c4.id]).count == 4)
    #expect(c2.permitted == [.lookup, .resolve])

    // PoolDraft & GrantDraft validation
    var badPool = PoolDraft(name: "Bad Name")
    #expect(badPool.problem(editing: false) != nil)
    badPool.name = "mac-studio"
    #expect(badPool.problem(editing: false) == nil)

    var badGrant = GrantDraft(roles: ["agent"], maxSlots: "-1")
    #expect(badGrant.problem != nil)
    badGrant.maxSlots = "4"
    #expect(badGrant.problem == nil)
    badGrant.roles = []
    #expect(badGrant.problem != nil)
}

@Test @MainActor func placementStatePoolsGrantsAndInvitesM3Parity() async throws {
    // 1. PlacementState validation & RawRunSpec building
    var ps = PlacementState()
    #expect(ps.problem != nil) // empty folder
    ps.cwd = "~/git/app"
    #expect(ps.problem == nil)
    let localSpec = try #require(ps.buildRawRunSpec(docket: "D-40", app: "claude-code", prompt: "Fix tests"))
    #expect((localSpec["placement"] as? [String: Any])?["mode"] as? String == "this_device")
    #expect((localSpec["workspace"] as? [String: Any])?["kind"] as? String == "folder")

    ps.host = "rex:studio"
    let rexSpec = try #require(ps.buildRawRunSpec(docket: "D-40", app: "claude-code"))
    let rexPlacement = try #require(rexSpec["placement"] as? [String: Any])
    #expect(rexPlacement["mode"] as? String == "basic")
    #expect(rexPlacement["host"] as? String == "rex:studio")

    ps.host = "tmux:dgx"
    #expect(ps.buildRawRunSpec(docket: "D-40", app: "claude-code") == nil) // invalid host not sent to /api/v1/placement/preview
    ps.host = "local"

    ps.workspace = .git
    ps.repo = "bad-repo"
    #expect(ps.problem != nil)
    ps.repo = "acme/api"
    ps.head = "not-a-sha"
    #expect(ps.problem != nil)
    ps.head = "0123456789abcdef0123456789abcdef01234567"
    ps.target = .pool("mac-pool")
    ps.requires = "tool:xcodebuild, label:gpu"
    ps.priority = .normal
    #expect(ps.problem == nil)

    let gitSpec = try #require(ps.buildRawRunSpec(docket: nil, app: "codex", prompt: "Review", title: "API review"))
    let gitPlacement = try #require(gitSpec["placement"] as? [String: Any])
    #expect(gitPlacement["mode"] as? String == "pool")
    #expect(gitPlacement["pool"] as? String == "mac-pool")
    #expect(gitPlacement["requires"] as? [String] == ["tool:xcodebuild", "label:gpu"])
    #expect(gitSpec["priority"] as? String == "normal")
    #expect(gitSpec["title"] as? String == "API review")

    // Folder mode restricts targets to This Mac
    let targets = [
        PlacementTarget(kind: .auto, worker: nil, pool: nil, label: "Auto", reachable: true, slots: nil, members: [], note: "best worker"),
        PlacementTarget(kind: .worker, worker: "w-local", pool: nil, label: "This Mac", reachable: true, slots: SlotPair(used: 1, total: 4), members: [], note: "3 of 4 free"),
        PlacementTarget(kind: .pool, worker: nil, pool: "mac-pool", label: "mac-pool", reachable: true, slots: nil, members: ["mbp", "studio"], note: "2 workers"),
    ]
    #expect(PlacementState.targetsForWorkspace(targets, workspace: .folder).map(\.label) == ["This Mac"])
    #expect(PlacementState.targetsForWorkspace(targets, workspace: .git).count == 3)
    #expect(PlacementState.targetNote(targets[1]) == "3 of 4 free")
    #expect(PlacementState.targetNote(targets[2]) == "2 workers (mbp, studio)")

    // 2. RunBook Pools PUT/DELETE, Grants, Invites (normal + rotate), Placement preview & submit
    let transport = M4MockTransport { method, path, body in
        if method == "PUT", path == "/api/v1/pools/gpu-macs" {
            #expect(body?["projects"] as? [String] == ["acme/*"])
            return try jsonResponse(200, [
                "name": "gpu-macs",
                "kind": "host",
                "generation": 1,
                "description": "GPU Macs",
                "projects": ["acme/*"],
                "roles": ["builder"],
                "members": [],
                "revision": 1,
            ])
        }
        if method == "DELETE", path == "/api/v1/pools/gpu-macs" {
            #expect(body?["expected_revision"] as? UInt64 == 1)
            return try jsonResponse(200, ["ok": true])
        }
        if method == "POST", path == "/api/v1/workers/invites" {
            let isRotate = (body?["rotate"] as? Bool) == true
            #expect(body?["kind"] as? String == "host")
            if isRotate {
                #expect(body?["grant"] == nil)
            } else {
                let grant = body?["grant"] as? [String: Any]
                #expect(grant?["pools"] as? [String] == ["gpu-macs"])
                #expect(grant?["labels"] as? [String] == ["gpu"])
            }
            return try jsonResponse(201, [
                "invite": "inv_1",
                "code": "ABCD-1234",
                "expires_at": "2026-12-13T12:15:00Z",
                "control": [
                    "id": "ctrl_1",
                    "fingerprint": "sha256:deadbeef",
                    "endpoint": "https://hub.example.ts.net:7500",
                ],
                "rotates": isRotate ? "w-mbp" : NSNull(),
            ])
        }
        if method == "POST", path == "/api/v1/workers/w-mbp/commands" {
            #expect(body?["action"] as? String == "grant")
            #expect(body?["expected_enrollment"] as? Int == 2)
            let grant = body?["grant"] as? [String: Any]
            #expect(grant?["trust"] == nil)
            #expect(grant?["pools"] as? [String] == ["gpu-macs"])
            return try jsonResponse(200, [
                "worker": "w-mbp",
                "label": "mbp",
                "kind": "host",
                "state": "active",
                "enrollment": 2,
                "revision": 5,
                "observation": ["quality": "current"],
                "charged": 0,
                "grant": [
                    "revision": 2,
                    "projects": ["acme/*"],
                    "roles": ["agent", "builder"],
                    "pools": ["gpu-macs"],
                    "labels": ["gpu"],
                    "max_slots": 4,
                    "trust": "full",
                ],
                "pools": ["gpu-macs"],
                "runtimes": [],
                "attempts": [],
            ])
        }
        if method == "POST", path == "/api/v1/placement/preview" {
            return try jsonResponse(200, [
                "stage": "placed",
                "text": "Would start on mbp (3 of 4 slots free).",
                "candidates": [],
                "permits": [],
                "at": "2026-12-13T12:00:00Z",
            ])
        }
        if method == "POST", path == "/api/v1/runs" {
            return try jsonResponse(201, [
                "run": [
                    "run": "r-new",
                    "alias": "D-99/r1",
                    "docket": "D-99",
                    "role": ["kind": "agent"],
                    "desired": "run",
                    "status": "queued",
                    "revision": 1,
                    "created_at": "2026-12-13T12:00:00Z",
                    "updated_at": "2026-12-13T12:00:00Z",
                ],
            ])
        }
        return try jsonResponse(404, ["error": ["code": "not_found", "message": "Not found"]])
    }

    let book = RunBook(transport: transport, longPollWaitMs: 0)

    let poolDraft = PoolDraft(name: "gpu-macs", description: "GPU Macs", projects: "acme/*", roles: ["builder"])
    let putRes = await book.putPool(draft: poolDraft, expectedRevision: nil, editing: false, commandId: String(repeating: "1", count: 32))
    if case let .done(pool) = putRes {
        #expect(pool?.name == "gpu-macs")
        #expect(book.hostPools.map(\.name) == ["gpu-macs"])
    } else {
        Issue.record("expected .done for putPool, got \(putRes)")
    }

    let inv = await book.createInvite(label: "mbp", projects: ["acme/*"], roles: ["agent"], pools: ["gpu-macs"], labels: ["gpu"], maxSlots: 4, ttlSeconds: 900, rotate: false)
    if case let .success(resp) = inv {
        #expect(resp.code == "ABCD-1234")
        #expect(resp.cliCommand == "wh worker enroll --server https://hub.example.ts.net:7500")
        #expect(resp.resolvedFingerprint == "sha256:deadbeef")
    } else {
        Issue.record("expected .success for createInvite, got \(inv)")
    }

    let rot = await book.createInvite(label: "mbp", projects: [], roles: [], pools: [], labels: [], maxSlots: nil, ttlSeconds: 900, rotate: true)
    if case let .success(resp) = rot {
        #expect(resp.cliCommand == "wh worker rotate")
    } else {
        Issue.record("expected .success for rotate invite, got \(rot)")
    }

    let workerData = Data(#"{"worker":"w-mbp","label":"mbp","kind":"host","state":"active","enrollment":2,"revision":4,"observation":{"quality":"current"},"charged":0,"grant":{"revision":1,"projects":[],"roles":["agent"],"pools":[],"labels":[],"max_slots":4,"trust":"full"},"pools":[],"runtimes":[],"attempts":[]}"#.utf8)
    let worker = try JSONDecoder().decode(WorkerView.self, from: workerData)
    let gDraft = GrantDraft(projects: "acme/*", roles: ["agent", "builder"], pools: ["gpu-macs"], labels: "gpu", maxSlots: "4", reason: "add gpu pool")
    let gRes = await book.sendGrantCommand(worker: worker, draft: gDraft, commandId: String(repeating: "2", count: 32))
    if case let .done(updated) = gRes {
        #expect(updated.pools == ["gpu-macs"])
    } else {
        Issue.record("expected .done for sendGrantCommand, got \(gRes)")
    }

    let delRes = await book.deletePool(name: "gpu-macs", expectedRevision: 1, commandId: String(repeating: "3", count: 32))
    if case .done = delRes {
        #expect(book.hostPools.isEmpty)
    } else {
        Issue.record("expected .done for deletePool, got \(delRes)")
    }

    let prevRes = await book.previewPlacement(spec: gitSpec)
    if case let .success(exp) = prevRes {
        #expect(exp.text.hasPrefix("Would start on mbp"))
    } else {
        Issue.record("expected .success for previewPlacement, got \(prevRes)")
    }

    let subRes = await book.submitRun(spec: gitSpec, requestId: String(repeating: "4", count: 32))
    if case let .success(run) = subRes {
        #expect(run.alias == "D-99/r1")
    } else {
        Issue.record("expected .success for submitRun, got \(subRes)")
    }
}

@Test func r1_6_suppressedInvalidatedEffectsDoNotNeedAttention() throws {
    for reason in ["retried", "newer_version", "draft_changed", "docket_closed", "head_moved", "parent_failed"] {
        var d = sampleEffectDict(state: "invalidated", revision: 2, permitted: ["retry"])
        d["effect"] = "eff-\(reason)"
        d["reason"] = reason
        let eff = try decodeValue(EffectView.self, from: d)
        #expect(!eff.needsAttention, "invalidated reason=\(reason) must not need attention")
        #expect(!eff.effectivePermitted().contains(.retry), "suppressed invalidated effect must not offer retry")
    }

    var retriedFailedDict = sampleEffectDict(effect: "eff-failed-retried", state: "failed", revision: 2, permitted: ["retry"])
    retriedFailedDict["reason"] = "retried"
    let retriedFailed = try decodeValue(EffectView.self, from: retriedFailedDict)
    #expect(!retriedFailed.needsAttention, "failed effect with reason=retried must not need attention")
    #expect(!retriedFailed.effectivePermitted().contains(.retry), "failed effect with reason=retried must not offer retry")

    var olderDict = sampleEffectDict(effect: "eff-v1", state: "failed", revision: 2, permitted: ["retry"])
    olderDict["op_key"] = "pr_create:D-40:v1"
    var newerDict = sampleEffectDict(effect: "eff-v2", state: "confirmed", revision: 3, permitted: [])
    newerDict["op_key"] = "pr_create:D-40:v2"
    let older = try decodeValue(EffectView.self, from: olderDict)
    let newer = try decodeValue(EffectView.self, from: newerDict)
    #expect(older.isSuperseded(in: [older, newer]))
    #expect(!older.needsAttention(in: [older, newer]))
    #expect(!older.effectivePermitted(in: [older, newer]).contains(.retry))
    #expect(older.needsAttention(in: [older]))
}

@Test func r1_7_prCreateConfirmWithChildrenRequiresPrNumber() throws {
    let parent = try decodeValue(EffectView.self, from: sampleEffectDict(effect: "eff-pr", kind: "pr_create", state: "unknown"))
    var childDict = sampleEffectDict(effect: "eff-rev", kind: "reviewers_request", state: "proposed")
    childDict["parent"] = "eff-pr"
    let child = try decodeValue(EffectView.self, from: childDict)

    #expect(parent.hasChildren(in: [parent, child]))
    #expect(!child.hasChildren(in: [parent, child]))

    var draft = EffectCommandDraft(action: .resolve, resolveAs: .confirmed, reason: "Verified PR on GitHub", prNumber: "", prUrl: "")
    #expect(!draft.isReady(for: parent, hasChildren: true))
    #expect(draft.isReady(for: parent, hasChildren: false))

    draft.prNumber = "88"
    #expect(draft.isReady(for: parent, hasChildren: true))

    draft.prNumber = ""
    draft.resolveAs = .failed
    #expect(draft.isReady(for: parent, hasChildren: true))
}

@MainActor
@Test func feedRemoveTombstoneBlocksLateMergeEffectAndMergeLineage() async throws {
    let transport = M4MockTransport { _, _, _ in
        try jsonResponse(404, ["error": ["code": "not_found", "message": "Not found"]])
    }
    let book = RunBook(transport: transport, longPollWaitMs: 0)
    let eff = try decodeValue(EffectView.self, from: sampleEffectDict(effect: "eff-rm", revision: 2))
    let lin = try decodeValue(LineageView.self, from: sampleLineageDict(revision: 3))

    book.apply(FeedChange(seq: 1, subject: .effect("eff-rm"), op: .upsert, revision: 2, object: .effect(eff)))
    book.apply(FeedChange(seq: 2, subject: .lineage("build:D-40"), op: .upsert, revision: 3, object: .lineage(lin)))
    book.apply(FeedChange(seq: 3, subject: .effect("eff-rm"), op: .remove, revision: 2, object: nil))
    book.apply(FeedChange(seq: 4, subject: .lineage("build:D-40"), op: .remove, revision: 3, object: nil))

    let effNext = try decodeValue(EffectView.self, from: sampleEffectDict(effect: "eff-rm", revision: 3))
    let linNext = try decodeValue(LineageView.self, from: sampleLineageDict(revision: 4))
    book.mergeEffect(effNext, fromCommand: true)
    book.mergeLineage(linNext, fromCommand: true)

    #expect(book.effect("eff-rm") == nil)
    #expect(book.lineage("build:D-40") == nil)

    book.apply(FeedChange(seq: 5, subject: .effect("eff-rm"), op: .upsert, revision: 4, object: .effect(effNext)))
    #expect(book.effect("eff-rm")?.revision == 3)
}

@MainActor
@Test func loadEffectsFollowsNextCursorPagination() async throws {
    let e1 = sampleEffectDict(effect: "eff-p1", revision: 1)
    let e2 = sampleEffectDict(effect: "eff-p2", revision: 1)
    let transport = M4MockTransport { _, path, _ in
        if path.contains("after=eff-p1") {
            return try jsonResponse(200, ["effects": [e2], "next": NSNull()])
        }
        return try jsonResponse(200, ["effects": [e1], "next": "eff-p1"])
    }
    let book = RunBook(transport: transport, longPollWaitMs: 0)
    await book.loadEffects(docket: "D-40")
    let reqs = await transport.requests
    #expect(reqs.count == 2)
    #expect(reqs.last?.path.contains("after=eff-p1") == true)
    #expect(reqs.last?.path.contains("cursor=") == false)
    #expect(book.effect("eff-p1") != nil)
    #expect(book.effect("eff-p2") != nil)
}

@Test func r1_2_encodeJSONBodyIsDeterministicAcrossRebuiltDictionaries() throws {
    var distinct = Set<Data>()
    for i in 0 ..< 200 {
        var d: [String: Any] = [:]
        if i % 2 == 0 {
            d["command_id"] = String(repeating: "a", count: 32)
            d["action"] = "move"
            d["expected_checkpoint"] = "sha256:150c"
            d["expected_revision"] = UInt64(4)
            d["reason"] = "mbp offline"
            d["accept_loss"] = ["checkpoint": "sha256:150c", "lost_attempt": ["run": "r1", "n": 1]]
        } else {
            d["reason"] = "mbp offline"
            d["accept_loss"] = ["lost_attempt": ["n": 1, "run": "r1"], "checkpoint": "sha256:150c"]
            d["expected_revision"] = UInt64(4)
            d["expected_checkpoint"] = "sha256:150c"
            d["action"] = "move"
            d["command_id"] = String(repeating: "a", count: 32)
        }
        distinct.insert(try HubClient.encodeJSONBody(d))
    }
    #expect(distinct.count == 1, "JSON body bytes must be identical across resends; got \(distinct.count) variants")
}

@Test func r1_1_r1_4_r1_5_lineageMoveStatePinsRevisionRequiresReasonAndResetsAcceptance() throws {
    let previewData = Data(#"{"checkpoint":"sha256:150c","tip":"4a5b6c7","excluded":[],"lost_attempt":{"run":"r1","n":1},"expected_checkpoint":"sha256:150c"}"#.utf8)
    let preview = try JSONDecoder().decode(PreviewMove.self, from: previewData)

    var state = LineageMoveState()
    state.recordPreview(preview, forRevision: 4, keepNotice: false)

    // A blank reason cannot submit even after accepting loss
    state.acceptLossChecked = true
    state.reason = "   "
    #expect(!state.canSubmit(currentRevision: 4, loadingPreview: false, submitting: false))

    state.reason = "mbp offline"
    #expect(state.canSubmit(currentRevision: 4, loadingPreview: false, submitting: false))

    // A mismatch between current revision and previewedRevision blocks submit
    #expect(!state.canSubmit(currentRevision: 5, loadingPreview: false, submitting: false))

    // A revision change clears preview, resets acceptance, and sets refreshed notice
    let shouldRefresh = state.handleRevisionChange(to: 5)
    #expect(shouldRefresh)
    #expect(state.preview == nil)
    #expect(state.previewedRevision == nil)
    #expect(!state.acceptLossChecked)
    #expect(state.notice == LineageMoveState.refreshedNotice)

    // Recording refreshed preview keeps notice when keepNotice is true
    state.recordPreview(preview, forRevision: 5, keepNotice: true)
    #expect(state.notice == LineageMoveState.refreshedNotice)
    #expect(!state.acceptLossChecked)
}

@Test func r1_3_r1_4_lineageRestoreStateNeverGuessesLostAttemptAndResetsAcceptance() throws {
    var noWriterDict = sampleLineageDict(state: "parked", revision: 4)
    noWriterDict.removeValue(forKey: "last_writer")
    let noWriter = try decodeValue(LineageView.self, from: noWriterDict)

    // A nil last_writer returns nil and refuses submit
    #expect(LineageRestoreState.lostAttempt(for: noWriter) == nil)
    var restoreNoWriter = LineageRestoreState(lineage: noWriter)
    restoreNoWriter.reason = "rebuild"
    restoreNoWriter.acceptLossChecked = true
    #expect(!restoreNoWriter.canSubmit(for: noWriter, submitting: false))

    // A revision or last_writer change resets acceptance
    let linRev4 = try decodeValue(LineageView.self, from: sampleLineageDict(state: "parked", revision: 4))
    var restore = LineageRestoreState(lineage: linRev4)
    restore.reason = "rebuild from pushed tip"
    restore.acceptLossChecked = true
    #expect(restore.canSubmit(for: linRev4, submitting: false))

    var linRev5Dict = sampleLineageDict(state: "parked", revision: 5)
    linRev5Dict["last_writer"] = ["run": "f94c9a505f809e136adb174d89c121f0", "n": 2]
    let linRev5 = try decodeValue(LineageView.self, from: linRev5Dict)
    #expect(!restore.canSubmit(for: linRev5, submitting: false))
    restore.sync(with: linRev5)
    #expect(!restore.acceptLossChecked)
    #expect(restore.trackedRevision == 5)
    #expect(restore.trackedLastWriter == AttemptRef(run: "f94c9a505f809e136adb174d89c121f0", n: 2))
}

@Test func attemptEndWordsOmitsDanglingColonAndRolePrefersLabel() {
    let role = RoleSpec(kind: "reviewer", instance: "review:acme/api#61/r2/claude", label: "claude reviewer", round: 2)
    #expect(role.displayText == "claude reviewer")

    let att = AttemptState(
        attempt: AttemptRef(run: "r1", n: 1),
        alias: "D-40/r1.1",
        worker: "w1",
        provider: nil,
        workerLabel: "mbp",
        activation: .required,
        phase: .ended,
        priorPhase: nil,
        observation: .current(ageMs: 0),
        revision: 2,
        reason: nil,
        placement: nil,
        binding: nil,
        end: AttemptEnd(outcome: .completed, reason: "", at: "2026-12-13T11:25:00Z"),
        createdAt: "2026-12-13T11:00:00Z"
    )
    #expect(att.endWords == "completed")
    #expect(att.summaryLine == "r1.1 completed")
}

@Test func r3_lineageMoveOffersRestoreOnRealServerInvalidStateCheckpointIncomplete() throws {
    let parked = try decodeValue(LineageView.self, from: sampleLineageDict(state: "parked", revision: 2))
    let live = try decodeValue(LineageView.self, from: sampleLineageDict(state: "live", revision: 2))
    // Real server (control/lineages.rs:373) returns code="invalid_state" with message="checkpoint_incomplete: ..."
    #expect(LineageMoveState.offersRestoreFromBranch(
        for: parked,
        previewErrorCode: "invalid_state",
        previewErrorMessage: "checkpoint_incomplete: build:D-3 has no verified checkpoint to move."
    ))
    #expect(!LineageMoveState.offersRestoreFromBranch(
        for: live,
        previewErrorCode: "invalid_state",
        previewErrorMessage: "checkpoint_incomplete: build:D-3 has no verified checkpoint to move."
    ))
}

@Test func attemptEndWordsDropsOtherReasonAndKeepsRealReasons() {
    let mk: (RunOutcome, String, Int?) -> AttemptState = { outcome, reason, exit in
        AttemptState(
            attempt: AttemptRef(run: "r1", n: 1),
            alias: "D-2/r1.1",
            worker: "w1",
            provider: nil,
            workerLabel: "this-mac",
            activation: .required,
            phase: .ended,
            priorPhase: nil,
            observation: .current(ageMs: 0),
            revision: 2,
            reason: nil,
            placement: nil,
            binding: nil,
            end: AttemptEnd(outcome: outcome, reason: reason, at: "2026-12-16T12:00:00Z", exit: exit),
            createdAt: "2026-12-16T11:55:00Z"
        )
    }
    #expect(mk(.completed, "other", nil).endWords == "completed")
    #expect(mk(.completed, "other", 0).endWords == "completed, exit 0")
    #expect(mk(.completed, "other", nil).summaryLine == "r1.1 completed")
    #expect(mk(.exited, "result_missing", nil).endWords == "exited: result missing")
}

@Test func effectPayloadDecodingCoversAllSixVariants() throws {
    let decoder = JSONDecoder()

    let prJson = #"""
    {"effect":"eff-pr","kind":"pr_create","docket":"S-141","repo":"acme/api","target":"acme/api#new","state":"proposed","digest":"sha256:abc","payload":{"kind":"pr_create","repo":"acme/api","base":"main","branch":"feat/x","head":"0123456789abcdef0123456789abcdef01234567","title":"Add Fleet v2","body":"sha256:def","draft":true,"body_text":"## Summary\nShips Fleet v2.","body_missing":false,"body_truncated":false}}
    """#
    let prResp = try decoder.decode(EffectPayloadResponse.self, from: Data(prJson.utf8))
    if case let .prCreate(repo, base, branch, _, title, _, draft, bodyText, bodyMissing, bodyTruncated) = prResp.payload {
        #expect(repo == "acme/api")
        #expect(base == "main")
        #expect(branch == "feat/x")
        #expect(title == "Add Fleet v2")
        #expect(draft)
        #expect(bodyText == "## Summary\nShips Fleet v2.")
        #expect(!bodyMissing && !bodyTruncated)
    } else {
        Issue.record("expected .prCreate payload")
    }

    let pushJson = #"""
    {"effect":"eff-push","kind":"push","docket":"S-141","repo":"acme/api","target":"acme/api:feat/x","state":"proposed","digest":"sha256:1","payload":{"kind":"push","repo":"acme/api","branch":"feat/x","new":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","bundle":"sha256:b","lease":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","rewrite":true}}
    """#
    let pushResp = try decoder.decode(EffectPayloadResponse.self, from: Data(pushJson.utf8))
    if case let .push(_, branch, newSha, _, lease, rewrite) = pushResp.payload {
        #expect(branch == "feat/x" && newSha.count == 40 && lease?.count == 40 && rewrite)
    } else {
        Issue.record("expected .push payload")
    }

    let reviewJson = #"""
    {"effect":"eff-rev","kind":"review_post","docket":"S-141","repo":"acme/api","target":"acme/api#42","state":"proposed","digest":"sha256:2","payload":{"kind":"review_post","repo":"acme/api","pr":42,"head":"cccccccccccccccccccccccccccccccccccccccc","marker":"m1","review":{"event":"APPROVE","body":"Looks great!","comments":[{"path":"src/main.rs","line":18,"body":"Nice clean helper."}]}}}
    """#
    let revResp = try decoder.decode(EffectPayloadResponse.self, from: Data(reviewJson.utf8))
    if case let .reviewPost(_, pr, _, _, review) = revResp.payload {
        #expect(pr == 42)
        #expect(review.eventLabel.label == "Approve")
        #expect(review.comments.count == 1 && review.comments[0].path == "src/main.rs")
    } else {
        Issue.record("expected .reviewPost payload")
    }

    let replyJson = #"""
    {"effect":"eff-rep","kind":"comment_reply","docket":"S-141","repo":"acme/api","target":"acme/api#42","state":"proposed","digest":"sha256:3","payload":{"kind":"comment_reply","repo":"acme/api","pr":42,"reply_to":901,"body":"Fixed in abc123."}}
    """#
    let repResp = try decoder.decode(EffectPayloadResponse.self, from: Data(replyJson.utf8))
    if case let .commentReply(_, pr, replyTo, body) = repResp.payload {
        #expect(pr == 42 && replyTo == 901 && body == "Fixed in abc123.")
    } else {
        Issue.record("expected .commentReply payload")
    }

    let issueJson = #"""
    {"effect":"eff-ic","kind":"issue_comment","docket":"S-141","repo":"acme/api","target":"acme/api#7","state":"proposed","digest":"sha256:4","payload":{"kind":"issue_comment","repo":"acme/api","number":7,"body":"Shipped!"}}
    """#
    let icResp = try decoder.decode(EffectPayloadResponse.self, from: Data(issueJson.utf8))
    if case let .issueComment(_, num, body) = icResp.payload {
        #expect(num == 7 && body == "Shipped!")
    } else {
        Issue.record("expected .issueComment payload")
    }

    let reviewersParentJson = #"""
    {"effect":"eff-rr","kind":"reviewers_request","docket":"S-141","repo":"acme/api","target":"acme/api","state":"proposed","digest":"sha256:5","payload":{"kind":"reviewers_request","repo":"acme/api","pr":{"from_parent":"eff-pr"},"reviewers":["alice","bob"]}}
    """#
    let rrResp = try decoder.decode(EffectPayloadResponse.self, from: Data(reviewersParentJson.utf8))
    if case let .reviewersRequest(_, pr, reviewers) = rrResp.payload {
        #expect(pr.displayLabel == "PR opened by parent effect")
        #expect(reviewers == ["alice", "bob"])
    } else {
        Issue.record("expected .reviewersRequest payload")
    }
}

@Test @MainActor func providersElsewhereAndPlacementReposRefsRoundTrip() async throws {
    let transport = M4MockTransport { method, path, body in
        if method == "GET", path == "/api/v1/providers" {
            return try jsonResponse(200, [
                "providers": [[
                    "provider": "p-yard",
                    "label": "yard",
                    "kind": "sandbox_provider",
                    "state": "active",
                    "enrollment": 1,
                    "revision": 3,
                    "observation": ["quality": "current", "age_ms": 10],
                    "grant": [
                        "revision": 1,
                        "projects": ["acme/*"],
                        "roles": ["agent", "builder"],
                        "pools": ["yard:small"],
                        "labels": ["linux"],
                        "max_slots": 8,
                        "trust": "limited",
                    ],
                    "pools": [],
                    "attempts": [],
                ]],
            ])
        }
        if method == "POST", path == "/api/v1/providers/p-yard/commands" {
            #expect(body?["expected_revision"] as? UInt64 == 3)
            #expect(body?["action"] as? String == "drain")
            return try jsonResponse(200, [
                "provider": "p-yard",
                "label": "yard",
                "kind": "sandbox_provider",
                "state": "draining",
                "enrollment": 1,
                "revision": 4,
                "observation": ["quality": "current", "age_ms": 10],
                "grant": [
                    "revision": 1,
                    "projects": ["acme/*"],
                    "roles": ["agent", "builder"],
                    "pools": ["yard:small"],
                    "labels": ["linux"],
                    "max_slots": 8,
                    "trust": "limited",
                ],
                "pools": [],
                "attempts": [],
            ])
        }
        if method == "GET", path == "/api/v1/runs?status=live&limit=1" {
            return try jsonResponse(200, [
                "runs": [],
                "elsewhere": [[
                    "control": "ctrl_studio",
                    "name": "studio",
                    "run": "6f8a0c2e9911",
                    "attempt": 2,
                    "pane": "p1",
                    "state": "running",
                    "since": "2026-12-24T10:00:00Z",
                ]],
            ])
        }
        if method == "GET", path == "/api/v1/placement/repos" {
            return try jsonResponse(200, [
                "repos": [[
                    "repo": "acme/api",
                    "configured": true,
                    "mirror": true,
                    "workers": ["studio"],
                    "default_branch": "main",
                ]],
            ])
        }
        if method == "GET", path.hasPrefix("/api/v1/placement/refs?repo=") {
            return try jsonResponse(200, [
                "repo": "acme/api",
                "default_branch": "main",
                "head": String(repeating: "f", count: 40),
                "branches": [
                    ["name": "main", "head": String(repeating: "f", count: 40)],
                    ["name": "feat/v2", "head": String(repeating: "e", count: 40)],
                ],
            ])
        }
        return try jsonResponse(404, ["error": ["code": "not_found", "message": "Not found"]])
    }

    let book = RunBook(transport: transport, longPollWaitMs: 0)
    await book.refreshProviders()
    let prov = try #require(book.providers["p-yard"])
    #expect(prov.label == "yard" && prov.revision == 3)

    // ProviderGrantDraft pool validation & normalization
    var pDraft = ProviderGrantDraft.from(prov.grant)
    pDraft.pools = "small, yard:gpu"
    #expect(pDraft.problem(providerLabel: "yard") == nil)
    #expect(ProviderGrantDraft.normalizePools(providerLabel: "yard", raw: pDraft.pools) == ["yard:small", "yard:gpu"])
    pDraft.pools = "other:small"
    #expect(pDraft.problem(providerLabel: "yard") != nil)

    let cmdRes = await book.sendProviderCommand(provider: prov, action: .drain, reason: "maintenance", commandId: String(repeating: "a", count: 32))
    if case let .done(updated) = cmdRes {
        #expect(updated.state == .draining && updated.revision == 4)
    } else {
        Issue.record("expected .done for provider drain")
    }

    let elsewhere = await book.fetchElsewhereRuns()
    #expect(elsewhere.count == 1)
    #expect(elsewhere[0].shortId == "6f8a0c2e.2")
    #expect(elsewhere[0].onLabel == "on studio")
    #expect(elsewhere[0].paneLabel == "pane p1")

    let repos = await book.fetchPlacementRepos()
    #expect(repos.map(\.repo) == ["acme/api"])
    #expect(repos[0].defaultBranch == "main")

    let refs = try #require(await book.fetchPlacementRefs(repo: "acme/api"))
    #expect(refs.defaultBranch == "main" && refs.branches.map(\.name) == ["main", "feat/v2"])
}
