import AppKit
import Foundation
import Observation

/// A short note at the bottom of the window: what just happened, and its undo.
struct Toast: Identifiable {
    let id = UUID()
    let text: String
    let error: Bool
    let action: (label: String, run: () -> Void)?
}

/// One thing in the Inbox: a prompt, a review to post, a message, a failure,
/// or a finished turn.
struct InboxItem: Identifiable, Hashable {
    enum Kind: Int { case blocked, review, message, error, done }
    let kind: Kind
    let docket: Docket?
    let docketId: String
    let title: String
    let line: String
    let at: String?
    let msg: Msg?
    let pr: ReviewPr?
    let id: String
    /// The agent asking, on a docket with several (nil on an older hub's).
    var agent: DocketAgent? = nil
    /// What it's doing: the prompt it waits on.
    var live: Live? = nil
    /// An agent's message to you on another Mac.
    var fleetMsg: FleetMessage? = nil
    /// A review on another Mac that needs you: read only here.
    var fleetReview: FleetReview? = nil
    /// The other Mac it's on, when it's another Mac's.
    var node: String? = nil
    /// A Fleet v2 remote worker binding's permission prompt (answered via `/api/v1/bindings/{b}/answer`).
    var remotePrompt: RemotePromptAsk? = nil
    /// The enrolled worker label when this Inbox item comes from a Fleet v2 remote worker.
    var remoteWorker: String? = nil
    /// That Mac isn't heard from: greyed, nothing to press.
    var away: Bool { fleetMsg?.away == true || fleetReview?.away == true || live?.away == true }

    /// Which agent, when its docket has more than one on it.
    var who: String? { docket?.several == true ? agent?.label : nil }
    /// The block to act on: nil means the docket's lead.
    var block: String? { remotePrompt?.binding ?? live?.binding ?? agent?.block }

    static func == (a: InboxItem, b: InboxItem) -> Bool {
        a.id == b.id && a.line == b.line && a.docket == b.docket && a.msg == b.msg && a.pr == b.pr
            && a.live == b.live && a.fleetMsg == b.fleetMsg && a.fleetReview == b.fleetReview
            && a.node == b.node && a.remotePrompt == b.remotePrompt && a.remoteWorker == b.remoteWorker
    }
    func hash(into h: inout Hasher) { h.combine(id) }
}

/// Reads that may overlap, in the order they started: one lands only if no
/// read that started after it has landed already.
struct Overtaking {
    private var started = 0
    private var landed = 0

    /// A read starts: its number.
    mutating func begin() -> Int {
        started += 1
        return started
    }

    /// Read `n` finished: whether it may land (none newer has).
    mutating func land(_ n: Int) -> Bool {
        guard n > landed else { return false }
        landed = n
        return true
    }
}

/// A docket's change counter (`Store.changes(of:)`): one object each, so a
/// change to one docket wakes only the views that show it.
@Observable @MainActor
final class Tick {
    var n = 0
}

/// One `settings` event from the hub's event stream.
struct SettingsEvent: Equatable {
    let seq: Int
    let version: Int
    let changed: Set<String>
    let broken: JSON?
    var isReconnect: Bool = false
}

/// The app's one view of the hub: its state, kept live, and what you do to it.
@Observable @MainActor
final class Store {
    static let shared = Store()

    let hub = HubClient()
    /// Fleet v2 runs, workers and pools on the change feed.
    let runBook: RunBook

    init() {
        runBook = RunBook(transport: hub)
    }

    func applyStateForTest(_ next: HubState) {
        current = next
        state = next
        hasState = true
        publish(next)
        inbox = Self.inbox(next)
    }
    /// The whole of /api/state. A view that reads it draws again whenever
    /// anything in it changes: a docket's page reads the pieces below, and
    /// `docket(_:)`, which change only when they do.
    private(set) var state: HubState?
    /// There's a state (the hub has answered once).
    private(set) var hasState = false
    /// `state`, read without following it (`docket(_:)` follows the docket's
    /// own `Tick` instead).
    @ObservationIgnored private var current: HubState?
    /// Pieces of the state, each set only when it changes.
    private(set) var messages: [Msg] = []
    private(set) var owner = "you"
    private(set) var tasks: [BuildTask] = []
    private(set) var prs: [ReviewPr] = []
    private(set) var reviewOn = false
    private(set) var reviewPaused = false
    /// How Review posts: "auto", or "ask".
    private(set) var reviewPost: String?
    private(set) var spawnRuntime = "Rex"
    private(set) var buildRepos: [String] = []
    /// This hub's member handle in its workspace, if it's in one.
    private(set) var me: String?
    private(set) var error: String?
    /// Following the hub's events right now; and whether it ever has.
    private(set) var live = false {
        didSet { if live { wasLive = true } }
    }

    private(set) var wasLive = false
    /// What needs you, worked out once for each state (the sidebar, the
    /// menu bar and the Dock read them often).
    private(set) var inbox: [InboxItem] = []
    private(set) var concerns: [Concern] = []
    private(set) var urgent = 0
    /// Bumps when a refresh is asked for (⌘R, after a write, another hub):
    /// what reloads on its own clock (Recap) reloads now.
    private(set) var refreshes = 0
    /// Bumps when memory may have changed: a `memory` event, a refresh, or
    /// following the hub again. Memory views reload on it.
    private(set) var memoryChanges = 0
    /// Bumps when settings changed on disk, in the CLI, or in another app.
    private(set) var settingsChanges = 0
    /// Bumps on an event that may move Traffic: a message sent, an agent's
    /// state (a message's status changes with it), a docket's change.
    private(set) var trafficChanges = 0
    /// Moves on each `live` event: a page with another Mac's agents reads them again.
    private(set) var liveChanges = 0
    /// Bumps when anything may have changed unseen (following the hub
    /// again): Traffic reads its window whole, not only past its cursor.
    private(set) var trafficResets = 0
    private(set) var lastSettingsEvent: SettingsEvent?
    /// Monotonic log of recent `settings` and reconnect events so fast bursts
    /// never overwrite an unread event's `changed` keys before Settings drains them.
    private(set) var settingsEvents: [SettingsEvent] = []
    private(set) var toasts: [Toast] = []
    /// Starting the hub (`wh up`) from the app.
    private(set) var startingHub = false

    private var started = false
    private var refreshing = false
    private var again = false
    private var scheduled = false
    /// The last /api/state, as it came, and its ETag: an answer the same
    /// as the last is no change, and costs nothing more.
    @ObservationIgnored private var stateBytes: Data?
    @ObservationIgnored private var stateTag: String?
    @ObservationIgnored private var stateMemo: JSONMemo = [:]
    /// The next read is whole, not only what changed since the state held
    /// (`?since=`): at first, after following the hub again, after ⌘R, and
    /// after an answer that couldn't be laid over the state held.
    @ObservationIgnored private var wholeNext = true
    @ObservationIgnored private var order = Overtaking()
    /// The dockets events named since the last refresh, and whether one
    /// came that names none we can place (each open page reloads then).
    @ObservationIgnored private var named: Set<String> = []
    @ObservationIgnored private var everyone = false
    /// Bumps when anything may have changed unseen (following the hub
    /// again, a refresh, an event we can't place): an open page reads itself
    /// whole then, not only the entries past its last.
    @ObservationIgnored private(set) var epoch = 0
    /// Each docket's change counter, made as a view first asks for it.
    @ObservationIgnored private var ticks: [String: Tick] = [:]

