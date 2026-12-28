import Foundation
import Testing
@testable import Wheelhouse

// Phase 5 Slice 5.4 (D-454) Mac tests: UiPrefs parsing, live reload matching,
// saved view filters, docket sorting, slugifyViewId, density metrics, font scale,
// repo/none grouping, and sidebar/landing navigation helpers.

@Test func uiPrefsParseDefaultsAndCustomProfileAndViews() throws {
    // Empty payload falls back to all 15 desktop defaults and 5 built-in starter views.
    let fallback = UiPrefs.parse(json: .object([:]))
    #expect(fallback.version == 0)
    #expect(fallback.desktop == DesktopUiPrefs())
    #expect(fallback.desktop.density == .default)
    #expect(fallback.desktop.fontSize == .default)
    #expect(fallback.desktop.landing == .inbox)
    #expect(fallback.desktop.listLayout == .list)
    #expect(fallback.desktop.groupBy == .attention)
    #expect(fallback.desktop.orderBy == .updated)
    #expect(fallback.desktop.rowFields == [.id, .status, .session, .agent, .turns, .age, .note])
    #expect(fallback.desktop.sidebarOrder == ["inbox", "reviews", "builds", "active", "all", "done", "agents", "traffic", "effects", "team", "memory", "recap"])
    #expect(fallback.desktop.sidebarHidden.isEmpty)
    #expect(fallback.desktop.pinnedViews == ["waiting-on-me", "building", "reviewing", "stalled", "by-repo"])
    #expect(fallback.desktop.pinnedSessions.isEmpty)
    #expect(fallback.desktop.hiddenSessions.isEmpty)
    #expect(fallback.desktop.docketTabs == ["activity", "intent", "calls", "decisions", "verify", "artifacts"])
    #expect(fallback.desktop.docketHiddenTabs.isEmpty)
    #expect(fallback.desktop.inspectorOpen == true)
    #expect(fallback.views.map(\.id) == ["waiting-on-me", "building", "reviewing", "stalled", "by-repo"])
    #expect(fallback.views.allSatisfy { $0.builtin })

    // Custom desktop profile + 5 built-in + 1 custom saved view.
    let payload = try JSON.parse(Data("""
    {
      "version": 14,
      "desktop": {
        "density": "compact",
        "font_size": "large",
        "landing": "active",
        "list_layout": "board",
        "group_by": "repo",
        "order_by": "priority",
        "row_fields": ["id", "status", "repo", "path"],
        "sidebar_order": ["active", "inbox", "builds"],
        "sidebar_hidden": ["recap", "done"],
        "pinned_views": ["waiting-on-me", "my-api"],
        "pinned_sessions": ["wheelhouse"],
        "hidden_sessions": ["scratch"],
        "docket_tabs": ["intent", "activity", "verify"],
        "docket_hidden_tabs": ["calls"],
        "inspector_open": false
      },
      "views": [
        {"id": "waiting-on-me", "name": "Waiting on me", "builtin": true, "filters": {"needs_me": true, "stalled": false}, "group_by": "attention", "order_by": "updated", "layout": "list"},
        {"id": "building", "name": "Building", "builtin": true, "filters": {"protocol": "build", "status": ["todo", "in_progress"], "needs_me": false, "stalled": false}, "group_by": "status", "order_by": "updated", "layout": "list"},
        {"id": "reviewing", "name": "Reviewing", "builtin": true, "filters": {"protocol": "review", "status": ["todo", "in_progress"], "needs_me": false, "stalled": false}, "group_by": "attention", "order_by": "updated", "layout": "list"},
        {"id": "stalled", "name": "Stalled", "builtin": true, "filters": {"status": ["todo", "in_progress"], "needs_me": false, "stalled": true}, "group_by": "attention", "order_by": "updated", "layout": "list"},
        {"id": "by-repo", "name": "By repo", "builtin": true, "filters": {"status": ["todo", "in_progress"], "needs_me": false, "stalled": false}, "group_by": "repo", "order_by": "updated", "layout": "list"},
        {"id": "my-api", "name": "API work", "builtin": false, "filters": {"repo": "acme/api", "session": "wheelhouse", "runtime": "rex", "protocol": "agent", "status": ["todo", "in_progress"], "needs_me": false, "stalled": false}, "group_by": "repo", "order_by": "priority", "layout": "board"}
      ]
    }
    """.utf8))

    let parsed = UiPrefs.parse(json: payload)
    #expect(parsed.version == 14)
    #expect(parsed.desktop.density == .compact)
    #expect(parsed.desktop.fontSize == .large)
    #expect(parsed.desktop.landing == .active)
    #expect(parsed.desktop.listLayout == .board)
    #expect(parsed.desktop.groupBy == .repo)
    #expect(parsed.desktop.orderBy == .priority)
    #expect(parsed.desktop.rowFields == [.id, .status, .repo, .path])
    #expect(parsed.desktop.sidebarOrder == ["active", "inbox", "builds"])
    #expect(parsed.desktop.sidebarHidden == ["recap", "done"])
    #expect(parsed.desktop.pinnedViews == ["waiting-on-me", "my-api"])
    #expect(parsed.desktop.pinnedSessions == ["wheelhouse"])
    #expect(parsed.desktop.hiddenSessions == ["scratch"])
    #expect(parsed.desktop.docketTabs == ["intent", "activity", "verify"])
    #expect(parsed.desktop.docketHiddenTabs == ["calls"])
    #expect(parsed.desktop.inspectorOpen == false)

    #expect(parsed.views.count == 6)
    let custom = try #require(parsed.views.first(where: { $0.id == "my-api" }))
    #expect(custom.name == "API work")
    #expect(custom.builtin == false)
    #expect(custom.filters.repo == "acme/api")
    #expect(custom.filters.session == "wheelhouse")
    #expect(custom.filters.runtime == "rex")
    #expect(custom.filters.protocolName == "agent")
    #expect(custom.filters.status == ["todo", "in_progress"])
    #expect(custom.groupBy == .repo)
    #expect(custom.orderBy == .priority)
    #expect(custom.layout == .board)
}

