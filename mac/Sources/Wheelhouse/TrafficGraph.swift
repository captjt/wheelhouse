import Observation
import SwiftUI

// Traffic's graph: agents as nodes that pull toward whoever they talk to,
// and each message as a dot that flies from sender to receiver, circles the
// receiver while it waits for a gap between turns, and drops in when it's
// typed in (a green ring) or given up (a red one). The web app's
// (web/src/traffic-graph.ts), drawn into a Canvas: a frame moves a few dozen
// nodes and dots, which views would lay out again sixty times a second.

/// The graph's state and its physics. Traffic.swift owns the data and calls
/// `update`, `send`, `park` and `settle`; `TrafficCanvas` draws a frame.
@MainActor @Observable
final class TrafficSim {
    /// How often it draws: every frame while things move, a few times a
    /// second while only a working agent's ring turns, not at all when still.
    enum Pace: Equatable { case moving, turning, still }
    private(set) var pace: Pace = .moving

    final class Node {
        var n: TrafficNode
        var x: Double, y: Double
        var vx = 0.0, vy = 0.0
        /// Half its width with its labels: how near the edge it may go.
        var hw = 40.0
        /// When it left the graph: forgotten after `forget`.
        var goneAt: Double?
        init(_ n: TrafficNode, x: Double, y: Double) {
            self.n = n
            self.x = x
            self.y = y
        }
    }

    enum Dot: Equatable { case agent, you, hub }
    enum Stage: Equatable { case travel, park, land, fail }

    struct Packet {
        let uid: String
        let from: String
        let to: String
        let dot: Dot
        var born: Double
        var stage = Stage.travel
        var final: Stage?
        var settleAt = Double.infinity
        var ang = 0.0
        var x = -99.0, y = -99.0
        var sx = 0.0, sy = 0.0
        var t = 0.0
        var done = false
    }

    struct Ring {
        let key: String
        let fail: Bool
        let born: Double
    }

    /// Dots that circle one node at most; the rest are its badge's count.
    static let orbit = 8
    static let travel = 1000.0
    static let land = 350.0
    static let ringTime = 700.0
    /// Dots kept at most: past it, the oldest go first, settled ones before them.
    static let most = 600
    /// A node not shown this long is forgotten (its place with it).
    static let forget = 10 * 60000.0

    @ObservationIgnored private(set) var nodes: [String: Node] = [:]
    @ObservationIgnored private(set) var shown: [Node] = []
    @ObservationIgnored private(set) var edges: [TrafficEdge] = []
    @ObservationIgnored private(set) var waiting: [String: Int] = [:]
    @ObservationIgnored private(set) var focus: Set<String>?
    @ObservationIgnored private(set) var packets: [Packet] = []
    @ObservationIgnored private var rings: [Ring] = []
    @ObservationIgnored private var W = 800.0
    @ObservationIgnored private var H = 500.0
    @ObservationIgnored private var narrow = false
    @ObservationIgnored private var alpha = 1.0
    @ObservationIgnored private var lastFrame = 0.0
    @ObservationIgnored private(set) var dragging: String?
    @ObservationIgnored private var pressing = false
    @ObservationIgnored private var moved = false
    /// Bumps on each wake: a pace worked out before one doesn't stand.
    @ObservationIgnored private var wakes = 0
    @ObservationIgnored private var grabbed = CGSize.zero
    /// Reduce Motion: dots arrive at once, and nothing spins or rings.
    @ObservationIgnored var reduce = false

    /// The time the graph keeps: milliseconds, as the timeline's date.
    nonisolated static func now(_ d: Date = Date()) -> Double { d.timeIntervalSinceReferenceDate * 1000 }

    nonisolated static func radius(_ key: String) -> Double { key == TrafficData.you ? 23 : 17 }

    // ---- what Traffic.swift calls

