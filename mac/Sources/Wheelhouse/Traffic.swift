import Observation
import SwiftUI

/// Traffic's reads of the hub: the window whole as it opens and for another
/// window, then only what changed past the cursor (a reconnect, or a read
/// that failed, reads on from it too: it's complete for messages, and
/// prompts come whole every time). What it finds goes to the graph
/// (`TrafficSim`) as dots. Read-only: nothing here sends, answers, or marks a
/// message read (src/traffic.rs).
@MainActor @Observable
final class TrafficFeed {
    /// Between two reads for events, at least this long: a busy hub's `live` events come often.
    static let gap = 0.7
    /// With no events at all, read anyway this often: what the stream may have missed.
    static let every = 5.0

    struct Replay: Equatable {
        let at: Double
        let i: Int
        let n: Int
    }

    /// Bumps when what's held changed.
    private(set) var version = 0
    private(set) var error: String?
    private(set) var loaded = false
    /// Bodies read so far, by item: what an open row shows.
    private(set) var bodies: [String: String] = [:]
    /// Bodies that didn't read: shown, and read again the next time the row opens.
    private(set) var bodyErrors: [String: String] = [:]
    private(set) var replay: Replay?

    @ObservationIgnored private(set) var held: [String: TrafficItem] = [:]
    @ObservationIgnored let sim = TrafficSim()
    @ObservationIgnored private var cursor: String?
    @ObservationIgnored private var whole = true
    @ObservationIgnored private var busy = false
    @ObservationIgnored private var again = false
    @ObservationIgnored private(set) var last = Date.distantPast
    @ObservationIgnored private var pending: Task<Void, Never>?
    @ObservationIgnored private var replaying: Task<Void, Never>?
    @ObservationIgnored private var reading: Set<String> = []
    @ObservationIgnored private var alive = true
    @ObservationIgnored private var window = 3600
    /// Your prompts show: their dots come and go with it.
    @ObservationIgnored private(set) var prompts = true

    /// Opening, or another window: read it whole.
    func open(window w: Int) {
        alive = true
        window = w
        whole = true
    }

    /// Your prompts on or off: those on their way park, or go.
    func show(prompts on: Bool) {
        guard on != prompts else { return }
        prompts = on
        let now = Self.ms()
        for it in held.values.sorted(by: { $0.created < $1.created }) where it.kind == .prompt && TrafficData.flight.contains(it.status) {
            if on {
                if shows(it, now: now) { sim.park(it) }
            } else {
                sim.drop(it.uid)
            }
        }
    }

    private static func ms() -> Double { Date().timeIntervalSince1970 * 1000 }

    private func shows(_ it: TrafficItem, now: Double) -> Bool {
        TrafficData.shows(it, now: now, windowMs: Double(window) * 1000, prompts: prompts)
    }

    func load(_ hub: HubClient) async {
        if busy {
            again = true
            return
        }
        busy = true
        again = false
        last = Date()
        let isWhole = whole || cursor == nil
        let asked = window
        // A snapshot waits for a whole read, so it shows the traffic, not an empty graph.
        if isWhole { Snapshot.pending.insert("traffic") }
        defer { if isWhole { Snapshot.pending.remove("traffic") } }
        var path = "/api/traffic?window=\(asked)"
        if !isWhole, let c = cursor {
            path += "&after=" + (c.addingPercentEncoding(withAllowedCharacters: .alphanumerics.union(CharacterSet(charactersIn: "-._~"))) ?? c)
        }
        do {
            let j = try await hub.get(path)
            if alive, asked == window { take(TrafficData.Answer(j), whole: isWhole) }
        } catch is CancellationError {
            // Another window, or the view went: not a failure.
        } catch let e as URLError where e.code == .cancelled {
        } catch {
            // The cursor still stands: the next read takes up from it.
            if alive { self.error = Store.words(error) }
        }
        busy = false
        // Its own task: the one that asked may be cancelled (another window).
        if alive, again { Task { await self.load(hub) } }
    }

