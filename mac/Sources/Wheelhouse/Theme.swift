import AppKit
import Observation
import SwiftUI

// Cloudflare's Kumo tokens, as the web app uses them (web/src/styles.css),
// each with its light and dark value. The sidebar and bars are the system's
// own materials; the content panel and the marks are Kumo's.

private func rgb(_ hex: UInt32, _ a: CGFloat = 1) -> NSColor {
    NSColor(srgbRed: CGFloat((hex >> 16) & 0xff) / 255, green: CGFloat((hex >> 8) & 0xff) / 255, blue: CGFloat(hex & 0xff) / 255, alpha: a)
}

private func dyn(_ light: UInt32, _ dark: UInt32, _ la: CGFloat = 1, _ da: CGFloat = 1) -> Color {
    Color(nsColor: NSColor(name: nil) { ap in
        ap.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua ? rgb(dark, da) : rgb(light, la)
    })
}

enum K {
    static let main = dyn(0xffffff, 0x111111)
    static let elev = dyn(0xffffff, 0x171717)
    static let recessed = dyn(0xf5f5f5, 0x0b0b0b)
    static let group = dyn(0xf9f9f9, 0x0d0d0d)
    static let hover = dyn(0xf3f3f3, 0x1a1a1a)
    static let sel = dyn(0xededed, 0x1e1e1e)
    static let line = dyn(0xe9e9e9, 0x232323)
    static let line2 = dyn(0xd9d9d9, 0x333333)
    static let text = dyn(0x18181b, 0xf5f5f5)
    static let text2 = dyn(0x3d3d3d, 0xd1d1d1)
    static let muted = dyn(0x737373, 0xa1a1a1)
    static let faint = dyn(0xa1a1a1, 0x737373)
    /// Cloudflare orange; Wheelhouse Dev's is blue, as a nightly build recolors its mark.
    static let brand = Color(nsColor: rgb(Flavor.isDev ? 0x2f7dff : 0xf6821f))
    static let brand2 = Color(nsColor: rgb(Flavor.isDev ? 0x8fb8ff : 0xfbad41))
    static let accent = dyn(0x056dff, 0x2f7dff)
    static let accentSoft = dyn(0xdbeafe, 0x1c398e, 0.65, 0.28)
    static let link = dyn(0x193cb8, 0x51a2ff)
    static let working = dyn(0x009966, 0x00d492)
    static let blocked = dyn(0xdb6809, 0xff8904)
    static let error = dyn(0xe7000b, 0xff6467)
    static let progress = dyn(0xe39f08, 0xf2bb3b)
    static let you = Color(nsColor: rgb(0x155dfc))
    static let successTint = dyn(0xdcfce7, 0x0c542b, 0.8, 0.22)
    static let warningTint = dyn(0xffebd4, 0x573100, 0.85, 0.37)
    static let dangerTint = dyn(0xffe2e2, 0x990003, 0.7, 0.2)
    static let claude = Color(nsColor: rgb(0xd97757))
    static let codex = Color(nsColor: rgb(0x3b3d44))
    static let agy = Color(nsColor: rgb(0x4f6ef7))
    static let pi = Color(nsColor: rgb(0x0f8f84))
    /// Codex's, readable on a dark background too (for OpenAI in charts).
    static let codexInk = dyn(0x52545c, 0xcdced3)
    /// Whose a memory is (as in the web app): a person's, an agent's, waiting for you.
    static let memPerson = dyn(0x257de0, 0x338ced)
    static let memAgent = dyn(0x00b894, 0x00a888)
    static let memWaiting = dyn(0xf47230, 0xe76624)

    static func live(_ s: LiveState?) -> Color {
        switch s {
        case .working: working
        case .blocked: blocked
        case .error: error
        case .done: accent
        default: faint
        }
    }

    static func status(_ s: Status) -> Color {
        switch s {
        case .in_progress: progress
        case .done: accent
        default: faint
        }
    }

    static func risk(_ level: String?) -> Color {
        switch level?.lowercased() {
        case "low": working
        case "medium": progress
        case "high", "critical": error
        default: muted
        }
    }
}

/// Quiet amber stale badge ("Herdr lost" or "Rex lost") for a pane whose runtime is disconnected.
/// Which Mac an item is on, when it's another Mac's: neutral, never orange.
struct NodeChip: View {
    let node: String?

    var body: some View {
        if let node {
            Text(macName(node))
                .font(.system(size: 10.5, weight: .medium))
                .foregroundStyle(K.muted)
                .padding(.horizontal, 6)
                .padding(.vertical, 1.5)
                .overlay(Capsule().strokeBorder(K.line2))
                .fixedSize()
                .help("On \(macName(node))")
        }
    }
}

/// "Mac Studio asleep": another Mac's item while that Mac isn't heard from.
struct AsleepChip: View {
    let node: String?

    var body: some View {
        Text(Fleet.asleepBadge(node))
            .font(.system(size: 10.5, weight: .medium))
            .foregroundStyle(K.blocked)
            .padding(.horizontal, 6)
            .padding(.vertical, 1.5)
            .background(K.warningTint, in: Capsule())
            .fixedSize()
            .help("\(Fleet.waitingOn(node)): you can answer once it's back")
    }
}

struct StaleChip: View {
    let live: Live?
    var reason: String? = nil

    var body: some View {
        if let badge = live?.staleBadge {
            Text(badge)
                .font(.system(size: 10.5, weight: .medium))
                .foregroundStyle(K.blocked)
                .padding(.horizontal, 6)
                .padding(.vertical, 1.5)
                .background(K.warningTint, in: Capsule())
                .overlay(Capsule().strokeBorder(K.blocked.opacity(0.28)))
                .fixedSize()
                .help(reason ?? "\(badge): actions come back when it reconnects")
        }
    }
}

// ---- marks ----

/// A docket's status, as Linear draws it.
struct StatusIcon: View {
    let status: Status
    var size: CGFloat = 14