    var dockets: [Docket] { state?.dockets ?? [] }

    /// One docket, as /api/state has it. A view that reads it draws again
    /// when that docket changes, not when another does.
    func docket(_ id: String?) -> Docket? {
        guard let id else { return nil }
        _ = tick(id).n
        return current?.byId[id]
    }

    func task(for docket: String) -> BuildTask? { tasks.first { $0.docket == docket } }
    func pr(for docket: String) -> ReviewPr? { prs.first { $0.docket == docket } }

    // ---- following the hub ----

    func start() {
        guard !started else { return }
        started = true
        Task { await runRefresh(now: true) }
        Task { await UiPrefs.shared.load(hub: hub) }
        Task { await follow() }
        runBook.start()
        // Times and anything missed: every 30 seconds, as the web app does.
        Task {
            while true {
                try? await Task.sleep(for: .seconds(30))
                await self.runRefresh()
                await self.checkNotifying()
            }
        }
        NotificationCenter.default.addObserver(forName: NSApplication.didBecomeActiveNotification, object: nil, queue: .main) { _ in
            Task { @MainActor in await Store.shared.checkNotifying() }
        }
    }

    private var stream: Task<Void, Never>?
    private var retrySleep: Task<Void, Never>?
    @ObservationIgnored private var reconnectImmediately = false
    /// The current stream told the hub the app posts notifications: only
    /// then does it post them (the hub posts none of its own).
    private(set) var notifying = false

    /// Whether the app may post changed (System Settings, or Settings here):
    /// follow again, telling the hub.
    func checkNotifying() async {
        if await Notifier.shared.canPost() != notifying { reconnect() }
    }

    /// Follow again from the top: the hub address changed (`resetState: true`), or whether the
    /// app posts notifications did (`resetState: false`).
    func reconnect(resetState: Bool = false) {
        reconnectImmediately = true
        if resetState {
            resetForHubSwitch(clearNav: true)
        } else {
            runBook.resetAndResnapshot()
        }
        stream?.cancel()
        retrySleep?.cancel()
        if resetState {
            let hub = self.hub
            Task { await runRefresh(now: true) }
            Task { await UiPrefs.shared.load(hub: hub) }
        }
    }

    /// Switch to a different hub URL: drop all cached state from the previous hub
    /// (ETag, bytes, memo, dockets, inbox, concerns, selection, RunBook) and reconnect immediately.
    func switchHub() {
        reconnect(resetState: true)
    }

    /// Pure state reset executed when switching hubs so zero cross-hub ETag or state leaks survive.
    func resetForHubSwitch(clearNav: Bool = true) {
        // Advance Overtaking so any in-flight refresh from the old hub cannot land.
        _ = order.begin()
        stateBytes = nil
        stateTag = nil
        stateMemo = [:]
        current = nil
        state = nil
        hasState = false
        messages = []
        owner = "you"
        tasks = []
        prs = []
        reviewOn = false
        reviewPaused = false
        reviewPost = nil
        spawnRuntime = "Rex"
        buildRepos = []
        me = nil
        inbox = []
        concerns = []
        urgent = 0
        error = nil
        live = false
        wasLive = false
        named = []
        everyone = true
        wholeNext = true
        epoch += 1
        refreshes += 1
        memoryChanges += 1
        trafficResets += 1
        if clearNav {
            Nav.main.selection.removeAll()
            Nav.main.current = nil
        }
        Badge.update(0)
        runBook.resetAndResnapshot()
    }

    private func follow() async {
        var wait = 1.0
        while true {
            reconnectImmediately = false
            let notifies = await Notifier.shared.canPost()
            notifying = notifies
            let task = Task { @MainActor in
                do {
                    for try await ev in hub.events(notifies: notifies) {
                        live = true
                        wait = 1
                        if ev["type"].str == "notify" { Notifier.shared.post(ev) }
                        heard(ev)
                        bump()
                    }
                } catch {}
            }
            stream = task
            await task.value
            live = false
            if reconnectImmediately {
                wait = 1.0
                continue
            }
            let sleepDuration = wait
            let sleeper = Task {
                _ = try? await Task.sleep(for: .seconds(sleepDuration))
            }
            retrySleep = sleeper
            await sleeper.value
            retrySleep = nil
            wait = reconnectImmediately ? 1.0 : min(wait * 2, 10)
        }
    }

    /// What an event from the hub can change, for what's open to reload.
    enum Reach: Equatable {
        /// These dockets' pages (none: only what /api/state has).
        case dockets(Set<String>)
        /// Memory, and what /api/state has.
        case memory
        /// Settings changed: reload open Settings windows and /api/state.
        case settings
        /// Anything: every open page, and memory.
        case everything
    }

    /// What an event concerns (src/hub.rs and friends send them): the
    /// dockets it names; every one for an event we can't place. The refresh
    /// after it also reloads any docket whose line in /api/state changed
    /// (how a `live` event that names none finds its dockets).
    nonisolated static func reach(_ ev: JSON) -> Reach {
        let docket = ev["docket"].text
        switch ev["type"].str {
        case "docket", "turn", "needs", "build":
            return docket.map { .dockets([$0]) } ?? .everything
        case "review":
            // One without a docket changes only the Reviews list, in /api/state.
            return .dockets(docket.map { [$0] } ?? [])
        case "live":
            // Some agent's state: the dockets it names, else the state's diff.
            return .dockets(Set(ev["dockets"].array.compactMap(\.text)))
        case "message", "notify":
            // Messages are in /api/state; a docket page shows them from there.
            return .dockets([])
        case "changes", "run":
            // The change feed hint and M1 run hint: RunBook follows the feed,
            // while /api/state stays up to date via delta/ETag for attention items.
            return .dockets([])
        case "memory":
            return .memory
        case "settings":
            return .settings
        default:
            // Connected again ("open", the hub's hello), a team's change, or
            // one we can't read: anything may have changed meanwhile.
            return .everything
        }
    }

    /// Whether an event may move Traffic (web/src/Traffic.tsx reads again on
    /// the same): a message, an agent's state, a docket's or a turn's change.
    nonisolated static func movesTraffic(_ ev: JSON) -> Bool {
        ["message", "live", "docket", "turn", "needs", "notify"].contains(ev["type"].str ?? "")
    }

    /// Whether any of `ids` is a repo's memory docket (src/memory.rs opens
    /// "Memory: <repo>", protocol none), as the web app tells (Memory.tsx).
    nonisolated static func touchesMemory(_ ids: Set<String>, _ state: HubState?) -> Bool {
        ids.contains { id in
            guard let d = state?.byId[id] else { return false }
            return d.proto == "none" && d.title.hasPrefix("Memory: ")
        }
    }

