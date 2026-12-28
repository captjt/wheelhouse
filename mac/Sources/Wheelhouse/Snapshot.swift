import AppKit
import SwiftUI

/// `Wheelhouse --snapshot DIR`: render the app's places, light and dark,
/// into DIR as PNGs, then quit. scripts/screenshots.sh runs it against the
/// made-up world, for the README. Windows stay behind yours, and the app
/// never takes the keyboard.
@MainActor
enum Snapshot {
    /// Loads still on their way (a record, Traffic's first read): a shot waits
    /// for none before it's taken, so it never catches a spinner. A view adds
    /// its key while it loads and removes it when done, failed or not.
    static var pending = Set<String>()

    /// Wait until nothing's loading (at most `limit` seconds), then a frame for it to paint.
    private static func settled(limit: Double = 15) async {
        let until = Date().addingTimeInterval(limit)
        while !pending.isEmpty, Date() < until { try? await Task.sleep(for: .milliseconds(100)) }
        if !pending.isEmpty { print("still loading after \(Int(limit))s: \(pending.sorted().joined(separator: ", "))") }
        try? await Task.sleep(for: .milliseconds(300))
    }

    static var requested: URL? {
        let a = CommandLine.arguments
        guard let i = a.firstIndex(of: "--snapshot"), i + 1 < a.count else { return nil }
        return URL(fileURLWithPath: a[i + 1], isDirectory: true)
    }

    /// Only these shots (`--only docket,inbox`), to iterate on one.
    static var only: Set<String>? {
        let a = CommandLine.arguments
        guard let i = a.firstIndex(of: "--only"), i + 1 < a.count else { return nil }
        return Set(a[i + 1].split(separator: ",").map(String.init))
    }

    enum Target { case main, popover, sheet, docketWindow, changesWindow, menuBar, quick, settings, settingsSheet, fixture, markup, compare }

    struct Shot {
        let name: String
        let place: Place
        var select: String?
        var target = Target.main
        /// The Settings tab, for a settings shot.
        var tab: String?
        /// Only captured when explicitly named in `--only`.
        var optIn = false
        var setup: (Nav) -> Void = { _ in }
    }

    /// The docket the envelope shot opens (`WH_SNAP_DOCKET`, for a long record).
    static let snapDocket = ProcessInfo.processInfo.environment["WH_SNAP_DOCKET"] ?? "D-7"
    /// An active docket selected by id (`WH_SNAP_ACTIVE`): the made-up world's acme-web, or a fleet docket.
    static let snapActive = ProcessInfo.processInfo.environment["WH_SNAP_ACTIVE"] ?? "D-8"
    /// The Review docket to show (`WH_SNAP_REVIEW`): its number moves as other dockets open first.
    static let snapReview = ProcessInfo.processInfo.environment["WH_SNAP_REVIEW"] ?? "D-7"
    /// A docket whose code is on this Mac, for its Changes window (`WH_SNAP_CHANGES`).
    static let snapChanges = ProcessInfo.processInfo.environment["WH_SNAP_CHANGES"] ?? "D-6"
    /// A docket with a call on it (`WH_SNAP_CALL`): the made-up world's
    /// "Retry failed webhook deliveries", which keeps "Webhooks sync".
    static let snapCall = ProcessInfo.processInfo.environment["WH_SNAP_CALL"] ?? "D-6"

    /// The docket whose Chat to show (`WH_SNAP_CHAT`): one with its agent on another Mac, say.
    static let snapChat = ProcessInfo.processInfo.environment["WH_SNAP_CHAT"] ?? "D-6"