    var body: some View {
        Canvas { ctx, sz in
            let s = sz.width / 14
            let c = K.status(status)
            let full = Path(ellipseIn: CGRect(x: 0.5 * s, y: 0.5 * s, width: 13 * s, height: 13 * s))
            let ring = Path(ellipseIn: CGRect(x: 1 * s, y: 1 * s, width: 12 * s, height: 12 * s))
            switch status {
            case .todo:
                ctx.stroke(ring, with: .color(c), lineWidth: 1.5 * s)
            case .in_progress:
                ctx.stroke(ring, with: .color(c), lineWidth: 1.5 * s)
                var half = Path()
                half.move(to: CGPoint(x: 7 * s, y: 3.5 * s))
                half.addArc(center: CGPoint(x: 7 * s, y: 7 * s), radius: 3.5 * s, startAngle: .degrees(-90), endAngle: .degrees(90), clockwise: false)
                half.closeSubpath()
                ctx.fill(half, with: .color(c))
            case .done:
                ctx.fill(full, with: .color(c))
                var tick = Path()
                tick.move(to: CGPoint(x: 4.3 * s, y: 7.2 * s))
                tick.addLine(to: CGPoint(x: 6.2 * s, y: 9 * s))
                tick.addLine(to: CGPoint(x: 9.8 * s, y: 5.2 * s))
                ctx.stroke(tick, with: .color(.white), style: StrokeStyle(lineWidth: 1.6 * s, lineCap: .round, lineJoin: .round))
            case .dropped:
                ctx.fill(full, with: .color(c))
                var x = Path()
                x.move(to: CGPoint(x: 5 * s, y: 5 * s))
                x.addLine(to: CGPoint(x: 9 * s, y: 9 * s))
                x.move(to: CGPoint(x: 9 * s, y: 5 * s))
                x.addLine(to: CGPoint(x: 5 * s, y: 9 * s))
                ctx.stroke(x, with: .color(.white), style: StrokeStyle(lineWidth: 1.5 * s, lineCap: .round))
            }
        }
        .frame(width: size, height: size)
        .accessibilityLabel(status.label)
    }
}

/// What an agent is doing: a pulse while it works, a mark when it needs you.
struct LiveIcon: View {
    let state: LiveState?
    var size: CGFloat = 14

    var body: some View {
        Group {
            switch state {
            case nil:
                Color.clear
            case .working?:
                Pulse(color: K.working)
            case .blocked?, .error?:
                Canvas { ctx, sz in
                    let s = sz.width / 14
                    let c = K.live(state)
                    ctx.fill(Path(roundedRect: CGRect(x: 1 * s, y: 1 * s, width: 12 * s, height: 12 * s), cornerRadius: 3.5 * s), with: .color(c))
                    var p = Path()
                    if state == .blocked {
                        p.move(to: CGPoint(x: 7 * s, y: 4 * s))
                        p.addLine(to: CGPoint(x: 7 * s, y: 7.6 * s))
                        ctx.stroke(p, with: .color(.white), style: StrokeStyle(lineWidth: 1.6 * s, lineCap: .round))
                        ctx.fill(Path(ellipseIn: CGRect(x: 6.05 * s, y: 9.05 * s, width: 1.9 * s, height: 1.9 * s)), with: .color(.white))
                    } else {
                        p.move(to: CGPoint(x: 5 * s, y: 5 * s))
                        p.addLine(to: CGPoint(x: 9 * s, y: 9 * s))
                        p.move(to: CGPoint(x: 9 * s, y: 5 * s))
                        p.addLine(to: CGPoint(x: 5 * s, y: 9 * s))
                        ctx.stroke(p, with: .color(.white), style: StrokeStyle(lineWidth: 1.5 * s, lineCap: .round))
                    }
                }
            default:
                Circle().fill(K.live(state)).padding(size * 0.28)
            }
        }
        .frame(width: size, height: size)
        .accessibilityLabel(state?.word ?? "")
    }
}

/// A working agent's pulse: a ring that swells and fades every 1.4 s around
/// a dot. Core Animation runs it in the render server, so no SwiftUI body or
/// layout runs for it frame by frame (a `TimelineView` re-ran the window's
/// layout 24 times a second for each one); and a layer's animation doesn't
/// move when its row does, as a SwiftUI one would. Every pulse keeps the
/// same beat, from the clock.
private struct Pulse: NSViewRepresentable {
    let color: Color
    func makeNSView(context: Context) -> PulseView { PulseView() }
    func updateNSView(_ v: PulseView, context: Context) { v.color = NSColor(color) }
}

/// A view that only draws (layers it animates): clicks and the pointer go
/// to what's under it, the row it's in.
class LayerView: NSView {
    override init(frame: NSRect) {
        super.init(frame: frame)
        // Layer-hosting: the layers are this view's own.
        layer = CALayer()
        wantsLayer = true
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    override func hitTest(_ point: NSPoint) -> NSView? { nil }
    override func layout() {
        super.layout()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        place()
        CATransaction.commit()
    }

    override func viewDidChangeEffectiveAppearance() {
        super.viewDidChangeEffectiveAppearance()
        recolor()
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        if window != nil { animate() }
    }

    /// Lay out the layers in `bounds`.
    func place() {}
    /// Set their colors, in this view's appearance (light or dark).
    func recolor() {}
    /// (Re)start the animations: after a move to another window too.
    func animate() {}

    /// A color as this view's appearance shows it.
    func resolved(_ c: NSColor, alpha: CGFloat = 1) -> CGColor {
        var out = c.cgColor
        effectiveAppearance.performAsCurrentDrawingAppearance { out = c.withAlphaComponent(c.alphaComponent * alpha).cgColor }
        return out
    }

    /// Where a repeating animation of `period` seconds is now, by the clock:
    /// so every one of them keeps the same beat, wherever it starts.
    static func phase(_ period: Double, lag: Double = 0) -> Double {
        let t = (Date().timeIntervalSinceReferenceDate - lag).truncatingRemainder(dividingBy: period)
        return t < 0 ? t + period : t
    }
}

final class PulseView: LayerView {
    static let period = 1.4
    var color = NSColor.systemGreen {
        didSet { if color != oldValue { recolor() } }
    }