@Test func uiPrefsShouldReloadMatchesUiAndSettingsFileOnly() {
    #expect(UiPrefs.shouldReload(changed: ["ui"]))
    #expect(UiPrefs.shouldReload(changed: ["ui.desktop.density"]))
    #expect(UiPrefs.shouldReload(changed: ["ui.views"]))
    #expect(UiPrefs.shouldReload(changed: ["file:settings.json"]))
    #expect(UiPrefs.shouldReload(changed: ["review.max_rounds", "ui.desktop.font_size"]))

    #expect(!UiPrefs.shouldReload(changed: []))
    #expect(!UiPrefs.shouldReload(changed: ["review.max_rounds"]))
    #expect(!UiPrefs.shouldReload(changed: ["build.repos", "sound.pack"]))
    #expect(!UiPrefs.shouldReload(changed: ["uikit.something"]))
}

@Test func uiPrefsMatchesAllFiveStarterViewsAndCustomFilters() throws {
    let state = HubState(try JSON.parse(Data("""
    {
      "dockets": [
        {
          "id": "D-1",
          "title": "Blocked API task",
          "status": "in_progress",
          "protocol": "agent",
          "agent": {"app": "claude-code", "block": "block:t1", "rex_session": "wheelhouse", "cwd": "/Users/dev/acme/api"},
          "live": {"state": "blocked", "block": "block:t1", "runtime": "rex", "msg": "Bash: cargo test"}
        },
        {
          "id": "D-2",
          "title": "Building web feature",
          "status": "in_progress",
          "protocol": "build",
          "agent": {"app": "codex", "block": "block:01a2", "rex_session": "web", "cwd": "/Users/dev/acme/web"},
          "live": {"state": "working", "block": "block:01a2", "runtime": "rex"}
        },
        {
          "id": "D-3",
          "title": "Reviewing PR #42",
          "status": "in_progress",
          "protocol": "review",
          "review": {"key": "acme/api#42"}
        },
        {
          "id": "D-4",
          "title": "Held task",
          "status": "todo",
          "protocol": "agent",
          "hold": "Waiting on design",
          "agent": {"app": "claude-code", "block": "block:t2", "rex_session": "design", "cwd": "/Users/dev/acme/docs"}
        },
        {
          "id": "D-5",
          "title": "Quiet stalled task",
          "status": "in_progress",
          "protocol": "agent",
          "agent": {"app": "pi", "block": "block:09b1", "rex_session": "ops", "cwd": "/Users/dev/acme/ops"},
          "live": {"state": "idle", "block": "block:09b1", "runtime": "rex"}
        },
        {
          "id": "D-6",
          "title": "Completed task",
          "status": "done",
          "protocol": "build",
          "agent": {"app": "codex", "block": "block:t9", "rex_session": "wheelhouse", "cwd": "/Users/dev/acme/api"}
        }
      ],
      "build": {
        "tasks": [
          {"docket": "D-2", "repo": "acme/web", "state": "active"}
        ]
      },
      "review": {
        "prs": [
          {"docket": "D-3", "key": "acme/api#42", "full_key": "acme/api#42", "repo": "acme/api", "state": "reviewing", "attention": {"kind": "ready", "text": "Ready to post", "round": 1}}
        ]
      },
      "attention": [
        {"docket": "D-5", "kind": "quiet", "title": "Quiet stalled task", "text": "No activity for 2h"}
      ]
    }
    """.utf8)))

    let byId = Dictionary(uniqueKeysWithValues: UiPrefs.builtinViews.map { ($0.id, $0) })
    let matchedIds: (SavedView) -> [String] = { view in
        state.dockets.filter { UiPrefs.matches($0, view: view, state: state) }.map(\.id)
    }

    // 1. waiting-on-me: D-1 (blocked live) and D-3 (review PR attention).
    #expect(matchedIds(try #require(byId["waiting-on-me"])) == ["D-1", "D-3"])

    // 2. building: open build dockets (D-2 only, D-6 is done).
    #expect(matchedIds(try #require(byId["building"])) == ["D-2"])

    // 3. reviewing: open review dockets (D-3).
    #expect(matchedIds(try #require(byId["reviewing"])) == ["D-3"])

    // 4. stalled: open dockets that are held, error, stale, or quiet/long attention (D-4 held, D-5 quiet).
    #expect(matchedIds(try #require(byId["stalled"])) == ["D-4", "D-5"])

    // 5. by-repo: all open dockets (D-1..D-5, excluding done D-6).
    #expect(matchedIds(try #require(byId["by-repo"])) == ["D-1", "D-2", "D-3", "D-4", "D-5"])

    // Custom filter: repo = acme/api.
    let apiView = SavedView(
        id: "api-only",
        name: "API",
        builtin: false,
        filters: SavedViewFilters(repo: "acme/api"),
        groupBy: .attention,
        orderBy: .updated,
        layout: .list
    )
    #expect(matchedIds(apiView) == ["D-1", "D-3", "D-6"])

    // Custom filter: session = wheelhouse + status = done.
    let doneWheelhouse = SavedView(
        id: "done-wh",
        name: "Done WH",
        builtin: false,
        filters: SavedViewFilters(session: "wheelhouse", status: ["done"]),
        groupBy: .status,
        orderBy: .updated,
        layout: .list
    )
    #expect(matchedIds(doneWheelhouse) == ["D-6"])

    // Custom filter: runtime = rex + protocol = agent.
    let rexAgents = SavedView(
        id: "rex-agents",
        name: "Rex agents",
        builtin: false,
        filters: SavedViewFilters(runtime: "rex", protocolName: "agent"),
        groupBy: .attention,
        orderBy: .updated,
        layout: .list
    )
    #expect(matchedIds(rexAgents) == ["D-1", "D-4", "D-5"])

    // Custom filter: runtime = rex excludes dockets without an agent (D-3).
    let anyRex = SavedView(
        id: "any-rex",
        name: "Any Rex",
        builtin: false,
        filters: SavedViewFilters(runtime: "rex"),
        groupBy: .attention,
        orderBy: .updated,
        layout: .list
    )
    #expect(matchedIds(anyRex) == ["D-1", "D-2", "D-4", "D-5", "D-6"])

    // Grouping by repo and none.
    let openDockets = state.dockets.filter(\.isOpen)
    let byRepoGroups = groupDockets(openDockets, by: .repo, state: state)
    #expect(byRepoGroups.map(\.label) == ["acme/api", "acme/docs", "acme/ops", "acme/web"])
    let ungrouped = groupDockets(openDockets, by: .none, state: state)
    #expect(ungrouped.count == 1)
    #expect(ungrouped[0].items.count == 5)
}

