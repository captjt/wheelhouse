import Foundation
import Testing
@testable import Wheelhouse

// Phase 4 (D-454) Mac slice tests: 5-second delayed undo, Inbox previews & triage
// helpers, snooze persistence/expiry, grouping & filtering, Chat default, Docket tabs,
// reply-to-agent composer default, and Notifier badge/reconciliation alignment.

@MainActor
private func waitUntil(
    timeout: Duration = .seconds(2),
    poll: Duration = .milliseconds(10),
    _ condition: () -> Bool
) async throws -> Bool {
    let deadline = ContinuousClock.now + timeout
    while !condition() {
        if ContinuousClock.now >= deadline { return false }
        try await Task.sleep(for: poll)
    }
    return true
}

@MainActor
@Test func delayedUndoCancelsBeforeDeadlineWithZeroCommits() async throws {
    let undo = DelayedUndo(delay: .milliseconds(250))
    var committed = 0

    undo.schedule(key: "post:acme/api#12") {
        committed += 1
    }
    #expect(undo.isPending("post:acme/api#12"))
    #expect(committed == 0)

    let cancelled = undo.cancel("post:acme/api#12")
    #expect(cancelled)
    #expect(!undo.isPending("post:acme/api#12"))
    #expect(committed == 0)

    // Schedule a canary with a longer delay than the cancelled item; once the
    // canary commits we know the original deadline has elapsed and MainActor
    // timers have drained, so the cancelled action must still have 0 commits.
    let canary = DelayedUndo(delay: .milliseconds(280))
    var canaryCommitted = 0
    canary.schedule(key: "canary") {
        canaryCommitted += 1
    }
    let drained = try await waitUntil(timeout: .seconds(2)) { canaryCommitted == 1 }
    #expect(drained)
    #expect(committed == 0)
}

@MainActor
@Test func delayedUndoCommitsAfterDeadline() async throws {
    let delay: Duration = .milliseconds(50)
    let undo = DelayedUndo(delay: delay)
    var committed = 0
    var committedAt: ContinuousClock.Instant?

    let started = ContinuousClock.now
    undo.schedule(key: "deny:D-1") {
        committed += 1
        committedAt = ContinuousClock.now
    }
    #expect(undo.isPending("deny:D-1"))
    #expect(committed == 0)

    let finished = try await waitUntil(timeout: .seconds(2)) {
        committed == 1 && !undo.isPending("deny:D-1")
    }
    #expect(finished)
    #expect(committed == 1)
    #expect(!undo.isPending("deny:D-1"))
    let elapsed = try #require(committedAt) - started
    #expect(elapsed >= .milliseconds(30))
}

@Test func inboxBodyPreviewStripsMarkdownAndCapsAtThreeLines() {
    let md = """
    ## Build Plan for **D-454**

    - [ ] Add `DelayedUndo` controller in [Panels.swift](file:///Panels.swift)
    - *Streamline* Inbox triage controls
    > Quoted fourth line should be truncated
    ```swift
    let ignoredFence = true
    ```
    Fifth line should not appear
    """
    let preview = inboxBodyPreview(md)
    let lines = preview.components(separatedBy: "\n")
    #expect(lines.count == 3)
    #expect(lines[0] == "Build Plan for D-454")
    #expect(lines[1] == "Add DelayedUndo controller in Panels.swift")
    #expect(lines[2] == "Streamline Inbox triage controls")

    // Custom maxLines & empty input.
    #expect(inboxBodyPreview(md, maxLines: 2).components(separatedBy: "\n").count == 2)
    #expect(inboxBodyPreview("   \n\n---\n```").isEmpty)
    #expect(inboxBodyPreview(md, maxLines: 0).isEmpty)
}

@Test func reviseAndDiscardOptionMatching() {
    // Revise matches /^revise\b/i.
    #expect(isReviseOption("Revise"))
    #expect(isReviseOption("revise"))
    #expect(isReviseOption("  Revise plan  "))
    #expect(isReviseOption("Revise…"))
    #expect(!isReviseOption("Revised"))
    #expect(!isReviseOption("Approve"))
    #expect(!isReviseOption("Request changes"))

    // Discard matches /^discard$/i.
    #expect(isDiscardOption("Discard"))
    #expect(isDiscardOption("discard"))
    #expect(isDiscardOption("  DISCARD "))
    #expect(!isDiscardOption("Discard plan"))
    #expect(!isDiscardOption("Approve"))
}

