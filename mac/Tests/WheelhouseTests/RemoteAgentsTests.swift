import Foundation
import Testing
@testable import Wheelhouse

// An agent another Mac's worker runs: its docket's `live` is null, and its
// run says what it's doing (web/src/bindings.ts has the same rules).

private func run(state: Any = "idle", phase: String = "running", binding: String = "live", status: String = "running", seen: String = "current", prompt: Any = NSNull(), blocked: Bool = false, live: Bool = true) throws -> RunState {
    var b: [String: Any] = [
        "binding": "b1", "attempt": ["run": "r1", "n": 1], "generation": 1, "worker": "w2", "runtime": "rex", "instance": "i1",
        "session": "api", "block": "block:1", "label": "S-7", "state": binding,
    ]
    if blocked { b["blocked_by"] = ["delivery": "n1", "state": "unclear"] }
    var r: [String: Any] = [
        "run": "r1", "alias": "S-7/r1", "docket": "S-7", "role": ["kind": "agent"], "desired": "run", "status": status, "revision": 5, "current": 1,
        "created_at": "2026-12-01T10:00:00Z", "updated_at": "2026-12-01T10:00:00Z",
        "attempts": [[
            "attempt": ["run": "r1", "n": 1], "alias": "S-7/r1.1", "worker": "w2", "worker_label": "laptop", "phase": phase,
            "observation": ["quality": "current"], "revision": 3, "binding": b, "created_at": "2026-12-01T10:00:00Z",
        ] as [String: Any]],
    ]
    if live { r["live"] = ["state": state, "prompt": prompt, "seen": ["quality": seen]] }
    return try JSONDecoder().decode(RunState.self, from: JSONSerialization.data(withJSONObject: r))
}

private func workers(kind: String = "host") throws -> [String: WorkerView] {
    let w: [String: Any] = [
        "worker": "w2", "label": "laptop", "kind": kind, "state": "active", "enrollment": 1, "revision": 1, "observation": ["quality": "current"],
        "charged": 1, "grant": ["revision": 1, "roles": ["agent"], "projects": ["*"], "max_slots": 4, "trust": "owner"], "pools": [String](), "runtimes": [Any](), "attempts": [Any](),
    ]
    return ["w2": try JSONDecoder().decode(WorkerView.self, from: JSONSerialization.data(withJSONObject: w))]
}

private func agent(host: String? = "worker:laptop", block: String = "block:1", live: Bool = false, on: Bool = true) throws -> DocketAgent {
    var a: [String: Any] = ["app": "claude-code", "block": block, "pane": "S-7", "on": on, "live": NSNull()]
    if let host { a["host"] = host }
    if live { a["live"] = ["block": block, "state": "idle"] }
    return DocketAgent(j: try JSON.parse(JSONSerialization.data(withJSONObject: a)))
}