    private let halo = CALayer()
    private let dot = CALayer()

    override init(frame: NSRect) {
        super.init(frame: frame)
        layer?.addSublayer(halo)
        layer?.addSublayer(dot)
        // A still frame of it, should the animation not run.
        halo.opacity = 0.7
        halo.transform = CATransform3DMakeScale(0.6, 0.6, 1)
        recolor()
    }

    override func place() {
        // As `Circle()` draws: the largest that fits, in the middle.
        let side = min(bounds.width, bounds.height)
        let box = CGRect(x: bounds.midX - side / 2, y: bounds.midY - side / 2, width: side, height: side)
        halo.bounds = CGRect(origin: .zero, size: box.size)
        halo.position = CGPoint(x: box.midX, y: box.midY)
        halo.cornerRadius = side / 2
        let inner = box.insetBy(dx: 3.5, dy: 3.5)
        let d = max(0, min(inner.width, inner.height))
        dot.frame = CGRect(x: inner.midX - d / 2, y: inner.midY - d / 2, width: d, height: d)
        dot.cornerRadius = d / 2
    }

    override func recolor() {
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        halo.backgroundColor = resolved(color, alpha: 0.35)
        dot.backgroundColor = resolved(color)
        CATransaction.commit()
    }

    override func animate() {
        let grow = CABasicAnimation(keyPath: "transform.scale")
        grow.fromValue = 0.45
        grow.toValue = 1.0
        let fade = CABasicAnimation(keyPath: "opacity")
        fade.fromValue = 1.0
        fade.toValue = 0.0
        let g = CAAnimationGroup()
        g.animations = [grow, fade]
        g.duration = Self.period
        g.repeatCount = .infinity
        g.timingFunction = CAMediaTimingFunction(name: .linear)
        g.timeOffset = Self.phase(Self.period)
        g.isRemovedOnCompletion = false
        halo.add(g, forKey: "pulse")
    }
}

/// An agent's app: Claude Code's coral C, Codex's slate X, Antigravity's blue A, Pi's teal π.
struct AppAvatar: View {
    let app: String?
    var size: CGFloat = 18
    var body: some View {
        let letter = app == "codex" ? "X" : app == "claude-code" || app == "claude" ? "C" : app == "pi" ? "π" : "A"
        let fill = app == "codex" ? K.codex : app == "claude-code" || app == "claude" ? K.claude : app == "agy" ? K.agy : app == "pi" ? K.pi : K.faint
        RoundedRectangle(cornerRadius: size * 0.28, style: .continuous)
            .fill(fill)
            .overlay(Text(letter).font(.system(size: size * 0.55, weight: .semibold)).foregroundStyle(.white))
            .frame(width: size, height: size)
            .help(appName(app))
    }
}

struct PersonAvatar: View {
    let name: String
    var size: CGFloat = 18
    var body: some View {
        Circle().fill(K.you)
            .overlay(Text(String(name.first ?? "?").uppercased()).font(.system(size: size * 0.55, weight: .semibold)).foregroundStyle(.white))
            .frame(width: size, height: size)
    }
}

struct HubAvatar: View {
    var size: CGFloat = 18
    var body: some View {
        RoundedRectangle(cornerRadius: size * 0.28, style: .continuous)
            .fill(LinearGradient(colors: [K.brand2, K.brand], startPoint: .topLeading, endPoint: .bottomTrailing))
            .overlay(Logo(color: .white).padding(size * 0.19))
            .frame(width: size, height: size)
            .help(Flavor.name)
    }
}

/// DEV, as a nightly build marks itself: at Wheelhouse Dev's sidebar foot, in
/// its quick panel and menu bar panel, with the build it is under the pointer.
/// Nothing on the daily app.
struct DevBadge: View {
    var body: some View {
        if Flavor.isDev {
            Text("DEV")
                .font(.system(size: 9.5, weight: .heavy))
                .tracking(0.6)
                .foregroundStyle(.white)
                .padding(.horizontal, 6)
                .padding(.vertical, 2)
                .background(LinearGradient(colors: [K.brand2, K.brand], startPoint: .topLeading, endPoint: .bottomTrailing), in: Capsule())
                .help("Wheelhouse Dev\(Flavor.build.map { ": \($0)" } ?? ""). A copy of your dockets, with nothing live.")
                .accessibilityLabel("Wheelhouse Dev")
        }
    }
}

/// A session (a Rex session, a Herdr space): its first letter, in a hue of its own.
struct SessionIcon: View {
    let name: String
    var size: CGFloat = 16
    @Environment(\.colorScheme) private var scheme

    static func hue(_ name: String) -> Double {
        var h = 0
        for c in name.unicodeScalars { h = (h * 31 + Int(c.value)) % 360 }
        return Double((h * 7 + 200) % 360) / 360
    }

