import AppKit
import Observation
import SwiftUI

/// The sidebar's places.
enum Place: Hashable {
    case inbox, reviews, builds, active, all, done, agents, traffic, team, memory, recap, effects
    case session(String)
    case saved(String)

    @MainActor
    var title: String {
        switch self {
        case .inbox: "Inbox"
        case .reviews: "Reviews"
        case .builds: "Builds"
        case .active: "Active"
        case .all: "All dockets"
        case .done: "Done"
        case .agents: "Agents"
        case .traffic: "Traffic"
        case .team: "Team"
        case .memory: "Memory"
        case .recap: "Recap"
        case .effects: "Effects"
        case let .session(s): s
        case let .saved(id): UiPrefs.shared.views.first(where: { $0.id == id })?.name ?? id
        }
    }

    var symbol: String {
        switch self {
        case .inbox: "tray"
        case .reviews: "arrow.triangle.pull"
        case .builds: "hammer"
        case .active: "circle.dashed"
        case .all: "square.stack"
        case .done: "checkmark.circle"
        case .agents: "terminal"
        case .traffic: "arrow.left.arrow.right"
        case .team: "person.2"
        case .memory: "book.closed"
        case .recap: "chart.bar.xaxis"
        case .effects: "paperplane"
        case .session: "rectangle.split.3x1"
        case .saved: "line.3.horizontal.decrease.circle"
        }
    }

    static func place(forLanding landing: UiLanding) -> Place {
        switch landing {
        case .inbox: .inbox
        case .active: .active
        case .reviews: .reviews
        case .builds: .builds
        case .agents: .agents
        }
    }

    static func sidebarId(for place: Place) -> String? {
        switch place {
        case .inbox: "inbox"
        case .reviews: "reviews"
        case .builds: "builds"
        case .active: "active"
        case .all: "all"
        case .done: "done"
        case .agents: "agents"
        case .traffic: "traffic"
        case .team: "team"
        case .memory: "memory"
        case .recap: "recap"
        case .effects: "effects"
        case .session, .saved: nil
        }
    }

    static func place(forSidebarId id: String) -> Place? {
        switch id {
        case "inbox": .inbox
        case "reviews": .reviews
        case "builds": .builds
        case "active": .active
        case "all": .all
        case "done": .done
        case "agents": .agents
        case "traffic": .traffic
        case "effects": .effects
        case "team": .team
        case "memory": .memory
        case "recap": .recap
        default: nil
        }
    }

    /// Its key in the Go menu (⌘1…⌘9) and after G (as in the web app).
    /// Unified sidebar order: Memory before Recap (Team sits between Agents and Memory when in a workspace).
    static let order: [(Place, String)] = [(.inbox, "i"), (.reviews, "r"), (.builds, "b"), (.active, "a"), (.all, "d"), (.done, "x"), (.agents, "n"), (.memory, "m"), (.recap, "p")]

    /// Places reached by G then a key, with no ⌘ number: `order` numbers ⌘1–⌘9 by
    /// position, and a tenth would ask for "⌘10". In the sidebar they sit where
    /// `DesktopUiPrefs.defaultSidebarOrder` puts them (Traffic & Effects after Agents).
    static let goOnly: [(Place, String)] = [(.traffic, "f"), (.effects, "e")]

    /// Resolve a `G` then `<key>` shortcut to a place (including `.team` when in a workspace).
    static func forGoKey(_ key: String, hasTeam: Bool = false) -> Place? {
        if key == "t" { return hasTeam ? .team : nil }
        return (order + goOnly).first(where: { $0.1 == key })?.0
    }

    /// Which dockets a list shows.
    func shows(_ d: Docket) -> Bool {
        switch self {
        case .active: d.isOpen
        case .all: true
        case .done: !d.isOpen
        case let .session(s): d.isOpen && d.agent?.rexSession == s
        default: false
        }
    }
}