    static let shots: [Shot] = [
        Shot(name: "docket", place: .active, select: "D-6") { _ in docketTab("docket") },
        Shot(name: "inbox", place: .inbox),
        // A workspace's shared dockets (docs/teams.md): only against a hub in one.
        Shot(name: "team", place: .team, select: "ACME-1"),
        // Every agent across Rex sessions, and an active docket selected by id.
        Shot(name: "agents", place: .agents, select: "D-6"),
        Shot(name: "docket-active", place: .active, select: snapActive) { _ in docketTab("docket") },
        Shot(name: "chat", place: .active, select: snapChat) { _ in docketTab("chat") },
        Shot(name: "reviews", place: .reviews, select: snapReview),
        Shot(name: "board", place: .all),
        Shot(name: "display", place: .active, select: "D-6", target: .popover) { _ in
            Task {
                try? await Task.sleep(for: .milliseconds(500))
                NotificationCenter.default.post(name: .snapshotDisplay, object: true)
            }
        },
        Shot(name: "saved-views", place: .saved("by-repo")),
        Shot(name: "recap", place: .recap),
        // Traffic: who's talking to whom, and every message beside it.
        Shot(name: "traffic", place: .traffic),
        // Memory: a repo's list with one open, and the map (`WH_SNAP_MEMORY`: a memory's id).
        Shot(name: "memory", place: .memory) { nav in
            UserDefaults.standard.set("list", forKey: "memory:mode")
            nav.select(ProcessInfo.processInfo.environment["WH_SNAP_MEMORY"], in: .memory)
        },
        // A docket's Memory section: what its agents were given (`WH_SNAP_GIVEN`: a docket that had some).
        Shot(name: "docket-memory", place: .all, select: ProcessInfo.processInfo.environment["WH_SNAP_GIVEN"] ?? "D-6") { _ in docketTab("docket") },
        Shot(name: "memory-ask", place: .memory) { nav in
            UserDefaults.standard.set("map", forKey: "memory:mode")
            nav.select(nil, in: .memory)
        },
        Shot(name: "memory-map", place: .memory) { nav in
            UserDefaults.standard.set("map", forKey: "memory:mode")
            nav.select(ProcessInfo.processInfo.environment["WH_SNAP_MEMORY"], in: .memory)
        },
        // A docket's Calls section, and adding another call to it.
        Shot(name: "call", place: .all, select: snapCall) { _ in scroll("calls") },
        Shot(name: "call-add", place: .all, select: snapCall, target: .sheet) { nav in nav.addingCall = snapCall },
        Shot(name: "palette", place: .inbox) { nav in nav.palette = true },
        Shot(name: "record", place: .active, select: "D-6", target: .sheet) { nav in nav.record = "D-6" },
        // A checkable link's signed envelope, open: it once hung the app.
        Shot(name: "envelope", place: .all, select: snapDocket, target: .sheet) { nav in
            nav.record = snapDocket
            Task {
                try? await Task.sleep(for: .milliseconds(500))
                NotificationCenter.default.post(name: .snapshotEnvelope, object: "checkable")
            }
        },
        Shot(name: "agent", place: .inbox, target: .sheet) { nav in
            UserDefaults.standard.set("local", forKey: Where.hostKey)
            nav.creating = .agent
        },
        // On the Rex host, with its folders open: no folder picked there yet.
        Shot(name: "agent-host", place: .inbox, target: .sheet) { nav in
            UserDefaults.standard.set("rex:studio", forKey: Where.hostKey)
            UserDefaults.standard.removeObject(forKey: Where.foldersKey)
            nav.creating = .agent
        },
        Shot(name: "window", place: .inbox, target: .docketWindow) { _ in docketTab("docket") },
        // A docket's code changes: the hub's page, in the app's web view.
        Shot(name: "docket-changes", place: .all, select: snapChanges),
        Shot(name: "changes", place: .all, select: snapChanges, target: .changesWindow),
        Shot(name: "menubar", place: .inbox, target: .menuBar),
        Shot(name: "quick", place: .inbox, target: .quick),
        Shot(name: "shortcuts", place: .inbox, target: .sheet) { nav in nav.shortcuts = true },
        // Verify: the docket's section, a check's output, hold, and done refused.
        Shot(name: "verify", place: .active, select: "D-6") { _ in scroll("verify") },
        Shot(name: "verify-held", place: .active, select: "D-3") { _ in scroll("verify") },
        Shot(name: "output", place: .active, select: "D-6", target: .sheet) { _ in
            scroll("verify")
            Task {
                try? await Task.sleep(for: .milliseconds(400))
                NotificationCenter.default.post(name: .snapshotOutput, object: "lint")
            }
        },
        Shot(name: "hold", place: .active, select: "D-6", target: .sheet) { nav in nav.holding = "D-6" },
        Shot(name: "start-agent", place: .active, select: "D-6", target: .sheet) { nav in nav.starting = "D-6" },
        // A docket with no agent (the made-up world's storefront review): the last host used, studio.
        Shot(name: "start-agent-host", place: .all, select: "D-9", target: .sheet) { nav in
            UserDefaults.standard.set("rex:studio", forKey: Where.hostKey)
            UserDefaults.standard.removeObject(forKey: Where.foldersKey)
            nav.starting = "D-9"
        },
        // The real refusal: D-1 has acceptance items and nothing behind them.
        Shot(name: "closing", place: .active, select: "D-1", target: .sheet) { nav in
            Task {
                if let p = try? await Store.shared.page("D-1"), p.evidence.needs, p.evidence.verifiedLines.isEmpty, p.docket.status != .done {
                    Store.shared.setStatus("D-1", .done)
                } else {
                    nav.closing = Closing(id: "D-1", why: "", from: .in_progress)
                }
            }
        },
        Shot(name: "verify-fixture", place: .inbox, target: .fixture),
        // Images shared with the agents: in the Activity, marked up, and compared.
        // On the landing docket, which the made-up world sends a mockup to.
        Shot(name: "images", place: .active, select: snapActive) { _ in scroll("activity") },
        Shot(name: "markup", place: .inbox, target: .markup),
        Shot(name: "compare", place: .inbox, target: .compare),
        // Settings: each tab of what Wheelhouse does on its own.
        Shot(name: "settings-orders", place: .inbox, target: .settings, tab: "orders"),
        Shot(name: "settings-agents", place: .inbox, target: .settings, tab: "agents"),
        Shot(name: "settings-repos", place: .inbox, target: .settings, tab: "repos"),
        Shot(name: "settings-check", place: .inbox, target: .settingsSheet, tab: "repos") { _ in
            Task {
                try? await Task.sleep(for: .milliseconds(600))
                NotificationCenter.default.post(name: .snapshotCheck, object: "lint")
            }
        },
        // Who posts a checked review: a repo's own, and the rule's editor.
        Shot(name: "settings-posting", place: .inbox, target: .settings, tab: "repos") { _ in Snapshot.scroll("posting") },
        Shot(name: "settings-rule", place: .inbox, target: .settingsSheet, tab: "orders") { _ in
            Task {
                try? await Task.sleep(for: .milliseconds(600))
                NotificationCenter.default.post(name: .snapshotRule, object: "")
            }
        },
        Shot(name: "settings-guides", place: .inbox, target: .settings, tab: "guides") { _ in UserDefaults.standard.set("guide/plan-format.md", forKey: "settingsGuide") },
        Shot(name: "settings-brief", place: .inbox, target: .settings, tab: "guides") { _ in
            UserDefaults.standard.set("build/brief/plan.md", forKey: "settingsGuide")
            Task {
                try? await Task.sleep(for: .milliseconds(900))
                NotificationCenter.default.post(name: .snapshotGuide, object: "{{PLAN_GUIDE}}")
            }
        },
        Shot(name: "settings-general", place: .inbox, target: .settings, tab: "general"),
        Shot(name: "settings-setup", place: .inbox, target: .settings, tab: "hub"),
        // Sound: the macOS sound, a pack picked, and the packs to pick from
        // (WH_SOUND_PACKS and WH_SOUND_REGISTRY point them at made-up ones).
        Shot(name: "settings-notifications", place: .inbox, target: .settings, tab: "notifications") { _ in UserDefaults.standard.set("", forKey: "soundPack") },
        Shot(name: "settings-sound", place: .inbox, target: .settings, tab: "notifications") { _ in
            UserDefaults.standard.set(SoundPacks.shared.installed.first?.name ?? "", forKey: "soundPack")
        },
        Shot(name: "settings-packs", place: .inbox, target: .settingsSheet, tab: "notifications") { _ in
            Task {
                try? await Task.sleep(for: .milliseconds(600))
                NotificationCenter.default.post(name: .snapshotSounds, object: "")
            }
        },
        Shot(name: "settings-packs-search", place: .inbox, target: .settingsSheet, tab: "notifications") { _ in
            UserDefaults.standard.set(SoundPacks.shared.installed.first?.name ?? "", forKey: "soundPack")
            Task {
                try? await Task.sleep(for: .milliseconds(600))
                NotificationCenter.default.post(name: .snapshotSounds, object: "peon")
            }
        },
        // Refused (nothing is written): the hub's sentence, under the builder.
        Shot(name: "settings-error", place: .inbox, target: .settings, tab: "agents") { _ in
            Task {
                try? await Task.sleep(for: .milliseconds(600))
                NotificationCenter.default.post(name: .snapshotPatch, object: ("build.builder", SettingsPatch.make("build", ["builder"], ["agent": "gpt"])))
            }
        },
        // Live settings checkpoint shots (opt-in via --only).
        Shot(name: "settings-conflict", place: .inbox, target: .settings, tab: "repos", optIn: true) { _ in
            UserDefaults.standard.set("acme/api", forKey: "settingsRepo")
            Task {
                let target = "Run cargo test before you push."
                try? await Task.sleep(for: .milliseconds(400))
                if let cur = try? await Store.shared.hub.get("/api/settings"),
                   cur["build"]["config"]["repos"]["acme/api"]["notes"].str == target
                {
                    _ = try? await Store.shared.hub.post("/api/settings", SettingsPatch.make("build", ["repos", "acme/api", "notes"], "Run cargo test."))
                    try? await Task.sleep(for: .milliseconds(350))
                }
                NotificationCenter.default.post(name: .snapshotRepoDraft, object: "Run just check before committing and keep migrations reversible.")
                try? await Task.sleep(for: .milliseconds(250))
                _ = try? await Store.shared.hub.post("/api/settings", SettingsPatch.make("build", ["repos", "acme/api", "notes"], target))
            }
        },
        Shot(name: "settings-doc-changed", place: .inbox, target: .settings, tab: "guides", optIn: true) { _ in
            UserDefaults.standard.set("guide/plan-format.md", forKey: "settingsGuide")
            Task {
                try? await Task.sleep(for: .milliseconds(500))
                NotificationCenter.default.post(name: .snapshotGuideDraft, object: "\n- Keep rollback steps explicit.\n")
                try? await Task.sleep(for: .milliseconds(250))
                if let cur = try? await Store.shared.hub.get("/api/settings/doc?id=guide/plan-format.md"),
                   let text = cur["text"].str
                {
                    let marker = "\n<!-- updated elsewhere -->\n"
                    let next = text.hasSuffix(marker) ? String(text.dropLast(marker.count)) : text + marker
                    _ = try? await Store.shared.hub.post("/api/settings/doc", ["id": "guide/plan-format.md", "text": next])
                }
            }
        },
        Shot(name: "settings-broken", place: .inbox, target: .settings, tab: "orders", optIn: true),
        // M3 opt-in shots for runs, run detail (with explanation) and Settings › Workers.
        Shot(name: "runs", place: .all, select: ProcessInfo.processInfo.environment["WH_SNAP_RUNS_DOCKET"] ?? "D-1", optIn: true) { _ in docketTab("docket") },
        Shot(name: "run-detail", place: .all, select: ProcessInfo.processInfo.environment["WH_SNAP_RUNS_DOCKET"] ?? "D-1", target: .sheet, optIn: true) { nav in
            docketTab("docket")
            Task {
                try? await Task.sleep(for: .milliseconds(500))
                let docket = ProcessInfo.processInfo.environment["WH_SNAP_RUNS_DOCKET"] ?? "D-1"
                let runId = ProcessInfo.processInfo.environment["WH_SNAP_RUN_ID"]
                    ?? Store.shared.runBook.runs(for: docket).first?.run
                    ?? Store.shared.runBook.runs.values.first?.run
                if let runId {
                    nav.openRun(runId)
                }
            }
        },
        Shot(name: "settings-workers", place: .inbox, target: .settings, tab: "workers", optIn: true) { _ in
            Task {
                try? await Task.sleep(for: .milliseconds(400))
                let target = Store.shared.runBook.orderedWorkers.first { $0.kind != .embedded } ?? Store.shared.runBook.orderedWorkers.first
                WorkersNav.shared.selectedWorkerId = target?.worker
            }
        },
        Shot(name: "inbox-attention", place: .inbox, optIn: true) { nav in
            Task {
                try? await Task.sleep(for: .milliseconds(500))
                let target = Store.shared.concerns.first { $0.kind == "effect" }
                    ?? Store.shared.concerns.first { $0.kind == "quarantined" }
                    ?? Store.shared.concerns.first { $0.kind == "worker" || $0.kind == "fleet" }
                    ?? Store.shared.concerns.first
                if let id = target?.id {
                    nav.select(id, in: .inbox)
                }
            }
        },
        // M4 opt-in shots for effects, lineages, results/rounds, and M3 parity (pools, workers, placement).
        Shot(name: "effects", place: .effects, optIn: true) { nav in
            Task {
                try? await Task.sleep(for: .milliseconds(500))
                let target = Store.shared.runBook.orderedEffects.first { $0.state == .unknown }
                    ?? Store.shared.runBook.orderedEffects.first
                if let id = target?.effect {
                    nav.select(id, in: .effects)
                }
            }
        },
        Shot(name: "docket-m4", place: .all, select: ProcessInfo.processInfo.environment["WH_SNAP_M4_DOCKET"] ?? "D-40", optIn: true) { _ in
            docketTab("docket")
        },
        Shot(name: "docket-m4-review", place: .all, select: ProcessInfo.processInfo.environment["WH_SNAP_M4_REVIEW_DOCKET"] ?? "D-42", optIn: true) { _ in
            docketTab("docket")
        },
        Shot(name: "lineage-move", place: .all, select: ProcessInfo.processInfo.environment["WH_SNAP_M4_DOCKET"] ?? "D-40", target: .sheet, optIn: true) { _ in
            docketTab("docket")
            Task {
                try? await Task.sleep(for: .milliseconds(700))
                let docket = ProcessInfo.processInfo.environment["WH_SNAP_M4_DOCKET"] ?? "D-40"
                NotificationCenter.default.post(name: .snapshotLineageMove, object: "build:\(docket)")
            }
        },
        Shot(name: "settings-pools", place: .inbox, target: .settings, tab: "pools", optIn: true),
        Shot(name: "start-agent-m3", place: .all, select: ProcessInfo.processInfo.environment["WH_SNAP_M4_DOCKET"] ?? "D-40", target: .sheet, optIn: true) { nav in
            nav.starting = ProcessInfo.processInfo.environment["WH_SNAP_M4_DOCKET"] ?? "D-40"
        },
    ]