    var body: some View {
        let h = Self.hue(name)
        let dark = scheme == .dark
        let letter = String((name.hasPrefix("rex") ? String(name.dropFirst(3).drop { $0 == "-" }) : name).first ?? name.first ?? "?").uppercased()
        RoundedRectangle(cornerRadius: 4, style: .continuous)
            .fill(Color(hue: h, saturation: dark ? 0.45 : 0.75, brightness: dark ? 0.42 : 0.97).opacity(dark ? 0.75 : 1))
            .overlay(RoundedRectangle(cornerRadius: 4, style: .continuous).strokeBorder(Color(hue: h, saturation: 0.55, brightness: dark ? 0.7 : 0.85).opacity(0.5), lineWidth: 1))
            .overlay(Text(letter).font(.system(size: size * 0.62, weight: .semibold)).foregroundStyle(Color(hue: h, saturation: dark ? 0.45 : 0.75, brightness: dark ? 0.98 : 0.52)))
            .frame(width: size, height: size)
    }
}

/// The wheel: Wheelhouse's mark.
struct Logo: View {
    var color: Color = K.brand
    var body: some View {
        Canvas { ctx, sz in
            let u = min(sz.width, sz.height) / 32
            let c = CGPoint(x: sz.width / 2, y: sz.height / 2)
            ctx.stroke(Path(ellipseIn: CGRect(x: c.x - 11 * u, y: c.y - 11 * u, width: 22 * u, height: 22 * u)), with: .color(color), lineWidth: 3.2 * u)
            ctx.fill(Path(ellipseIn: CGRect(x: c.x - 3.4 * u, y: c.y - 3.4 * u, width: 6.8 * u, height: 6.8 * u)), with: .color(color))
            var spokes = Path()
            for i in 0 ..< 6 {
                let a = Double(i) * .pi / 3 - .pi / 2
                spokes.move(to: CGPoint(x: c.x + cos(a) * 11 * u, y: c.y + sin(a) * 11 * u))
                spokes.addLine(to: CGPoint(x: c.x + cos(a) * 14 * u, y: c.y + sin(a) * 14 * u))
            }
            ctx.stroke(spokes, with: .color(color), style: StrokeStyle(lineWidth: 2.6 * u, lineCap: .round))
        }
    }
}

// ---- small pieces ----

/// A docket id, in the list's quiet monospace.
struct IdText: View {
    let id: String
    var size: CGFloat = 11.5
    var body: some View {
        Text(id).font(.system(size: size, design: .monospaced)).foregroundStyle(.secondary)
    }
}

/// A rounded tag: a verdict, a risk, a phase.
struct Chip: View {
    let text: String
    var color: Color = K.muted
    var filled = false
    var body: some View {
        Text(text)
            .font(.system(size: 11, weight: .medium))
            .foregroundStyle(filled ? .white : color)
            .padding(.horizontal, 6)
            .padding(.vertical, 1.5)
            .lineLimit(1)
            .fixedSize()
            .background(filled ? color : color.opacity(0.12), in: Capsule())
    }
}

/// A status line under a panel: tinted by what it's about.
struct Callout<Content: View>: View {
    let tone: LiveState
    @ViewBuilder var content: Content
    var body: some View {
        HStack(alignment: .top, spacing: 10) {
            LiveIcon(state: tone, size: 16).padding(.top, 1)
            content
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(tone == .error ? K.dangerTint : K.warningTint, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder((tone == .error ? K.error : K.blocked).opacity(0.25)))
    }
}

/// A card on the content panel.
struct Panel<Content: View>: View {
    var alert = false
    @ViewBuilder var content: Content
    var body: some View {
        VStack(alignment: .leading, spacing: 10) { content }
            .padding(14)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(K.elev, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: 12, style: .continuous).strokeBorder(alert ? K.blocked.opacity(0.45) : K.line))
    }
}

extension View {
    /// A section's small caps label, as the web app's are.
    func sectionLabel() -> some View {
        font(.system(size: 11, weight: .semibold)).foregroundStyle(K.muted).textCase(.uppercase).kerning(0.4)
    }
}

// ---- hub-synced display preferences & saved views (GET /api/views) ----

/// Row height and vertical spacing metrics for a density preset.
struct DensityMetrics: Equatable, Sendable {
    let rowHeight: CGFloat
    let rowVerticalPadding: CGFloat
    let groupHeight: CGFloat
    let sidebarRowHeight: CGFloat
}

enum UiDensity: String, CaseIterable, Codable, Sendable {
    case compact
    case `default`
    case comfortable

    var label: String {
        switch self {
        case .compact: "Compact"
        case .default: "Default"
        case .comfortable: "Comfortable"
        }
    }

    var metrics: DensityMetrics {
        switch self {
        case .compact:
            DensityMetrics(rowHeight: 30, rowVerticalPadding: 4, groupHeight: 24, sidebarRowHeight: 24)
        case .default:
            DensityMetrics(rowHeight: 36, rowVerticalPadding: 7, groupHeight: 28, sidebarRowHeight: 28)
        case .comfortable:
            DensityMetrics(rowHeight: 46, rowVerticalPadding: 11, groupHeight: 34, sidebarRowHeight: 32)
        }
    }
}

enum UiFontSize: String, CaseIterable, Codable, Sendable {
    case small
    case `default`
    case large

    var label: String {
        switch self {
        case .small: "Small"
        case .default: "Default"
        case .large: "Large"
        }
    }

    var delta: CGFloat {
        switch self {
        case .small: -1
        case .default: 0
        case .large: 1.5
        }
    }

    func scaled(_ base: CGFloat) -> CGFloat {
        max(9, base + delta)
    }
}

enum UiListLayout: String, CaseIterable, Codable, Sendable {
    case list
    case board

    var label: String {
        switch self {
        case .list: "List"
        case .board: "Board"
        }
    }
}

enum UiOrderBy: String, CaseIterable, Codable, Sendable {
    case updated
    case created
    case priority
    case title

    var label: String {
        switch self {
        case .updated: "Updated"
        case .created: "Created"
        case .priority: "Priority"
        case .title: "Title"
        }
    }
}

enum UiRowField: String, CaseIterable, Codable, Sendable, Identifiable {
    case id, status, session, agent, turns, age, repo, path, note

    var id: String { rawValue }

    var label: String {
        switch self {
        case .id: "ID"
        case .status: "Status"
        case .session: "Session"
        case .agent: "Agent"
        case .turns: "Turns"
        case .age: "Age"
        case .repo: "Repo"
        case .path: "Path"
        case .note: "Note"
        }
    }
}

enum UiLanding: String, CaseIterable, Codable, Sendable, Identifiable {
    case inbox, active, reviews, builds, agents

    var id: String { rawValue }

    var label: String {
        switch self {
        case .inbox: "Inbox"
        case .active: "Active"
        case .reviews: "Reviews"
        case .builds: "Builds"
        case .agents: "Agents"
        }
    }
}

struct SavedViewFilters: Equatable, Hashable, Sendable {
    var repo: String? = nil
    var session: String? = nil
    var runtime: String? = nil
    var protocolName: String? = nil
    var status: [String]? = nil
    var worker: String? = nil
    var needsMe: Bool = false
    var stalled: Bool = false

