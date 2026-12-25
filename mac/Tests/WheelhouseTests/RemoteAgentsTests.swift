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

@Test func remotePromptDecodingTapsAnsweredAndDeliveryBlock() throws {
    let r = try run(
        state: "blocked",
        prompt: [
            "record": "rec-42",
            "updated_at": "2026-12-01T10:05:00Z",
            "kind": "permission",
            "words": "Run cargo test?",
            "digest": "sha256:abc123",
        ],
        blocked: true
    )
    let ra = try one(r)
    #expect(ra.generation == 1)
    #expect(ra.prompt?.record == "rec-42")
    #expect(ra.prompt?.updatedAt == "2026-12-01T10:05:00Z")
    #expect(ra.prompt?.digest == "sha256:abc123")
    #expect(ra.blockedBy?.delivery == "n1")
    #expect(ra.deliveryBlock?.delivery == "n1")
    // No dead-end "web app" copy anywhere in refuses().
    #expect(ra.refuses("Claude Code")?.contains("web app") == false)

    let ask = try #require(ra.promptAsk(docket: "S-7"))
    #expect(ask.digest == "sha256:abc123")
    #expect(ask.wordsText == "Run cargo test?")

    var taps = PromptTaps(makeNonce: { "0123456789abcdef0123456789abcdef" })
    let n1 = taps.tap(ask, choice: .approve)
    #expect(n1 == "0123456789abcdef0123456789abcdef")
    // Double tap while in flight is ignored.
    #expect(taps.tap(ask, choice: .approve) == nil)
    taps.done()
    // "Check again" replays the exact same nonce for the same prompt & choice.
    #expect(taps.again(ask, choice: .approve) == n1)
    taps.done()
    #expect(taps.again(ask, choice: .deny) == nil)

    let confirmed = RemoteAnswered.parse(
        status: 200,
        data: try JSONSerialization.data(withJSONObject: ["result": "confirmed", "cleared": true]),
        ask: ask,
        choice: .approve
    )
    #expect(confirmed.isSettled)
    #expect(confirmed.headline.contains("Approved"))

    let stale = RemoteAnswered.parse(
        status: 409,
        data: try JSONSerialization.data(withJSONObject: ["result": "stale", "why": "Prompt changed."]),
        ask: ask,
        choice: .approve
    )
    #expect(!stale.isSettled)
    if case .stale = stale {} else { Issue.record("expected .stale") }

    let uncertain = RemoteAnswered.parse(
        status: 502,
        data: try JSONSerialization.data(withJSONObject: ["result": "uncertain"]),
        ask: ask,
        choice: .approve
    )
    if case .uncertain = uncertain {} else { Issue.record("expected .uncertain") }

    // T11 structured 502 / 409 parsing.
    let del502 = RemoteDelivered.parse(
        status: 502,
        data: try JSONSerialization.data(withJSONObject: ["error": "Timed out. It may have gone in.", "delivery": "d999", "binding": "b1"]),
        binding: "b1",
        nonce: "fallback"
    )
    #expect(del502 == .unclear(words: "Timed out. It may have gone in.", binding: "b1", delivery: "d999"))

    let del409 = RemoteDelivered.parse(
        status: 409,
        data: try JSONSerialization.data(withJSONObject: ["error": "Blocked by earlier message", "delivery": "d888", "binding": "b1"]),
        binding: "b1",
        nonce: "fallback"
    )
    #expect(del409 == .blocked(words: "Blocked by earlier message", binding: "b1", delivery: "d888"))

    let steered = RemoteDelivered.parse(
        status: 200,
        data: try JSONSerialization.data(withJSONObject: ["ok": true, "delivery": "d777", "steered": true]),
        binding: "b1",
        nonce: "fallback"
    )
    #expect(steered == .delivered(delivery: "d777", steered: true))
}

@Test func remoteAgentMostUrgentAndCanSteer() throws {
    let idle = try one(try run(state: "idle"))
    let working = try one(try run(state: "working"))
    let blocked = try one(try run(state: "blocked", prompt: ["record": "r", "kind": "permission", "digest": "d", "updated_at": "2026-12-01T10:00:00Z"]))
    #expect(RemoteAgent.mostUrgent(in: [idle, working])?.state == .working)
    #expect(RemoteAgent.mostUrgent(in: [idle, working, blocked])?.waiting == true)
    #expect(working.canSteer(fallbackApp: "claude-code") == true)
    #expect(working.canSteer(fallbackApp: "pi") == false)
    #expect(idle.canSteer(fallbackApp: "claude-code") == false)
}