    /// Scroll the docket to a section, once it's there.
    static func scroll(_ id: String) {
        Task {
            try? await Task.sleep(for: .milliseconds(350))
            if ["calls", "verify", "activity", "intent", "decisions", "artifacts"].contains(id) {
                NotificationCenter.default.post(name: .snapshotTab, object: "docket")
                try? await Task.sleep(for: .milliseconds(350))
            }
            NotificationCenter.default.post(name: .snapshotScroll, object: id)
        }
    }

    /// Switch the open docket between Chat and Docket, once it has mounted.
    static func docketTab(_ tab: String) {
        Task {
            try? await Task.sleep(for: .milliseconds(500))
            NotificationCenter.default.post(name: .snapshotTab, object: tab)
        }
    }

    static var settingsWindow: NSWindow? {
        NSApp.windows.first { $0.isVisible && ($0.identifier?.rawValue ?? "").localizedCaseInsensitiveContains("settings") }
    }

    /// Verify's rows with what the made-up world lacks: verdicts, a timed-out
    /// check, a close on your word. D-6's page, with those laid in.
    static func fixture() async -> NSWindow? {
        guard let live = try? await Store.shared.hub.get("/api/dockets/D-6"), var page = live.object, var ev = live["evidence"].object else { return nil }
        var checks = live["evidence"]["checks"].array
        if var e2e = checks.first?.object {
            e2e["name"] = .string("e2e")
            e2e["command"] = .string("pnpm e2e --project chromium --grep 'webhook retries' --reporter line --workers 2")
            e2e["exit"] = .null
            e2e["ok"] = .bool(false)
            e2e["required"] = .bool(true)
            e2e["dirty"] = .bool(true)
            e2e["ms"] = .number(1_200_000)
            checks.append(.object(e2e))
        }
        ev["checks"] = .array(checks)
        ev["verdicts"] = .array([
            .object(["seq": .number(20), "at": live["evidence"]["checks"][0]["at"], "n": .number(1), "verdict": .string("fail"), "findings": .number(2), "summary": .string("Retries don't log the attempt number, and `deliver.ts` retries a 409, which can't succeed."), "by": .string("claude-code@s-webhooks"), "role": .string("checker"), "independent": .bool(false), "head": .string("30297c98"), "mark": .string("said")]),
            .object(["seq": .number(24), "at": live["evidence"]["checks"][1]["at"], "n": .number(2), "verdict": .string("pass"), "findings": .array([]), "summary": .string("Each retry logs its attempt; 4xx responses fail at once. Matches the intent and the plan."), "by": .string("codex@s-check"), "role": .string("checker"), "independent": .bool(true), "head": .string("30297c98"), "mark": .string("said")]),
        ])
        ev["closed_on"] = .string("Covered by the wiki page; the tests run in CI there")
        page["evidence"] = .object(ev)
        let p = DocketPage(.object(page))
        let view = ScrollView {
            VerifySection(page: p).padding(24).frame(width: 760)
        }
        .frame(width: 808, height: 560)
        .background(K.main)
        .environment(Store.shared)
        .environment(Nav())
        let w = NSWindow(contentRect: NSRect(x: 80, y: 80, width: 808, height: 560), styleMask: [.titled], backing: .buffered, defer: false)
        w.title = "Verify"
        w.isReleasedWhenClosed = false
        w.contentView = NSHostingView(rootView: view)
        w.orderBack(nil)
        return w
    }