    func toJSONDict() -> [String: Any] {
        var dict: [String: Any] = [
            "repo": repo.flatMap { $0.isEmpty ? nil : $0 } ?? NSNull(),
            "session": session.flatMap { $0.isEmpty ? nil : $0 } ?? NSNull(),
            "runtime": runtime.flatMap { $0.isEmpty ? nil : $0 } ?? NSNull(),
            "protocol": protocolName.flatMap { $0.isEmpty ? nil : $0 } ?? NSNull(),
            "status": status.flatMap { $0.isEmpty ? nil : $0 } ?? NSNull(),
            "needs_me": needsMe,
            "stalled": stalled,
        ]
        if let w = worker, !w.isEmpty {
            dict["worker"] = w
        }
        return dict
    }
}

struct SavedView: Identifiable, Equatable, Hashable, Sendable {
    let id: String
    var name: String
    var builtin: Bool
    var filters: SavedViewFilters
    var groupBy: GroupBy
    var orderBy: UiOrderBy
    var layout: UiListLayout

    func toJSONDict() -> [String: Any] {
        [
            "id": id,
            "name": name.trimmingCharacters(in: .whitespacesAndNewlines),
            "builtin": false,
            "filters": filters.toJSONDict(),
            "group_by": groupBy.rawValue,
            "order_by": orderBy.rawValue,
            "layout": layout.rawValue,
        ]
    }
}

/// All 15 `ui.desktop.*` settings matching the hub's Display schema.
struct DesktopUiPrefs: Equatable, Sendable {
    static let defaultRowFields: [UiRowField] = [.id, .status, .session, .agent, .turns, .age, .note]
    static let defaultSidebarOrder: [String] = ["inbox", "reviews", "builds", "active", "all", "done", "agents", "traffic", "effects", "team", "memory", "recap"]
    static let defaultPinnedViews: [String] = ["waiting-on-me", "building", "reviewing", "stalled", "by-repo"]
    static let defaultDocketTabs: [String] = ["activity", "intent", "calls", "decisions", "verify", "artifacts"]

    var density: UiDensity = .default
    var fontSize: UiFontSize = .default
    var landing: UiLanding = .inbox
    var listLayout: UiListLayout = .list
    var groupBy: GroupBy = .attention
    var orderBy: UiOrderBy = .updated
    var rowFields: [UiRowField] = DesktopUiPrefs.defaultRowFields
    var sidebarOrder: [String] = DesktopUiPrefs.defaultSidebarOrder
    var sidebarHidden: [String] = []
    var pinnedViews: [String] = DesktopUiPrefs.defaultPinnedViews
    var pinnedSessions: [String] = []
    var hiddenSessions: [String] = []
    var docketTabs: [String] = DesktopUiPrefs.defaultDocketTabs
    var docketHiddenTabs: [String] = []
    var inspectorOpen: Bool = true
}

/// Hub-synced display preferences and saved views (`GET /api/views`, written via `POST /api/settings`).
@Observable @MainActor
final class UiPrefs {
    static let shared = UiPrefs()

    nonisolated static let builtinViewIds: [String] = ["waiting-on-me", "building", "reviewing", "stalled", "by-repo"]

    nonisolated static let builtinViews: [SavedView] = [
        SavedView(
            id: "waiting-on-me",
            name: "Waiting on me",
            builtin: true,
            filters: SavedViewFilters(needsMe: true),
            groupBy: .attention,
            orderBy: .updated,
            layout: .list
        ),
        SavedView(
            id: "building",
            name: "Building",
            builtin: true,
            filters: SavedViewFilters(protocolName: "build", status: ["todo", "in_progress"]),
            groupBy: .status,
            orderBy: .updated,
            layout: .list
        ),
        SavedView(
            id: "reviewing",
            name: "Reviewing",
            builtin: true,
            filters: SavedViewFilters(protocolName: "review", status: ["todo", "in_progress"]),
            groupBy: .attention,
            orderBy: .updated,
            layout: .list
        ),
        SavedView(
            id: "stalled",
            name: "Stalled",
            builtin: true,
            filters: SavedViewFilters(status: ["todo", "in_progress"], stalled: true),
            groupBy: .attention,
            orderBy: .updated,
            layout: .list
        ),
        SavedView(
            id: "by-repo",
            name: "By repo",
            builtin: true,
            filters: SavedViewFilters(status: ["todo", "in_progress"]),
            groupBy: .repo,
            orderBy: .updated,
            layout: .list
        ),
    ]

    var version: Int = 0
    var desktop: DesktopUiPrefs = DesktopUiPrefs()
    var views: [SavedView] = UiPrefs.builtinViews
    var loaded: Bool = false

    var metrics: DensityMetrics { desktop.density.metrics }
    var fontDelta: CGFloat { desktop.fontSize.delta }