@MainActor
@Test func inboxSnoozeStorePersistsUnsnoozesAndExpires() throws {
    let suite = "dev.wheelhouse.tests.snooze.\(UUID().uuidString)"
    let defaults = try #require(UserDefaults(suiteName: suite))
    defer { defaults.removePersistentDomain(forName: suite) }

    let t0 = Date(timeIntervalSince1970: 1_800_000_000)
    let store = InboxSnoozeStore(defaults: defaults, key: "wh.snooze")
    #expect(!store.isSnoozed("D-1", now: t0))

    // Snooze for 30 minutes and verify persistence across reloads.
    store.snooze("D-1", for: 30 * 60, now: t0)
    #expect(store.isSnoozed("D-1", now: t0.addingTimeInterval(60)))
    #expect(store.until("D-1", now: t0) == t0.addingTimeInterval(30 * 60))

    let reloaded = InboxSnoozeStore(defaults: defaults, key: "wh.snooze")
    #expect(reloaded.isSnoozed("D-1", now: t0.addingTimeInterval(29 * 60)))

    // Expiry after 30 minutes.
    let expired = t0.addingTimeInterval(30 * 60 + 1)
    #expect(!reloaded.isSnoozed("D-1", now: expired))
    reloaded.prune(now: expired)
    #expect(reloaded.entries.isEmpty)

    // Unsnooze removes immediately.
    reloaded.snooze("m7", for: 120, now: t0)
    #expect(reloaded.isSnoozed("m7", now: t0))
    reloaded.unsnooze("m7")
    #expect(!reloaded.isSnoozed("m7", now: t0))
}

@Test func inboxGroupingByDocketAndFilteringByFacets() throws {
    let state = HubState(try JSON.parse(Data("""
    {
      "dockets": [
        {
          "id": "D-1",
          "title": "Auth refactor",
          "status": "in_progress",
          "protocol": "agent",
          "agent": {"app": "claude-code", "block": "block:01a1", "rex_session": "wheelhouse", "pane": "D-1", "cwd": "/Users/dev/acme-api"},
          "live": {"state": "blocked", "block": "block:01a1", "runtime": "rex", "rex_session": "wheelhouse", "cwd": "/Users/dev/acme-api", "msg": "Bash: cargo test", "since": "2026-11-17T10:00:00Z"}
        },
        {
          "id": "D-2",
          "title": "Web polish",
          "status": "in_progress",
          "protocol": "agent",
          "agent": {"app": "codex", "block": "block:01a2", "rex_session": "frontend", "pane": "D-2", "cwd": "/Users/dev/acme-web"},
          "live": {"state": "done", "block": "block:01a2", "runtime": "rex", "rex_session": "frontend", "cwd": "/Users/dev/acme-web", "since": "2026-11-17T09:00:00Z"}
        }
      ],
      "messages": [
        {"id": 9, "docket": "D-1", "from": "wheelhouse", "subject": "Plan ready", "body": "Approve plan?", "options": ["Approve", "Revise", "Discard"], "created_at": "2026-11-17T11:00:00Z"}
      ]
    }
    """.utf8)))

    let items = Store.inbox(state)
    // Priority order: D-1 blocked, m9 message (on D-1), D-2 done.
    #expect(items.map(\.id) == ["D-1", "m9", "D-2"])

    // Grouping by priority produces one flat group.
    let byPriority = groupInboxItems(items, by: .priority)
    #expect(byPriority.count == 1)
    #expect(byPriority[0].items.map(\.id) == ["D-1", "m9", "D-2"])

    // Grouping by docket combines D-1's blocked prompt + message under one docket header.
    let byDocket = groupInboxItems(items, by: .docket)
    #expect(byDocket.count == 2)
    #expect(byDocket[0].docketId == "D-1")
    #expect(byDocket[0].items.map(\.id) == ["D-1", "m9"])
    #expect(byDocket[1].docketId == "D-2")
    #expect(byDocket[1].items.map(\.id) == ["D-2"])

    // Facets & filtering by repo, session, and runtime.
    let facets = InboxFilter.facets(from: items, tasks: state.tasks)
    #expect(facets.repos == ["acme-api", "acme-web"])
    #expect(facets.sessions == ["frontend", "wheelhouse"])
    #expect(facets.runtimes == ["Rex"])

    let byRepo = InboxFilter(repo: "acme-api").apply(items)
    #expect(byRepo.map(\.id) == ["D-1", "m9"])

    let bySession = InboxFilter(session: "frontend").apply(items)
    #expect(bySession.map(\.id) == ["D-2"])

    let byRuntime = InboxFilter(runtime: "Rex").apply(items)
    #expect(byRuntime.map(\.id) == ["D-1", "m9", "D-2"])

    let combinedMiss = InboxFilter(repo: "acme-api", session: "frontend").apply(items)
    #expect(combinedMiss.isEmpty)
}