/// How a list groups its dockets.
enum GroupBy: String, CaseIterable, Codable, Sendable {
    case attention, status, session, repo, none
    var label: String {
        switch self {
        case .attention: "Attention"
        case .status: "Status"
        case .session: "Session"
        case .repo: "Repo"
        case .none: "None"
        }
    }
}

/// What a new docket starts as.
enum NewMode: String, Identifiable {
    case blank, linear, agent, call
    var id: String { rawValue }
}

/// Target for opening a run's detail sheet (optionally straight into an action form).
struct RunInspectTarget: Identifiable, Hashable {
    let runId: String
    var initialAction: RunAction? = nil
    var id: String { "\(runId):\(initialAction?.rawValue ?? "")" }
}

/// Target for opening an effect's detail sheet (optionally straight into an action form).
struct EffectInspectTarget: Identifiable, Hashable {
    let effectId: String
    var initialAction: EffectAction? = nil
    var id: String { "\(effectId):\(initialAction?.rawValue ?? "")" }
}

/// Shared selection state for Settings › Workers when opened from an attention item.
@Observable @MainActor
final class WorkersNav {
    static let shared = WorkersNav()
    var selectedWorkerId: String?
}

/// Shared selection state for Settings › Providers when opened from Pools or Palette.
@Observable @MainActor
final class ProvidersNav {
    static let shared = ProvidersNav()
    var selectedProviderId: String?
}

/// One window's place: its section, what's selected in each list, and the
/// sheets it has open.
@Observable @MainActor
final class Nav {
    static let main = Nav()

    var section: Place = .inbox
    var userNavigated = false
    var selection: [Place: String] = [:]
    var palette = false
    var creating: NewMode?
    var pane: String?
    /// Which of the docket's agents the pane sheet shows; nil, its lead.
    var paneBlock: String?
    var record: String?
    var linking: String?
    /// Holding a docket: asking why.
    var holding: String?
    /// Handing a docket's pen while agents work it here: asking first.
    var penAsk: PenAsk?

    /// Hand `id`'s pen to `to`: asks you first, naming them, when agents work it here.
    func handPen(_ id: String, to: String, store: Store) {
        Task {
            let agents = await store.handPen(id, to: to)
            if !agents.isEmpty { penAsk = PenAsk(docket: id, to: to, agents: agents) }
        }
    }
    /// Starting an agent on a docket: asking where, and with what.
    var starting: String?
    /// What `/task` in the composer said the new agent should do.
    var startingPrompt: String?
    /// Done was refused for want of evidence: its checks, or your word.
    var closing: Closing?
    /// Adding a call's transcript to a docket, from its page.
    var addingCall: String?
    /// Inspecting a run's detail sheet (from a docket, Workers, or Inbox attention).
    var inspectingRun: RunInspectTarget?
    /// Inspecting an effect's detail sheet (from a docket, run, or Inbox attention).
    var inspectingEffect: EffectInspectTarget?
    /// The docket New Docket's Call starts About on: the one you were on.
    var callOn: String?
    var inspector = true
    var shortcuts = false
    /// The docket the window is about now: the one selected and shown.
    var current: String?

    /// Peek at an agent's pane: that block's, or the docket's lead's.
    func peek(_ id: String, block: String? = nil) {
        paneBlock = block
        pane = id
    }

    /// Open a run's detail sheet (optionally straight into an action form).
    func openRun(_ runId: String, action: RunAction? = nil) {
        inspectingRun = RunInspectTarget(runId: runId, initialAction: action)
    }

    /// Open an effect's detail sheet (optionally straight into an action form).
    func openEffect(_ effectId: String, action: EffectAction? = nil) {
        inspectingEffect = EffectInspectTarget(effectId: effectId, initialAction: action)
    }

    /// Open Settings › Workers, optionally focusing a specific worker.
    func openWorker(_ workerId: String? = nil) {
        WorkersNav.shared.selectedWorkerId = workerId
        UserDefaults.standard.set("workers", forKey: "settingsTab")
        Windows.openSettings?()
    }

