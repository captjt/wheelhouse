import Foundation
import Testing
@testable import Wheelhouse

// Unit tests for S-180 PR 4b:
// 1. Enriched PlacementTarget decoding, grouped targets, sandbox pool badges & placement pickers
// 2. First-class "waking" & "suspended" RunStatus / AttemptPhase / RunObservation / RemoteAgent + wakeRun
// 3. ProviderHealth decoding & summary formatting
// 4. DocketUsage / DocketBudget / RecapSandboxes decoding, summary & budget-override API

private final class ScriptedTransport: RunFeedTransport, @unchecked Sendable {
    struct Call: Sendable {
        let method: String
        let path: String
        let body: Data?
    }

    private let lock = NSLock()
    private var getHandlers: [(String) throws -> HubClient.RawResponse] = []
    private var postHandlers: [(String, Data) throws -> HubClient.RawResponse] = []
    private(set) var calls: [Call] = []

    func enqueueGet(_ status: Int, jsonObject: Any) throws {
        let data = try JSONSerialization.data(withJSONObject: jsonObject)
        lock.withLock {
            getHandlers.append { _ in HubClient.RawResponse(status: status, data: data, etag: nil) }
        }
    }

    func enqueuePost(_ status: Int, jsonObject: Any) throws {
        let data = try JSONSerialization.data(withJSONObject: jsonObject)
        lock.withLock {
            postHandlers.append { _, _ in HubClient.RawResponse(status: status, data: data, etag: nil) }
        }
    }

