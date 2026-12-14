import Foundation
import Testing
@testable import Wheelhouse

// RunBook on the change feed (docs/fleet-v2.md §21.8, §29 M3-H):
// snapshot -> changes by cursor, 410 resnapshot, repeated-change no-op,
// unknown event type -> everything, `changes` hint, and command flows.

private func loadFeedFixture() throws -> [String: Any] {
    let url = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent()
        .appendingPathComponent("../../../tests/fixtures/execution/v1/m3/feed.json")
        .standardized
    let obj = try JSONSerialization.jsonObject(with: Data(contentsOf: url))
    return try #require(obj as? [String: Any])
}

private func jsonData(_ any: Any) throws -> Data {
    try JSONSerialization.data(withJSONObject: any)
}

/// Deterministic scripted transport for RunBook tests.
private final class MockFeedTransport: RunFeedTransport, @unchecked Sendable {
    struct Call: Sendable {
        let method: String
        let path: String
        let body: Data?
    }

    private let lock = NSLock()
    private var getHandlers: [(delayMs: Int, handler: (String) throws -> HubClient.RawResponse)] = []
    private var postHandlers: [(String, Data) throws -> HubClient.RawResponse] = []
    private(set) var calls: [Call] = []

    func enqueueGet(_ status: Int, body: Any, delayMs: Int = 0) throws {
        let data = try jsonData(body)
        lock.withLock {
            getHandlers.append((delayMs, { _ in HubClient.RawResponse(status: status, data: data, etag: nil) }))
        }
    }

    func enqueueGetHandler(delayMs: Int = 0, _ handler: @escaping (String) throws -> HubClient.RawResponse) {
        lock.withLock { getHandlers.append((delayMs, handler)) }
    }

    func enqueueGetError(_ error: Error, delayMs: Int = 0) {
        lock.withLock { getHandlers.append((delayMs, { _ in throw error })) }
    }

    func enqueuePost(_ status: Int, body: Any) throws {
        let data = try jsonData(body)
        lock.withLock {
            postHandlers.append { _, _ in HubClient.RawResponse(status: status, data: data, etag: nil) }
        }
    }

    func enqueuePostError(_ error: Error) {
        lock.withLock { postHandlers.append { _, _ in throw error } }
    }

    func get(_ path: String, longPoll _: Bool) async throws -> HubClient.RawResponse {
        let entry: (delayMs: Int, handler: (String) throws -> HubClient.RawResponse) = lock.withLock {
            calls.append(Call(method: "GET", path: path, body: nil))
            precondition(!getHandlers.isEmpty, "unexpected GET \(path)")
            return getHandlers.removeFirst()
        }
        if entry.delayMs > 0 {
            try await Task.sleep(for: .milliseconds(entry.delayMs))
        }
        return try entry.handler(path)
    }

    func post(_ path: String, body: [String: Any], timeout _: TimeInterval) async throws -> HubClient.RawResponse {
        let payload = try JSONSerialization.data(withJSONObject: body)
        let handler: (String, Data) throws -> HubClient.RawResponse = lock.withLock {
            calls.append(Call(method: "POST", path: path, body: payload))
            precondition(!postHandlers.isEmpty, "unexpected POST \(path)")
            return postHandlers.removeFirst()
        }
        return try handler(path, payload)
    }
}