@Test func uiPrefsSortCoversUpdatedCreatedPriorityAndTitle() throws {
    let dockets: [Docket] = try [
        """
        {"id": "D-1", "title": "Zebra task", "status": "todo", "created_at": "2026-12-01T10:00:00Z", "updated_at": "2026-12-05T10:00:00Z"}
        """,
        """
        {"id": "D-2", "title": "Alpha task", "status": "in_progress", "created_at": "2026-12-03T10:00:00Z", "updated_at": "2026-12-04T10:00:00Z", "live": {"state": "blocked"}}
        """,
        """
        {"id": "D-3", "title": "Middle task", "status": "in_progress", "created_at": "2026-12-02T10:00:00Z", "updated_at": "2026-12-06T10:00:00Z", "live": {"state": "working"}}
        """,
        """
        {"id": "D-4", "title": "Beta error", "status": "in_progress", "created_at": "2026-12-04T10:00:00Z", "updated_at": "2026-12-04T12:00:00Z", "live": {"state": "error"}}
        """,
    ].map { Docket(j: try JSON.parse(Data($0.utf8))) }

    #expect(UiPrefs.sort(dockets, by: .updated).map(\.id) == ["D-3", "D-1", "D-4", "D-2"])
    #expect(UiPrefs.sort(dockets, by: .created).map(\.id) == ["D-4", "D-2", "D-3", "D-1"])
    #expect(UiPrefs.sort(dockets, by: .priority).map(\.id) == ["D-2", "D-4", "D-3", "D-1"])
    #expect(UiPrefs.sort(dockets, by: .title).map(\.id) == ["D-2", "D-4", "D-3", "D-1"])
}