    /// The nodes to draw, the lines between them, how many wait at each, and which to bring forward.
    func update(nodes list: [TrafficNode], edges es: [TrafficEdge], waiting w: [String: Int], focus f: Set<String>?, at: Double = TrafficSim.now()) {
        let keep = Set(list.map(\.key))
        for n in list {
            if let had = nodes[n.key] {
                had.n = n
                had.goneAt = nil
            } else {
                // New nodes start near whoever they talk to, else on a ring around the middle.
                let near = es.first { $0.a == n.key || $0.b == n.key }
                let peer = near.flatMap { nodes[$0.a == n.key ? $0.b : $0.a] }
                let a = Double.random(in: 0 ..< 2 * .pi)
                let x = peer.map { $0.x + cos(a) * 60 } ?? W / 2 + cos(a) * W * 0.3
                let y = peer.map { $0.y + sin(a) * 60 } ?? H / 2 + sin(a) * H * 0.3
                nodes[n.key] = Node(n, x: x, y: y)
                alpha = 1
            }
        }
        // Gone nodes keep their place a while, should they come back.
        for (k, n) in nodes where !keep.contains(k) {
            if n.goneAt == nil { n.goneAt = at }
            if let g = n.goneAt, at - g > Self.forget { nodes[k] = nil }
        }
        shown = list.compactMap { nodes[$0.key] }
        for n in shown { n.hw = Self.halfWidth(n.n) }
        edges = es.filter { keep.contains($0.a) && keep.contains($0.b) }
        waiting = w
        focus = f
        wake()
    }

    /// A message just sent: it flies, then circles until `settle`, unless
    /// it's settled already: then it lands (or fails, `fail`) `settleIn`
    /// after it reaches its receiver.
    func send(_ it: TrafficItem, settleIn: Double? = nil, fail: Bool = false, delay: Double = 0) {
        var p = packet(it, born: Self.now() + delay)
        if let s = settleIn {
            p.final = fail ? .fail : .land
            p.settleAt = p.born + Self.travel + s
        }
        keep(p)
    }

    /// One already waiting: circling its receiver from the start (once: one
    /// circling already stays as it is).
    func park(_ it: TrafficItem) {
        guard !packets.contains(where: { $0.uid == it.uid && !$0.done }) else { return }
        var p = packet(it, born: 0)
        p.stage = .park
        p.ang = Double.random(in: 0 ..< 2 * .pi)
        keep(p)
    }

    /// A waiting one arrived (`fail` false) or didn't. One the graph never saw just rings its receiver.
    func settle(_ it: TrafficItem, fail: Bool) {
        if let i = packets.firstIndex(where: { $0.uid == it.uid && $0.final == nil }) {
            packets[i].final = fail ? .fail : .land
            packets[i].settleAt = Self.now()
        } else {
            ring(it.to, fail: fail)
        }
        wake()
    }

    /// Take one's dot away, with no ring: it's gone from view, not delivered.
    func drop(_ uid: String) {
        packets.removeAll { $0.uid == uid }
        wake()
    }

    func clearPackets() {
        packets.removeAll()
        wake()
    }

    private func packet(_ it: TrafficItem, born: Double) -> Packet {
        let dot: Dot = it.from == TrafficData.you ? .you : it.from == TrafficData.hub ? .hub : .agent
        var p = Packet(uid: it.uid, from: it.from, to: it.to, dot: dot, born: born)
        if reduce { p.born = min(p.born, Self.now() - Self.travel) }
        return p
    }

    private func keep(_ p: Packet) {
        packets.append(p)
        // A view left open on a busy hub: the oldest dots go, settled ones first.
        while packets.count > Self.most {
            packets.remove(at: packets.firstIndex { $0.final != nil } ?? 0)
        }
        wake()
    }

    private func ring(_ key: String, fail: Bool) {
        guard !reduce else { return }
        rings.append(Ring(key: key, fail: fail, born: Self.now()))
    }

    /// Draw every frame again: something moves.
    private func wake() {
        wakes += 1
        if pace != .moving { pace = .moving }
    }

    // ---- pointing

    /// The node under a point: its avatar, or its name.
    func hit(_ pt: CGPoint) -> String? {
        for n in shown.reversed() {
            let r = Self.radius(n.n.key)
            let dx = pt.x - n.x, dy = pt.y - n.y
            if dx * dx + dy * dy <= (r + 6) * (r + 6) { return n.n.key }
            if abs(dx) <= min(n.hw, 110), dy > r, dy < r + 24 { return n.n.key }
        }
        return nil
    }

    func node(_ key: String) -> Node? { nodes[key] }