@Test @MainActor func runBookFollowsM3FeedFixtureFromSnapshotToChanges() async throws {
    let feed = try loadFeedFixture()
    let snap = try #require(feed["snapshot"] as? [[String: Any]])
    let changes = try #require(feed["changes"] as? [[String: Any]])

    let mock = MockFeedTransport()
    try mock.enqueueGet(200, body: try #require((snap[0]["response"] as? [String: Any])?["body"]))
    try mock.enqueueGet(200, body: try #require((snap[1]["response"] as? [String: Any])?["body"]))
    try mock.enqueueGet(200, body: try #require((changes[0]["response"] as? [String: Any])?["body"]))
    try mock.enqueueGet(200, body: try #require((changes[1]["response"] as? [String: Any])?["body"]))

    let book = RunBook(transport: mock)

    // 1. Two-page snapshot establishes cursor 1342 and populates run, 3 workers, 1 pool.
    try await book.syncStep()
    #expect(book.hasSnapshot)
    #expect(!book.resnapshotting)
    #expect(book.cursor == "c1.3f9a2c4e5b6d7081.1342")
    #expect(book.lastSeq == 1342)
    #expect(book.runs(for: "D-12").count == 1)
    #expect(book.runs(for: "D-12")[0].currentAttempt?.observation.isCurrent == true)
    #expect(book.orderedWorkers.map(\.label) == ["studio", "mbp", "mini"])
    #expect(book.pools["mac"]?.members.count == 2)
    #expect(mock.calls.count == 2)
    #expect(mock.calls[1].path.contains("page="))

    // 2. Changes page (1343..1348): run updates at same revision 3 (observation flips unreachable),
    //    mbp goes draining + unreachable, pool updates, mini is removed.
    let changed = try await book.syncStep()
    #expect(changed)
    #expect(book.cursor == "c1.3f9a2c4e5b6d7081.1348")
    #expect(book.lastSeq == 1348)
    let updatedRun = try #require(book.runs(for: "D-12").first)
    #expect(updatedRun.revision == 3)
    #expect(updatedRun.currentAttempt?.observation.isUnreachable == true)
    #expect(book.orderedWorkers.map(\.label) == ["studio", "mbp"])
    let mbp = try #require(book.orderedWorkers.first { $0.label == "mbp" })
    #expect(mbp.state == .draining)
    #expect(mbp.observation.isUnreachable)

    // 3. Empty changes page keeps cursor and does not bump version.
    let vBefore = book.version
    let changedEmpty = try await book.syncStep()
    #expect(!changedEmpty)
    #expect(book.version == vBefore)
    #expect(book.cursor == "c1.3f9a2c4e5b6d7081.1348")
}

@Test @MainActor func runBookRepeatedChangeIsANoOp() async throws {
    let feed = try loadFeedFixture()
    let snap = try #require(feed["snapshot"] as? [[String: Any]])
    let changes = try #require(feed["changes"] as? [[String: Any]])

    let mock = MockFeedTransport()
    try mock.enqueueGet(200, body: try #require((snap[0]["response"] as? [String: Any])?["body"]))
    try mock.enqueueGet(200, body: try #require((snap[1]["response"] as? [String: Any])?["body"]))
    let changesBody = try #require((changes[0]["response"] as? [String: Any])?["body"])
    // Deliver the exact same changes page twice.
    try mock.enqueueGet(200, body: changesBody)
    try mock.enqueueGet(200, body: changesBody)

    let book = RunBook(transport: mock)
    try await book.syncStep() // snapshot
    #expect(try await book.syncStep() == true) // first delivery applies changes

    let versionAfterFirst = book.version
    let workersAfterFirst = book.orderedWorkers
    let runsAfterFirst = book.runs(for: "D-12")

    // Replaying the same changes page (same seqs) must be a strict no-op.
    #expect(try await book.syncStep() == false)
    #expect(book.version == versionAfterFirst)
    #expect(book.orderedWorkers == workersAfterFirst)
    #expect(book.runs(for: "D-12") == runsAfterFirst)

    // Even an older upsert (seq 1342) cannot overwrite seq 1343 or resurrect mini (removed at 1348).
    let snapPage1 = try JSONDecoder().decode(FeedSnapshotPage.self, from: try jsonData(try #require((snap[0]["response"] as? [String: Any])?["body"])))
    for oldItem in snapPage1.items {
        #expect(!book.apply(oldItem))
    }
    #expect(book.version == versionAfterFirst)
    #expect(book.orderedWorkers.map(\.label) == ["studio", "mbp"])
}

@Test @MainActor func runBookHandles410CursorExpiredByClearingAndResnapshotting() async throws {
    let feed = try loadFeedFixture()
    let snap = try #require(feed["snapshot"] as? [[String: Any]])
    let changes = try #require(feed["changes"] as? [[String: Any]])
    let snapBody1 = try #require((snap[0]["response"] as? [String: Any])?["body"])
    let snapBody2 = try #require((snap[1]["response"] as? [String: Any])?["body"])

    // Test all three 410 fixtures from m3/feed.json (below floor, above MAX(seq), another epoch).
    for expiredIndex in 2 ... 4 {
        let expiredBody = try #require((changes[expiredIndex]["response"] as? [String: Any])?["body"])
        let mock = MockFeedTransport()
        try mock.enqueueGet(200, body: snapBody1)
        try mock.enqueueGet(200, body: snapBody2)
        // Next poll returns 410 cursor_expired.
        try mock.enqueueGet(410, body: expiredBody)
        // Fresh snapshot after 410: verify the book cleared cached state before taking it.
        var sawClearedDuringResnapshot = false
        let book = RunBook(transport: mock)
        let freshData1 = try jsonData(snapBody1)
        mock.enqueueGetHandler { _ in
            // Observe state mid-resnapshot on MainActor is verified via explicit poll + clear below;
            // here we return the fresh snapshot pages.
            HubClient.RawResponse(status: 200, data: freshData1, etag: nil)
        }
        try mock.enqueueGet(200, body: snapBody2)

        try await book.syncStep()
        #expect(book.orderedWorkers.count == 3)

        // First confirm pollChanges throws cursorExpired and clearForResnapshot drops stale items.
        await #expect(throws: FeedSyncError.cursorExpired) {
            _ = try await book.pollChanges(waitMs: 0)
        }
        book.clearForResnapshot()
        sawClearedDuringResnapshot = book.runs.isEmpty && book.workers.isEmpty && book.pools.isEmpty && book.resnapshotting
        #expect(sawClearedDuringResnapshot)

        // Fresh snapshot restores live state and clears resnapshotting flag.
        try await book.syncStep()
        #expect(!book.resnapshotting)
        #expect(book.hasSnapshot)
        #expect(book.cursor == "c1.3f9a2c4e5b6d7081.1342")
        #expect(book.orderedWorkers.count == 3)
    }

    // Also verify syncStep() recovers end-to-end from a 410 in one call.
    let mock2 = MockFeedTransport()
    try mock2.enqueueGet(200, body: snapBody1)
    try mock2.enqueueGet(200, body: snapBody2)
    try mock2.enqueueGet(410, body: try #require((changes[2]["response"] as? [String: Any])?["body"]))
    try mock2.enqueueGet(200, body: snapBody1)
    try mock2.enqueueGet(200, body: snapBody2)
    let book2 = RunBook(transport: mock2)
    try await book2.syncStep()
    try await book2.syncStep()
    #expect(!book2.resnapshotting)
    #expect(book2.cursor == "c1.3f9a2c4e5b6d7081.1342")
    #expect(book2.runs(for: "D-12").count == 1)
}

@Test @MainActor func runBookDrainsMorePagesAndKeepsStateOnTransportFailure() async throws {
    let mock = MockFeedTransport()
    try mock.enqueueGet(200, body: [
        "cursor": "c1.3f9a2c4e5b6d7081.10",
        "items": [],
    ])
    // Page 1 of changes with more: true
    try mock.enqueueGet(200, body: [
        "changes": [
            [
                "seq": 11,
                "subject": ["kind": "pool", "pool": "mac"],
                "op": "upsert",
                "revision": 2,
                "object": [
                    "name": "mac",
                    "kind": "host",
                    "generation": 1,
                    "members": [],
                    "revision": 2,
                ],
            ],
        ],
        "next": "c1.3f9a2c4e5b6d7081.11",
        "more": true,
    ])
    // Page 2 with more: false + unknown subject ignored
    try mock.enqueueGet(200, body: [
        "changes": [
            [
                "seq": 12,
                "subject": ["kind": "lineage", "lineage": "build-1"],
                "op": "upsert",
                "revision": 1,
                "object": ["name": "build-1"],
            ],
        ],
        "next": "c1.3f9a2c4e5b6d7081.12",
        "more": false,
    ])
    // Transport error retains cursor & cached state
    mock.enqueueGetError(URLError(.cannotConnectToHost))

    let book = RunBook(transport: mock)
    try await book.syncStep()
    #expect(book.cursor == "c1.3f9a2c4e5b6d7081.10")

    try await book.syncStep()
    #expect(book.cursor == "c1.3f9a2c4e5b6d7081.12")
    #expect(book.pools["mac"]?.revision == 2)

    await #expect(throws: (any Error).self) {
        _ = try await book.syncStep()
    }
    #expect(book.cursor == "c1.3f9a2c4e5b6d7081.12")
    #expect(book.pools["mac"]?.revision == 2)
}

@Test @MainActor func changesHintAndUnknownEventsInStoreReach() {
    // M3-D line 6 & brief item 2: changes hint does not trigger .everything,
    // while unknown event types still return .everything.
    let hint = JSON(any: ["type": "changes", "seq": 1348])
    #expect(Store.reach(hint) == .dockets([]))
    #expect(Store.reach(JSON(any: ["type": "run", "run": "abc", "revision": 2])) == .dockets([]))
    #expect(Store.reach(JSON(any: ["type": "totally-unknown-event"])) == .everything)

    // RunBook records hints ahead of its seq and ignores hints at or behind lastSeq.
    let book = RunBook(transport: MockFeedTransport())
    book.onHint(seq: 1348)
    #expect(book.lastHintSeq == 1348)
}

@Test @MainActor func runBookSendRunCommandHandlesStaleRevisionAndTimeout() async throws {
    let staleUrl = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent()
        .appendingPathComponent("../../../tests/fixtures/execution/v1/api/stale.json")
        .standardized
    let staleDoc = try #require(try JSONSerialization.jsonObject(with: Data(contentsOf: staleUrl)) as? [String: Any])
    let staleBody = try #require((staleDoc["response"] as? [String: Any])?["body"])

    let runV3 = RunState(
        run: "7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c",
        alias: "D-57/r1",
        docket: "D-57",
        role: RoleSpec(kind: "agent"),
        desired: .run,
        status: .starting,
        revision: 3,
        current: 1,
        createdAt: "2026-12-12T18:04:11Z",
        updatedAt: "2026-12-12T18:04:11Z",
        attempts: [],
        permitted: [.cancel]
    )

    let mock = MockFeedTransport()
    // First POST returns 409 stale_revision from api/stale.json.
    try mock.enqueuePost(409, body: staleBody)
    // RunBook re-reads GET /api/v1/runs/{run} at revision 5.
    try mock.enqueueGet(200, body: [
        "run": runV3.run,
        "alias": "D-57/r1",
        "docket": "D-57",
        "role": ["kind": "agent"],
        "desired": "run",
        "status": "running",
        "revision": 5,
        "current": 1,
        "created_at": "2026-12-12T18:04:11Z",
        "updated_at": "2026-12-12T18:05:00Z",
        "attempts": [],
        "permitted": ["cancel"],
    ])
    // Second POST at revision 5 succeeds.
    try mock.enqueuePost(200, body: [
        "run": [
            "run": runV3.run,
            "alias": "D-57/r1",
            "docket": "D-57",
            "role": ["kind": "agent"],
            "desired": "cancel",
            "status": "stopping",
            "revision": 6,
            "current": 1,
            "created_at": "2026-12-12T18:04:11Z",
            "updated_at": "2026-12-12T18:05:10Z",
            "attempts": [],
            "permitted": [],
        ],
    ])
    // Third POST times out -> .unknown
    mock.enqueuePostError(URLError(.timedOut))

    let book = RunBook(transport: mock)
    let draft = RunCommandDraft.initial(for: runV3, action: .cancel)

    let out1 = await book.sendRunCommand(run: runV3, draft: draft, commandId: "0a1b2c3d4e5f60718293a4b5c6d7e8f9", expectedAttempt: 1)
    guard case let .stale(msg, freshRun, again, rereadErr) = out1 else {
        Issue.record("expected .stale, got \(out1)")
        return
    }
    #expect(msg.contains("revision 3"))
    #expect(freshRun?.revision == 5)
    #expect(again)
    #expect(rereadErr == nil)

    let out2 = await book.sendRunCommand(run: freshRun!, draft: draft, commandId: "11111111111111111111111111111111", expectedAttempt: 1)
    guard case let .done(stopped) = out2 else {
        Issue.record("expected .done, got \(out2)")
        return
    }
    #expect(stopped.status == .stopping)
    #expect(book.run(runV3.run)?.revision == 6)

    let out3 = await book.sendRunCommand(run: stopped, draft: draft, commandId: "22222222222222222222222222222222", expectedAttempt: 1)
    guard case let .unknown(unknownMsg) = out3 else {
        Issue.record("expected .unknown, got \(out3)")
        return
    }
    #expect(unknownMsg.contains("may have gone through"))
}

@Test func concernIdsStayUniqueAcrossQuarantinedRunsAndFleetChecks() {
    let r1 = Concern(j: JSON(any: ["docket": "D-1", "title": "Fix", "kind": "quarantined", "run": "aaaa", "text": "D-1/r1.1 stalled"]))
    let r2 = Concern(j: JSON(any: ["docket": "D-1", "title": "Fix", "kind": "quarantined", "run": "bbbb", "text": "D-1/r2.1 stalled"]))
    #expect(r1.id != r2.id)
    #expect(r1.targetRunId == "aaaa")

    let w1 = Concern(j: JSON(any: ["title": "mbp", "kind": "worker", "worker": "w111", "text": "Worker mbp is quarantined"]))
    let f1 = Concern(j: JSON(any: ["title": "mbp", "kind": "fleet", "check": "workers_reporting", "subject": "worker:w111", "text": "mbp hasn't reported"]))
    let f2 = Concern(j: JSON(any: ["title": "mbp", "kind": "fleet", "check": "stopped_streams", "subject": "worker:w111", "text": "mbp stopped stream"]))
    #expect(Set([w1.id, f1.id, f2.id]).count == 3)
    #expect(f1.targetWorkerId == "w111")

    let stopping = Concern(j: JSON(any: [
        "docket": "D-2", "title": "Fix", "kind": "quarantined", "run": "cccc", "alias": "D-2/r1",
        "text": "D-2/r1.1 stalled while stopping",
        "actions": ["wh run show D-2/r1", "wh run resolve D-2/r1 --as canceled --reason TEXT", "wh run mark-lost D-2/r1 --reason TEXT"],
    ]))
    #expect(stopping.prefersResolve)
    #expect(stopping.remoteQuarantinedWords == nil)

    let remote = Concern(j: JSON(any: [
        "docket": "S-61", "title": "Fix", "kind": "quarantined", "run": "dddd", "alias": "S-61/r1", "node": "studio",
        "text": "S-61/r1.1 stalled",
        "actions": ["wh run show S-61/r1"],
    ]))
    #expect(remote.remoteQuarantinedWords?.contains("S-61/r1") == true)
    #expect(remote.remoteQuarantinedWords?.contains("studio") == true)
}

@Test @MainActor func runBookFetchRunDetailDecodesPlacementAndAllocations() async throws {
    let placementUrl = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent()
        .appendingPathComponent("../../../tests/fixtures/execution/v1/m3/placement.json")
        .standardized
    let placementDoc = try #require(try JSONSerialization.jsonObject(with: Data(contentsOf: placementUrl)) as? [String: Any])
    let expObj = try #require(placementDoc["explanation"])

    let mock = MockFeedTransport()
    try mock.enqueueGet(200, body: [
        "run": "4051d2823e1702dd9c7ca6d0e8d1b08d",
        "alias": "D-62/r1",
        "docket": "D-62",
        "role": ["kind": "agent"],
        "desired": "run",
        "status": "queued",
        "revision": 1,
        "queue": [
            "code": "fair_share",
            "text": "Waiting · other runs took the free slots first this pass",
            "since": "2026-12-13T09:49:00.000Z",
            "stage": "queue",
        ],
        "project": "repo:acme/api",
        "priority": "normal",
        "created_at": "2026-12-13T09:49:00.000Z",
        "updated_at": "2026-12-13T10:00:00.000Z",
        "attempts": [],
        "permitted": ["cancel"],
        "allocations": [
            [
                "attempt": ["run": "4051d2823e1702dd9c7ca6d0e8d1b08d", "n": 1],
                "class": "slot:mbp",
                "amount": 1,
                "state": "held",
            ],
        ],
        "placement": expObj,
    ])

    let book = RunBook(transport: mock)
    let detail = try await book.fetchRunDetail("4051d2823e1702dd9c7ca6d0e8d1b08d")
    #expect(detail.run.alias == "D-62/r1")
    #expect(detail.run.permitted == [.cancel])
    #expect(detail.allocations.count == 1)
    #expect(detail.allocations[0].state == "held")
    #expect(detail.placement?.stage == .queue)
    #expect(detail.placement?.candidates.count == 3)
    #expect(detail.placement?.permits.count == 2)
    #expect(book.run("4051d2823e1702dd9c7ca6d0e8d1b08d")?.alias == "D-62/r1")
}

@Test @MainActor func runBookSendWorkerCommandHandlesDrainStaleAndRevoke() async throws {
    let feed = try loadFeedFixture()
    let snap = try #require(feed["snapshot"] as? [[String: Any]])
    let snapPage1 = try JSONDecoder().decode(FeedSnapshotPage.self, from: try jsonData(try #require((snap[0]["response"] as? [String: Any])?["body"])))
    let mbp: WorkerView = try #require(snapPage1.items.compactMap { if case let .worker(w) = $0.object, w.label == "mbp" { return w } else { return nil } }.first)

    var mbpDrainingObj = try #require(JSONSerialization.jsonObject(with: try JSONEncoder().encode(mbp)) as? [String: Any])
    mbpDrainingObj["state"] = "draining"
    mbpDrainingObj["revision"] = 7

    var mbpRevokedObj = mbpDrainingObj
    mbpRevokedObj["state"] = "revoked"
    mbpRevokedObj["revision"] = 8

    var mbpEnrolled2Obj = mbpDrainingObj
    mbpEnrolled2Obj["enrollment"] = 2

    let mock = MockFeedTransport()
    // 1. Drain succeeds -> updates worker in RunBook.
    try mock.enqueuePost(200, body: mbpDrainingObj)
    // 2. Revoke hits 409 stale_revision -> re-reads worker at enrollment 2.
    try mock.enqueuePost(409, body: [
        "error": ["code": "stale_revision", "message": "mbp enrolled again since enrollment 1."],
    ])
    try mock.enqueueGet(200, body: mbpEnrolled2Obj)
    // 3. Revoke at enrollment 2 succeeds -> removes worker from RunBook.
    try mock.enqueuePost(200, body: mbpRevokedObj)

    let book = RunBook(transport: mock)
    book.mergeWorker(mbp)

    let out1 = await book.sendWorkerCommand(worker: mbp, action: .drain, reason: "maintenance", commandId: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
    guard case let .done(drained) = out1 else {
        Issue.record("expected .done, got \(out1)")
        return
    }
    #expect(drained.state == .draining)
    #expect(book.worker(mbp.worker)?.state == .draining)

    let out2 = await book.sendWorkerCommand(worker: drained, action: .revoke, reason: "retired", commandId: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
    guard case let .stale(msg, fresh) = out2 else {
        Issue.record("expected .stale, got \(out2)")
        return
    }
    #expect(msg.contains("enrollment 1"))
    #expect(fresh?.enrollment == 2)

    let out3 = await book.sendWorkerCommand(worker: fresh!, action: .revoke, reason: "retired", commandId: "cccccccccccccccccccccccccccccccc")
    guard case let .done(revoked) = out3 else {
        Issue.record("expected .done, got \(out3)")
        return
    }
    #expect(revoked.state == .revoked)
    #expect(book.worker(mbp.worker) == nil)
}

// MARK: - Round 1 review regressions

@Test @MainActor func runBookResetDuringInFlightPollDropsStaleResultAndResnapshots() async throws {
    let feed = try loadFeedFixture()
    let snap = try #require(feed["snapshot"] as? [[String: Any]])
    let body = try #require((snap[0]["response"] as? [String: Any])?["body"] as? [String: Any])
    let items = try #require(body["items"] as? [[String: Any]])
    let obj = try #require(items[0]["object"] as? [String: Any])
    let oneSnap: [String: Any] = [
        "cursor": "c1.3f9a2c4e5b6d7081.1342",
        "items": [[
            "seq": 1342,
            "subject": ["kind": "run", "run": obj["run"]!],
            "op": "upsert",
            "revision": 3,
            "object": obj,
        ]],
    ]

    let mock = MockFeedTransport()
    try mock.enqueueGet(200, body: oneSnap)
    try mock.enqueueGet(200, body: [
        "changes": [],
        "next": "c1.3f9a2c4e5b6d7081.1350",
        "more": false,
    ], delayMs: 250)
    try mock.enqueueGet(200, body: oneSnap)

    let book = RunBook(transport: mock)
    try await book.syncStep()
    #expect(book.runs.count == 1)

    let poll = Task { try await book.pollChanges(waitMs: 25_000) }
    try await Task.sleep(for: .milliseconds(40))
    book.resetAndResnapshot()
    #expect(book.cursor == nil)
    #expect(book.runs.isEmpty)

    _ = try await poll.value
    // The stale poll from before reset must not restore cursor or leave the book stuck without a snapshot.
    #expect(book.cursor == nil)
    #expect(book.runs.isEmpty)
    #expect(book.resnapshotting)
    #expect(!book.hasSnapshot)

    // The next syncStep takes a fresh snapshot and restores live state.
    try await book.syncStep()
    #expect(book.hasSnapshot)
    #expect(!book.resnapshotting)
    #expect(book.cursor == "c1.3f9a2c4e5b6d7081.1342")
    #expect(book.runs.count == 1)
}

@Test @MainActor func runBookIdenticalDetailGetsDoNotBumpVersion() async throws {
    let feed = try loadFeedFixture()
    let snap = try #require(feed["snapshot"] as? [[String: Any]])
    let body = try #require((snap[0]["response"] as? [String: Any])?["body"] as? [String: Any])
    let items = try #require(body["items"] as? [[String: Any]])
    let obj = try #require(items[0]["object"] as? [String: Any])
    let id = try #require(obj["run"] as? String)
    let oneSnap: [String: Any] = [
        "cursor": "c1.3f9a2c4e5b6d7081.1342",
        "items": [[
            "seq": 1342,
            "subject": ["kind": "run", "run": id],
            "op": "upsert",
            "revision": 3,
            "object": obj,
        ]],
    ]

    let mock = MockFeedTransport()
    let changes = try #require(feed["changes"] as? [[String: Any]])
    let ch0 = try #require((changes[0]["response"] as? [String: Any])?["body"])
    try mock.enqueueGet(200, body: oneSnap)
    try mock.enqueueGet(200, body: obj)
    try mock.enqueueGet(200, body: obj)
    try mock.enqueueGet(200, body: obj)
    try mock.enqueueGet(200, body: ch0)

    let book = RunBook(transport: mock)
    try await book.syncStep()

    let initialRunVersion = book.runVersion(id)
    let initialFeedVersion = book.feedRunVersion(id)
    let initialBookVersion = book.version
    for _ in 0 ..< 3 {
        _ = try await book.fetchRunDetail(id)
        #expect(book.runVersion(id) == initialRunVersion)
        #expect(book.feedRunVersion(id) == initialFeedVersion)
        #expect(book.version == initialBookVersion)
    }

    // A feed change for this run DOES bump feedRunVersion so RunDetailView refreshes placement.
    try await book.syncStep()
    #expect(book.feedRunVersion(id) == initialFeedVersion + 1)
}

@Test @MainActor func runBookGetDoesNotOverwriteNewerFeedObjectAtSameRevision() async throws {
    let feed = try loadFeedFixture()
    let snap = try #require(feed["snapshot"] as? [[String: Any]])
    let changes = try #require(feed["changes"] as? [[String: Any]])
    let snapBody1 = try #require((snap[0]["response"] as? [String: Any])?["body"] as? [String: Any])
    let snapBody2 = try #require((snap[1]["response"] as? [String: Any])?["body"] as? [String: Any])
    let ch0Body = try #require((changes[0]["response"] as? [String: Any])?["body"] as? [String: Any])
    let items = try #require(snapBody1["items"] as? [[String: Any]])
    let olderRun = try #require(items[0]["object"] as? [String: Any])
    let runId = try #require(olderRun["run"] as? String)
    let olderMbp = try #require(items.first { ($0["subject"] as? [String: Any])?["kind"] as? String == "worker" && ($0["object"] as? [String: Any])?["label"] as? String == "mbp" }?["object"] as? [String: Any])
    let studio = try #require(items.first { ($0["subject"] as? [String: Any])?["kind"] as? String == "worker" && ($0["object"] as? [String: Any])?["label"] as? String == "studio" }?["object"] as? [String: Any])
    var staleMbp = olderMbp
    // Same revision as the draining+unreachable feed change, but stale active+current fields.
    staleMbp["revision"] = 7
    var freshStudio = studio
    freshStudio["capacity"] = ["slots_free": 2, "slots_total": 8]

    let mock = MockFeedTransport()
    try mock.enqueueGet(200, body: snapBody1)
    try mock.enqueueGet(200, body: snapBody2)
    try mock.enqueueGet(200, body: ch0Body)
    try mock.enqueueGet(200, body: olderRun) // stale detail GET at same revision 3 (observation: current)
    try mock.enqueueGet(200, body: ["workers": [staleMbp, freshStudio]]) // stale mbp + fresher capacity on studio

    let book = RunBook(transport: mock)
    try await book.syncStep() // snapshot
    try await book.syncStep() // changes: run rev 3 -> unreachable; mbp rev 7 -> draining + unreachable

    #expect(book.run(runId)?.currentAttempt?.observation.isUnreachable == true)
    _ = try await book.fetchRunDetail(runId)
    #expect(book.run(runId)?.currentAttempt?.observation.isUnreachable == true)

    let mbpBefore = try #require(book.orderedWorkers.first { $0.label == "mbp" })
    #expect(mbpBefore.state == .draining)
    #expect(mbpBefore.observation.isUnreachable)

    await book.refreshWorkers()
    let mbpAfter = try #require(book.orderedWorkers.first { $0.label == "mbp" })
    #expect(mbpAfter.state == .draining)
    #expect(mbpAfter.observation.isUnreachable)
    // Heartbeat-only capacity update on a matching-quality worker still applies.
    let studioAfter = try #require(book.orderedWorkers.first { $0.label == "studio" })
    #expect(studioAfter.capacity?.slotsFree == 2)
}

@Test @MainActor func runBookOneUndecodableItemDoesNotWedgeFeedOrSnapshot() async throws {
    let feed = try loadFeedFixture()
    let snap = try #require(feed["snapshot"] as? [[String: Any]])
    let snapBody1 = try #require((snap[0]["response"] as? [String: Any])?["body"] as? [String: Any])
    let items = try #require(snapBody1["items"] as? [[String: Any]])
    let goodRunItem = items[0]
    let goodWorkerItem = try #require(items.first { ($0["subject"] as? [String: Any])?["kind"] as? String == "worker" })
    let goodRunObj = try #require(goodRunItem["object"] as? [String: Any])
    let runId = try #require(goodRunObj["run"] as? String)

    // Snapshot page with 1 malformed worker item and 1 valid run item.
    var badSnapWorkerObj = try #require(goodWorkerItem["object"] as? [String: Any])
    badSnapWorkerObj["revision"] = "broken"
    let snapWithBadItem: [String: Any] = [
        "cursor": "c1.3f9a2c4e5b6d7081.1342",
        "items": [
            [
                "seq": 1341,
                "subject": goodWorkerItem["subject"]!,
                "op": "upsert",
                "revision": 1,
                "object": badSnapWorkerObj,
            ],
            goodRunItem,
        ],
    ]

    // Changes page with 1 malformed run update (revision as string) and 1 valid worker upsert.
    var badRunObj = goodRunObj
    badRunObj["revision"] = "4"
    let changesWithBadItem: [String: Any] = [
        "changes": [
            [
                "seq": 1343,
                "subject": ["kind": "run", "run": runId],
                "op": "upsert",
                "revision": 4,
                "object": badRunObj,
            ],
            [
                "seq": 1344,
                "subject": goodWorkerItem["subject"]!,
                "op": "upsert",
                "revision": 2,
                "object": goodWorkerItem["object"]!,
            ],
        ],
        "next": "c1.3f9a2c4e5b6d7081.1344",
        "more": false,
    ]
    let emptyNext: [String: Any] = [
        "changes": [],
        "next": "c1.3f9a2c4e5b6d7081.1344",
        "more": false,
    ]

    let mock = MockFeedTransport()
    try mock.enqueueGet(200, body: snapWithBadItem)
    try mock.enqueueGet(200, body: changesWithBadItem)
    try mock.enqueueGet(200, body: emptyNext)

    let book = RunBook(transport: mock)
    // Snapshot succeeds despite the malformed worker item and loads the valid run.
    try await book.syncStep()
    #expect(book.hasSnapshot)
    #expect(book.runs[runId] != nil)
    #expect(book.workers.isEmpty)

    // Poll advances cursor past the malformed run, drops the stale cached run, and applies the valid worker.
    let feedVerBefore = book.feedRunVersion(runId)
    _ = try await book.pollChanges()
    #expect(book.cursor == "c1.3f9a2c4e5b6d7081.1344")
    #expect(book.runs[runId] == nil)
    #expect(book.feedRunVersion(runId) > feedVerBefore)
    #expect(book.workers.count == 1)

    // Subsequent poll succeeds from the advanced cursor.
    _ = try await book.pollChanges()
    #expect(book.cursor == "c1.3f9a2c4e5b6d7081.1344")
}

@Test @MainActor func runBookLoadDocketRunsMergesOlderHistoryWithoutOverwritingFeed() async throws {
    let feed = try loadFeedFixture()
    let snap = try #require(feed["snapshot"] as? [[String: Any]])
    let changes = try #require(feed["changes"] as? [[String: Any]])
    let snapBody1 = try #require((snap[0]["response"] as? [String: Any])?["body"] as? [String: Any])
    let snapBody2 = try #require((snap[1]["response"] as? [String: Any])?["body"] as? [String: Any])
    let ch0Body = try #require((changes[0]["response"] as? [String: Any])?["body"] as? [String: Any])
    let items = try #require(snapBody1["items"] as? [[String: Any]])
    let recentRunObj = try #require(items[0]["object"] as? [String: Any])
    let recentRunId = try #require(recentRunObj["run"] as? String)

    // An older ended run (>7 days old) not present in the 7-day feed snapshot.
    let olderEndedRun: [String: Any] = [
        "run": "11111111111111111111111111111111",
        "alias": "D-12/r1",
        "docket": "D-12",
        "role": ["kind": "agent"],
        "desired": "run",
        "status": "ended",
        "revision": 4,
        "outcome": "completed",
        "created_at": "2026-11-01T10:00:00Z",
        "updated_at": "2026-11-01T10:30:00Z",
        "attempts": [],
        "permitted": [],
    ]

    let mock = MockFeedTransport()
    try mock.enqueueGet(200, body: snapBody1)
    try mock.enqueueGet(200, body: snapBody2)
    try mock.enqueueGet(200, body: ch0Body) // flips recentRun to unreachable at rev 3
    // Docket history GET returns both the older ended run and an older-observation copy of recentRun.
    try mock.enqueueGet(200, body: [
        "runs": [recentRunObj, olderEndedRun],
        "next": "11111111111111111111111111111111",
    ])

    let book = RunBook(transport: mock)
    try await book.syncStep() // snapshot (only 7-day run)
    try await book.syncStep() // changes (recentRun -> unreachable)
    #expect(book.runs(for: "D-12").count == 1)

    await book.loadDocketRuns("D-12")
    let all = book.runs(for: "D-12")
    #expect(all.count == 2)
    #expect(all.map(\.alias) == ["D-12/r2", "D-12/r1"])
    // Feed-held run MUST NOT be overwritten by the docket history GET.
    #expect(book.run(recentRunId)?.currentAttempt?.observation.isUnreachable == true)
    #expect(book.docketHasMoreRuns("D-12") == true)
    #expect(mock.calls.last?.path == "/api/v1/runs?docket=D-12&status=all&limit=200")
}

@Test @MainActor func runBookBackoffHonorsRetryAfterMsAndJitter() async throws {
    // Backoff without retry_after_ms jitters around base (±20%).
    let low = RunBook.backoffSeconds(base: 2.0, retryAfterMs: nil, jitterUnit: 0.0)
    let high = RunBook.backoffSeconds(base: 2.0, retryAfterMs: nil, jitterUnit: 1.0)
    #expect(abs(low - 1.6) < 1e-9)
    #expect(abs(high - 2.4) < 1e-9)
    #expect(low < high)

    // With retry_after_ms on 503, never sleeps less than retry_after_ms and adds small jitter.
    let retryLow = RunBook.backoffSeconds(base: 1.0, retryAfterMs: 4000, jitterUnit: 0.0)
    let retryHigh = RunBook.backoffSeconds(base: 1.0, retryAfterMs: 4000, jitterUnit: 1.0)
    #expect(retryLow >= 4.0)
    #expect(retryHigh > retryLow)
    #expect(retryHigh <= 4.5)

    // 503 response carries retry_after_ms through FeedSyncError.http.
    let mock = MockFeedTransport()
    try mock.enqueueGet(503, body: [
        "error": [
            "code": "admission_pressure",
            "message": "Busy; try again shortly.",
            "retry_after_ms": 2500,
        ],
    ])
    let book = RunBook(transport: mock)
    do {
        try await book.takeSnapshot()
        Issue.record("expected 503 error")
    } catch let FeedSyncError.http(status, _, retryAfterMs) {
        #expect(status == 503)
        #expect(retryAfterMs == 2500)
    }

    // sleepOrWake handles zero-duration sleeps and immediate nudges without hanging or double-resuming.
    for _ in 0 ..< 20 {
        await book.sleepOrWake(seconds: 0)
    }
    let waiter = Task { await book.sleepOrWake(seconds: 5.0) }
    try await Task.sleep(for: .milliseconds(20))
    book.nudge()
    await waiter.value
}