@Test @MainActor func remotePromptsFlowIntoInboxNeedsYouCountAndSavedViewWorkerFilter() throws {
    let rawState: [String: Any] = [
        "dockets": [[
            "id": "S-42",
            "title": "Remote refactor",
            "status": "in_progress",
            "protocol": "agent",
            "created_at": "2026-12-01T10:00:00Z",
            "updated_at": "2026-12-01T10:05:00Z",
            "remote_live": [
                "block": "block:9",
                "app": "claude-code",
                "state": "blocked",
                "worker": "mbp",
                "host": "worker:mbp",
                "binding": "b99",
                "run": "r99",
                "alias": "S-42/r1",
                "generation": 2,
                "remote": true,
                "prompt": [
                    "record": "rec-9",
                    "updated_at": "2026-12-01T10:05:00Z",
                    "kind": "permission",
                    "words": "Approve rm -rf tmp?",
                    "digest": "sha256:999",
                ],
            ],
            "remote_agents": [[
                "block": "block:9",
                "app": "claude-code",
                "state": "blocked",
                "worker": "mbp",
                "host": "worker:mbp",
                "binding": "b99",
                "run": "r99",
                "alias": "S-42/r1",
                "generation": 2,
                "remote": true,
                "prompt": [
                    "record": "rec-9",
                    "updated_at": "2026-12-01T10:05:00Z",
                    "kind": "permission",
                    "words": "Approve rm -rf tmp?",
                    "digest": "sha256:999",
                ],
            ]],
        ]],
        "asks": [[
            "docket": "S-42",
            "what": "blocked",
            "kind": "permission",
            "msg": "Approve rm -rf tmp?",
            "remote": true,
            "binding": "b99",
            "worker": "mbp",
            "run": "r99",
            "alias": "S-42/r1",
            "generation": 2,
            "record": "rec-9",
            "updated_at": "2026-12-01T10:05:00Z",
            "prompt_digest": "sha256:999",
        ]],
        "attention": [[
            "kind": "prompt",
            "docket": "S-42",
            "title": "Remote refactor",
            "run": "r99",
            "alias": "S-42/r1",
            "binding": "b99",
            "generation": 2,
            "worker": "mbp",
            "text": "Approve rm -rf tmp?",
            "at": "2026-12-01T10:05:00Z",
            "prompt": [
                "record": "rec-9",
                "updated_at": "2026-12-01T10:05:00Z",
                "kind": "permission",
                "words": "Approve rm -rf tmp?",
                "digest": "sha256:999",
            ],
        ]],
    ]
    let state = HubState(try JSON.parse(JSONSerialization.data(withJSONObject: rawState)))
    let inbox = Store.inbox(state)
    // Deduplicated across attention + asks + remote_agents into a single primary blocked InboxItem.
    #expect(inbox.count == 1)
    #expect(inbox[0].id == "rp:b99")
    #expect(inbox[0].kind == .blocked)
    #expect(inbox[0].remotePrompt?.binding == "b99")
    #expect(inbox[0].remotePrompt?.digest == "sha256:999")
    #expect(Store.urgent(state) == 1)
    #expect(Notifier.needsYouCount(items: inbox) == 1)
    #expect(Keymap.needsYouCount(inbox, snoozed: []) == 1)
    // Deduplicated out of Concerns so it isn't shown twice.
    #expect(Store.concerns(state, inbox: inbox).isEmpty)

    // SavedView worker filter & docketNeedsYou parity.
    let d = try #require(state.byId["S-42"])
    #expect(UiPrefs.docketNeedsYou(d, state: state))
    let viewMatch = SavedView(id: "mbp", name: "MBP", builtin: false, filters: SavedViewFilters(worker: "mbp"), groupBy: .attention, orderBy: .updated, layout: .list)
    let viewMiss = SavedView(id: "mini", name: "Mini", builtin: false, filters: SavedViewFilters(worker: "mini"), groupBy: .attention, orderBy: .updated, layout: .list)
    #expect(UiPrefs.matches(d, view: viewMatch, state: state))
    #expect(!UiPrefs.matches(d, view: viewMiss, state: state))
    #expect(viewMatch.filters.toJSONDict()["worker"] as? String == "mbp")
}

@Test @MainActor func runBookFollowsProviderSubjectsOnFeed() async throws {
    let providerObj: [String: Any] = [
        "provider": "p1",
        "label": "docker-eu",
        "kind": "container",
        "state": "active",
        "enrollment": 1,
        "revision": 3,
        "observation": ["quality": "current"],
        "grant": ["revision": 1, "roles": ["agent"], "projects": ["*"], "pools": ["docker-eu:default"], "max_slots": 8, "trust": "sandbox", "labels": []],
        "pools": [],
        "attempts": [],
    ]
    let snapshot: [String: Any] = [
        "cursor": "c1.3f9a2c4e5b6d7081.10",
        "items": [[
            "seq": 10,
            "subject": ["kind": "provider", "provider": "p1"],
            "op": "upsert",
            "revision": 3,
            "object": providerObj,
        ]],
    ]
    let hub = try Hub([snapshot])
    let book = RunBook(transport: hub)
    try await book.syncStep()
    #expect(hub.asked.first?.contains("provider") == true)
    #expect(book.orderedProviders.count == 1)
    #expect(book.provider("p1")?.label == "docker-eu")
}