@Test func uiPrefsSlugifyHandlesBuiltinsDuplicatesAndPunctuation() {
    #expect(UiPrefs.slugifyViewId("API Work!", existing: []) == "api-work")
    #expect(UiPrefs.slugifyViewId("   ", existing: []) == "view")

    // Built-in view ID collision gets suffixed cleanly.
    #expect(UiPrefs.slugifyViewId("Waiting on me", existing: []) == "waiting-on-me-2")
    #expect(UiPrefs.slugifyViewId("Building", existing: ["building-2"]) == "building-3")

    // Custom duplicate handling increments suffix.
    #expect(UiPrefs.slugifyViewId("My API", existing: ["my-api"]) == "my-api-2")
    #expect(UiPrefs.slugifyViewId("My API", existing: ["my-api", "my-api-2"]) == "my-api-3")
}

@Test func densityMetricsAndFontScalingMatchContract() {
    #expect(UiDensity.compact.metrics == DensityMetrics(rowHeight: 30, rowVerticalPadding: 4, groupHeight: 24, sidebarRowHeight: 24))
    #expect(UiDensity.default.metrics == DensityMetrics(rowHeight: 36, rowVerticalPadding: 7, groupHeight: 28, sidebarRowHeight: 28))
    #expect(UiDensity.comfortable.metrics == DensityMetrics(rowHeight: 46, rowVerticalPadding: 11, groupHeight: 34, sidebarRowHeight: 32))

    #expect(UiFontSize.small.delta == -1)
    #expect(UiFontSize.default.delta == 0)
    #expect(UiFontSize.large.delta == 1.5)

    #expect(UiFontSize.small.scaled(13) == 12)
    #expect(UiFontSize.default.scaled(13) == 13)
    #expect(UiFontSize.large.scaled(13) == 14.5)
    #expect(UiFontSize.small.scaled(9) == 9)

    // Landing and sidebar ID mapping round-trips cleanly.
    #expect(Place.place(forLanding: .inbox) == .inbox)
    #expect(Place.place(forLanding: .active) == .active)
    #expect(Place.place(forLanding: .reviews) == .reviews)
    #expect(Place.place(forLanding: .builds) == .builds)
    #expect(Place.place(forLanding: .agents) == .agents)

    for id in DesktopUiPrefs.defaultSidebarOrder {
        let place = Place.place(forSidebarId: id)
        #expect(place != nil)
        #expect(place.flatMap(Place.sidebarId(for:)) == id)
    }
    #expect(Place.sidebarId(for: .saved("waiting-on-me")) == nil)
    #expect(Place.sidebarId(for: .session("wheelhouse")) == nil)
}