    /// Open Settings › Providers, optionally focusing a specific provider.
    func openProvider(_ providerId: String? = nil) {
        ProvidersNav.shared.selectedProviderId = providerId
        UserDefaults.standard.set("providers", forKey: "settingsTab")
        Windows.openSettings?()
    }

    func selected(_ s: Place) -> String? { selection[s] }

    func select(_ id: String?, in s: Place) {
        selection[s] = id
    }

    /// Show a docket in the main window: where it is in the list you're on,
    /// or in the Inbox if it needs you, or in All dockets.
    func show(_ id: String, store: Store) {
        userNavigated = true
        if section == .inbox, let item = store.inbox.first(where: { $0.docketId == id }) {
            select(item.id, in: .inbox)
            return
        }
        if case let .saved(viewId) = section,
           let d = store.docket(id),
           let view = UiPrefs.shared.views.first(where: { $0.id == viewId }),
           UiPrefs.matches(d, view: view, state: store.state)
        {
            select(id, in: section)
            return
        }
        if let d = store.docket(id), section.shows(d) {
            select(id, in: section)
            return
        }
        if let item = store.inbox.first(where: { $0.docketId == id }) {
            section = .inbox
            select(item.id, in: .inbox)
            return
        }
        section = .all
        select(id, in: .all)
    }

    func go(_ s: Place) {
        userNavigated = true
        section = s
    }
}

/// Typing in a text box: single-letter keys (G, C, J, K…) are text then.
@MainActor
func typing() -> Bool {
    NSApp.keyWindow?.firstResponder is NSText
}

/// The docket a window shows, and that window's place: for the Docket menu,
/// which acts on the window you're in.
struct DocketFocus {
    let id: String
    let nav: Nav
    /// The Mac its pen can be handed to from here now, from its page.
    var handTo: String? = nil
}

struct DocketFocusKey: FocusedValueKey {
    typealias Value = DocketFocus
}

extension FocusedValues {
    var docket: DocketFocus? {
        get { self[DocketFocusKey.self] }
        set { self[DocketFocusKey.self] = newValue }
    }
}

/// Done, refused: the docket's intent has acceptance items, and nothing
/// witnessed or checkable says they're met.
struct Closing: Identifiable {
    let id: String
    /// The hub's words.
    let why: String
    /// Where it was, to stay there if you cancel.
    let from: Status
}

/// Which window shows what the Store has to ask: each window's Nav, by its
/// window, so a refusal appears where you acted.
extension Windows {
    private final class Weak {
        weak var nav: Nav?
        init(_ n: Nav) { nav = n }
    }

    private static var navs: [Int: Weak] = [:]

    static func register(_ window: NSWindow?, _ nav: Nav) {
        guard let window else { return }
        navs = navs.filter { $0.value.nav != nil }
        navs[window.windowNumber] = Weak(nav)
    }

    /// The key window's Nav, or the main window's (brought forward).
    static func presenting() -> Nav {
        if let w = NSApp.keyWindow, let n = navs[w.windowNumber]?.nav { return n }
        if Snapshot.requested == nil { showMain() }
        return Nav.main
    }

    /// Settings, from outside a view.
    static var openSettings: (() -> Void)?
}

/// Hands a view its window, once it has one.
struct WindowReader: NSViewRepresentable {
    let found: (NSWindow?) -> Void

    func makeNSView(context: Context) -> NSView {
        let v = Probe()
        v.found = found
        return v
    }

    func updateNSView(_ v: NSView, context: Context) {}

    private final class Probe: NSView {
        var found: ((NSWindow?) -> Void)?
        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            let w = window
            DispatchQueue.main.async { [found] in found?(w) }
        }
    }
}

/// When G was last pressed: the key after it goes somewhere (G then D is All
/// dockets). A focused list sees keys before the window does, so its own
/// keys check this before acting on a single-letter shortcut.
@MainActor
enum Chord {
    static var gAt = Date.distantPast
    static var afterG: Bool { Date.now.timeIntervalSince(gAt) < 0.9 }
}