    private func take(_ a: TrafficData.Answer, whole isWhole: Bool) {
        let now = Self.ms()
        var changed: Bool
        if isWhole {
            // Start over from what the window holds now: nothing kept from
            // before can go stale. What's in flight circles its receiver from the start.
            held.removeAll()
            _ = TrafficData.fold(&held, a, first: true)
            changed = true
            sim.clearPackets()
            for it in held.values.sorted(by: { $0.created < $1.created }) where TrafficData.flight.contains(it.status) && shows(it, now: now) {
                sim.park(it)
            }
        } else {
            let r = TrafficData.fold(&held, a, first: false)
            changed = r.changed
            for it in r.arrived where shows(it, now: now) {
                // Settled already by the time we read it: it flies, then lands (or fails) at once.
                let ph = TrafficData.phaseOf(it.status)
                sim.send(it, settleIn: ph == .flight ? nil : 250, fail: ph == .failed)
            }
            for (item, was) in r.moved where TrafficData.flight.contains(was) {
                // Only what was on its way settles: delivered → read is no news.
                let ph = TrafficData.phaseOf(item.status)
                if ph != .flight { sim.settle(item, fail: ph == .failed) }
            }
            if TrafficData.prune(&held, now: now, windowMs: Double(window) * 1000) > 0 { changed = true }
        }
        if let c = a.cursor { cursor = c }
        whole = false
        // Cut at the hub's limit: the rest straight away.
        if a.more { again = true }
        error = nil
        loaded = true
        if changed { version += 1 }
    }

    /// An event came: read soon, at most once in `gap`.
    func soon(_ hub: HubClient) {
        guard pending == nil, alive else { return }
        let wait = max(0, Self.gap - Date().timeIntervalSince(last))
        pending = Task { [weak self] in
            if wait > 0 { try? await Task.sleep(for: .seconds(wait)) }
            guard let self, !Task.isCancelled else { return }
            self.pending = nil
            await self.load(hub)
        }
    }

    /// A row opened: its whole text, read once; one that didn't read is read again.
    func readBody(_ it: TrafficItem, _ hub: HubClient) {
        guard bodies[it.uid] == nil, !reading.contains(it.uid) else { return }
        reading.insert(it.uid)
        bodyErrors[it.uid] = nil
        let path = "/api/traffic/\(it.kind == .message ? "messages" : "prompts")/\(it.id)"
        Task {
            defer { reading.remove(it.uid) }
            do {
                let j = try await hub.get(path)
                bodies[it.uid] = j["body"].str ?? ""
            } catch {
                bodyErrors[it.uid] = "Couldn't read it: \(Store.words(error)). Close it and open it again to try again."
            }
        }
    }

    /// The window again, squeezed into a minute or two: what landed or
    /// failed, in the order sent. Each lands (or fails) after its own wait,
    /// squeezed: nothing replayed circles for good.
    func startReplay(_ shown: [TrafficItem]) {
        let list = shown.filter { !TrafficData.flight.contains($0.status) }.sorted { $0.created < $1.created }
        guard !list.isEmpty else { return }
        stopReplay()
        let gaps = TrafficData.replayGaps(list)
        replaying = Task { [weak self] in
            for (i, it) in list.enumerated() {
                try? await Task.sleep(for: .milliseconds(Int(gaps[i])))
                guard let self, !Task.isCancelled else { return }
                var ghost = it
                ghost.uid = "\(it.uid)@\(i)"
                let wait = min(2500, max(300, (it.updated - it.created) / 30))
                self.sim.send(ghost, settleIn: wait, fail: TrafficData.phaseOf(it.status) == .failed)
                self.replay = Replay(at: it.created, i: i + 1, n: list.count)
            }
            try? await Task.sleep(for: .milliseconds(2500))
            guard let self, !Task.isCancelled else { return }
            self.replay = nil
            self.replaying = nil
        }
    }

    func stopReplay() {
        replaying?.cancel()
        replaying = nil
        replay = nil
    }

    /// The view went: nothing more to read or play.
    func stop() {
        alive = false
        pending?.cancel()
        pending = nil
        stopReplay()
    }
}

/// What the graph shows, as one value: it's told again only when this changes.
private struct Picture: Equatable {
    let nodes: [TrafficNode]
    let edges: [TrafficEdge]
    let waiting: [String: Int]
    let focus: Set<String>?
}

/// Traffic: who's talking to whom, live. Agents are nodes that pull toward
/// whoever they message; each message crosses the graph as it's sent,
/// circles its receiver while it waits for a gap between turns, and drops in
/// when it's typed in. Beside it, every message with its words. The web
/// app's Traffic view (web/src/Traffic.tsx).
struct TrafficScreen: View {
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    @Environment(\.accessibilityReduceMotion) private var reduce
    @AppStorage("traffic:window") private var storedWindow = 3600
    @AppStorage("traffic:prompts") private var prompts = true
    @AppStorage("traffic:quiet") private var quiet = true
    @State private var feed = TrafficFeed()
    @State private var pick: String?
    @State private var open: String?
    /// Moves every few seconds, so the window slides and "waiting" counts up.
    @State private var clock = Date()

    /// Rows the feed shows at most.
    static let rows = 300