    func heard(_ ev: JSON) {
        if ["needs", "notify"].contains(ev["type"].str) { hurry = true }
        if Self.movesTraffic(ev) { trafficChanges += 1 }
        // One from a worker's agent names no docket, and isn't in /api/state.
        if ev["type"].str == "live" { liveChanges += 1 }
        if ev["type"].str == "changes" {
            let seq = ev["seq"].int.map { UInt64(max(0, $0)) }
            runBook.onHint(seq: seq)
        }
        switch Self.reach(ev) {
        case let .dockets(ids):
            named.formUnion(ids)
        case .memory: memoryChanges += 1
        case .settings:
            settingsChanges += 1
            let changedKeys = ev["changed"].strings
            let sEv = SettingsEvent(
                seq: settingsChanges,
                version: ev["version"].int ?? 0,
                changed: Set(changedKeys),
                broken: ev["broken"].exists ? ev["broken"] : nil,
                isReconnect: false
            )
            lastSettingsEvent = sEv
            settingsEvents.append(sEv)
            if settingsEvents.count > 64 { settingsEvents.removeFirst(settingsEvents.count - 64) }
            if UiPrefs.shouldReload(changed: changedKeys) {
                let hub = self.hub
                Task { await UiPrefs.shared.load(hub: hub) }
            }
        case .everything:
            everyone = true
            wholeNext = true
            epoch += 1
            trafficResets += 1
            memoryChanges += 1
            settingsChanges += 1
            runBook.nudge()
            let sEv = SettingsEvent(seq: settingsChanges, version: 0, changed: [], broken: nil, isReconnect: true)
            lastSettingsEvent = sEv
            settingsEvents.append(sEv)
            if settingsEvents.count > 64 { settingsEvents.removeFirst(settingsEvents.count - 64) }
            let hub = self.hub
            Task { await UiPrefs.shared.load(hub: hub) }
        }
    }

    /// A docket's change counter: a view that shows the docket reads it
    /// (`.task(id:)`) to reload when the docket changes, and only then.
    func changes(of docket: String) -> Int {
        tick(docket).n
    }

    private func tick(_ id: String) -> Tick {
        if let t = ticks[id] { return t }
        let t = Tick()
        ticks[id] = t
        return t
    }

    /// While the hub is busy (agents at work: an event every moment), a
    /// refresh starts at most this often; each one redraws the lists.
    static let busyGap: Duration = .milliseconds(500)
    @ObservationIgnored private var lastRefresh = ContinuousClock.now - .seconds(60)
    /// An agent asks you something: refresh without waiting out the gap.
    @ObservationIgnored private var hurry = false

    /// Something changed: refresh soon, once for a burst of changes.
    func bump() {
        if refreshing {
            again = true
            return
        }
        guard !scheduled else { return }
        scheduled = true
        Task {
            try? await Task.sleep(for: .milliseconds(150))
            scheduled = false
            await runRefresh()
        }
    }

    /// `now`: you asked for it (⌘R, a write): no waiting out the gap.
    private func runRefresh(now: Bool = false) async {
        if refreshing {
            again = true
            return
        }
        refreshing = true
        var first = now
        repeat {
            again = false
            let since = ContinuousClock.now - lastRefresh
            if !first, !hurry, since < Self.busyGap {
                try? await Task.sleep(for: Self.busyGap - since)
            }
            first = false
            hurry = false
            lastRefresh = .now
            // What the events since the last refresh named, taken now: those
            // that come while it runs are the next one's.
            let names = named, all = everyone
            named = []
            everyone = false
            // (The dockets whose line changed it bumps itself.)
            let changed = await refresh()
            // A repo's memory is kept on a docket of its own: its events are
            // memory's. (Told after the refresh, so a new one is known.)
            if !all, Self.touchesMemory(names.union(changed), current) { memoryChanges += 1 }
            if all {
                for t in ticks.values { t.n += 1 }
            } else {
                for id in names.subtracting(changed) { ticks[id]?.n += 1 }
            }
        } while again
        refreshing = false
    }

    /// Read /api/state again. Off the main thread: the read, the parse, and
    /// the comparison with the last (an answer the same as the last stops
    /// there). Dockets and the rest that didn't change keep their values, so
    /// a list row of one that didn't change compares equal at once and isn't
    /// drawn again. The dockets that changed (or came, or went).
    @discardableResult
    func refresh() async -> Set<String> {
        // Refreshes can overlap (at launch, a notification's answer, the
        // clock's): one that started before the last applied doesn't land
        // after it, so the state never goes back.
        let mine = order.begin()
        // Only what changed since the state held, unless it's to be read whole.
        let since = wholeNext ? nil : current?.cursor
        wholeNext = false
        let path = since.flatMap { $0.addingPercentEncoding(withAllowedCharacters: .alphanumerics.union(CharacterSet(charactersIn: ".-_"))) }.map { "/api/state?since=\($0)" } ?? "/api/state"
        do {
            let got = try await hub.fetch(path, etag: stateTag)
            guard case let .new(bytes, tag) = got, bytes != stateBytes else {
                // The same as before: the hub answers again, whatever failed before.
                guard order.land(mine) else { return [] }
                error = nil
                let n = Notifier.needsYouCount(items: inbox)
                if n != urgent { urgent = n }
                Badge.update(n)
                if let state { Notifier.shared.reconcile(state) }
                return []
            }
            let before = state, memo = stateMemo
            let read: (HubState, Set<String>, JSONMemo)?
            do {
                read = try await Task.detached(priority: .userInitiated) { () throws -> (HubState, Set<String>, JSONMemo) in
                    try HubState.answer(bytes, since: since, over: before, memo: memo)
                }.value
            } catch is HubState.Unplaceable {
                read = nil
            }
            guard let (next, changed, nextMemo) = read else {
                // A change it can't place over what it holds: read it whole, now.
                wholeNext = true
                stateBytes = nil
                guard order.land(mine) else { return [] }
                return await refresh()
            }
            guard order.land(mine) else { return [] }
            stateMemo = nextMemo
            stateBytes = bytes
            stateTag = tag
            Docket.me = next.team?.you
            Fleet.set(next.j["fleet"])
            current = next
            state = next
            hasState = true
            publish(next)
            for id in changed { ticks[id]?.n += 1 }
            error = nil
            let items = Self.inbox(next)
            if items != inbox { inbox = items }
            let worries = Self.concerns(next, inbox: items)
            if worries != concerns { concerns = worries }
            let n = Notifier.needsYouCount(items: items)
            if n != urgent { urgent = n }
            Notifier.shared.reconcile(next)
            Badge.update(n)
            return changed
        } catch {
            // A failure that a later answer already overtook says nothing.
            guard order.land(mine) else { return [] }
            if !(error is CancellationError) { self.error = Self.words(error) }
            Badge.update(0)
            return []
        }
    }

    /// Set each piece of the state a docket's page reads, if it changed.
    private func publish(_ s: HubState) {
        if s.messages != messages { messages = s.messages }
        if s.owner != owner { owner = s.owner }
        let t = s.tasks
        if t != tasks { tasks = t }
        let p = s.prs
        if p != prs { prs = p }
        let on = s.review?.enabled == true
        if on != reviewOn { reviewOn = on }
        let paused = s.review?.paused == true
        if paused != reviewPaused { reviewPaused = paused }
        let post = s.review?.j["post"].str
        if post != reviewPost { reviewPost = post }
        if s.spawnRuntime != spawnRuntime { spawnRuntime = s.spawnRuntime }
        let r = s.build?.repos ?? []
        if r != buildRepos { buildRepos = r }
        if s.team?.you != me { me = s.team?.you }
    }