    func get(_ path: String, longPoll _: Bool) async throws -> HubClient.RawResponse {
        let handler: (String) throws -> HubClient.RawResponse = lock.withLock {
            calls.append(Call(method: "GET", path: path, body: nil))
            precondition(!getHandlers.isEmpty, "unexpected GET \(path)")
            return getHandlers.removeFirst()
        }
        return try handler(path)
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

private func decodeJSON<T: Decodable>(_ type: T.Type, _ raw: String) throws -> T {
    try JSONDecoder().decode(type, from: Data(raw.utf8))
}

@Test func decodesEnrichedPlacementTargetsGroupsBadgesAndSettingOptions() throws {
    let payload = """
    {
      "targets": [
        {
          "kind": "auto",
          "label": "Auto",
          "reachable": true,
          "note": "Best fit",
          "auto_pools": ["yard-prod:review-gvisor"]
        },
        {
          "kind": "worker",
          "worker": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
          "label": "This Mac",
          "reachable": true,
          "slots": [1, 4],
          "note": "3 of 4 free"
        },
        {
          "kind": "worker",
          "worker": "cccccccccccccccccccccccccccccccc",
          "label": "studio",
          "reachable": true,
          "slots": [0, 4],
          "note": "4 of 4 free"
        },
        {
          "kind": "pool",
          "pool": "macs",
          "pool_kind": "host",
          "label": "macs",
          "reachable": true,
          "members": ["This Mac", "studio"],
          "slots": [1, 8],
          "note": "7 of 8 free"
        },
        {
          "kind": "pool",
          "pool": "yard-prod:review-gvisor",
          "pool_kind": "provider",
          "provider_label": "yard-prod",
          "isolation": "gvisor",
          "egress_profile": "review",
          "active_sandboxes": 2,
          "max_sandboxes": 8,
          "auto_eligible": true,
          "label": "review-gvisor",
          "reachable": true,
          "note": ""
        },
        {
          "kind": "pool",
          "pool": "build-elastic",
          "pool_kind": "provider",
          "provider_label": "yard-prod",
          "isolation": "runc",
          "egress_profile": "build",
          "active_sandboxes": 0,
          "auto_eligible": false,
          "label": "build-elastic",
          "reachable": true,
          "note": ""
        }
      ],
      "default": { "kind": "auto" }
    }
    """
    let decoded = try decodeJSON(PlacementTargets.self, payload)
    #expect(decoded.targets.count == 6)

    // Groups into Auto, Macs, Host pools, Sandbox pools (Yard)
    let groups = PlacementState.groupTargets(decoded.targets)
    #expect(groups.map(\.title) == ["Auto", "Macs", "Host pools", "Sandbox pools (Yard)"])
    #expect(groups[3].targets.map(\.pool) == ["yard-prod:review-gvisor", "build-elastic"])

    // Folder workspace filters out sandbox pools (leaving only Macs)
    let folderTargets = PlacementState.targetsForWorkspace(decoded.targets, workspace: .folder)
    #expect(folderTargets.allSatisfy { !$0.isSandboxPool })
    #expect(PlacementState.groupTargets(folderTargets).map(\.title) == ["Macs"])

    // Badges & formatting
    let autoTarget = decoded.targets[0]
    let gvisorTarget = decoded.targets[4]
    let elasticTarget = decoded.targets[5]
    #expect(PlacementState.targetBadges(autoTarget).map(\.label) == ["Includes sandbox pools"])
    #expect(gvisorTarget.isSandboxPool)
    #expect(gvisorTarget.formattedIsolation == "gVisor")
    #expect(gvisorTarget.sandboxCapacityLabel == "2/8")
    #expect(elasticTarget.sandboxCapacityLabel == "elastic")
    #expect(PlacementState.targetBadges(gvisorTarget).map(\.label) == ["gVisor", "review", "auto", "2/8"])
    #expect(PlacementState.targetNote(gvisorTarget) == "yard-prod")
    #expect(PlacementState.targetMenuText(gvisorTarget).contains("gVisor"))

    // Backward compat: older hub without any new optional fields still decodes cleanly
    let legacy = try decodeJSON(PlacementTarget.self, #"{"kind":"pool","pool":"macs","label":"macs","reachable":true,"note":""}"#)
    #expect(!legacy.isSandboxPool)
    #expect(legacy.isolation == nil)
    #expect(legacy.egressProfile == nil)
    #expect(legacy.autoPools == nil)

    // auto_pools & structured placement setting options
    #expect(PlacementState.isValidAutoPool("yard-prod:review-gvisor"))
    #expect(!PlacementState.isValidAutoPool("yard-prod:"))
    #expect(!PlacementState.isValidAutoPool("bad pool:review"))
    let providerOpts = PlacementState.providerPoolOptions(from: decoded.targets)
    #expect(providerOpts.map(\.name) == ["yard-prod:review-gvisor", "yard-prod:build-elastic"])

    let workers = try decodeJSON(
        [WorkerView].self,
        """
        [
          {
            "worker": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "label": "mbp-local",
            "kind": "embedded",
            "state": "active",
            "enrollment": 1,
            "revision": 1,
            "observation": { "quality": "current", "age_ms": 0 },
            "charged": 1,
            "grant": { "revision": 1, "max_slots": 4, "trust": "owner" },
            "pools": ["macs"],
            "runtimes": [],
            "attempts": []
          },
          {
            "worker": "cccccccccccccccccccccccccccccccc",
            "label": "studio",
            "kind": "host",
            "state": "active",
            "enrollment": 1,
            "revision": 2,
            "observation": { "quality": "current", "age_ms": 0 },
            "charged": 0,
            "grant": { "revision": 1, "max_slots": 4, "trust": "owner" },
            "pools": ["macs"],
            "runtimes": [],
            "attempts": []
          }
        ]
        """
    )
    let settingOpts = PlacementState.settingOptions(
        from: decoded.targets,
        workers: workers,
        allowInherit: true,
        currentValue: "pool:offline-pool"
    )
    #expect(settingOpts.first?.value == "")
    #expect(settingOpts.contains { $0.value == "auto" && $0.group == .auto })
    #expect(settingOpts.contains { $0.value == "pool:yard-prod:review-gvisor" && $0.group == .sandboxPools })
    #expect(!settingOpts.contains { $0.value == "pin:This Mac" })
    #expect(settingOpts.contains { $0.value == "pin:mbp-local" && $0.group == .workers })
    #expect(settingOpts.contains { $0.value == "pool:offline-pool" && $0.group == .custom })
}

@Test @MainActor func decodesWakingAndSuspendedRunsAndExecutesWakeCommand() async throws {
    let suspendedRaw = """
    {
      "run": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      "alias": "S-180/r1",
      "docket": "S-180",
      "role": { "kind": "reviewer" },
      "desired": "run",
      "status": "suspended",
      "revision": 4,
      "current": 1,
      "priority": "interactive",
      "project": "git:acme/api",
      "created_at": "2026-12-24T12:00:00Z",
      "updated_at": "2026-12-24T12:05:00Z",
      "attempts": [
        {
          "attempt": { "run": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "n": 1 },
          "alias": "S-180/r1.1",
          "worker": "cccccccccccccccccccccccccccccccc",
          "worker_label": "yard-prod",
          "phase": "suspended",
          "activation": "not_required",
          "observation": { "quality": "suspended", "since": "2026-12-24T12:04:00Z" },
          "revision": 4,
          "created_at": "2026-12-24T12:00:05Z"
        }
      ],
      "results": [],
      "permitted": ["wake", "cancel"]
    }
    """
    let suspended = try decodeJSON(RunState.self, suspendedRaw)
    #expect(suspended.status == .suspended)
    #expect(suspended.canWake)
    #expect(suspended.currentAttempt?.phase == .suspended)
    #expect(suspended.currentAttempt?.observation.isSuspended == true)
    #expect(suspended.currentAttempt?.seenNote == "suspended")
    #expect(suspended.actionView(.wake).label == "Wake")

    let wakingRaw = """
    {
      "run": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      "alias": "S-180/r1",
      "docket": "S-180",
      "role": { "kind": "reviewer" },
      "desired": "run",
      "status": "waking",
      "revision": 5,
      "current": 1,
      "priority": "interactive",
      "project": "git:acme/api",
      "created_at": "2026-12-24T12:00:00Z",
      "updated_at": "2026-12-24T12:06:00Z",
      "attempts": [
        {
          "attempt": { "run": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "n": 1 },
          "alias": "S-180/r1.1",
          "worker": "cccccccccccccccccccccccccccccccc",
          "worker_label": "yard-prod",
          "phase": "waking",
          "activation": "not_required",
          "observation": { "quality": "waking", "since": "2026-12-24T12:06:00Z" },
          "revision": 5,
          "created_at": "2026-12-24T12:00:05Z"
        }
      ],
      "results": [],
      "permitted": ["cancel"]
    }
    """
    let waking = try decodeJSON(RunState.self, wakingRaw)
    #expect(waking.status == .waking)
    #expect(!waking.canWake)
    #expect(waking.statusWord == "waking")
    #expect(waking.tone == .progress)
    #expect(waking.currentAttempt?.phase == .waking)
    #expect(waking.currentAttempt?.observation.isWaking == true)
    #expect(waking.currentAttempt?.seenNote == "waking")

    // Activity runLine formats waking event
    let wakingEvent = try JSON.parse(Data(#"{"what":"run","event":"waking","run":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","attempt":1}"#.utf8))
    #expect(runLine(wakingEvent, alias: "S-180/r1") == "Run S-180/r1.1 waking")

    // RemoteAgent waking & suspended states
    let wakingLiveJson = try JSON.parse(Data("""
    {
      "block": "block:1",
      "app": "claude-code",
      "state": "waking",
      "attempt_phase": "waking",
      "worker": "yard-prod",
      "binding": "dddddddddddddddddddddddddddddddd",
      "run": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      "alias": "S-180/r1",
      "generation": 1,
      "remote": true,
      "unreachable": false
    }
    """.utf8))
    let wakingLive = try #require(Live.fromRemoteLive(wakingLiveJson))
    let wakingRemote = try #require(RemoteAgent.fromState(wakingLive))
    #expect(wakingRemote.isWaking)
    #expect(!wakingRemote.isSuspended)
    #expect(wakingRemote.ready)
    #expect(wakingRemote.refuses("Claude Code") == nil)
    #expect(wakingRemote.icon == .waking)
    #expect(wakingRemote.words == "Waking sandbox on yard-prod…")
    #expect(wakingRemote.chatStatusWords == "Waking sandbox on yard-prod… · send a message to queue it")
    #expect(!wakingRemote.canSteer())

    let suspendedLiveJson = try JSON.parse(Data("""
    {
      "block": "block:2",
      "app": "claude-code",
      "state": "suspended",
      "attempt_phase": "suspended",
      "worker": "yard-prod",
      "binding": "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
      "run": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      "alias": "S-180/r1",
      "generation": 1,
      "remote": true,
      "unreachable": false
    }
    """.utf8))
    let suspendedLive = try #require(Live.fromRemoteLive(suspendedLiveJson))
    let suspendedRemote = try #require(RemoteAgent.fromState(suspendedLive))
    #expect(suspendedRemote.isSuspended)
    #expect(suspendedRemote.ready)
    #expect(suspendedRemote.refuses("Claude Code") == nil)
    #expect(!suspendedRemote.canSteer())
    #expect(suspendedRemote.icon == .suspended)
    #expect(suspendedRemote.words == "Suspended on yard-prod")
    #expect(suspendedRemote.chatStatusWords == "Suspended on yard-prod · send a message to wake it")
    #expect(RemoteAgent.mostUrgent(in: [suspendedRemote, wakingRemote])?.binding == wakingRemote.binding)

    // Unreachable suspended sandbox still refuses compose
    let unreachableSuspendedJson = try JSON.parse(Data("""
    {
      "block": "block:3",
      "app": "claude-code",
      "state": "suspended",
      "attempt_phase": "suspended",
      "worker": "yard-prod",
      "binding": "ffffffffffffffffffffffffffffffff",
      "run": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      "alias": "S-180/r1",
      "generation": 1,
      "remote": true,
      "unreachable": true
    }
    """.utf8))
    let unreachableLive = try #require(Live.fromRemoteLive(unreachableSuspendedJson))
    let unreachableRemote = try #require(RemoteAgent.fromState(unreachableLive))
    #expect(!unreachableRemote.ready)
    #expect(unreachableRemote.refuses("Claude Code") != nil)

    // Merging state overlay onto a suspended/waking base keeps ready=true for wake-on-message
    let merged = RemoteAgent.mergeState([suspendedRemote], stateRemotes: [suspendedLive])
    #expect(merged.first?.ready == true)
    #expect(merged.first?.refuses("Claude Code") == nil)
    #expect(merged.first?.canSteer() == false)

    // RunBook.wakeRun sends POST /api/v1/runs/{run}/commands with action="wake"
    let transport = ScriptedTransport()
    let wokeObj = try JSONSerialization.jsonObject(with: Data(wakingRaw.utf8))
    try transport.enqueuePost(200, jsonObject: ["run": wokeObj])
    let book = RunBook(transport: transport)
    let outcome = await book.wakeRun(suspended, commandId: "wake-1")
    guard case let .done(returned) = outcome else {
        Issue.record("expected .done outcome, got \(outcome)")
        return
    }
    #expect(returned.status == .waking)
    #expect(transport.calls.count == 1)
    #expect(transport.calls[0].path == "/api/v1/runs/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/commands")
    let sentBody = try #require(transport.calls[0].body)
    let sentDict = try #require(try JSONSerialization.jsonObject(with: sentBody) as? [String: Any])
    #expect(sentDict["action"] as? String == "wake")
    #expect(sentDict["command_id"] as? String == "wake-1")
    #expect(sentDict["expected_revision"] as? Int == 4)
}

@Test func decodesProviderHealthAndBuildsSummaryChipsAndBanners() throws {
    let healthyRaw = """
    {
      "provider": "11111111111111111111111111111111",
      "label": "yard-prod",
      "kind": "yard",
      "state": "active",
      "enrollment": 1,
      "revision": 3,
      "observation": { "quality": "current", "age_ms": 0 },
      "grant": { "revision": 1, "max_slots": 8, "trust": "sandbox" },
      "health": {
        "yard_ok": true,
        "codex_auth": "ok",
        "tailscale_socks5_ok": true,
        "checked_at": "2026-12-24T12:00:00Z"
      }
    }
    """
    let healthyProvider = try decodeJSON(ProviderView.self, healthyRaw)
    let okHealth = try #require(healthyProvider.health)
    let okSummary = okHealth.summary
    #expect(okSummary.ok)
    #expect(okSummary.chips.map(\.label) == ["Yard OK"])
    #expect(okSummary.banners.isEmpty)

    let brokenRaw = """
    {
      "yard_ok": false,
      "yard_error": "connection refused",
      "codex_auth": "permanently_invalid",
      "codex_auth_detail": "token revoked",
      "tailscale_socks5_ok": false,
      "tailscale_error": "socks5 timeout"
    }
    """
    let broken = try decodeJSON(ProviderHealth.self, brokenRaw)
    let badSummary = broken.summary
    #expect(!badSummary.ok)
    #expect(badSummary.chips.map(\.label) == ["Yard unreachable", "Codex auth invalid", "Tailscale SOCKS5 down"])
    #expect(badSummary.banners.count == 3)
    #expect(badSummary.banners[1].detail.contains("Re-seed"))

    let expiring = try decodeJSON(ProviderHealth.self, #"{"yard_ok":true,"codex_auth":"expiring"}"#)
    #expect(!expiring.summary.ok)
    #expect(expiring.summary.chips.map(\.label) == ["Codex auth expiring"])
    #expect(expiring.summary.banners.first?.tone == .warn)

    // Backward compat: ProviderView without `health` field decodes cleanly
    let legacyProvider = try decodeJSON(
        ProviderView.self,
        """
        {
          "provider": "22222222222222222222222222222222",
          "label": "yard-old",
          "kind": "yard",
          "state": "active",
          "enrollment": 1,
          "revision": 1,
          "observation": { "quality": "current", "age_ms": 0 },
          "grant": { "revision": 1, "max_slots": 8, "trust": "sandbox" }
        }
        """
    )
    #expect(legacyProvider.health == nil)
}

@Test @MainActor func decodesDocketUsageBudgetOverrideAndRecapSandboxes() async throws {
    let usageRaw = """
    {
      "docket": "S-180",
      "tokens": 1250000,
      "input_tokens": 900000,
      "output_tokens": 150000,
      "cache_read_tokens": 200000,
      "cost_micros": 12500000,
      "cost_usd": 12.5,
      "unpriced_tokens": 0,
      "by_model": [
        { "provider": "anthropic", "model": "claude-sonnet-4-6", "tokens": 1250000, "cost_micros": 12500000, "cost_usd": 12.5 }
      ],
      "sandbox_runs": 4,
      "sandbox_active_runs": 1,
      "sandbox_active_secs": 8100,
      "budget": {
        "warn_usd": 8.0,
        "cap_usd": 10.0,
        "max_sandboxes": 6,
        "effective_cap_usd": 10.0,
        "warn_exceeded": true,
        "cap_exceeded": true,
        "sandbox_cap_exceeded": false
      }
    }
    """
    let usage = try decodeJSON(DocketUsage.self, usageRaw)
    #expect(usage.docket == "S-180")
    #expect(usage.tokens == 1_250_000)
    #expect(usage.costMicros == 12_500_000)
    #expect(usage.sandboxRuns == 4)
    #expect(usage.byModel?.count == 1)
    let summary = usage.summary
    #expect(summary.visible)
    #expect(summary.tone == .error)
    #expect(summary.capExceeded)
    #expect(summary.costPct == 1.0)
    #expect(summary.effectiveCapUsd == 10.0)
    #expect(summary.maxSandboxes == 6)

    // Formatting helpers
    #expect(DocketUsage.formatCompactTokens(1_260_000) == "1.3M")
    #expect(DocketUsage.formatCompactTokens(1_200_000) == "1.2M")
    #expect(DocketUsage.formatCompactTokens(14_200) == "14k")
    #expect(DocketUsage.formatActiveDuration(8100) == "2h 15m")
    #expect(DocketUsage.formatActiveDuration(97_200) == "1d 3h")

    // DocketPage JSON parsing reads docket.usage cleanly
    let pageJson = try JSON.parse(Data("""
    {
      "docket": {
        "id": "S-180",
        "title": "Yard hardening",
        "status": "in_progress",
        "usage": \(usageRaw)
      },
      "entries": []
    }
    """.utf8))
    let page = DocketPage(pageJson)
    #expect(page.resolvedUsage == usage)

    // RunBook.setDocketBudgetOverride sends POST /api/v1/dockets/{id}/budget-override
    let updatedRaw = """
    {
      "docket": "S-180",
      "tokens": 1250000,
      "cost_micros": 12500000,
      "cost_usd": 12.5,
      "sandbox_runs": 4,
      "budget": {
        "cap_usd": 10.0,
        "override_cap_usd": 25.0,
        "unlimited": false,
        "effective_cap_usd": 25.0,
        "warn_exceeded": false,
        "cap_exceeded": false,
        "sandbox_cap_exceeded": false
      }
    }
    """
    let transport = ScriptedTransport()
    try transport.enqueuePost(200, jsonObject: try JSONSerialization.jsonObject(with: Data(updatedRaw.utf8)))
    let book = RunBook(transport: transport)
    let result = await book.setDocketBudgetOverride(docket: "S-180", capUsd: 25.0, unlimited: false)
    guard case let .success(updated) = result else {
        Issue.record("expected .success, got \(result)")
        return
    }
    #expect(updated.summary.effectiveCapUsd == 25.0)
    #expect(updated.summary.hasOverride)
    #expect(updated.summary.tone == .idle)
    #expect(transport.calls.count == 1)
    #expect(transport.calls[0].path == "/api/v1/dockets/S-180/budget-override")
    let sent = try #require(transport.calls[0].body)
    let body = try #require(try JSONSerialization.jsonObject(with: sent) as? [String: Any])
    #expect(body["cap_usd"] as? Double == 25.0)
    #expect(body["unlimited"] as? Bool == false)

    // RecapSandboxes decoding (both Codable and JSON)
    let sbRaw = #"{"runs":12,"dockets":5,"active_secs":5400,"tokens":3400000,"cost_micros":18200000,"cost_usd":18.2}"#
    let sbCodable = try decodeJSON(RecapSandboxes.self, sbRaw)
    let sbJson = try #require(RecapSandboxes(json: try JSON.parse(Data(sbRaw.utf8))))
    #expect(sbCodable == sbJson)
    #expect(sbCodable.runs == 12)
    #expect(sbCodable.dockets == 5)
    #expect(sbCodable.activeSecs == 5400)
    #expect(sbCodable.tokens == 3_400_000)
    #expect(sbCodable.costMicros == 18_200_000)
    #expect(sbCodable.costUsd == 18.2)
}