    private var window: Int { TrafficData.windows.contains { $0.secs == storedWindow } ? storedWindow : 3600 }

    var body: some View {
        let _ = feed.version
        let now = max(clock, Date()).timeIntervalSince1970 * 1000
        let agents = store.state?.agents ?? []
        let byBlock = Dictionary(agents.map { ($0.block, $0) }, uniquingKeysWith: { a, _ in a })
        let all = Array(feed.held.values)
        let vis = all.filter { TrafficData.shows($0, now: now, windowMs: Double(window) * 1000, prompts: prompts) }
        let nodes = TrafficData.nodes(all: all, shown: vis, agents: agents, quiet: quiet)
        let edges = TrafficData.edgesOf(vis)
        let names = Dictionary(nodes.map { ($0.key, $0.name) }, uniquingKeysWith: { a, _ in a })
        let apps = TrafficData.appsOf(all)
        let openItem = open.flatMap { feed.held[$0] }
        let focus: Set<String>? = pick.map { p in
            var s: Set<String> = [p]
            for e in edges where e.a == p || e.b == p { s.insert(e.a); s.insert(e.b) }
            return s
        } ?? openItem.map { [$0.from, $0.to] }
        let picture = Picture(nodes: nodes, edges: edges, waiting: TrafficData.waitingBy(vis), focus: focus)
        let rows = Array(vis.filter { pick == nil || $0.from == pick || $0.to == pick }
            .sorted { $0.created != $1.created ? $0.created > $1.created : $0.id > $1.id }
            .prefix(Self.rows))
        let nameFor = { (k: String) in names[k] ?? TrafficData.nameOf(k, addr: nil, agent: byBlock[k]) }
        let msgs = vis.filter { $0.kind == .message }

        VStack(spacing: 0) {
            stats(msgs: msgs, flight: vis.filter { TrafficData.flight.contains($0.status) }.count, agents: agents)
            Divider()
            HStack(spacing: 0) {
                VStack(spacing: 0) {
                    TrafficCanvas(sim: feed.sim) { k in pick = k == nil || pick == k ? nil : k }
                        .overlay(alignment: .top) {
                            if let r = feed.replay {
                                Text("Replaying \(Self.clockOf(r.at)) · \(r.i) of \(r.n)")
                                    .font(.system(size: 12, weight: .semibold))
                                    .padding(.horizontal, 10).padding(.vertical, 4)
                                    .background(K.elev, in: Capsule())
                                    .overlay(Capsule().strokeBorder(K.line))
                                    .padding(.top, 10)
                            }
                        }
                    legend
                }
                .frame(minWidth: 320, maxWidth: .infinity, maxHeight: .infinity)
                Divider()
                feedColumn(rows: rows, now: now, nameFor: nameFor, apps: apps, byBlock: byBlock)
                    .frame(width: 360)
            }
        }
        .onChange(of: picture, initial: true) { _, p in feed.sim.update(nodes: p.nodes, edges: p.edges, waiting: p.waiting, focus: p.focus) }
        .onChange(of: reduce, initial: true) { _, r in feed.sim.reduce = r }
        // Whole as it opens and for another window; then on the hub's
        // events, at most every 0.7 s, and every 5 s with none.
        .task(id: window) {
            feed.open(window: window)
            await feed.load(store.hub)
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(TrafficFeed.every))
                if Task.isCancelled { return }
                clock = Date()
                if onScreen(), Date().timeIntervalSince(feed.last) >= TrafficFeed.every - 0.1 { await feed.load(store.hub) }
            }
        }
        .onChange(of: store.trafficChanges) { feed.soon(store.hub) }
        // Following the hub again, or ⌘R: read on from the cursor, as for any event.
        .onChange(of: store.trafficResets) { feed.soon(store.hub) }
        .onChange(of: store.refreshes) { feed.soon(store.hub) }
        .onChange(of: prompts, initial: true) { _, on in feed.show(prompts: on) }
        .onDisappear { feed.stop() }
        .toolbar {
            ToolbarItemGroup {
                Picker("Window", selection: Binding(get: { window }, set: { storedWindow = $0 })) {
                    ForEach(TrafficData.windows, id: \.secs) { w in Text(w.label).tag(w.secs) }
                }
                .pickerStyle(.segmented)
                .help("How far back to show messages; those still waiting show whenever they were sent")
                Toggle("Your prompts", isOn: $prompts)
                    .toggleStyle(.button)
                    .help("Show the prompts you queued for working agents")
                Toggle("Quiet agents", isOn: $quiet)
                    .toggleStyle(.button)
                    .help("Show live agents that sent nothing in this window")
                if feed.replay != nil {
                    Button { feed.stopReplay() } label: { Label("Stop Replay", systemImage: "stop.fill") }
                        .help("Stop the replay")
                } else {
                    Button { feed.startReplay(vis) } label: { Label("Replay", systemImage: "play.fill") }
                        .disabled(msgs.isEmpty)
                        .help("Play this window again, squeezed into a minute or two")
                }
            }
        }
    }

    private func stats(msgs: [TrafficItem], flight: Int, agents: [Live]) -> some View {
        let median = TrafficData.medianDelivery(msgs)
        let working = agents.filter { $0.j["state"].str == "working" }.count
        return HStack(spacing: 18) {
            stat("\(msgs.count)", msgs.count == 1 ? "message" : "messages")
            stat("\(flight)", "in flight", warn: flight > 0)
            stat(median.map(TrafficData.span) ?? "–", "median to delivery")
            stat("\(working) of \(agents.count)", "agents working")
            if let e = feed.error {
                Text("Couldn't read traffic: \(e)").foregroundStyle(K.error).lineLimit(1).truncationMode(.tail)
            }
            Spacer(minLength: 0)
        }
        .font(.system(size: 12.5))
        .padding(.horizontal, 20)
        .frame(minHeight: 38)
    }

    private func stat(_ value: String, _ label: String, warn: Bool = false) -> some View {
        (Text(value).fontWeight(.semibold).foregroundStyle(warn ? K.blocked : K.text) + Text(" \(label)").foregroundStyle(warn ? K.blocked : K.muted))
            .monospacedDigit()
            .accessibilityElement(children: .combine)
    }

    private var legend: some View {
        let dots = HStack(spacing: 14) {
            keyDot(K.brand, "an agent's")
            keyDot(K.you, "yours")
            keyDot(K.faint, "Wheelhouse's")
        }
        let words = ["Circling, with a count: waiting for a gap between turns", "Turning ring: working", "Click an agent to follow it"]
        return ViewThatFits(in: .horizontal) {
            HStack(spacing: 14) {
                dots
                ForEach(words, id: \.self) { Text($0) }
            }
            VStack(alignment: .leading, spacing: 4) {
                dots
                HStack(spacing: 14) { ForEach(words.dropLast(), id: \.self) { Text($0) } }
            }
            VStack(alignment: .leading, spacing: 4) {
                dots
                Text(words[0])
            }
        }
        .font(.system(size: 11.5))
        .foregroundStyle(K.muted)
        .lineLimit(1)
        .padding(.horizontal, 16)
        .padding(.vertical, 9)
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func keyDot(_ c: Color, _ label: String) -> some View {
        HStack(spacing: 5) {
            Circle().fill(c).frame(width: 9, height: 9)
            Text(label)
        }
    }

    private func feedColumn(rows: [TrafficItem], now: Double, nameFor: @escaping (String) -> String, apps: [String: String], byBlock: [String: Live]) -> some View {
        VStack(spacing: 0) {
            HStack {
                Text(pick.map { "With \(nameFor($0))" } ?? "Every message")
                    .font(.system(size: 13, weight: .semibold))
                    .lineLimit(1).truncationMode(.middle)
                Spacer()
                if pick != nil {
                    Button("Show All") { pick = nil }.buttonStyle(.borderless)
                }
            }
            .padding(.horizontal, 16)
            .frame(minHeight: 40)
            Divider()
            if rows.isEmpty {
                Text(!feed.loaded ? (feed.error == nil ? "Reading the hub…" : "") : "Nothing in this window. Messages show here, and cross the graph, as agents send them.")
                    .font(.system(size: 12.5))
                    .foregroundStyle(K.muted)
                    .multilineTextAlignment(.center)
                    .padding(24)
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
            } else {
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 0) {
                        ForEach(rows, id: \.uid) { it in
                            TrafficRow(
                                it: it, now: now, open: open == it.uid, text: feed.bodies[it.uid] ?? feed.bodyErrors[it.uid],
                                from: nameFor(it.from), to: nameFor(it.to),
                                app: apps[it.from] ?? byBlock[it.from].flatMap { $0.app.isEmpty ? nil : $0.app },
                                title: it.docket.flatMap { store.docket($0)?.title },
                                onToggle: { toggle(it) },
                                onDocket: { nav.show($0, store: store) }
                            )
                            Divider()
                        }
                    }
                }
                .scrollIndicators(.automatic)
            }
        }
        .background(K.group)
    }

    private func toggle(_ it: TrafficItem) {
        if open == it.uid {
            open = nil
            return
        }
        open = it.uid
        if !reduce {
            var again = it
            again.uid = "\(it.uid)~"
            feed.sim.send(again, settleIn: 200)
        }
        feed.readBody(it, store.hub)
    }

    private static let today: DateFormatter = {
        let f = DateFormatter()
        f.setLocalizedDateFormatFromTemplate("jmmss")
        return f
    }()

    private static let earlier: DateFormatter = {
        let f = DateFormatter()
        f.setLocalizedDateFormatFromTemplate("MMMdjmmss")
        return f
    }()

    /// When it went: the time today, the day too before today.
    static func clockOf(_ ms: Double) -> String {
        let d = Date(timeIntervalSince1970: ms / 1000)
        return Calendar.current.isDateInToday(d) ? today.string(from: d) : earlier.string(from: d)
    }
}