@Test func hubClientDetectsLoopbackAndGatesClientMacOnRemoteHub() throws {
    #expect(HubClient.isLocal(url: try #require(URL(string: "http://127.0.0.1:7500"))))
    #expect(HubClient.isLocal(url: try #require(URL(string: "http://localhost:7500"))))
    #expect(HubClient.isLocal(url: try #require(URL(string: "http://LOCALHOST:7500"))))
    #expect(HubClient.isLocal(url: try #require(URL(string: "http://[::1]:7500"))))
    #expect(!HubClient.isLocal(url: try #require(URL(string: "https://studio.tailnet.ts.net"))))
    #expect(!HubClient.isLocal(url: try #require(URL(string: "http://100.64.0.12:7500"))))

    // Only local loopback hubs receive `?client=mac` so remote Mac clients never suppress Studio's notifications.
    #expect(HubClient.eventsPath(notifies: true, isLocalHub: true) == "/api/events?client=mac")
    #expect(HubClient.eventsPath(notifies: false, isLocalHub: true) == "/api/events")
    #expect(HubClient.eventsPath(notifies: true, isLocalHub: false) == "/api/events")
    #expect(HubClient.eventsPath(notifies: false, isLocalHub: false) == "/api/events")
}

@Test @MainActor func storeResetForHubSwitchClearsCachedStateAndResetsRunBook() throws {
    let store = Store()
    let nav = Nav.main
    nav.select("D-99", in: .active)
    nav.current = "D-99"
    let epochBefore = store.epoch
    let trafficBefore = store.trafficResets

    store.resetForHubSwitch(clearNav: true)

    #expect(store.state == nil)
    #expect(!store.hasState)
    #expect(store.inbox.isEmpty)
    #expect(store.concerns.isEmpty)
    #expect(store.urgent == 0)
    #expect(store.epoch == epochBefore + 1)
    #expect(store.trafficResets == trafficBefore + 1)
    #expect(nav.selected(.active) == nil)
    #expect(nav.current == nil)
    #expect(store.runBook.cursor == nil)
    #expect(store.runBook.resnapshotting == true)
}

@Test func hubAddressDraftIsolatesTypingFromPersistedAddressAndEnablesConnect() {
    var state = HubAddressDraft(persisted: HubClient.defaultAddress)
    #expect(state.draft == HubClient.defaultAddress)
    #expect(!state.canConnect(currentBase: HubClient.defaultAddress))

    // Typing a half-typed remote URL modifies only `draft`, leaving `persisted` untouched and enabling Connect.
    state.draft = "https://studio.tailnet.ts.net/"
    #expect(state.persisted == HubClient.defaultAddress)
    #expect(state.canConnect(currentBase: HubClient.defaultAddress))
    #expect(HubAddressDraft.normalized(state.draft) == "https://studio.tailnet.ts.net")

    // Committing normalizes and updates `persisted`, disabling Connect once `currentBase` matches.
    let committed = state.commit()
    #expect(committed == "https://studio.tailnet.ts.net")
    #expect(state.persisted == "https://studio.tailnet.ts.net")
    #expect(!state.canConnect(currentBase: "https://studio.tailnet.ts.net/"))

    // Clearing draft falls back to the local default address and enables Connect when currently remote.
    state.draft = "   "
    #expect(HubAddressDraft.normalized(state.draft) == HubClient.defaultAddress)
    #expect(state.canConnect(currentBase: "https://studio.tailnet.ts.net"))
}

private final class SwitchingTransport: RunFeedTransport, @unchecked Sendable {
    private let lock = NSLock()
    private var callCount = 0
    private var firstStarted: CheckedContinuation<Void, Never>?
    private var firstGate: CheckedContinuation<Void, Never>?
    private var firstHasStarted = false
    private var gateReleased = false
    private let snapshotData: Data

    init() throws {
        let snap: [String: Any] = ["cursor": "c1.new.1", "items": [Any]()]
        snapshotData = try JSONSerialization.data(withJSONObject: snap)
    }

    func waitForFirstCall() async {
        await withCheckedContinuation { cont in
            let ready = lock.withLock { () -> Bool in
                if firstHasStarted { return true }
                firstStarted = cont
                return false
            }
            if ready { cont.resume() }
        }
    }