    /// A press: on a node, it follows the pointer until let go.
    func press(_ pt: CGPoint) {
        guard !pressing else { return }
        pressing = true
        dragging = hit(pt)
        moved = false
        if let k = dragging, let n = nodes[k] { grabbed = CGSize(width: n.x - pt.x, height: n.y - pt.y) }
    }

    func drag(_ pt: CGPoint) {
        guard let k = dragging, let n = nodes[k], k != TrafficData.you else { return }
        let x = pt.x + grabbed.width, y = pt.y + grabbed.height
        if hypot(x - n.x, y - n.y) > 3 { moved = true }
        guard moved else { return }
        n.x = max(n.hw, min(W - n.hw, x))
        n.y = max(0, min(H, y))
        n.vx = 0
        n.vy = 0
        alpha = max(alpha, 0.3)
        wake()
    }

    /// Let go: the node clicked (pressed and let go without moving), or nil.
    /// `background`: a click that hit none.
    func release() -> (key: String?, background: Bool) {
        defer {
            dragging = nil
            moved = false
            pressing = false
        }
        if let k = dragging { return moved ? (nil, false) : (k, false) }
        return (nil, true)
    }

    // ---- physics

    private static func halfWidth(_ n: TrafficNode) -> Double {
        let name = n.key == TrafficData.you ? "" : label(n.name)
        return max(radius(n.key) + 6, Double(name.count) * 3.7 + 8, Double(n.sub.count) * 3.3 + 8)
    }

    /// A name cut to fit under its node, its end kept (a pane's name ends in what tells it apart).
    nonisolated static func label(_ name: String, cap: Int = 30) -> String {
        name.count > cap ? "…" + name.suffix(cap - 1) : name
    }

    private func resize(_ size: CGSize) {
        let w = max(280, size.width), h = max(240, size.height)
        guard w != W || h != H else { return }
        W = w
        H = h
        narrow = W < 600
        alpha = max(alpha, 0.6)
        DispatchQueue.main.async { [weak self] in self?.wake() }
    }

    private func step() {
        let list = shown
        let cx = W / 2, cy = H / 2 + 10
        let a = alpha
        let flat = narrow ? 0.25 : 0.45
        for n in list where n.n.key != TrafficData.you && n.n.key != dragging {
            n.vx += (cx - n.x) * 0.0022 * a
            n.vy += (cy - n.y) * 0.0032 * a
        }
        if list.count > 1 {
            for i in 0 ..< list.count - 1 {
                for j in i + 1 ..< list.count {
                    let p = list[i], q = list[j]
                    var dx = q.x - p.x, dy = q.y - p.y
                    var d2 = dx * dx * flat + dy * dy
                    if d2 < 1 {
                        dx = Double.random(in: -0.5 ..< 0.5)
                        dy = Double.random(in: -0.5 ..< 0.5)
                        d2 = 1
                    }
                    let d = d2.squareRoot()
                    let f = min(12, 13000 / d2) * a
                    p.vx -= dx / d * f
                    p.vy -= dy / d * f
                    q.vx += dx / d * f
                    q.vy += dy / d * f
                }
            }
        }
        for e in edges {
            guard let p = nodes[e.a], let q = nodes[e.b] else { continue }
            let dx = q.x - p.x, dy = q.y - p.y
            let d = max(hypot(dx, dy), 1)
            let f = (d - (narrow ? 120 : 175)) * 0.012 * min(3, 1 + log(Double(e.n))) * a
            p.vx += dx / d * f
            p.vy += dy / d * f
            q.vx -= dx / d * f
            q.vy -= dy / d * f
        }
        let top = narrow ? 96.0 : 110, bottom = H - (narrow ? 40 : 58)
        for n in list {
            if n.n.key == TrafficData.you {
                n.x = W / 2
                n.y = narrow ? 44 : 52
                continue
            }
            if n.n.key == dragging { continue }
            n.vx *= 0.8
            n.vy *= 0.8
            n.x = max(n.hw, min(W - n.hw, n.x + n.vx))
            n.y = max(top, min(max(top, bottom), n.y + n.vy))
        }
        alpha = max(alpha * 0.992, 0.04)
    }