    /// Parse a `GET /api/views` JSON response with safe fallback defaults.
    nonisolated static func parse(json: JSON) -> (version: Int, desktop: DesktopUiPrefs, views: [SavedView]) {
        let version = json["version"].int ?? 0
        let d = json["desktop"]
        var desktop = DesktopUiPrefs()
        if let v = d["density"].str.flatMap(UiDensity.init(rawValue:)) { desktop.density = v }
        if let v = d["font_size"].str.flatMap(UiFontSize.init(rawValue:)) { desktop.fontSize = v }
        if let v = d["landing"].str.flatMap(UiLanding.init(rawValue:)) { desktop.landing = v }
        if let v = d["list_layout"].str.flatMap(UiListLayout.init(rawValue:)) { desktop.listLayout = v }
        if let v = d["group_by"].str.flatMap(GroupBy.init(rawValue:)) { desktop.groupBy = v }
        if let v = d["order_by"].str.flatMap(UiOrderBy.init(rawValue:)) { desktop.orderBy = v }
        if case .array = d["row_fields"] {
            desktop.rowFields = d["row_fields"].strings.compactMap(UiRowField.init(rawValue:))
        }
        if case .array = d["sidebar_order"] { desktop.sidebarOrder = d["sidebar_order"].strings }
        if case .array = d["sidebar_hidden"] { desktop.sidebarHidden = d["sidebar_hidden"].strings }
        if case .array = d["pinned_views"] { desktop.pinnedViews = d["pinned_views"].strings }
        if case .array = d["pinned_sessions"] { desktop.pinnedSessions = d["pinned_sessions"].strings }
        if case .array = d["hidden_sessions"] { desktop.hiddenSessions = d["hidden_sessions"].strings }
        if case .array = d["docket_tabs"] { desktop.docketTabs = d["docket_tabs"].strings }
        if case .array = d["docket_hidden_tabs"] { desktop.docketHiddenTabs = d["docket_hidden_tabs"].strings }
        if d["inspector_open"].exists { desktop.inspectorOpen = d["inspector_open"].bool }

        let views: [SavedView]
        if case let .array(arr) = json["views"] {
            views = arr.compactMap { item -> SavedView? in
                guard let id = item["id"].text, let name = item["name"].text else { return nil }
                let f = item["filters"]
                let rawStatuses: [String]? = {
                    guard case .array = f["status"] else { return nil }
                    let s = f["status"].strings
                    return s.isEmpty ? nil : s
                }()
                let filters = SavedViewFilters(
                    repo: f["repo"].text,
                    session: f["session"].text,
                    runtime: f["runtime"].text,
                    protocolName: f["protocol"].text,
                    status: rawStatuses,
                    worker: f["worker"].text,
                    needsMe: f["needs_me"].bool,
                    stalled: f["stalled"].bool
                )
                return SavedView(
                    id: id,
                    name: name,
                    builtin: item["builtin"].bool,
                    filters: filters,
                    groupBy: item["group_by"].str.flatMap(GroupBy.init(rawValue:)) ?? .attention,
                    orderBy: item["order_by"].str.flatMap(UiOrderBy.init(rawValue:)) ?? .updated,
                    layout: item["layout"].str.flatMap(UiListLayout.init(rawValue:)) ?? .list
                )
            }
        } else {
            views = builtinViews
        }
        return (version, desktop, views)
    }

    /// True when a `settings` SSE event touches UI preferences or `settings.json` on disk.
    nonisolated static func shouldReload(changed: [String]) -> Bool {
        changed.contains { $0 == "ui" || $0.hasPrefix("ui.") || $0 == "file:settings.json" }
    }

    /// Derive a docket's repository slug from build tasks, review PRs, or its working folder.
    nonisolated static func docketRepo(_ d: Docket, state: HubState?) -> String? {
        if let repo = state?.task(for: d.id)?.repo, !repo.isEmpty { return repo }
        if let repo = state?.pr(for: d.id)?.repo, !repo.isEmpty { return repo }
        if let key = d.review?.key, let hash = key.firstIndex(of: "#") {
            let r = String(key[..<hash])
            if !r.isEmpty { return r }
        }
        guard let dir = d.j["dir"].text ?? d.agent?.j["dir"].text ?? d.agent?.cwd ?? d.live?.cwd else { return nil }
        let parts = dir.split(separator: "/").map(String.init).filter { !$0.isEmpty }
        if parts.count >= 2 { return parts.suffix(2).joined(separator: "/") }
        return parts.last
    }

    /// Whether a docket matches a saved view's filter predicate.
    nonisolated static func matches(_ d: Docket, view: SavedView, state: HubState?) -> Bool {
        let f = view.filters
        if let statuses = f.status, !statuses.isEmpty, !statuses.contains(d.status.rawValue) {
            return false
        }
        if let proto = f.protocolName, !proto.isEmpty, d.proto != proto {
            return false
        }
        if let sess = f.session, !sess.isEmpty, (d.agent?.rexSession ?? "") != sess {
            return false
        }
        if let rt = f.runtime, !rt.isEmpty {
            let docketRt: String?
            if let l = d.live {
                docketRt = l.runtimeName
            } else if let a = d.agent {
                docketRt = a.j["runtime"].str ?? (a.block.isEmpty || a.block.hasPrefix("herdr:") ? "herdr" : "rex")
            } else {
                docketRt = nil
            }
            if docketRt?.lowercased() != rt.lowercased() { return false }
        }
        if let repo = f.repo, !repo.isEmpty {
            guard let r = docketRepo(d, state: state), r == repo else { return false }
        }
        if let worker = f.worker, !worker.isEmpty {
            let needle = worker.lowercased()
            var workers = Set<String>()
            if let w = d.remoteLive?.worker { workers.insert(w.lowercased()) }
            for ra in d.remoteAgents {
                if let w = ra.worker { workers.insert(w.lowercased()) }
            }
            for a in d.onAgents {
                if let h = a.host, h.hasPrefix("worker:") {
                    workers.insert(String(h.dropFirst("worker:".count)).lowercased())
                }
            }
            if let h = d.agent?.host, h.hasPrefix("worker:") {
                workers.insert(String(h.dropFirst("worker:".count)).lowercased())
            }
            if !workers.contains(needle) { return false }
        }
        if f.needsMe, !docketNeedsYou(d, state: state) { return false }
        if f.stalled {
            let hasStallConcern = state?.attention.contains(where: {
                $0.docket == d.id && ($0.kind == "quiet" || $0.kind == "long" || $0.kind == "held")
            }) ?? false
            let eff = d.effectiveLive
            let isStalled = d.hold != nil || hasStallConcern || eff?.state == .error || eff?.stale == true
            if !isStalled { return false }
        }
        return true
    }

    /// Canonical "needs you" predicate for a docket, matching Inbox and `waiting-on-me`:
    /// any blocked live agent (local or remote), an open inbox message on this docket,
    /// or a review PR gate needing attention.
    nonisolated static func docketNeedsYou(_ d: Docket, state: HubState?) -> Bool {
        d.lives.contains(where: { $0.live.state == .blocked }) ||
            d.live?.state == .blocked ||
            d.remoteLive?.state == .blocked ||
            d.remoteAgents.contains(where: { $0.state == .blocked }) ||
            (state?.messages.contains(where: { $0.docket == d.id }) ?? false) ||
            (state?.prs.contains(where: { $0.docket == d.id && $0.attention != nil }) ?? false) ||
            (state?.attention.contains(where: { $0.kind == "prompt" && $0.docket == d.id }) ?? false) ||
            (state?.asks.contains(where: { $0.docket == d.id && $0.what == "blocked" }) ?? false)
    }