    /// D-6's images, in a window of their own: the markup editor on the
    /// newest reference with a few marks, or Compare on the newest pair.
    static func imagesFixture(_ t: Target) async -> NSWindow? {
        guard let page = try? await Store.shared.page("D-6") else { return nil }
        let all = DocketImage.all(page.entries)
        let view: AnyView
        let size: NSSize
        switch t {
        case .compare:
            guard let shot = all.first(where: { $0.against != nil }), let ref = all.first(where: { $0.seq == shot.against }) else { return nil }
            view = AnyView(CompareView(left: shot, right: ref))
            size = NSSize(width: 1200, height: 760)
        default:
            guard let ref = all.first(where: { $0.role != "attached" }), let data = try? await ImageCache.shared.data(ref.digest) else { return nil }
            let c = ImageMarks.defaultColor
            let marks = [
                MarkupMark(tool: .box, color: c, points: [MarkupPoint(CGPoint(x: 280, y: 95)), MarkupPoint(CGPoint(x: 720, y: 185))]),
                MarkupMark(tool: .arrow, color: ImageMarks.colors[4], points: [MarkupPoint(CGPoint(x: 160, y: 520)), MarkupPoint(CGPoint(x: 150, y: 390))]),
                MarkupMark(tool: .text, color: c, points: [MarkupPoint(CGPoint(x: 300, y: 300))], text: "Too much space"),
                MarkupMark(tool: .pin, color: c, points: [MarkupPoint(CGPoint(x: 720, y: 95))], text: "Make this the primary action", n: 1),
                MarkupMark(tool: .pin, color: c, points: [MarkupPoint(CGPoint(x: 260, y: 210))], text: "Less padding here", n: 2),
            ]
            view = AnyView(MarkupSheet(data: data, name: ref.name, initial: marks) { _ in })
            size = NSSize(width: 1180, height: 780)
        }
        let w = NSWindow(contentRect: NSRect(origin: CGPoint(x: 80, y: 80), size: size), styleMask: [.titled], backing: .buffered, defer: false)
        w.title = t == .compare ? "Compare" : "Mark Up"
        w.isReleasedWhenClosed = false
        w.contentView = NSHostingView(rootView: view.environment(Store.shared).environment(Nav()).environment(\.docketImages, all))
        w.orderBack(nil)
        try? await Task.sleep(for: .seconds(1.5))
        return w
    }