    /// Move the dots on to `now`.
    private func advance(_ now: Double, frames: Double) {
        var orbiting: [String: Int] = [:]
        for i in packets.indices {
            var p = packets[i]
            defer { packets[i] = p }
            guard let a = nodes[p.from], let b = nodes[p.to], visible(p.from), visible(p.to), now >= p.born else {
                p.x = -99
                // Its node left the graph: once settled, it's gone.
                if p.final != nil, now >= p.settleAt { p.done = true }
                continue
            }
            let r = Self.radius(b.n.key) + 11
            if p.stage == .travel {
                let dx = b.x - a.x, dy = b.y - a.y
                let len = max(hypot(dx, dy), 1)
                // A slight bend, so messages each way take their own lane.
                let bend = min(40, len * 0.18)
                let cx = (a.x + b.x) / 2 - dy / len * bend
                let cy = (a.y + b.y) / 2 + dx / len * bend
                let end = max(0.5, 1 - r / len)
                let k = min(1, (now - p.born) / Self.travel)
                let e = (k < 0.5 ? 2 * k * k : 1 - pow(-2 * k + 2, 2) / 2) * end
                let u = 1 - e
                p.x = u * u * a.x + 2 * u * e * cx + e * e * b.x
                p.y = u * u * a.y + 2 * u * e * cy + e * e * b.y
                if k >= 1 {
                    p.stage = .park
                    p.ang = atan2(p.y - b.y, p.x - b.x)
                }
            }
            if p.stage == .park {
                p.ang += 0.012 * frames
                p.x = b.x + cos(p.ang) * r
                p.y = b.y + sin(p.ang) * r
                if let f = p.final, now >= p.settleAt {
                    p.stage = f
                    p.t = now
                    p.sx = p.x
                    p.sy = p.y
                } else {
                    let k = (orbiting[p.to] ?? 0) + 1
                    orbiting[p.to] = k
                    if k > Self.orbit { p.x = -99 }
                }
            }
            if p.stage == .land || p.stage == .fail {
                let k = min(1, (now - p.t) / Self.land)
                p.x = p.sx + (b.x - p.sx) * k
                p.y = p.sy + (b.y - p.sy) * k
                if k >= 1 {
                    p.done = true
                    ring(p.to, fail: p.stage == .fail)
                }
            }
        }
        packets.removeAll(where: \.done)
        rings.removeAll { now - $0.born >= Self.ringTime || nodes[$0.key] == nil }
    }

    private var shownKeys: Set<String> { Set(shown.map(\.n.key)) }
    @ObservationIgnored private var visibleKeys: Set<String> = []
    private func visible(_ key: String) -> Bool { visibleKeys.contains(key) }

    /// Move everything on to `now`, and say how often to draw next.
    func frame(_ size: CGSize, now: Double) {
        resize(size)
        let frames = lastFrame == 0 ? 1 : min(4, max(0.25, (now - lastFrame) / (1000 / 60)))
        lastFrame = now
        visibleKeys = shownKeys
        step()
        advance(now, frames: frames)
        // Every frame while a dot flies or lands, a node settles or a ring
        // spreads; fewer while dots only circle or a working ring turns.
        let moving = alpha > 0.041 || rings.count > 0 || dragging != nil
            || packets.contains { $0.born > now || $0.stage == .travel || $0.stage == .land || $0.stage == .fail || $0.final != nil }
        let turning = packets.contains { $0.x > -99 } || !reduce && shown.contains { $0.n.state == "working" }
        let next: Pace = moving ? .moving : turning ? .turning : .still
        let asOf = wakes
        if next != pace {
            DispatchQueue.main.async { [weak self] in
                guard let self, self.wakes == asOf else { return }
                self.pace = next
            }
        }
    }

    // ---- drawing