    /// Sort dockets by the chosen ordering without mutating the input.
    nonisolated static func sort(_ dockets: [Docket], by order: UiOrderBy) -> [Docket] {
        switch order {
        case .created:
            return dockets.sorted { $0.createdAt > $1.createdAt }
        case .title:
            return dockets.sorted { a, b in
                let ta = a.title.isEmpty ? a.id : a.title
                let tb = b.title.isEmpty ? b.id : b.title
                let cmp = ta.localizedCaseInsensitiveCompare(tb)
                return cmp == .orderedSame ? a.id < b.id : cmp == .orderedAscending
            }
        case .priority:
            return dockets.sorted { a, b in
                let ra = priorityRank(a)
                let rb = priorityRank(b)
                if ra != rb { return ra < rb }
                return a.updatedAt > b.updatedAt
            }
        case .updated:
            return dockets.sorted { $0.updatedAt > $1.updatedAt }
        }
    }

    nonisolated private static func priorityRank(_ d: Docket) -> Int {
        switch d.effectiveLive?.state {
        case .blocked: 0
        case .error: 1
        case .working, .starting: 2
        case .done: 3
        default: d.status == .in_progress ? 4 : 5
        }
    }

    /// Generate a valid unique custom view ID (`[a-z0-9-]`, 1 to 48 chars, avoiding built-ins).
    nonisolated static func slugifyViewId(_ name: String, existing: Set<String>) -> String {
        var slug = ""
        var prevDash = false
        for scalar in name.lowercased().unicodeScalars {
            if ("a" ... "z").contains(scalar) || ("0" ... "9").contains(scalar) {
                slug.unicodeScalars.append(scalar)
                prevDash = false
            } else if !slug.isEmpty, !prevDash {
                slug.append("-")
                prevDash = true
            }
        }
        while slug.hasSuffix("-") { slug.removeLast() }
        let base = slug.isEmpty ? "view" : String(slug.prefix(40)).trimmingCharacters(in: CharacterSet(charactersIn: "-"))
        let safeBase = base.isEmpty ? "view" : base
        let taken = existing.union(builtinViewIds)
        if !taken.contains(safeBase) { return safeBase }
        for i in 2 ..< 100 {
            let candidate = "\(String(safeBase.prefix(44)))-\(i)"
            if !taken.contains(candidate) { return candidate }
        }
        return "\(String(safeBase.prefix(40)))-\(Int(Date().timeIntervalSince1970) % 10000)"
    }

    /// Most recent save error message (nil after a successful load or save).
    var lastError: String?

    struct Transport {
        var get: @MainActor (String) async throws -> JSON
        var post: @MainActor (String, [String: Any]) async throws -> JSON
        var reportError: @MainActor (String) -> Void
    }

    private func defaultTransport(hub: HubClient?) -> Transport {
        let client = hub ?? Store.shared.hub
        return Transport(
            get: { path in try await client.get(path) },
            post: { path, body in try await client.post(path, body) },
            reportError: { msg in Store.shared.toast(msg, error: true) }
        )
    }

    /// Fetch resolved display preferences and saved views from `GET /api/views`.
    func load(hub: HubClient? = nil, transport: Transport? = nil) async {
        let io = transport ?? defaultTransport(hub: hub)
        do {
            let json = try await io.get("/api/views")
            let parsed = Self.parse(json: json)
            version = parsed.version
            desktop = parsed.desktop
            views = parsed.views
            loaded = true
        } catch {
            if !loaded { loaded = true }
        }
    }

    private static func isConflict(_ error: Error) -> Bool {
        (error as? HubError)?.status == 409
    }

    private static func mergeListDelta(oldBase: [String], intended: [String], freshBase: [String]) -> [String] {
        let added = intended.filter { !oldBase.contains($0) }
        let removed = Set(oldBase.filter { !intended.contains($0) })
        var merged = freshBase.filter { !removed.contains($0) }
        for item in added where !merged.contains(item) {
            merged.append(item)
        }
        return merged
    }

    /// Optimistically apply a desktop preference patch, persist via `POST /api/settings`, and reload.
    /// Uses compare-and-set `expect` for `pinned_views`, retrying once on 409 after reload.
    /// Reverts and surfaces an error toast if the server refuses the write.
    func saveDesktop(_ patch: [String: Any], hub: HubClient? = nil, transport: Transport? = nil) async {
        await saveDesktopAttempt(patch, hub: hub, transport: transport, allowRetry: true)
    }

    private func saveDesktopAttempt(_ patch: [String: Any], hub: HubClient?, transport: Transport?, allowRetry: Bool) async {
        let io = transport ?? defaultTransport(hub: hub)
        let prevDesktop = desktop
        applyDesktopPatch(patch)
        var body: [String: Any] = ["ui": ["desktop": patch]]
        if patch["pinned_views"] != nil {
            body["expect"] = ["ui.desktop.pinned_views": prevDesktop.pinnedViews]
        }
        do {
            _ = try await io.post("/api/settings", body)
            lastError = nil
            await load(hub: hub, transport: io)
        } catch {
            if allowRetry, Self.isConflict(error), let intendedPinned = patch["pinned_views"] as? [String] {
                await load(hub: hub, transport: io)
                var mergedPatch = patch
                mergedPatch["pinned_views"] = Self.mergeListDelta(
                    oldBase: prevDesktop.pinnedViews,
                    intended: intendedPinned,
                    freshBase: desktop.pinnedViews
                )
                await saveDesktopAttempt(mergedPatch, hub: hub, transport: io, allowRetry: false)
                return
            }
            desktop = prevDesktop
            let msg = "Couldn't save display preference: \(error.localizedDescription)"
            lastError = msg
            io.reportError(msg)
        }
    }