@Test func defaultDocketViewAndReplyToAgentDefault() throws {
    let agentDocket = Docket(j: try JSON.parse(Data("""
    {
      "id": "D-10",
      "title": "Fix retries",
      "status": "in_progress",
      "protocol": "agent",
      "agent": {"app": "claude-code", "block": "block:t1", "rex_session": "wheelhouse", "pane": "D-10"},
      "agents": [{"app": "claude-code", "block": "block:t1", "rex_session": "wheelhouse", "pane": "D-10", "on": true, "live": {"state": "done", "block": "block:t1"}}],
      "live": {"state": "done", "block": "block:t1"}
    }
    """.utf8)))
    let manualDocket = Docket(j: try JSON.parse(Data("""
    {
      "id": "D-11",
      "title": "Write release notes",
      "status": "todo",
      "protocol": "none"
    }
    """.utf8)))

    // Agent dockets default to Chat; non-agent dockets default to Docket.
    #expect(defaultDocketViewTab(for: agentDocket) == "chat")
    #expect(defaultDocketViewTab(for: manualDocket) == "docket")

    // Composer defaults to Message <agent> when an agent is attached, Note otherwise.
    #expect(defaultComposerTarget(for: agentDocket) == .agent)
    #expect(defaultComposerTarget(for: manualDocket) == .note)

    // Plain text in .agent mode routes directly to store.send; explicit /commands & .note route to /compose.
    #expect(
        resolveComposerSubmission(text: "Please add a unit test too", target: .agent, docket: agentDocket)
            == .sendToAgent(text: "Please add a unit test too", block: "block:t1")
    )
    #expect(
        resolveComposerSubmission(text: "/decide Storage: SQLite", target: .agent, docket: agentDocket)
            == .compose(text: "/decide Storage: SQLite")
    )
    #expect(
        resolveComposerSubmission(text: "Context for later", target: .note, docket: agentDocket)
            == .compose(text: "Context for later")
    )
    #expect(
        resolveComposerSubmission(text: "Look at this screenshot", target: .agent, docket: agentDocket, hasImages: true)
            == .compose(text: "@d-10 Look at this screenshot")
    )
}

@Test func docketTabsIncludeActivityFirstAndCounts() throws {
    let page = DocketPage(try JSON.parse(Data("""
    {
      "docket": {
        "id": "D-20",
        "title": "Tabs test",
        "status": "in_progress",
        "protocol": "agent",
        "intent": {"body": "## Goal\\nShip tabs", "source": "person", "at": "2026-11-17T10:00:00Z"},
        "intent_versions": 2
      },
      "entries": [
        {"seq": 1, "kind": "artifact", "body": "plan.md", "data": {"name": "plan.md"}}
      ],
      "decisions": [
        {"question": "DB?", "answer": "SQLite"}
      ],
      "calls": [
        {"call": 1, "title": "Kickoff", "at": "2026-11-17T10:00:00Z", "proposals": []}
      ],
      "evidence": {
        "needs": true,
        "checks": [{"name": "test", "ok": true, "required": true}]
      }
    }
    """.utf8)))

    let tabs = docketTabs(for: page)
    #expect(tabs.map(\.tab) == [.activity, .intent, .calls, .decisions, .verify, .artifacts])
    #expect(tabs.first(where: { $0.tab == .intent })?.dot == true)
    #expect(tabs.first(where: { $0.tab == .calls })?.badge == "1")
    #expect(tabs.first(where: { $0.tab == .decisions })?.badge == "1")
    #expect(tabs.first(where: { $0.tab == .verify })?.badge == "1")
    #expect(tabs.first(where: { $0.tab == .artifacts })?.badge == "1")
}

@Test func saidOnlyEvidenceKeepsNeedsBadgeAndDoesNotSatisfyDone() throws {
    let page = DocketPage(try JSON.parse(Data("""
    {
      "docket": {
        "id": "D-40",
        "title": "Reported check only",
        "status": "in_progress",
        "protocol": "build"
      },
      "entries": [],
      "decisions": [],
      "evidence": {
        "needs": true,
        "evidence": [
          {"how": "said", "what": "`test` passed on mbp at 2222222, not repeated here yet"}
        ],
        "checks": [],
        "verdicts": []
      }
    }
    """.utf8)))

    let tabs = docketTabs(for: page)
    #expect(tabs.first(where: { $0.tab == .verify })?.badge == "Needs")
    #expect(page.evidence.verifiedLines.isEmpty)
    #expect(page.evidence.reportedLines.count == 1)
    #expect(VerifySection.subtitle(page.evidence) == "done needs evidence")
}