    /// Refresh now, and tell open dockets (and Recap, and Memory) to reload.
    func reload() {
        everyone = true
        wholeNext = true
        epoch += 1
        refreshes += 1
        memoryChanges += 1
        runBook.nudge()
        Task { await runRefresh(now: true) }
        let hub = self.hub
        Task { await UiPrefs.shared.load(hub: hub) }
    }

    static func words(_ e: Error) -> String {
        if let h = e as? HubError { return h.message }
        let ns = e as NSError
        if ns.domain == NSURLErrorDomain, [NSURLErrorCannotConnectToHost, NSURLErrorNetworkConnectionLost, NSURLErrorTimedOut, NSURLErrorCannotFindHost].contains(ns.code) {
            return "The hub isn't running"
        }
        return e.localizedDescription
    }

    /// The hub isn't answering at all (as opposed to answering with an error).
    /// (It reads `hasState`, not `state`: the window around everything
    /// reads it, and needn't draw again for each change in the state.)
    var hubDown: Bool { !hasState && error == "The hub isn't running" }

    /// Start the hub at login and now: `wh up`, as in a terminal. Local hub only.
    func startHub() {
        guard hub.isLocalHub, !startingHub else { return }
        startingHub = true
        Task.detached {
            let result = Shell.run(Shell.wh, ["up"])
            await MainActor.run {
                self.startingHub = false
                if result.ok {
                    self.toast("The hub is starting")
                } else {
                    self.toast(result.output.isEmpty ? "Couldn't find wh: install it with `\(Flavor.setup)`" : result.output, error: true)
                }
                Task {
                    try? await Task.sleep(for: .seconds(1.5))
                    await self.runRefresh()
                }
            }
        }
    }

    // ---- what needs you ----

    nonisolated static func inbox(_ state: HubState?) -> [InboxItem] {
        guard let state else { return [] }
        var items: [InboxItem] = []
        let attention = ["ready": "Ready to post", "blocked": "Blocked", "start-failed": "Didn't start", "stalled": "Stalled", "pane-closed": "Pane closed", "error": "Failed"]
        for p in state.prs {
            guard let a = p.attention else { continue }
            let d = p.docket.flatMap { state.byId[$0] }
            let what = a.kind == "ready" ? [draftLine(p) ?? a.text, p.waitsWhy.map { "waits for you: \($0)" }].compactMap { $0 }.joined(separator: " · ") : a.text
            items.append(InboxItem(kind: .review, docket: d, docketId: p.docket ?? p.key, title: d?.title ?? "Review \(p.key)\(p.title.map { ": \($0)" } ?? "")", line: "\(attention[a.kind] ?? "Needs you") (round \(a.round)): \(what)", at: p.updatedAt, msg: nil, pr: p, id: "rv:\(p.fullKey)"))
        }
        for r in state.fleetReviews {
            let d = state.byId[r.docket]
            let round = r.round.map { " (round \($0))" } ?? ""
            let line = "\(r.kind.flatMap { attention[$0] } ?? "Needs you")\(round): \(r.text ?? r.title ?? "") · answer on \(macName(r.node))"
            items.append(InboxItem(kind: .review, docket: d, docketId: r.docket, title: d?.title ?? "Review \(r.key ?? r.docket)\(r.title.map { ": \($0)" } ?? "")", line: line, at: r.updatedAt, msg: nil, pr: nil, id: r.id, fleetReview: r, node: r.node))
        }
        for m in state.messages {
            let d = m.docket.flatMap { state.byId[$0] }
            items.append(InboxItem(kind: .message, docket: d, docketId: m.docket ?? "#\(m.id)", title: d?.title ?? m.title, line: "\(m.who): \(m.title)", at: m.createdAt, msg: m, pr: nil, id: "m\(m.id)"))
        }
        for m in state.fleetMessages {
            let d = state.byId[m.docket]
            items.append(InboxItem(kind: .message, docket: d, docketId: m.docket, title: d?.title ?? m.docketTitle ?? m.title, line: "\(m.who): \(m.title)", at: m.createdAt, msg: nil, pr: nil, id: m.id, fleetMsg: m, node: m.node))
        }
        // One for each agent that needs you, not one for each docket: the
        // lead's is the docket's own (its id), the others' are by block.
        let presence = state.j["presence"]
        for d in state.dockets {
            let node = Fleet.node(of: d.id, presence: presence)
            for (i, (a, l)) in d.lives.enumerated() {
                let id = i == 0 ? d.id : "\(d.id)@\(a?.block ?? "\(i)")"
                let name = a.map { d.several ? $0.label : appName($0.app) } ?? appName(d.agent?.app)
                switch l.state {
                case .blocked:
                    items.append(InboxItem(kind: .blocked, docket: d, docketId: d.id, title: d.title, line: l.msg.flatMap { $0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : $0 } ?? l.wordlessAsk(app: a?.app) ?? "\(name) needs you", at: l.since, msg: nil, pr: nil, id: id, agent: a, live: l, node: node))
                case .error where d.isOpen:
                    items.append(InboxItem(kind: .error, docket: d, docketId: d.id, title: d.title, line: l.msg ?? "Failed", at: l.since, msg: nil, pr: nil, id: id, agent: a, live: l, node: node))
                case .done where d.isOpen:
                    // The docket's last turn is the lead's, or the only one's.
                    let said = i == 0 ? firstLine(d.lastTurn) : nil
                    items.append(InboxItem(kind: .done, docket: d, docketId: d.id, title: d.title, line: said ?? "Finished its turn", at: l.since ?? d.updatedAt, msg: nil, pr: nil, id: id, agent: a, live: l, node: node))
                default: break
                }
            }
        }
        // Remote Fleet v2 permission prompts & asks (from `attention` + `asks[]`), deduplicated by binding.
        var coveredRemoteBindings = Set<String>()
        for c in state.attention where c.kind == "prompt" {
            guard let rp = c.promptAsk else { continue }
            coveredRemoteBindings.insert(rp.binding)
            let d = state.byId[rp.docket]
            let agent = d?.onAgents.first { $0.block == rp.binding }
            items.append(InboxItem(
                kind: .blocked,
                docket: d,
                docketId: rp.docket,
                title: d?.title ?? (c.title.isEmpty ? rp.alias : c.title),
                line: rp.wordsText,
                at: rp.at ?? c.at,
                msg: nil,
                pr: nil,
                id: "rp:\(rp.binding)",
                agent: agent,
                live: d?.remoteAgents.first(where: { $0.binding == rp.binding }),
                node: rp.worker,
                remotePrompt: rp,
                remoteWorker: rp.worker
            ))
        }
        for a in state.asks where a.remote {
            let d = state.byId[a.docket]
            let binding = a.binding ?? a.block ?? a.docket
            if let rp = RemotePromptAsk.fromAsk(a, docket: d) {
                guard coveredRemoteBindings.insert(rp.binding).inserted else { continue }
                let agent = d?.onAgents.first { $0.block == rp.binding }
                items.append(InboxItem(
                    kind: .blocked,
                    docket: d,
                    docketId: rp.docket,
                    title: d?.title ?? rp.alias,
                    line: rp.wordsText,
                    at: rp.at ?? a.since,
                    msg: nil,
                    pr: nil,
                    id: "rp:\(rp.binding)",
                    agent: agent,
                    live: d?.remoteAgents.first(where: { $0.binding == rp.binding }),
                    node: rp.worker,
                    remotePrompt: rp,
                    remoteWorker: rp.worker
                ))
            } else if a.what == "blocked", !coveredRemoteBindings.contains(binding) {
                coveredRemoteBindings.insert(binding)
                let rl = d?.remoteAgents.first(where: { $0.binding == binding }) ?? d?.remoteLive
                let agent = d?.onAgents.first { $0.block == binding }
                let label = a.alias ?? appName(a.app)
                let line = a.msg?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty == false ? a.msg! : "\(label) needs you"
                items.append(InboxItem(
                    kind: .blocked,
                    docket: d,
                    docketId: a.docket,
                    title: d?.title ?? label,
                    line: line,
                    at: a.updatedAt ?? a.since,
                    msg: nil,
                    pr: nil,
                    id: "rp:\(binding)",
                    agent: agent,
                    live: rl,
                    node: a.worker,
                    remotePrompt: nil,
                    remoteWorker: a.worker
                ))
            } else if a.what == "error", d?.isOpen != false, !coveredRemoteBindings.contains(binding) {
                coveredRemoteBindings.insert(binding)
                let rl = d?.remoteAgents.first(where: { $0.binding == binding }) ?? d?.remoteLive
                let agent = d?.onAgents.first { $0.block == binding }
                items.append(InboxItem(
                    kind: .error,
                    docket: d,
                    docketId: a.docket,
                    title: d?.title ?? a.alias ?? a.docket,
                    line: a.msg ?? "Failed",
                    at: a.updatedAt ?? a.since,
                    msg: nil,
                    pr: nil,
                    id: "re:\(binding)",
                    agent: agent,
                    live: rl,
                    node: a.worker,
                    remotePrompt: nil,
                    remoteWorker: a.worker
                ))
            }
        }
        // Remote bindings on dockets that finished a turn (or blocked/errored without appearing in asks).
        for d in state.dockets {
            for rl in d.remoteAgents {
                let b = rl.binding ?? rl.block
                guard !b.isEmpty, !coveredRemoteBindings.contains(b) else { continue }
                let agent = d.onAgents.first { $0.block == b || $0.block == rl.block }
                switch rl.state {
                case .blocked:
                    coveredRemoteBindings.insert(b)
                    let rp = RemoteAgent.fromState(rl)?.promptAsk(docket: d.id)
                    items.append(InboxItem(
                        kind: .blocked,
                        docket: d,
                        docketId: d.id,
                        title: d.title,
                        line: rp?.wordsText ?? rl.msg ?? "\(rl.alias ?? appName(rl.app)) needs you",
                        at: rl.updatedAt ?? rl.since,
                        msg: nil,
                        pr: nil,
                        id: "rp:\(b)",
                        agent: agent,
                        live: rl,
                        node: rl.worker,
                        remotePrompt: rp,
                        remoteWorker: rl.worker
                    ))
                case .error where d.isOpen:
                    coveredRemoteBindings.insert(b)
                    items.append(InboxItem(
                        kind: .error,
                        docket: d,
                        docketId: d.id,
                        title: d.title,
                        line: rl.msg ?? "Failed",
                        at: rl.since,
                        msg: nil,
                        pr: nil,
                        id: "re:\(b)",
                        agent: agent,
                        live: rl,
                        node: rl.worker,
                        remotePrompt: nil,
                        remoteWorker: rl.worker
                    ))
                case .done where d.isOpen:
                    coveredRemoteBindings.insert(b)
                    items.append(InboxItem(
                        kind: .done,
                        docket: d,
                        docketId: d.id,
                        title: d.title,
                        line: firstLine(d.lastTurn) ?? "Finished its turn",
                        at: rl.since ?? d.updatedAt,
                        msg: nil,
                        pr: nil,
                        id: "rd:\(b)",
                        agent: agent,
                        live: rl,
                        node: rl.worker,
                        remotePrompt: nil,
                        remoteWorker: rl.worker
                    ))
                default: break
                }
            }
        }
        return items.sorted { a, b in a.kind.rawValue != b.kind.rawValue ? a.kind.rawValue < b.kind.rawValue : (a.at ?? "") > (b.at ?? "") }
    }