    func releaseFirstCallWithCancelledError() {
        let cont = lock.withLock { () -> CheckedContinuation<Void, Never>? in
            gateReleased = true
            let c = firstGate
            firstGate = nil
            return c
        }
        cont?.resume()
    }

    func get(_ path: String, longPoll _: Bool) async throws -> HubClient.RawResponse {
        let idx = lock.withLock { () -> Int in
            callCount += 1
            return callCount
        }
        if idx == 1 {
            // Simulate an in-flight old-hub request that fails with URLError(.cancelled) after hub switch.
            let notify = lock.withLock { () -> CheckedContinuation<Void, Never>? in
                firstHasStarted = true
                let c = firstStarted
                firstStarted = nil
                return c
            }
            notify?.resume()
            await withCheckedContinuation { cont in
                let already = lock.withLock { () -> Bool in
                    if gateReleased { return true }
                    firstGate = cont
                    return false
                }
                if already { cont.resume() }
            }
            throw URLError(.cancelled)
        }
        if path.contains("/snapshot") {
            return .init(status: 200, data: snapshotData, etag: nil)
        }
        try await Task.sleep(for: .seconds(60))
        return .init(status: 200, data: Data("{\"cursor\":\"c1.new.1\",\"items\":[],\"more\":false}".utf8), etag: nil)
    }

    func post(_: String, body _: [String: Any], timeout _: TimeInterval) async throws -> HubClient.RawResponse {
        .init(status: 200, data: Data(), etag: nil)
    }
}

@Test @MainActor func runBookCancelledOldHubErrorDoesNotClobberNewHubState() async throws {
    let transport = try SwitchingTransport()
    let book = RunBook(transport: transport)
    book.start()
    await transport.waitForFirstCall()

    // Switch hub while the old request is in flight: bumps generation, cancels old loop, starts new loop.
    book.resetAndResnapshot()
    for _ in 0 ..< 100 where book.cursor == nil {
        try await Task.sleep(for: .milliseconds(10))
    }
    #expect(book.cursor == "c1.new.1")
    #expect(book.error == nil)

    // Now let the old cancelled request throw URLError(.cancelled): must NOT overwrite book.error!
    transport.releaseFirstCallWithCancelledError()
    try await Task.sleep(for: .milliseconds(50))
    #expect(book.error == nil)
    #expect(book.cursor == "c1.new.1")
    book.stop()
}

@Test @MainActor func paletteDeduplicatesRemoteBindingIDsWhenOpenDocketHasActivePrompt() throws {
    let remoteLive: [String: Any] = [
        "binding": "b-remote-1",
        "generation": 1,
        "run": "r-1",
        "alias": "S-1/r1",
        "worker": "laptop",
        "app": "claude-code",
        "block": "block:42",
        "state": "blocked",
        "msg": "Allow cargo test?",
        "record": "rec-1",
        "updated_at": "2026-12-25T12:00:00Z",
        "prompt_digest": "sha256:abc",
        "short": true,
        "plain": true,
        "remote": true,
        "unreachable": false,
    ]
    let stateObj: [String: Any] = [
        "dockets": [[
            "id": "S-1",
            "title": "Remote Fleet UI",
            "status": "in_progress",
            "protocol": "agent",
            "remote_live": remoteLive,
            "remote_agents": [remoteLive],
        ]],
        "asks": [[
            "docket": "S-1",
            "title": "Remote Fleet UI",
            "binding": "b-remote-1",
            "generation": 1,
            "run": "r-1",
            "alias": "S-1/r1",
            "worker": "laptop",
            "app": "claude-code",
            "what": "blocked",
            "msg": "Allow cargo test?",
            "record": "rec-1",
            "updated_at": "2026-12-25T12:00:00Z",
            "prompt_digest": "sha256:abc",
            "short": true,
            "plain": true,
            "remote": true,
            "unreachable": false,
        ]],
    ]
    let bytes = try JSONSerialization.data(withJSONObject: stateObj)
    let hubState = try HubState(JSON.parse(bytes))
    let store = Store()
    store.applyStateForTest(hubState)

    // Precondition: inbox has the remote prompt AND the open docket has the same remote agent binding.
    #expect(store.inbox.contains(where: { $0.remotePrompt?.binding == "b-remote-1" }))
    let nav = Nav()
    nav.current = "S-1"

    let cmds = PaletteOverlay.buildCommands(store: store, nav: nav, floating: false)
    let ids = cmds.map(\.id)
    #expect(Set(ids).count == ids.count, "Palette must never emit duplicate Command IDs: \(ids)")
    #expect(ids.filter { $0 == "rap-b-remote-1" }.count == 1)
    #expect(ids.filter { $0 == "rdn-b-remote-1" }.count == 1)
    #expect(ids.contains("rfocus-b-remote-1"))
    #expect(ids.contains("rpeek-b-remote-1"))
}