@Test func r1_8_saidCheckRunKeepsNeedsBadge() throws {
    let page = DocketPage(try JSON.parse(Data("""
    {
      "docket": {
        "id": "D-41",
        "title": "Reported check run only",
        "status": "in_progress",
        "protocol": "build"
      },
      "entries": [],
      "decisions": [],
      "evidence": {
        "needs": true,
        "evidence": [],
        "checks": [
          {"name": "test", "ok": true, "required": true, "mark": "said"}
        ],
        "verdicts": []
      }
    }
    """.utf8)))

    let tabs = docketTabs(for: page)
    #expect(tabs.first(where: { $0.tab == .verify })?.badge == "Needs")
}

@MainActor
@Test func notifierCountsAndReconcilesAgainstSingleNeedsYouCount() throws {
    let suite = "dev.wheelhouse.tests.notifier.\(UUID().uuidString)"
    let defaults = try #require(UserDefaults(suiteName: suite))
    defer { defaults.removePersistentDomain(forName: suite) }

    // Realistic demo-like state: 2 permissions (blocked) + 1 message with options + 1 failed + 1 finished turn + 1 closed.
    let state = HubState(try JSON.parse(Data("""
    {
      "dockets": [
        {"id": "D-1", "title": "Blocked 1", "status": "in_progress", "live": {"state": "blocked", "msg": "Bash: ls"}},
        {"id": "D-11", "title": "Blocked 2", "status": "in_progress", "live": {"state": "blocked", "msg": "Bash: test"}},
        {"id": "D-3", "title": "Failed", "status": "in_progress", "live": {"state": "error", "msg": "Migration failed"}},
        {"id": "D-2", "title": "Finished", "status": "in_progress", "live": {"state": "done"}},
        {"id": "D-4", "title": "Closed done", "status": "done", "live": {"state": "done"}}
      ],
      "messages": [
        {"id": 5, "docket": "D-2", "from": "codex", "body": "Reindex now or tonight?", "options": ["Tonight at 2am", "Now"]}
      ]
    }
    """.utf8)))

    let now = Date(timeIntervalSince1970: 1_800_000_000)
    let snoozed = InboxSnoozeStore(defaults: defaults, key: "wh.snooze")
    let items = Store.inbox(state)

    // Every canonical surface agrees on 3 answerable asks (D-1, D-11, m5); failures (D-3) are separate (1); done (D-2) excluded from badge.
    let expected = 3
    #expect(Notifier.badgeCount(for: state, snoozed: snoozed, now: now) == expected)
    #expect(Notifier.needsYouCount(items: items, snoozed: snoozed, now: now) == expected)
    #expect(Keymap.needsYouCount(items, snoozed: []) == expected)
    #expect(Store.urgent(state) == expected)
    #expect(Keymap.failedCount(items, snoozed: []) == 1)

    #expect(Notifier.isNotificationDue(["kind": "turn", "docket": "D-2"], state: state, snoozed: snoozed, now: now))
    #expect(!Notifier.isNotificationDue(["kind": "turn", "docket": "D-4"], state: state, snoozed: snoozed, now: now))

    // Snoozing D-1 decrements every count surface in lockstep to 2 and withdraws its notification.
    snoozed.snooze("D-1", for: 1800, now: now)
    #expect(Notifier.badgeCount(for: state, snoozed: snoozed, now: now) == 2)
    #expect(Notifier.needsYouCount(items: items, snoozed: snoozed, now: now) == 2)
    #expect(Keymap.needsYouCount(items, snoozed: ["D-1"]) == 2)
    #expect(!Notifier.isNotificationDue(["kind": "needs", "docket": "D-1"], state: state, snoozed: snoozed, now: now))
}

@Test func s6DenyingUndoRemainsEnabledWhenPromptGoesStale() {
    let stale = AnswerButtons.buttonDisabled(busy: nil, reason: "Rex isn't running", denyPending: true)
    #expect(stale.approve, "Approve must stay disabled when prompt is stale")
    #expect(stale.deny, "Deny must stay disabled when prompt is stale")
    #expect(!stale.undo, "Denying… Undo must stay enabled even if prompt goes stale during the 5s window")

    let normal = AnswerButtons.buttonDisabled(busy: nil, reason: nil, denyPending: false)
    #expect(!normal.approve)
    #expect(!normal.deny)
    #expect(!normal.undo)
}