    // `concerns`: what needs a look beyond your asks, the Inbox's Attention.

    /// The hub's attention list, less what's already an ask: a Review's,
    /// a Build's stop, or a remote permission prompt shows in the Inbox as its
    /// primary ask, so it isn't listed twice.
    nonisolated static func concerns(_ state: HubState?, inbox: [InboxItem]) -> [Concern] {
        guard let state else { return [] }
        return state.attention.filter { c in
            switch c.kind {
            case "review":
                return !inbox.contains { $0.kind == .review && ($0.docketId == c.docket || $0.pr?.key == c.title || $0.pr?.fullKey == c.title) }
            case "build":
                return !inbox.contains { $0.docketId == c.docket }
            case "prompt":
                if let b = c.binding, !b.isEmpty {
                    return !inbox.contains { $0.remotePrompt?.binding == b || $0.id == "rp:\(b)" }
                }
                return true
            default:
                return true
            }
        }
    }

    /// What needs you now: the Dock badge and the menu bar's count.
    /// Canonical count of answerable items waiting on you (`blocked`, `message`, `review`),
    /// matching `Keymap.needsYouCount` and `Notifier.needsYouCount`. Failures are counted separately.
    nonisolated static func urgent(_ state: HubState?) -> Int {
        Self.inbox(state).filter { Keymap.isAnswerable($0.kind) }.count
    }

    // ---- toasts ----

    func toast(_ text: String, error: Bool = false, action: (label: String, run: () -> Void)? = nil) {
        let t = Toast(text: text, error: error, action: action)
        toasts = Array(toasts.suffix(2)) + [t]
        let wait: Double = action != nil ? 5.5 : error ? 6 : 3.2
        Task {
            try? await Task.sleep(for: .seconds(wait))
            toasts.removeAll { $0.id == t.id }
        }
    }

    func dismiss(_ t: Toast) { toasts.removeAll { $0.id == t.id } }

    /// Run a write; on failure, say why. True if it went through.
    @discardableResult
    func act(_ path: String, _ body: [String: Any] = [:], done: String? = nil, slow: Bool = false) async -> JSON? {
        do {
            let r = try await hub.post(path, body, slow: slow)
            if let done { toast(done) }
            reload()
            return r
        } catch {
            toast(Self.words(error), error: true)
            reload()
            return nil
        }
    }

    // ---- dockets ----

    /// A docket's page, read once (an open page reads through `PageLoader`).
    nonisolated func page(_ id: String) async throws -> DocketPage {
        let bytes = try await hub.data("/api/dockets/\(id)")
        return try await Task.detached(priority: .userInitiated) { try DocketPage.read(bytes, over: nil) }.value
    }

    func setStatus(_ id: String, _ status: Status, undo: Status? = nil) {
        Task {
            do {
                try await hub.post("/api/dockets/\(id)/set", ["status": status.rawValue])
                reload()
            } catch let e as HubError where e.status == 409 && status == .done {
                // The rule for done: it needs evidence. Say why, in the
                // window you're in, and offer its checks or your word.
                reload()
                Windows.presenting().closing = Closing(id: id, why: e.message, from: undo ?? docket(id)?.status ?? .in_progress)
                return
            } catch {
                toast(Self.words(error), error: true)
                reload()
                return
            }
            if let undo, undo != status {
                toast("\(id) moved to \(status.label)", action: ("Undo", { [weak store = self] in
                    Task { await store?.act("/api/dockets/\(id)/set", ["status": undo.rawValue], done: "\(id) is back in \(undo.label)") }
                }))
            } else {
                toast("\(id) moved to \(status.label)")
            }
        }
    }