    static func run(into dir: URL) {
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        Task {
            let store = Store.shared
            for _ in 0 ..< 100 where store.state == nil { try? await Task.sleep(for: .milliseconds(200)) }
            try? await Task.sleep(for: .seconds(1))
            for theme in ["light", "dark"] {
                Appearance.apply(theme)
                for shot in shots where only.map({ $0.contains(shot.name) }) ?? !shot.optIn {
                    let nav = Nav.main
                    reset(nav)
                    UserDefaults.standard.set(shot.name == "board" ? "board" : "list", forKey: "layout:\(shot.place)")
                    UiPrefs.shared.desktop.listLayout = shot.name == "board" ? .board : .list
                    nav.section = shot.place
                    if let s = shot.select { nav.select(s, in: shot.place) }
                    try? await Task.sleep(for: .seconds(1.2))
                    if shot.target == .docketWindow { Windows.openDocket?("D-6") }
                    if shot.target == .changesWindow { Windows.openChanges?(snapChanges) }
                    if shot.target == .menuBar {
                        settingsWindow?.close()
                        clickStatusItem()
                    }
                    if shot.target == .quick { QuickPanel.show(key: false) }
                    if let tab = shot.tab {
                        UserDefaults.standard.set(tab, forKey: "settingsTab")
                        if settingsWindow == nil { Windows.openSettings?() }
                    }
                    var fixtureWindow: NSWindow?
                    if shot.target == .fixture { fixtureWindow = await fixture() }
                    if shot.target == .markup || shot.target == .compare { fixtureWindow = await imagesFixture(shot.target) }
                    shot.setup(nav)
                    try? await Task.sleep(for: .seconds(shot.optIn ? 2.4 : 1.8))
                    await settled()
                    guard let main = mainWindow else {
                        print("no main window among \(NSApp.windows.map { "\($0.identifier?.rawValue ?? "-") \($0.title)" })")
                        continue
                    }
                    if main.frame.size != NSSize(width: 1440, height: 900) {
                        main.setFrame(NSRect(x: main.frame.minX, y: main.frame.minY, width: 1440, height: 900), display: true)
                        try? await Task.sleep(for: .seconds(1))
                    }
                    let w: NSWindow?
                    switch shot.target {
                    case .main: w = main
                    case .popover: w = main.childWindows?.first(where: { $0.isVisible }) ?? main
                    case .sheet: w = main.attachedSheet
                    case .docketWindow: w = NSApp.windows.first { $0.isVisible && $0 != main && $0.title.hasPrefix("D-6") }
                    case .changesWindow:
                        w = NSApp.windows.first { $0.isVisible && $0 != main && $0.title.hasPrefix("\(snapChanges) · Changes") }
                        // The page loads its highlighter on first open: a moment more.
                        if let w, w.frame.size != NSSize(width: 1440, height: 900) { w.setFrame(NSRect(x: w.frame.minX, y: w.frame.minY, width: 1440, height: 900), display: true) }
                        try? await Task.sleep(for: .seconds(2.5))
                    case .menuBar: w = NSApp.windows.first { $0.isVisible && $0 != main && abs($0.frame.width - 380) < 2 }
                    case .quick: w = QuickPanel.window
                    case .settings: w = settingsWindow
                    case .settingsSheet: w = settingsWindow?.attachedSheet
                    case .fixture, .markup, .compare: w = fixtureWindow
                    }
                    if let w {
                        if shot.target != .menuBar && shot.target != .quick { w.orderBack(nil) }
                        capture(w, to: dir.appendingPathComponent("mac-\(shot.name)-\(theme).png"))
                    } else {
                        print("no window for \(shot.name) among \(NSApp.windows.filter(\.isVisible).map { "\($0.identifier?.rawValue ?? "-") \($0.title)" })")
                    }
                    fixtureWindow?.close()
                    if shot.target == .docketWindow { NSApp.windows.first { $0.title.hasPrefix("D-6") }?.close() }
                    if shot.target == .changesWindow { NSApp.windows.first { $0.title.hasPrefix("\(snapChanges) · Changes") }?.close() }
                    if shot.target == .menuBar { clickStatusItem() }
                    if shot.target == .quick { QuickPanel.close() }
                    reset(nav)
                    try? await Task.sleep(for: .seconds(0.6))
                }
                settingsWindow?.close()
            }
            NSApp.terminate(nil)
        }
    }