/// Single shared keymap table matching `web/src/keymap.ts` (F1.2, F3.4).
/// No key means opposite things in two places: in Inbox, `x` denies with 5s undo
/// and `d` NEVER denies. In Docket, `r` replies and `⇧R` renames.
enum Keymap {
    enum Scope: String, CaseIterable {
        case global = "Global"
        case inbox = "Inbox"
        case docket = "Docket"
    }

    struct Entry: Equatable {
        let scope: Scope
        let key: String
        let binding: String?
        let action: String
        let guardNote: String?
        let undoSeconds: Int?

        var description: String {
            if let guardNote { return "\(action) (\(guardNote))" }
            return action
        }
    }

    /// High-consequence actions wait this long with Undo before firing.
    static let undoSeconds = 5

    /// UserDefaults key for client-side Inbox snoozes (`wh.snooze`).
    static let snoozeDefaultsKey = "wh.snooze"

    /// Canonical go-to keys (`g` then key), matching `GO_MAP` in `web/src/keymap.ts`.
    static let goMap: [String: Place] = [
        "i": .inbox,
        "r": .reviews,
        "b": .builds,
        "a": .active,
        "d": .all,
        "x": .done,
        "n": .agents,
        "f": .traffic,
        "e": .effects,
        "t": .team,
        "m": .memory,
        "p": .recap,
    ]

    static let entries: [Entry] = [
        // Global
        Entry(scope: .global, key: "⌘K / /", binding: "/", action: "Command palette / search", guardNote: nil, undoSeconds: nil),
        Entry(scope: .global, key: "⌘,", binding: ",", action: "Settings", guardNote: nil, undoSeconds: nil),
        Entry(scope: .global, key: "c", binding: "c", action: "New docket", guardNote: nil, undoSeconds: nil),
        Entry(scope: .global, key: "g then i r b a d x n f e t m p s", binding: "g", action: "Go to view (Inbox, Reviews, Builds, Active, All, Done, Agents, Traffic, Effects, Team, Memory, Recap, Settings)", guardNote: nil, undoSeconds: nil),
        // Inbox
        Entry(scope: .inbox, key: "J / ↓", binding: "j", action: "Next row", guardNote: nil, undoSeconds: nil),
        Entry(scope: .inbox, key: "K / ↑", binding: "k", action: "Previous row", guardNote: nil, undoSeconds: nil),
        Entry(scope: .inbox, key: "↩", binding: "Enter", action: "Open selected docket", guardNote: nil, undoSeconds: nil),
        Entry(scope: .inbox, key: "O", binding: "o", action: "Open in Rex / Herdr", guardNote: "disabled if stale", undoSeconds: nil),
        Entry(scope: .inbox, key: "A", binding: "a", action: "Approve selected prompt", guardNote: "disabled if stale", undoSeconds: nil),
        Entry(scope: .inbox, key: "X", binding: "x", action: "Deny selected prompt", guardNote: "5-second undo", undoSeconds: undoSeconds),
        Entry(scope: .inbox, key: "R", binding: "r", action: "Reply to selected item", guardNote: nil, undoSeconds: nil),
        Entry(scope: .inbox, key: "P", binding: "p", action: "Post checked review", guardNote: "5-second undo", undoSeconds: undoSeconds),
        Entry(scope: .inbox, key: "S", binding: "s", action: "Snooze selected item (30m)", guardNote: "Undo toast", undoSeconds: nil),
        Entry(scope: .inbox, key: "E", binding: "e", action: "Mark selected docket Done (or File message)", guardNote: "5-second undo", undoSeconds: undoSeconds),
        Entry(scope: .inbox, key: "1–6", binding: "1-6", action: "Pick message option or prompt picker choice", guardNote: "Revise opens reply; Discard uses 5s undo", undoSeconds: nil),
        // Docket
        Entry(scope: .docket, key: "J / K", binding: "j/k", action: "Next / previous docket in list", guardNote: nil, undoSeconds: nil),
        Entry(scope: .docket, key: "Esc", binding: "Escape", action: "Back to list", guardNote: nil, undoSeconds: nil),
        Entry(scope: .docket, key: "O", binding: "o", action: "Open in Rex / Herdr", guardNote: "disabled if stale", undoSeconds: nil),
        Entry(scope: .docket, key: "R", binding: "r", action: "Focus reply / composer", guardNote: nil, undoSeconds: nil),
        Entry(scope: .docket, key: "⇧R", binding: "R", action: "Rename docket", guardNote: nil, undoSeconds: nil),
        Entry(scope: .docket, key: "S", binding: "s", action: "Change status menu", guardNote: nil, undoSeconds: nil),
        Entry(scope: .docket, key: "D", binding: "d", action: "Open Changes (diff)", guardNote: nil, undoSeconds: nil),
        Entry(scope: .docket, key: "E", binding: "e", action: "Mark docket Done", guardNote: "5-second undo", undoSeconds: undoSeconds),
        Entry(scope: .docket, key: "I", binding: "i", action: "Toggle inspector visibility", guardNote: nil, undoSeconds: nil),
    ]