    /// Close it with nothing witnessed or checkable behind it: on your word,
    /// with why. The record keeps the reason.
    /// Throws the hub's refusal, for the sheet to show.
    func closeOnWord(_ id: String, reason: String, undo: Status? = nil) async throws {
        defer { reload() }
        try await hub.post("/api/dockets/\(id)/set", ["status": Status.done.rawValue, "anyway": true, "reason": reason])
        if let undo, undo != .done {
            toast("\(id) closed on your word", action: ("Undo", { [weak self] in
                Task { await self?.act("/api/dockets/\(id)/set", ["status": undo.rawValue], done: "\(id) is back in \(undo.label)") }
            }))
        } else {
            toast("\(id) closed on your word")
        }
    }

    /// Hold it: Build and Review take no steps on it until you resume.
    /// Throws the hub's refusal, for the sheet to show.
    func hold(_ id: String, reason: String) async throws {
        let r = reason.trimmingCharacters(in: .whitespacesAndNewlines)
        defer { reload() }
        try await hub.post("/api/dockets/\(id)/hold", r.isEmpty ? [:] : ["reason": r])
        toast("\(id) is on hold: Build and Review take no steps on it")
    }

    func resume(_ id: String) {
        Task { await act("/api/dockets/\(id)/hold", ["off": true], done: "\(id) resumed") }
    }

    /// Run its witnessed checks now; their results arrive as entries.
    @discardableResult
    func runChecks(_ id: String) async -> Bool {
        do {
            try await startChecks(id)
            return true
        } catch {
            toast(Self.words(error), error: true)
            return false
        }
    }

    /// The same, throwing the hub's refusal (no checks, or running already).
    func startChecks(_ id: String) async throws {
        defer { reload() }
        let r = try await hub.post("/api/dockets/\(id)/check")
        let names = r["checks"].strings
        let list = names.isEmpty ? "" : ": " + names.joined(separator: ", ")
        if let worker = r["worker"].text, !worker.isEmpty {
            toast("Dispatched \(id)'s checks\(list) to \(worker)")
        } else {
            toast("Running \(id)'s checks\(list)")
        }
    }

    /// An answered decision, as a standing rule in its repo's notes: later
    /// briefs there carry it.
    func makeStanding(_ id: String, key: String) {
        Task {
            guard let r = await act("/api/dockets/\(id)/standing", ["key": key]) else { return }
            toast("Standing in \(r["repo"].str ?? "the repo")'s notes: \(r["rule"].str ?? key)")
        }
    }

    /// Ask the Mac holding a docket's pen for it (fleet phase 6): it comes
    /// here now, or the hub says why not (that Mac asleep, say).
    func askPen(_ id: String, from node: String) {
        Task {
            guard let r = await act("/api/dockets/\(id)/pen", ["action": "ask"], slow: true) else { return }
            toast(r["here"].bool ? "\(id) is written here now" : "\(macName(node)) passed \(id)'s pen: on its way here")
        }
    }

    /// Hand a docket's pen to `to` (fleet phase 6), a person's. Agents at
    /// work on it here: refused, nothing moved, and their names returned
    /// for you to confirm (then `force`).
    func handPen(_ id: String, to: String, force: Bool = false) async -> [String] {
        do {
            let r = try await hub.post("/api/dockets/\(id)/pen", ["action": "give", "to": to, "force": force], slow: true)
            let kept = r["kept"].text.map { "; your worktree here is kept as it was (\($0))" } ?? ""
            toast("\(id)'s pen went to \(macName(to)): it writes \(id) now\(kept)")
            reload()
            return []
        } catch let e as HubError where e.status == 409 && !force && !e.body["agents"].array.isEmpty {
            return e.body["agents"].array.compactMap(\.text)
        } catch {
            toast(Self.words(error), error: true)
            reload()
            return []
        }
    }

    func rename(_ id: String, _ title: String) {
        Task { await act("/api/dockets/\(id)/set", ["title": title]) }
    }

    /// What you typed in a docket's composer: a note, `@agent`, `/ask`,
    /// `/decide` or `/task` (src/compose.rs). The hub's answer, or nil when
    /// it refused (and said why in a toast).
    func compose(_ id: String, _ text: String, images: [TrayImage] = []) async -> JSON? {
        guard let r = await act("/api/dockets/\(id)/compose", Images.composeBody(text: text, tray: images)) else { return nil }
        if let t = Compose.toast(r) { toast(t.text, error: t.error) }
        return r
    }

    /// Stage an image for the composer or the intent (`POST /api/images`).
    nonisolated func stage(name: String, data: Data) async throws -> StagedImage {
        try await hub.stage(name: name, data: data)
    }

    func note(_ id: String, _ body: String) async -> Bool {
        await act("/api/dockets/\(id)/note", ["body": body]) != nil
    }

    func create(title: String, note: String) async -> String? {
        guard let r = await act("/api/dockets", ["title": title]), let id = r["docket"].str else { return nil }
        if !note.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty { _ = await self.note(id, note) }
        // Made on the Studio when this Mac's worker serves one.
        if let on = r["control"].str { toast("\(id) created on \(on)") } else { toast("\(id) created") }
        return id
    }

    // ---- calls (src/calls.rs) ----

    /// A call's transcript, kept on the docket it was about (nil: on a
    /// docket of its own), and the Listener starts reading it. The docket
    /// that keeps it, or nil when it was refused.
    func addCall(docket: String?, title: String, transcript: String) async -> String? {
        var body: [String: Any] = ["transcript": transcript]
        if let docket { body["docket"] = docket }
        let t = title.trimmingCharacters(in: .whitespacesAndNewlines)
        if !t.isEmpty { body["title"] = t }
        guard let r = await act("/api/calls", body), let id = r["docket"].text else { return nil }
        toast("\(id): the Listener is reading the call")
        return id
    }

    /// Read a docket's call again: after a failure, or with dockets that
    /// have changed. `call`: the entry keeping its transcript.
    @discardableResult
    func listen(_ id: String, call: Int) async -> Bool {
        await act("/api/dockets/\(id)/calls/\(call)/listen") != nil
    }

    /// Apply a proposal from one of a docket's calls (as edited), or ignore
    /// it. True if it went through.
    func answerProposal(_ id: String, _ n: Int, apply: Bool, edit: [String: Any]? = nil) async -> Bool {
        var body: [String: Any] = ["action": apply ? "apply" : "ignore"]
        if let edit { body["edit"] = edit }
        guard let r = await act("/api/dockets/\(id)/proposals/\(n)", body) else { return false }
        if apply { toast(Calls.appliedToast(r["result"])) }
        return true
    }

    /// `?block=B`, for a pane action on one of a docket's agents; nothing
    /// for its lead.
    /// A fresh mark for one press (32 hex digits), sent with an approve, a
    /// deny, a pick or a message: the same press sent twice goes into
    /// another Mac's agent once.
    nonisolated static func pressNonce() -> String {
        var rng = SystemRandomNumberGenerator()
        return (0..<16).map { _ in String(format: "%02x", UInt8.random(in: 0...255, using: &rng)) }.joined()
    }