@MainActor
@Test func b1UiPrefsPostsTopLevelUiWithoutSettingsWrapperAndRevertsOnFailure() async throws {
    let prefs = UiPrefs()
    var posted: [(path: String, body: [String: Any])] = []
    var errors: [String] = []
    var failNext = false

    let defaultPayload = try JSON.parse(Data(#"{"version":1,"desktop":{},"views":[]}"#.utf8))
    let transport = UiPrefs.Transport(
        get: { _ in defaultPayload },
        post: { path, body in
            posted.append((path, body))
            if failNext {
                failNext = false
                throw HubError(message: "unknown setting settings", status: 400)
            }
            return try JSON.parse(Data(#"{"ok":true,"version":2,"changed":["ui"]}"#.utf8))
        },
        reportError: { msg in errors.append(msg) }
    )

    // 1. saveDesktop posts top-level { "ui": { "desktop": ... } } (NO "settings" wrapper).
    await prefs.saveDesktop(["density": "compact"], transport: transport)
    #expect(posted.count == 1)
    #expect(posted[0].path == "/api/settings")
    #expect(posted[0].body["settings"] == nil)
    let ui1 = try #require(posted[0].body["ui"] as? [String: Any])
    let desk1 = try #require(ui1["desktop"] as? [String: Any])
    #expect(desk1["density"] as? String == "compact")

    // 2. resetDesktop posts top-level { "ui": { "desktop": NSNull() } }.
    await prefs.resetDesktop(transport: transport)
    #expect(posted.count == 2)
    #expect(posted[1].body["settings"] == nil)
    let ui2 = try #require(posted[1].body["ui"] as? [String: Any])
    #expect(ui2["desktop"] is NSNull)

    // 3. saveCustomView posts top-level { "ui": { "views": [...], "desktop": { "pinned_views": [...] } } }.
    let custom = SavedView(
        id: "my-api",
        name: "API work",
        builtin: false,
        filters: SavedViewFilters(repo: "acme/api"),
        groupBy: .repo,
        orderBy: .updated,
        layout: .list
    )
    await prefs.saveCustomView(custom, pin: true, transport: transport)
    #expect(posted.count == 3)
    #expect(posted[2].body["settings"] == nil)
    let ui3 = try #require(posted[2].body["ui"] as? [String: Any])
    let views3 = try #require(ui3["views"] as? [[String: Any]])
    #expect(views3.count == 1)
    #expect(views3[0]["id"] as? String == "my-api")

    // 4. deleteCustomView posts top-level { "ui": { "views": [], "desktop": { "pinned_views": [...] } } }.
    await prefs.deleteCustomView(id: "my-api", transport: transport)
    #expect(posted.count == 4)
    #expect(posted[3].body["settings"] == nil)
    let ui4 = try #require(posted[3].body["ui"] as? [String: Any])
    let views4 = try #require(ui4["views"] as? [[String: Any]])
    #expect(views4.isEmpty)

    // 5. Failed save reverts desktop state immediately and reports an error (never silently).
    failNext = true
    #expect(prefs.desktop.density == .default)
    await prefs.saveDesktop(["density": "comfortable"], transport: transport)
    #expect(prefs.desktop.density == .default)
    #expect(prefs.lastError != nil)
    #expect(errors.count == 1)
}

@MainActor
@Test func m1ConcurrentSavedViewsUseExpectAndRetryOn409PreservingBoth() async throws {
    let prefs = UiPrefs()
    var serverCustomViews: [[String: Any]] = []
    var serverPinned: [String] = DesktopUiPrefs.defaultPinnedViews
    var injectedRemote = false
    var postStatuses: [Int] = []
    var postBodies: [[String: Any]] = []

    let remoteViewDict: [String: Any] = [
        "id": "view-b",
        "name": "View B",
        "builtin": false,
        "filters": [
            "repo": "acme/web",
            "session": NSNull(),
            "runtime": NSNull(),
            "protocol": NSNull(),
            "status": NSNull(),
            "needs_me": false,
            "stalled": false,
        ],
        "group_by": "attention",
        "order_by": "updated",
        "layout": "list",
    ]

    let transport = UiPrefs.Transport(
        get: { _ in
            let payload: [String: Any] = [
                "version": 2,
                "desktop": ["pinned_views": serverPinned],
                "views": UiPrefs.builtinViews.map { v -> [String: Any] in
                    var d = v.toJSONDict()
                    d["builtin"] = true
                    return d
                } + serverCustomViews,
            ]
            let data = try JSONSerialization.data(withJSONObject: payload)
            return try JSON.parse(data)
        },
        post: { _, body in
            postBodies.append(body)
            if !injectedRemote {
                injectedRemote = true
                serverCustomViews = [remoteViewDict]
                serverPinned.append("view-b")
            }
            let expect = body["expect"] as? [String: Any] ?? [:]
            let expViews = expect["ui.views"] as? [[String: Any]] ?? []
            let expIds = expViews.compactMap { $0["id"] as? String }
            let srvIds = serverCustomViews.compactMap { $0["id"] as? String }
            if expIds != srvIds {
                postStatuses.append(409)
                throw HubError(message: "ui.views changed", status: 409)
            }
            if let ui = body["ui"] as? [String: Any] {
                if let vs = ui["views"] as? [[String: Any]] { serverCustomViews = vs }
                if let desk = ui["desktop"] as? [String: Any], let pins = desk["pinned_views"] as? [String] {
                    serverPinned = pins
                }
            }
            postStatuses.append(200)
            return try JSON.parse(Data(#"{"ok":true,"version":3}"#.utf8))
        },
        reportError: { _ in }
    )

    await prefs.load(transport: transport)
    let viewA = SavedView(
        id: "view-a",
        name: "View A",
        builtin: false,
        filters: SavedViewFilters(repo: "acme/api"),
        groupBy: .repo,
        orderBy: .updated,
        layout: .list
    )
    await prefs.saveCustomView(viewA, pin: true, transport: transport)

    #expect(postStatuses == [409, 200])
    #expect(postBodies[0]["expect"] != nil)
    let finalIds = serverCustomViews.compactMap { $0["id"] as? String }.sorted()
    #expect(finalIds == ["view-a", "view-b"])
    #expect(serverPinned.contains("view-a") && serverPinned.contains("view-b"))
    #expect(prefs.views.filter { !$0.builtin }.map(\.id).sorted() == ["view-a", "view-b"])
}

@Test func m4ActiveNeedsYouGroupingMatchesCanonicalDefinition() throws {
    // D-11 blocked, D-1 blocked, D-5 finished turn WITH open Codex question, D-9 open review gate, D-3 failed.
    let state = HubState(try JSON.parse(Data("""
    {
      "dockets": [
        {"id": "D-11", "title": "A11y findings", "status": "in_progress", "live": {"state": "blocked", "msg": "Bash: a11y"}},
        {"id": "D-1", "title": "Checkout tests", "status": "in_progress", "live": {"state": "blocked", "msg": "Bash: test"}},
        {"id": "D-5", "title": "Reindex products", "status": "in_progress", "live": {"state": "done"}},
        {"id": "D-9", "title": "Review PR", "status": "todo", "protocol": "review"},
        {"id": "D-3", "title": "Migration failed", "status": "in_progress", "live": {"state": "error"}}
      ],
      "messages": [
        {"id": 4, "docket": "D-5", "from": "codex", "body": "Reindex now or tonight?", "options": ["Tonight at 2am", "Now"]}
      ],
      "review": {
        "prs": [
          {"docket": "D-9", "key": "acme/web#214", "full_key": "acme/web#214", "repo": "acme/web", "state": "reviewing", "attention": {"kind": "ready", "text": "Ready to post", "round": 1}}
        ]
      }
    }
    """.utf8)))

    let groups = groupDockets(state.dockets, by: .attention, state: state)
    let needsYou = try #require(groups.first(where: { $0.label == "Needs you" }))
    #expect(needsYou.items.map(\.id).sorted() == ["D-1", "D-11", "D-5", "D-9"])
    #expect(groups.first(where: { $0.label == "Finished, your move" }) == nil)
    // Parity with Inbox canonical needs-you count and Waiting on me view.
    #expect(needsYou.items.count == Keymap.needsYouCount(Store.inbox(state), snoozed: []))
}