    func draw(_ ctx: inout GraphicsContext, now: Double) {
        let f = focus
        let near = { (k: String) in f == nil || f!.contains(k) }
        let fresh = Date().timeIntervalSince1970 * 1000 - 5 * 60000
        // Lines.
        for e in edges {
            guard let p = nodes[e.a], let q = nodes[e.b] else { continue }
            var path = Path()
            path.move(to: CGPoint(x: p.x, y: p.y))
            path.addLine(to: CGPoint(x: q.x, y: q.y))
            let hot = f != nil && f!.contains(e.a) && f!.contains(e.b)
            let color: Color = hot ? K.accent : f != nil ? K.line2.opacity(0.2) : e.last >= fresh ? K.faint.opacity(0.9) : K.line2.opacity(0.6)
            ctx.stroke(path, with: .color(color), style: StrokeStyle(lineWidth: 1 + log2(Double(max(1, e.n))) * 1.3, lineCap: .round))
        }
        // Dots under the nodes, as they leave and arrive.
        for p in packets where p.x > -99 {
            let k = p.stage == .land || p.stage == .fail ? min(1, (now - p.t) / Self.land) : 0
            let r = 5.5 * (1 - k * 0.7)
            let rect = CGRect(x: p.x - r, y: p.y - r, width: r * 2, height: r * 2)
            let fill: Color = p.stage == .fail ? K.error : p.dot == .you ? K.you : p.dot == .hub ? K.faint : K.brand
            var c = ctx
            if let f, !(f.contains(p.from) && f.contains(p.to)) { c.opacity = 0.2 }
            c.fill(Path(ellipseIn: rect), with: .color(fill))
            c.stroke(Path(ellipseIn: rect), with: .color(K.main), lineWidth: 2)
        }
        // Nodes.
        for n in shown {
            var c = ctx
            if !near(n.n.key) { c.opacity = 0.3 }
            node(n, in: &c, now: now)
        }
        // Rings as one lands.
        for rg in rings {
            guard let n = nodes[rg.key] else { continue }
            let k = min(1, max(0, (now - rg.born) / Self.ringTime))
            let r = Self.radius(n.n.key) + 5 + k * 18
            var c = ctx
            c.opacity = 1 - k
            c.stroke(Path(ellipseIn: CGRect(x: n.x - r, y: n.y - r, width: r * 2, height: r * 2)), with: .color(rg.fail ? K.error : K.working), lineWidth: 3)
        }
    }

    private func node(_ n: Node, in c: inout GraphicsContext, now: Double) {
        let key = n.n.key, r = Self.radius(key)
        let at = CGPoint(x: n.x, y: n.y)
        let mine = key == TrafficData.you || key == TrafficData.hub
        // The avatar: yours, Wheelhouse's, or the agent's app.
        let tag = key == TrafficData.you ? "you" : key == TrafficData.hub ? "hub" : "app:\(Self.appTag(n.n.app))"
        if let sym = c.resolveSymbol(id: tag) {
            var b = c
            if n.n.state == nil, !mine { b.opacity *= 0.5 }
            b.draw(sym, at: at)
        }
        // Its state: a turning ring while it works; a dashed one when its pane is gone.
        if !mine {
            let rr = r + 5, len = 2 * .pi * rr
            let circle = Path(ellipseIn: CGRect(x: n.x - rr, y: n.y - rr, width: rr * 2, height: rr * 2))
            switch n.n.state {
            case nil:
                c.stroke(circle, with: .color(K.line2), style: StrokeStyle(lineWidth: 2.5, dash: [len * 0.03, len * 0.05]))
            case "working":
                let turn = reduce ? 0 : (now / 3000).truncatingRemainder(dividingBy: 1)
                c.stroke(circle, with: .color(K.working), style: StrokeStyle(lineWidth: 2.5, dash: [len * 0.2, len * 0.05], dashPhase: -len * turn))
            case "blocked": c.stroke(circle, with: .color(K.blocked), lineWidth: 2.5)
            case "error": c.stroke(circle, with: .color(K.error), lineWidth: 2.5)
            default: c.stroke(circle, with: .color(K.line2), lineWidth: 2.5)
            }
        }
        // Its name and line, on the page's colour so lines don't cross them.
        if key != TrafficData.you {
            label(Text(Self.label(n.n.name)).font(.system(size: 12.5, weight: .semibold)).foregroundStyle(K.text), at: CGPoint(x: n.x, y: n.y + r + 14), in: &c)
        }
        if !n.n.sub.isEmpty {
            label(Text(Self.label(n.n.sub, cap: 40)).font(.system(size: 12)).foregroundStyle(K.muted), at: CGPoint(x: n.x, y: n.y + r + (key == TrafficData.you ? 14 : 29)), in: &c)
        }
        // How many wait for it.
        if let w = waiting[key], w > 0 {
            let bx = n.x + r * 0.95, by = n.y - r * 0.95
            let text = c.resolve(Text(w > 99 ? "99+" : "\(w)").font(.system(size: 11, weight: .bold)).foregroundStyle(.white))
            let width = max(22, text.measure(in: CGSize(width: 60, height: 20)).width + 10)
            c.fill(Path(roundedRect: CGRect(x: bx - width / 2, y: by - 9, width: width, height: 18), cornerRadius: 9), with: .color(K.brand))
            c.draw(text, at: CGPoint(x: bx, y: by))
        }
    }