    /// The main window: SwiftUI names it after its scene ("main").
    static var mainWindow: NSWindow? {
        NSApp.windows.first { $0.isVisible && ($0.identifier?.rawValue ?? "").hasPrefix("main") }
            ?? NSApp.windows.filter { $0.isVisible && Fleet.parse(String($0.title.prefix { $0 != " " })) == nil }.max { $0.frame.width < $1.frame.width }
    }

    private static func reset(_ nav: Nav) {
        nav.palette = false
        nav.record = nil
        nav.creating = nil
        nav.shortcuts = false
        nav.holding = nil
        nav.starting = nil
        nav.closing = nil
        nav.addingCall = nil
        nav.callOn = nil
        nav.inspectingRun = nil
        NotificationCenter.default.post(name: .snapshotTab, object: "docket")
        NotificationCenter.default.post(name: .snapshotDisplay, object: false)
        NotificationCenter.default.post(name: .snapshotOutput, object: nil)
        NotificationCenter.default.post(name: .snapshotCheck, object: nil)
        NotificationCenter.default.post(name: .snapshotGuide, object: "")
        NotificationCenter.default.post(name: .snapshotGuideDraft, object: nil)
        NotificationCenter.default.post(name: .snapshotRepoDraft, object: nil)
        NotificationCenter.default.post(name: .snapshotPatch, object: nil)
        NotificationCenter.default.post(name: .snapshotSounds, object: nil)
    }