    static func entries(in scope: Scope) -> [Entry] {
        entries.filter { $0.scope == scope }
    }

    /// Read active (non-expired) snoozed Inbox item keys from `UserDefaults` (`wh.snooze`).
    /// Accepts `[String: Double]` (epoch seconds or ms), JSON `Data`, or JSON `String`.
    static func activeSnoozedKeys(defaults: UserDefaults = .standard, now: Date = .now) -> Set<String> {
        guard let raw = defaults.object(forKey: snoozeDefaultsKey) else { return [] }
        let nowSec = now.timeIntervalSince1970
        let dict: [String: Double]
        if let d = raw as? [String: Double] {
            dict = d
        } else if let d = raw as? [String: NSNumber] {
            dict = d.mapValues(\.doubleValue)
        } else if let data = raw as? Data, let d = try? JSONDecoder().decode([String: Double].self, from: data) {
            dict = d
        } else if let str = raw as? String, let data = str.data(using: .utf8), let d = try? JSONDecoder().decode([String: Double].self, from: data) {
            dict = d
        } else {
            return []
        }
        var active = Set<String>()
        for (k, v) in dict where v.isFinite {
            let expirySec = v > 1_000_000_000_000 ? v / 1000.0 : v
            if expirySec > nowSec { active.insert(k) }
        }
        return active
    }

    /// True for Inbox items waiting on your answer right now: permissions/questions
    /// (`blocked`), inbox messages (`message`), and review gates (`review`).
    /// Failures (`error`) are counted separately; finished turns (`done`) stay in
    /// the list without inflating the badge.
    nonisolated static func isAnswerable(_ kind: InboxItem.Kind) -> Bool {
        kind == .blocked || kind == .message || kind == .review
    }

    /// Visible (non-snoozed) Inbox items.
    static func visibleInbox(_ inbox: [InboxItem], snoozed: Set<String> = activeSnoozedKeys()) -> [InboxItem] {
        guard !snoozed.isEmpty else { return inbox }
        return inbox.filter { !snoozed.contains($0.id) }
    }

    /// Single canonical "needs you" count used everywhere on Mac:
    /// sidebar Inbox badge, Inbox header subtitle, menu bar, Dock badge, and notification badge.
    static func needsYouCount(_ inbox: [InboxItem], snoozed: Set<String> = activeSnoozedKeys()) -> Int {
        visibleInbox(inbox, snoozed: snoozed).filter { isAnswerable($0.kind) }.count
    }

    /// Visible (non-snoozed) failure count shown beside the waiting-on-you count.
    static func failedCount(_ inbox: [InboxItem], snoozed: Set<String> = activeSnoozedKeys()) -> Int {
        visibleInbox(inbox, snoozed: snoozed).filter { $0.kind == .error }.count
    }

    static func hasUrgent(_ inbox: [InboxItem], snoozed: Set<String> = activeSnoozedKeys()) -> Bool {
        visibleInbox(inbox, snoozed: snoozed).contains { isAnswerable($0.kind) || $0.kind == .error }
    }
}