/// One message (or prompt) in Traffic's list: when, its status, who to whom,
/// and its first words; open, its whole text.
private struct TrafficRow: View {
    let it: TrafficItem
    let now: Double
    let open: Bool
    let text: String?
    let from: String
    let to: String
    let app: String?
    let title: String?
    let onToggle: () -> Void
    let onDocket: (String) -> Void
    @State private var hovering = false

    private var pill: Color {
        switch it.status {
        case "open", "waiting": K.blocked
        case "delivered", "read", "answered", "sent": K.working
        case "failed": K.error
        default: K.faint
        }
    }

    var body: some View {
        let said = [it.subject, it.choice.map { "Chose: \($0)" }, it.excerpt.split(whereSeparator: \.isWhitespace).joined(separator: " ")]
            .compactMap { $0?.isEmpty == false ? $0 : nil }.joined(separator: " · ")
        VStack(alignment: .leading, spacing: 5) {
            Button(action: onToggle) {
                VStack(alignment: .leading, spacing: 5) {
                    HStack(spacing: 7) {
                        Text(TrafficScreen.clockOf(it.created)).foregroundStyle(K.muted).monospacedDigit()
                        Text(it.kind == .prompt ? "prompt \(it.status)" : it.status)
                            .font(.system(size: 10.5, weight: .semibold))
                            .foregroundStyle(pill)
                            .padding(.horizontal, 6).padding(.vertical, 1)
                            .background(pill.opacity(0.14), in: Capsule())
                        if it.kind == .message {
                            Text("#\(it.id)" + (it.replyTo.map { " ↩ #\($0)" } ?? "")).foregroundStyle(K.faint).monospacedDigit()
                        }
                        Spacer(minLength: 4)
                        Text(TrafficData.timing(it, now: now)).foregroundStyle(K.faint).monospacedDigit().lineLimit(1)
                    }
                    .font(.system(size: 11.5))
                    HStack(spacing: 6) {
                        if it.from == TrafficData.you {
                            PersonAvatar(name: "You", size: 16)
                        } else if it.from == TrafficData.hub {
                            HubAvatar(size: 16)
                        } else {
                            AppAvatar(app: app, size: 16)
                        }
                        Text(from).fontWeight(.semibold).lineLimit(1).truncationMode(.middle)
                        Text("→").foregroundStyle(K.faint).accessibilityLabel("to")
                        Text(to).fontWeight(.semibold).lineLimit(1).truncationMode(.middle)
                    }
                    .font(.system(size: 12.5))
                    if !said.isEmpty {
                        Text(said).font(.system(size: 12.5)).foregroundStyle(K.text2).lineLimit(open ? nil : 2)
                    }
                    if let why = it.why, TrafficData.phaseOf(it.status) == .failed {
                        Text(why).font(.system(size: 12)).foregroundStyle(K.error)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityAddTraits(open ? .isSelected : [])
            .accessibilityHint(open ? "Closes its text" : "Shows its whole text")
            if let d = it.docket {
                Button { onDocket(d) } label: {
                    Text(title.map { "\(d) \($0)" } ?? d).lineLimit(1).truncationMode(.tail)
                }
                .buttonStyle(.link)
                .font(.system(size: 12))
                .help(title ?? d)
            }
            if open {
                Group {
                    if let text {
                        MarkdownView(text: text, size: 12.5, images: false)
                    } else {
                        Text("Reading…").foregroundStyle(K.muted).font(.system(size: 12.5))
                    }
                }
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(K.main, in: RoundedRectangle(cornerRadius: 6))
                .overlay(RoundedRectangle(cornerRadius: 6).strokeBorder(K.line))
            }
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
        .background(open ? K.sel : hovering ? K.hover : .clear)
        .onHover { hovering = $0 }
    }
}