private func one(_ r: RunState) throws -> RemoteAgent { try #require(RemoteAgent.all([r], workers: workers()).first) }

@Test func aWorkersAgentIsRunningThoughItsDocketHasNoLive() throws {
    let remote = RemoteAgent.all([try run(state: "done")], workers: try workers())
    let r = try #require(RemoteAgent.of(try agent(), in: remote))
    #expect(r.words == "Idle on laptop")
    #expect(r.refuses("Claude Code") == nil)
    // Found by its binding too, never by its worker alone.
    #expect(RemoteAgent.of(try agent(block: "b1"), in: remote) != nil)
    #expect(RemoteAgent.of(try agent(block: "block:2"), in: remote) == nil)
    #expect(RemoteAgent.of(try agent(host: "worker:other"), in: remote) == nil)
}

@Test func anAgentOfThisHubIsNeverTakenForARemoteOne() throws {
    #expect(RemoteAgent.all([try run()], workers: try workers(kind: "embedded")).isEmpty)
    #expect(RemoteAgent.all([try run()], workers: [:]).isEmpty)
    #expect(RemoteAgent.all([try run(status: "ended")], workers: try workers()).isEmpty)
    #expect(RemoteAgent.all([try run(binding: "released")], workers: try workers()).isEmpty)
    let remote = RemoteAgent.all([try run()], workers: try workers())
    #expect(RemoteAgent.of(try agent(live: true), in: remote) == nil)
    #expect(RemoteAgent.of(try agent(on: false), in: remote) == nil)
    #expect(RemoteAgent.of(try agent(host: nil), in: remote) == nil)
}

@Test func aRemoteAgentTakesAMessageOnlyBetweenTurns() throws {
    let working = try one(try run(state: "working"))
    #expect(working.words == "Working on laptop")
    #expect(working.refuses("Claude Code") == "Claude Code is busy on laptop: message it when its turn ends")
    let asks = try one(try run(state: "blocked", prompt: ["record": "x", "kind": "permission", "digest": "d", "updated_at": "2026-12-01T10:00:00Z"]))
    #expect(asks.icon == .blocked && asks.words == "Needs you on laptop" && asks.refuses("Claude Code") != nil)
    let gone = try one(try run(seen: "unreachable"))
    #expect(gone.words == "Not heard from laptop" && gone.refuses("Claude Code") != nil && !gone.ready)
    #expect(try one(try run(blocked: true)).refuses("Claude Code")?.contains("may have gone in") == true)
    let opening = try one(try run(state: NSNull(), phase: "starting", binding: "pending"))
    #expect(opening.words == "Starting on laptop" && opening.refuses("Claude Code") != nil)
    // Only the feed's copy yet, which doesn't say what it's doing: running, not gone.
    #expect(try one(try run(live: false)).words == "Running on laptop")
}

/// Answers each path from a list, and says what was asked.
private final class Hub: RunFeedTransport, @unchecked Sendable {
    private let lock = NSLock()
    private var said: [Data]
    private(set) var asked: [String] = []
    init(_ said: [Any]) throws { self.said = try said.map { try JSONSerialization.data(withJSONObject: $0) } }
    func get(_ path: String, longPoll _: Bool) async throws -> HubClient.RawResponse {
        lock.withLock {
            asked.append(path)
            return said.isEmpty ? .init(status: 500, data: Data(), etag: nil) : .init(status: 200, data: said.removeFirst(), etag: nil)
        }
    }
    func post(_: String, body _: [String: Any], timeout _: TimeInterval) async throws -> HubClient.RawResponse { .init(status: 500, data: Data(), etag: nil) }
}

private func object(_ x: some Encodable) throws -> Any { try JSONSerialization.jsonObject(with: JSONEncoder().encode(x)) }

@Test @MainActor func theFeedSaysWhichAgentsAreRemoteAndAReadSaysWhatTheyDo() async throws {
    let w = try #require(try workers()["w2"])
    let snapshot: [String: Any] = try [
        "cursor": "c1.3f9a2c4e5b6d7081.2", "page": NSNull(),
        "items": [
            ["seq": 1, "subject": ["kind": "run", "run": "r1"], "op": "upsert", "revision": 5, "object": object(run(live: false))],
            ["seq": 2, "subject": ["kind": "worker", "worker": "w2"], "op": "upsert", "revision": 1, "object": object(w)],
        ],
    ]
    let hub = try Hub([snapshot, ["runs": [object(run(state: "working"))]]])
    let book = RunBook(transport: hub)
    await book.loadLiveRuns("S-7")
    #expect(hub.asked.isEmpty) // No agents on another Mac: nothing to ask.
    try await book.syncStep()
    #expect(book.remoteAgents(for: "S-7").map(\.words) == ["Running on laptop"])
    await book.loadLiveRuns("S-7")
    #expect(hub.asked.last == "/api/v1/runs?docket=S-7&status=live")
    #expect(book.remoteAgents(for: "S-7").map(\.words) == ["Working on laptop"])
    // A read that fails keeps what was last known.
    await book.loadLiveRuns("S-7")
    #expect(book.remoteAgents(for: "S-7").map(\.words) == ["Working on laptop"])
}