    nonisolated static func blockQuery(_ block: String?) -> String {
        guard let block, !block.isEmpty else { return "" }
        return "?block=" + (block.addingPercentEncoding(withAllowedCharacters: .alphanumerics.union(CharacterSet(charactersIn: "-._~"))) ?? block)
    }

    /// Bring an agent's pane forward: that block's, or the docket's lead's.
    func openInRex(_ id: String, block: String? = nil) {
        let d = docket(id)
        let a = d?.member(block: block)
        let whose = a.map { d?.several == true ? "\($0.label)'s" : "\(id)'s" } ?? "\(id)'s"
        Task { await act("/api/dockets/\(id)/open\(Self.blockQuery(block))", done: "Showing \(whose) pane in \(a?.runtime ?? d?.runtime ?? "Rex")") }
    }

    /// Focus a remote worker binding's pane via `"interactive.v1"` (`POST /api/v1/bindings/{b}/focus`).
    func focusRemote(binding: String, worker: String) {
        Task {
            switch await runBook.remoteFocus(binding: binding) {
            case .success:
                toast("Focused pane on \(worker)")
            case let .failure(err):
                if case let .http(_, msg, _) = err {
                    toast(msg, error: true)
                } else {
                    toast("Couldn't focus the pane on \(worker)", error: true)
                }
            }
        }
    }

    /// Approve or deny an agent's prompt: that agent's, or the lead's. The
    /// hub reads the prompt from its runtime again and answers only if it's
    /// the one shown here.
    func answer(_ d: Docket, block: String? = nil, approve: Bool) async {
        let a = d.member(block: block)
        guard let l = a?.live ?? (block == nil ? d.live : nil) else { return }
        await answer(d.id, record: l.record ?? "", since: l.since, msg: l.msg, approve: approve, block: a?.block)
    }

    /// Answer the prompt an Inbox item shows: its agent's, exactly as shown.
    func answer(_ it: InboxItem, approve: Bool) async {
        guard let d = it.docket else { return }
        guard let l = it.live else { return await answer(d, approve: approve) }
        await answer(d.id, record: l.record ?? "", since: l.since, msg: l.msg, approve: approve, block: d.blockFor(it.agent))
    }

    /// Answer the prompt as it was shown: the hub refuses if what waits in
    /// the pane now is a different prompt.
    func answer(_ id: String, record: String, since: String?, msg: String?, approve: Bool, block: String? = nil) async {
        var body: [String: Any] = ["record": record, "updated_at": since ?? NSNull(), "msg": msg ?? NSNull(), "nonce": Self.pressNonce()]
        if let block, !block.isEmpty { body["block"] = block }
        guard let r = await act("/api/dockets/\(id)/\(approve ? "approve" : "deny")", body) else { return }
        if r["cleared"].bool {
            toast("\(approve ? "Approved" : "Denied")\(msg.map { ": \($0)" } ?? "")")
        } else {
            toast("Sent, but the prompt is still showing. Look at the pane.", error: true)
        }
    }

    /// The question picker on a docket's agent, read off its pane now.
    func picker(_ id: String, block: String?) async -> JSON? {
        try? await hub.get("/api/dockets/\(id)/picker\(Self.blockQuery(block))")
    }

    /// Answer it: the hub checks the pane still shows what you saw.
    func pick(_ id: String, _ body: [String: Any]) async -> JSON? {
        var body = body
        body["nonce"] = Self.pressNonce()
        return await act("/api/dockets/\(id)/pick", body)
    }

    /// Message an agent on the docket: that block's, or the lead.
    /// `steer`: while it works, send it now, for it to read at its next
    /// step, instead of queuing it for the turn's end.
    func send(_ id: String, _ text: String, block: String? = nil, steer: Bool = false) async -> Bool {
        var body: [String: Any] = ["text": text, "queue": true, "steer": steer, "nonce": Self.pressNonce()]
        if let block, !block.isEmpty { body["block"] = block }
        guard let r = await act("/api/dockets/\(id)/send", body) else { return false }
        if r["steered"].bool { toast("Sent: it reads it at its next step") }
        else if r["queued"].int != nil { toast("Queued: everything queued goes in together when the turn ends") }
        return true
    }

    /// Message an agent another Mac's worker runs: typed in between its
    /// turns (or steered mid-turn when `steer == true`), never queued.
    /// Returns the structured `RemoteDelivered` outcome so callers surface T11 `DeliveryBlock` cleanly.
    func sendRemote(_ id: String, _ text: String, to a: RemoteAgent, steer: Bool = false) async -> RemoteDelivered {
        let res = await runBook.sendRemote(docket: id, to: a, text: text, nonce: Self.pressNonce(), steer: steer)
        switch res {
        case let .delivered(_, steered):
            if steered { toast("Sent: \(a.alias) on \(a.worker) reads it at its next step") }
            reload()
            await runBook.loadLiveRuns(id)
        case let .refused(words):
            toast(words, error: true)
            reload()
            await runBook.loadLiveRuns(id)
        case .unclear, .blocked:
            reload()
            await runBook.loadLiveRuns(id)
        }
        return res
    }

    /// Convenience bool wrapper for callers that only need pass/fail.
    func send(_ id: String, _ text: String, to a: RemoteAgent, steer: Bool = false) async -> Bool {
        await sendRemote(id, text, to: a, steer: steer).isDelivered
    }

    func unqueue(_ id: String, _ q: Int) {
        Task { await act("/api/dockets/\(id)/queue/\(q)/cancel", done: "Taken back") }
    }

    func setIntent(_ id: String, _ body: String, versions: Int) async -> Bool {
        await act("/api/dockets/\(id)/intent", ["body": body], done: "\(id): intent saved as version \(versions + 1)") != nil
    }

    func takeLinear(_ d: Docket) {
        Task { await act("/api/dockets/\(d.id)/intent", ["take_linear": true], done: "\(d.id) follows \(d.linear?.key ?? "the issue")'s description again") }
    }

    func link(_ id: String, issue: String, hadIntent: Bool) async {
        await act("/api/dockets/\(id)/linear", ["key": issue], done: "\(id) linked to \(issue)\(hadIntent ? "" : ": its description is the intent")")
    }

    func attach(_ id: String, file: URL) async {
        guard let bytes = try? Data(contentsOf: file) else {
            toast("Couldn't read \(file.lastPathComponent)", error: true)
            return
        }
        await act("/api/dockets/\(id)/artifacts", ["name": file.lastPathComponent, "content": bytes.base64EncodedString()], done: "Kept \(file.lastPathComponent) with \(id), pinned by its hash")
    }

    func attach(_ id: String, link: URL) async {
        await act("/api/dockets/\(id)/artifacts", ["url": link.absoluteString], done: "Linked it to \(id)")
    }