    /// Reset all `ui.desktop.*` preferences back to hub defaults.
    func resetDesktop(hub: HubClient? = nil, transport: Transport? = nil) async {
        let io = transport ?? defaultTransport(hub: hub)
        let prevDesktop = desktop
        desktop = DesktopUiPrefs()
        do {
            _ = try await io.post("/api/settings", ["ui": ["desktop": NSNull()]])
            lastError = nil
            await load(hub: hub, transport: io)
        } catch {
            desktop = prevDesktop
            let msg = "Couldn't reset display preferences: \(error.localizedDescription)"
            lastError = msg
            io.reportError(msg)
        }
    }

    /// Save or update a custom saved view (and optionally pin it in the sidebar) using
    /// compare-and-set `expect`. On 409, reloads fresh views, re-applies the change, and retries once.
    func saveCustomView(_ view: SavedView, pin: Bool = true, hub: HubClient? = nil, transport: Transport? = nil) async {
        await saveCustomViewAttempt(view, pin: pin, hub: hub, transport: transport, allowRetry: true)
    }

    private func saveCustomViewAttempt(_ view: SavedView, pin: Bool, hub: HubClient?, transport: Transport?, allowRetry: Bool) async {
        let io = transport ?? defaultTransport(hub: hub)
        let prevDesktop = desktop
        let prevViews = views
        let baseCustom = prevViews.filter { !$0.builtin }
        let clean = SavedView(
            id: view.id,
            name: view.name.trimmingCharacters(in: .whitespacesAndNewlines),
            builtin: false,
            filters: view.filters,
            groupBy: view.groupBy,
            orderBy: view.orderBy,
            layout: view.layout
        )
        var custom = baseCustom.filter { $0.id != clean.id }
        custom.append(clean)
        views = prevViews.filter(\.builtin) + custom

        var uiBody: [String: Any] = ["views": custom.map { $0.toJSONDict() }]
        var expect: [String: Any] = ["ui.views": baseCustom.map { $0.toJSONDict() }]
        if pin {
            var pinned = prevDesktop.pinnedViews
            if !pinned.contains(clean.id) { pinned.append(clean.id) }
            desktop.pinnedViews = pinned
            uiBody["desktop"] = ["pinned_views": pinned]
            expect["ui.desktop.pinned_views"] = prevDesktop.pinnedViews
        }
        do {
            _ = try await io.post("/api/settings", ["ui": uiBody, "expect": expect])
            lastError = nil
            await load(hub: hub, transport: io)
        } catch {
            if allowRetry, Self.isConflict(error) {
                await load(hub: hub, transport: io)
                await saveCustomViewAttempt(view, pin: pin, hub: hub, transport: io, allowRetry: false)
                return
            }
            desktop = prevDesktop
            views = prevViews
            let msg = "Couldn't save view: \(error.localizedDescription)"
            lastError = msg
            io.reportError(msg)
        }
    }

    /// Delete a custom saved view and remove it from pinned views using compare-and-set `expect`.
    /// On 409, reloads fresh views, re-applies the deletion, and retries once.
    func deleteCustomView(id: String, hub: HubClient? = nil, transport: Transport? = nil) async {
        await deleteCustomViewAttempt(id: id, hub: hub, transport: transport, allowRetry: true)
    }

    private func deleteCustomViewAttempt(id: String, hub: HubClient?, transport: Transport?, allowRetry: Bool) async {
        let io = transport ?? defaultTransport(hub: hub)
        let prevDesktop = desktop
        let prevViews = views
        let baseCustom = prevViews.filter { !$0.builtin }
        let custom = baseCustom.filter { $0.id != id }
        views = prevViews.filter(\.builtin) + custom
        let pinned = prevDesktop.pinnedViews.filter { $0 != id }
        desktop.pinnedViews = pinned
        do {
            _ = try await io.post("/api/settings", [
                "ui": [
                    "views": custom.map { $0.toJSONDict() },
                    "desktop": ["pinned_views": pinned],
                ],
                "expect": [
                    "ui.views": baseCustom.map { $0.toJSONDict() },
                    "ui.desktop.pinned_views": prevDesktop.pinnedViews,
                ],
            ])
            lastError = nil
            await load(hub: hub, transport: io)
        } catch {
            if allowRetry, Self.isConflict(error) {
                await load(hub: hub, transport: io)
                await deleteCustomViewAttempt(id: id, hub: hub, transport: io, allowRetry: false)
                return
            }
            desktop = prevDesktop
            views = prevViews
            let msg = "Couldn't delete view: \(error.localizedDescription)"
            lastError = msg
            io.reportError(msg)
        }
    }

    private func applyDesktopPatch(_ patch: [String: Any]) {
        if let v = patch["density"] as? String, let e = UiDensity(rawValue: v) { desktop.density = e }
        if let v = patch["font_size"] as? String, let e = UiFontSize(rawValue: v) { desktop.fontSize = e }
        if let v = patch["landing"] as? String, let e = UiLanding(rawValue: v) { desktop.landing = e }
        if let v = patch["list_layout"] as? String, let e = UiListLayout(rawValue: v) { desktop.listLayout = e }
        if let v = patch["group_by"] as? String, let e = GroupBy(rawValue: v) { desktop.groupBy = e }
        if let v = patch["order_by"] as? String, let e = UiOrderBy(rawValue: v) { desktop.orderBy = e }
        if let v = patch["row_fields"] as? [String] { desktop.rowFields = v.compactMap(UiRowField.init(rawValue:)) }
        if let v = patch["sidebar_order"] as? [String] { desktop.sidebarOrder = v }
        if let v = patch["sidebar_hidden"] as? [String] { desktop.sidebarHidden = v }
        if let v = patch["pinned_views"] as? [String] { desktop.pinnedViews = v }
        if let v = patch["pinned_sessions"] as? [String] { desktop.pinnedSessions = v }
        if let v = patch["hidden_sessions"] as? [String] { desktop.hiddenSessions = v }
        if let v = patch["docket_tabs"] as? [String] { desktop.docketTabs = v }
        if let v = patch["docket_hidden_tabs"] as? [String] { desktop.docketHiddenTabs = v }
        if let v = patch["inspector_open"] as? Bool { desktop.inspectorOpen = v }
    }
}