    /// The menu bar item, clicked: its panel opens (or closes).
    static func clickStatusItem() {
        for w in NSApp.windows where w.className.contains("StatusBar") {
            func find(_ v: NSView) -> NSButton? { (v as? NSButton) ?? v.subviews.lazy.compactMap(find).first }
            if let v = w.contentView, let b = find(v) {
                b.performClick(nil)
                return
            }
        }
    }

    /// The window as the window server draws it (glass and all).
    static func capture(_ w: NSWindow, to url: URL) {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/usr/sbin/screencapture")
        p.arguments = ["-x", "-o", "-l\(w.windowNumber)", url.path]
        try? p.run()
        p.waitUntilExit()
        if p.terminationStatus == 0 { print("wrote \(url.path)") }
    }
}

extension Notification.Name {
    static let snapshotTab = Notification.Name("wheelhouse.snapshotTab")
    static let snapshotDisplay = Notification.Name("wheelhouse.snapshotDisplay")
    static let snapshotEnvelope = Notification.Name("wheelhouse.snapshotEnvelope")
    static let snapshotEnvelopeRow = Notification.Name("wheelhouse.snapshotEnvelopeRow")
    static let snapshotPatch = Notification.Name("wheelhouse.snapshotPatch")
    static let snapshotLineageMove = Notification.Name("wheelhouse.snapshotLineageMove")
}