    private func label(_ t: Text, at: CGPoint, in c: inout GraphicsContext) {
        let r = c.resolve(t)
        let s = r.measure(in: CGSize(width: 260, height: 30))
        let box = CGRect(x: at.x - s.width / 2 - 3, y: at.y - s.height / 2, width: s.width + 6, height: s.height)
        c.fill(Path(roundedRect: box, cornerRadius: 4), with: .color(K.main.opacity(0.85)))
        c.draw(r, at: at)
    }

    /// The avatar an app's node shows (`TrafficCanvas`'s symbols).
    nonisolated static func appTag(_ app: String?) -> String {
        switch app {
        case "claude-code", "claude": "claude-code"
        case "codex": "codex"
        case "agy", "antigravity": "agy"
        case "pi": "pi"
        default: "other"
        }
    }

    nonisolated static let appTags = ["claude-code", "codex", "agy", "pi", "other"]
}

/// The graph, drawn: a frame each time the timeline ticks, and the pointer
/// on it (click a node to follow it, drag one to move it).
struct TrafficCanvas: View {
    let sim: TrafficSim
    let onPick: (String?) -> Void
    @State private var hover: String?
    @State private var hoverAt: CGPoint = .zero

    var body: some View {
        let pace = sim.pace
        TimelineView(.animation(minimumInterval: pace == .moving ? nil : 1.0 / 30, paused: pace == .still)) { tl in
            let now = TrafficSim.now(tl.date)
            Canvas { ctx, size in
                sim.frame(size, now: now)
                sim.draw(&ctx, now: now)
            } symbols: {
                ForEach(TrafficSim.appTags, id: \.self) { a in
                    AppAvatar(app: a == "other" ? nil : a, size: 34).tag("app:\(a)")
                }
                HubAvatar(size: 34).tag("hub")
                Circle().fill(K.you)
                    .overlay(Text("You").font(.system(size: 13, weight: .bold)).foregroundStyle(.white))
                    .frame(width: 46, height: 46)
                    .tag("you")
            }
        }
        .contentShape(Rectangle())
        .gesture(
            DragGesture(minimumDistance: 0)
                .onChanged { g in
                    sim.press(g.startLocation)
                    sim.drag(g.location)
                }
                .onEnded { _ in
                    let (key, background) = sim.release()
                    if let key { onPick(key) } else if background { onPick(nil) }
                }
        )
        .onContinuousHover { phase in
            switch phase {
            case let .active(pt):
                let k = sim.hit(pt)
                if k != hover { hover = k }
                hoverAt = pt
            case .ended:
                hover = nil
            }
        }
        .overlay(alignment: .topLeading) { tip }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Agents, and the messages moving between them")
        .accessibilityHint("The list beside it has every message")
    }

    /// Under the pointer: the node's name, what it's doing, and what waits for it.
    @ViewBuilder private var tip: some View {
        if let k = hover, let n = sim.node(k) {
            let w = sim.waiting[k] ?? 0
            VStack(alignment: .leading, spacing: 2) {
                Text(n.n.name).font(.system(size: 12, weight: .semibold))
                if let note = n.n.note { Text(note).font(.system(size: 11.5)).foregroundStyle(K.text2).lineLimit(3) }
                if w > 0 { Text("\(w) waiting for a gap between turns").font(.system(size: 11.5)).foregroundStyle(K.blocked) }
                Text(k == TrafficData.you ? "Click to see what you sent" : "Click to follow it").font(.system(size: 11)).foregroundStyle(K.faint)
            }
            .padding(.horizontal, 9).padding(.vertical, 6)
            .frame(maxWidth: 280, alignment: .leading)
            .background(K.elev, in: RoundedRectangle(cornerRadius: 7))
            .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(K.line))
            .shadow(color: .black.opacity(0.12), radius: 6, y: 2)
            .offset(x: hoverAt.x + 14, y: hoverAt.y + 16)
            .allowsHitTesting(false)
        }
    }
}