    /// `docket`: work on that docket instead of opening a new one. `host`:
    /// where (`local`, `rex:<host>`, `herdr:<machine>`), as GET /api/hosts
    /// lists them; the folder is that host's. A start that goes through is
    /// remembered, so the next one offers the same host and folder first.
    func startAgent(app: String, cwd: String, prompt: String, title: String?, docket: String? = nil, host: String = "local") async -> String? {
        let host = Where.hostOk(host) ? host : "local"
        var body: [String: Any] = ["app": app, "cwd": cwd, "prompt": prompt, "host": host]
        if let title, !title.isEmpty { body["title"] = title }
        if let docket { body["docket"] = docket }
        // Patient: Rex may take up to 30 s to open the pane, and another
        // machine reads its folder first. The hub settles the start either
        // way; the app waits to say how it went.
        guard let r = await act("/api/agents/start", body, slow: true), let id = r["docket"].str else { return nil }
        Where.remember(host: host, folder: cwd)
        let pane = r["pane"].text ?? id
        let others = r["others"].int ?? 0
        let on = host == "local" ? "" : " on \(Where.split(host).1)"
        if docket == nil {
            toast(host == "local" ? "\(id): \(appName(app)) started in \(state?.spawnRuntime ?? "Rex")'s wheelhouse session" : "\(id): \(appName(app)) started\(on)")
        } else if others > 0 {
            toast("\(appName(app)) joined \(id) beside \(plural(others, "other agent")), in wheelhouse/\(pane)\(on)")
        } else {
            toast("\(appName(app)) is on \(id), in wheelhouse/\(pane)\(on)")
        }
        return id
    }

    /// Where an agent could start, and where this docket's should.
    func folders(for docket: String?) async -> (all: [String], suggested: String?) {
        let q = docket.map { "?docket=\($0)" } ?? ""
        guard let r = try? await hub.get("/api/folders\(q)") else { return ([], nil) }
        return (r["folders"].strings, r["suggested"].text)
    }

    func fromLinear(_ key: String) async -> String? {
        guard let r = await act("/api/dockets/from-linear", ["key": key]), let id = r["docket"].str else { return nil }
        let on = r["control"].str.map { " on \($0)" } ?? ""
        toast(r["existing"].bool ? "\(key) is already \(id)" : "\(id) created from \(key)\(on)")
        return id
    }

    func verifyAll() {
        Task {
            do {
                let r = try await hub.get("/api/verify")
                let n = r["dockets"].array.count
                if r["ok"].bool { toast("All \(n) records check: chains intact, signatures good") } else { toast("\(r["dockets"].array.filter { !$0["ok"].bool }.count) records don't check", error: true) }
            } catch { toast(Self.words(error), error: true) }
        }
    }

    // ---- messages ----

    func reply(_ m: Msg, _ body: String, choice: String? = nil) async -> Bool {
        var b: [String: Any] = ["body": body]
        if let choice { b["choice"] = choice }
        guard let r = await act("/api/messages/\(m.id)/reply", b) else { return false }
        toast("\(choice.map { "Chose \($0)" } ?? "Replied") · it goes to \(r["to"].str ?? m.who) between turns")
        return true
    }

    /// Answer another Mac's agent's message to you: sent to that Mac's hub
    /// now, never queued.
    func replyThere(_ m: FleetMessage, _ body: String, choice: String? = nil) async -> Bool {
        var b: [String: Any] = ["docket": m.docket, "entry": m.entry, "body": body, "nonce": Self.pressNonce()]
        if let choice { b["choice"] = choice }
        guard await act("/api/fleet/reply", b) != nil else { return false }
        toast("\(choice.map { "Chose \($0)" } ?? "Replied") · \(m.node) took it")
        return true
    }

    func file(_ m: Msg) {
        Task { await act("/api/messages/\(m.id)/done") }
    }

    // ---- reviews and builds ----

    func post(_ p: ReviewPr, digest: String?) async -> Bool {
        var b: [String: Any] = ["key": p.fullKey]
        if let d = digest ?? p.draft?.digest { b["digest"] = d }
        return await act("/api/review/post", b, done: "Posted the review of \(p.key)", slow: true) != nil
    }

    func dismissReview(_ p: ReviewPr) async -> Bool {
        // A round already on GitHub is recorded as posted, not dismissed.
        guard let r = await act("/api/review/dismiss", ["key": p.fullKey], slow: true) else { return false }
        toast(r["dismissed"].bool ? "Dismissed round \(p.round) of \(p.key); nothing was posted" : "Round \(p.round) of \(p.key) was on GitHub already; it's recorded as posted")
        return true
    }

    func preview(_ p: ReviewPr) async -> (text: String, digest: String?)? {
        do {
            let r = try await hub.post("/api/review/preview", ["key": p.fullKey], slow: true)
            return (r["preview"].str ?? "", r["digest"].text)
        } catch {
            toast(Self.words(error), error: true)
            return nil
        }
    }

    func reviewSettings(_ body: [String: Any], done: String) {
        Task { await act("/api/review/settings", body, done: done) }
    }

    func checkGitHub() {
        Task { await act("/api/review/check", done: "Checking GitHub") }
    }

    func build(_ d: Docket, into repo: String) {
        Task { await act("/api/build/start", ["from": d.id, "repo": repo], done: "\(d.id) is queued to build into \(repo)") }
    }

    func discardBuild(_ id: String) {
        Task { await act("/api/build/discard", ["docket": id], done: "Discarded \(id)'s Build; its branch stays") }
    }

    func pauseBuilds(_ paused: Bool) {
        Task { await act("/api/build/settings", ["paused": paused], done: paused ? "Builds paused: nothing new starts" : "Builds resumed") }
    }
}

/// The checked review, in a line: what it asks and what it found.
func draftLine(_ p: ReviewPr) -> String? {
    guard let d = p.draft else { return nil }
    let ask = d.event == "APPROVE" ? "Approve" : d.event == "REQUEST_CHANGES" ? "Request changes" : d.event
    return [ask, "\(d.blocking) blocking, \(d.nonBlocking) non-blocking", d.mergeRisk.map { "merge risk \($0)" }].compactMap { $0 }.joined(separator: " · ")
}

/// Some of the app is on screen (not hidden, minimized or covered): what
/// polls on a clock skips its turn when it isn't.
@MainActor func onScreen() -> Bool {
    NSApp?.occlusionState.contains(.visible) ?? true
}

/// The Dock icon's badge: what needs you.
enum Badge {
    @MainActor static func update(_ n: Int) {
        NSApp?.dockTile.badgeLabel = n > 0 ? String(n) : nil
    }
}

/// Running `wh` and friends, as from a login shell.
enum Shell {
    /// `wh`: on PATH, or where `cargo install` and Homebrew put it. Wheelhouse
    /// Dev's is its own hub's, and never falls back to the daily one.
    static var wh: String {
        if let own = Flavor.command { return own }
        let home = NSHomeDirectory()
        for p in ["\(home)/.cargo/bin/wh", "/opt/homebrew/bin/wh", "/usr/local/bin/wh"] where FileManager.default.isExecutableFile(atPath: p) {
            return p
        }
        return "wh"
    }

    static func run(_ cmd: String, _ args: [String]) -> (ok: Bool, output: String) {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/usr/bin/env")
        p.arguments = [cmd] + args
        var env = ProcessInfo.processInfo.environment
        env["PATH"] = "\(NSHomeDirectory())/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:" + (env["PATH"] ?? "/usr/bin:/bin")
        p.environment = env
        let pipe = Pipe()
        p.standardOutput = pipe
        p.standardError = pipe
        do {
            try p.run()
            p.waitUntilExit()
        } catch {
            return (false, "")
        }
        let out = String(decoding: pipe.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
        return (p.terminationStatus == 0, out)
    }
}
