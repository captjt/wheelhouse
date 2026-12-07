import Foundation

// Traffic's data: the messages between agents, and between agents and you,
// as the hub serves them (`GET /api/traffic`, src/traffic.rs). Pure, so the
// tests cover it (TrafficTests.swift); the same as the web app's
// (web/src/traffic-data.ts). Traffic.swift draws it.

/// One thing that moved: a message, or a prompt you queued.
struct TrafficItem: Hashable, Sendable {
    enum Kind: String, Sendable { case message, prompt }
    /// `m12` for message #12, `p3` for queued prompt 3.
    var uid: String
    let kind: Kind
    let id: Int
    /// Node keys (see `TrafficData.keyOf`).
    let from: String
    let to: String
    /// The addresses as the hub wrote them: the names shown for panes it no longer sees.
    let fromAddr: String
    let toAddr: String?
    let fromApp: String?
    let toApp: String?
    let fromMember: String?
    let docket: String?
    let subject: String?
    let excerpt: String
    let size: Int
    let options: [String]
    let choice: String?
    let replyTo: Int?
    /// Its status; a prompt taken back reads `cancelled` (see `fold`).
    var status: String
    let why: String?
    /// Milliseconds since the epoch; 0 when the hub's time doesn't read.
    let created: Double
    let updated: Double
}

/// One node of the graph: an agent's pane, you, Wheelhouse, or a docket's address.
struct TrafficNode: Hashable, Sendable {
    let key: String
    let name: String
    /// The line under the name: its docket and state.
    let sub: String
    /// `claude-code`, `codex`, `agy`, `pi`: the avatar's colour and letter.
    let app: String?
    /// Its live state (`working`, `blocked`, …); "" for you and Wheelhouse;
    /// nil when its pane is gone.
    let state: String?
    /// What it's doing now, under the pointer.
    let note: String?
}

/// A line between two nodes: how many went either way, and when the last went.
struct TrafficEdge: Hashable, Sendable {
    let key: String
    let a: String
    let b: String
    var n: Int
    var last: Double
}

enum TrafficData {
    /// You, and Wheelhouse itself, as nodes.
    static let you = "me"
    static let hub = "wheelhouse"

    /// Still moving: waiting for a pane's gap between turns, for your answer, or for you to let a teammate's in.
    static let flight: Set<String> = ["queued", "open", "waiting", "sending"]
    /// Arrived: typed into the pane, read, answered, or (for Wheelhouse's own asks) taken off the record.
    static let landed: Set<String> = ["delivered", "read", "answered", "done", "sent"]
    /// Didn't arrive: given up on, dropped by you, or taken back.
    static let failed: Set<String> = ["failed", "dropped", "cancelled"]

    enum Phase: Equatable { case flight, landed, failed, elsewhere }

    /// Where a status leaves a message. `remote`: a teammate's hub delivers it.
    static func phaseOf(_ status: String) -> Phase {
        flight.contains(status) ? .flight : landed.contains(status) ? .landed : failed.contains(status) ? .failed : .elsewhere
    }

    /// The windows offered, in seconds.
    static let windows: [(secs: Int, label: String)] = [(900, "15 min"), (3600, "1 hour"), (21600, "6 hours"), (86400, "1 day")]

    /// A node's key: the pane's block when there is one, else the address (`me`, `wheelhouse`, `@D-12`).
    static func keyOf(_ addr: String, _ block: String?) -> String {
        if let block, !block.isEmpty { return block }
        if addr == you || addr == hub { return addr }
        return addr.isEmpty ? "?" : addr
    }

    static func ms(_ s: String?) -> Double {
        guard let d = date(s) else { return 0 }
        return (d.timeIntervalSince1970 * 1000).rounded()
    }

    /// An app's id (`claude-code`, `codex`, `agy`, `pi`), from its id or the
    /// name people see (`Claude Code`): an avatar knows it either way.
    static func appId(_ s: String?) -> String? {
        guard let s = s?.trimmingCharacters(in: .whitespaces), !s.isEmpty else { return nil }
        switch s.lowercased() {
        case "claude-code", "claude code", "claude": return "claude-code"
        case "codex": return "codex"
        case "agy", "antigravity": return "agy"
        case "pi": return "pi"
        default: return s
        }
    }

    /// A message as `/api/traffic` serves it; nil for a row without an id.
    static func fromMessage(_ m: JSON) -> TrafficItem? {
        guard let id = m["id"].int else { return nil }
        let from = m["from"].str ?? "", to = m["to"].str ?? ""
        return TrafficItem(
            uid: "m\(id)", kind: .message, id: id,
            from: keyOf(from, m["from_block"].text), to: keyOf(to, m["to_block"].text),
            fromAddr: from, toAddr: to,
            fromApp: appId(m["from_app"].text), toApp: appId(m["to_app"].text), fromMember: m["from_member"].text,
            docket: m["docket"].text, subject: m["subject"].text,
            excerpt: m["excerpt"].str ?? "", size: m["size"].int ?? 0,
            options: m["options"].strings, choice: m["choice"].text, replyTo: m["reply_to"].int,
            status: m["status"].str ?? "", why: m["why"].text,
            created: ms(m["created_at"].str), updated: ms(m["updated_at"].str)
        )
    }

    /// A prompt you queued for a working agent; nil without an id or a pane.
    static func fromPrompt(_ p: JSON) -> TrafficItem? {
        guard let id = p["id"].int, let block = p["to_block"].text else { return nil }
        return TrafficItem(
            uid: "p\(id)", kind: .prompt, id: id,
            from: you, to: block, fromAddr: you, toAddr: nil,
            fromApp: nil, toApp: appId(p["to_app"].text), fromMember: nil,
            docket: p["docket"].text, subject: nil,
            excerpt: p["excerpt"].str ?? "", size: p["size"].int ?? 0,
            options: [], choice: nil, replyTo: nil,
            status: p["status"].str ?? "", why: nil,
            created: ms(p["created_at"].str), updated: ms(p["sent_at"].text ?? p["created_at"].str)
        )
    }

    /// One answer from `/api/traffic`.
    struct Answer: Sendable {
        let cursor: String?
        let items: [TrafficItem]
        /// The prompts' uids: they come whole every time (src/traffic.rs).
        let prompts: Set<String>
        /// Messages were cut at the hub's limit: read on from the cursor at once.
        let more: Bool

        init(_ j: JSON) {
            cursor = j["cursor"].text
            let ps = j["prompts"].array.compactMap(TrafficData.fromPrompt)
            items = j["messages"].array.compactMap(TrafficData.fromMessage) + ps
            prompts = Set(ps.map(\.uid))
            more = j["more"].bool
        }
    }

    /// What one answer changed in the items held.
    struct Fold {
        /// New since the last answer (not on a whole read: those were already there).
        var arrived: [TrafficItem] = []
        /// Held already, with another status now.
        var moved: [(item: TrafficItem, was: String)] = []
        /// Whether anything shown changed.
        var changed = false
    }

    /// Fold an answer into `held`. On a whole read (`first`) nothing counts
    /// as arrived: it was there before the view opened. A row that comes
    /// again unchanged (the cursor's own millisecond) changes nothing.
    static func fold(_ held: inout [String: TrafficItem], _ a: Answer, first: Bool) -> Fold {
        var out = Fold()
        // Prompts come whole every time: one that was waiting and isn't in
        // this answer was taken back; one that wasn't is out of the window.
        for (uid, was) in held where was.kind == .prompt && !a.prompts.contains(uid) {
            out.changed = true
            if flight.contains(was.status) {
                var it = was
                it.status = "cancelled"
                held[uid] = it
                out.moved.append((it, was.status))
            } else {
                held[uid] = nil
            }
        }
        let rows = a.items.sorted { $0.created != $1.created ? $0.created < $1.created : $0.id < $1.id }
        for it in rows {
            if let was = held[it.uid] {
                if was.status == it.status, was.updated == it.updated, was.toApp == it.toApp, was.fromApp == it.fromApp { continue }
                held[it.uid] = it
                out.changed = true
                if was.status != it.status { out.moved.append((it, was.status)) }
            } else {
                held[it.uid] = it
                out.changed = true
                if !first { out.arrived.append(it) }
            }
        }
        return out
    }

    /// Forget what's settled and out of the window (never what's in flight): how many went.
    @discardableResult
    static func prune(_ held: inout [String: TrafficItem], now: Double, windowMs: Double) -> Int {
        let gone = held.filter { !flight.contains($0.value.status) && $0.value.created < now - windowMs }.map(\.key)
        for k in gone { held[k] = nil }
        return gone.count
    }

    /// Whether an item shows in a window ending now: sent in it, or still in flight; your prompts only when asked for.
    static func shows(_ it: TrafficItem, now: Double, windowMs: Double, prompts: Bool) -> Bool {
        if it.kind == .prompt, !prompts { return false }
        return it.created >= now - windowMs || flight.contains(it.status)
    }

    /// The lines between nodes, in a steady order.
    static func edgesOf<S: Sequence>(_ items: S) -> [TrafficEdge] where S.Element == TrafficItem {
        var m: [String: TrafficEdge] = [:]
        for it in items where it.from != it.to {
            let (a, b) = it.from < it.to ? (it.from, it.to) : (it.to, it.from)
            let key = "\(a)|\(b)"
            var e = m[key] ?? TrafficEdge(key: key, a: a, b: b, n: 0, last: 0)
            e.n += 1
            e.last = max(e.last, it.created)
            m[key] = e
        }
        return m.values.sorted { $0.key < $1.key }
    }

    /// How many are waiting for each node: queued for its pane, or open for you.
    static func waitingBy<S: Sequence>(_ items: S) -> [String: Int] where S.Element == TrafficItem {
        var m: [String: Int] = [:]
        for it in items where flight.contains(it.status) { m[it.to, default: 0] += 1 }
        return m
    }

    /// The median time from sent to typed in, over the messages delivered (nil when none were).
    static func medianDelivery<S: Sequence>(_ items: S) -> Double? where S.Element == TrafficItem {
        var d: [Double] = []
        for it in items where it.kind == .message && it.status == "delivered" && it.created > 0 && it.updated > 0 {
            d.append(max(0, it.updated - it.created))
        }
        guard !d.isEmpty else { return nil }
        d.sort()
        return d.count % 2 == 1 ? d[(d.count - 1) / 2] : (d[d.count / 2 - 1] + d[d.count / 2]) / 2
    }

    /// A span for people: `340 ms`, `2.1 s`, `4 min`, `1.5 h`.
    static func span(_ msIn: Double) -> String {
        guard msIn.isFinite else { return "" }
        let v = max(0, msIn)
        if v < 1000 { return "\(Int(v.rounded())) ms" }
        if v < 60000 { return String(format: "%.1f s", v / 1000) }
        if v < 3_600_000 { return "\(Int((v / 60000).rounded())) min" }
        return String(format: "%.1f h", v / 3_600_000)
    }

    /// What a row says about its timing: how long it's waited, or how long it took.
    static func timing(_ it: TrafficItem, now: Double) -> String {
        if flight.contains(it.status) { return "waiting \(span(now - it.created))" }
        switch it.status {
        case "delivered", "sent": return "in after \(span(it.updated - it.created))"
        case "answered": return "answered after \(span(it.updated - it.created))"
        case "read": return "read after \(span(it.updated - it.created))"
        default: return ""
        }
    }

    private static func tail(_ key: String) -> String {
        String((key.hasPrefix("block:") ? String(key.dropFirst(6)) : key).prefix(8))
    }

    /// A node's name: the address its messages used (what agents call it), else its live pane's, else its block's tail.
    static func nameOf(_ key: String, addr: String?, agent: Live?) -> String {
        if key == you { return "You" }
        if key == hub { return "Wheelhouse" }
        if let addr, !addr.isEmpty { return addr }
        if let a = agent {
            if !a.pane.isEmpty { return a.rexSession.isEmpty ? a.pane : "\(a.rexSession)/\(a.pane)" }
            return "\(a.app.isEmpty ? "agent" : a.app) \(tail(key))"
        }
        return tail(key)
    }

    /// The addresses each node was called by, latest last: what to name panes the hub no longer sees.
    static func addressesOf<S: Sequence>(_ items: S) -> [String: String] where S.Element == TrafficItem {
        var m: [String: String] = [:]
        for it in items.sorted(by: { $0.created < $1.created }) {
            if it.from != you, it.from != hub, !it.fromAddr.hasPrefix("@") { m[it.from] = it.fromAddr }
            if let to = it.toAddr, it.to != you, it.to != hub, !to.hasPrefix("@") { m[it.to] = to }
        }
        return m
    }

    /// The app each node runs, as its messages said.
    static func appsOf<S: Sequence>(_ items: S) -> [String: String] where S.Element == TrafficItem {
        var m: [String: String] = [:]
        for it in items {
            if let a = it.fromApp { m[it.from] = a }
            if let a = it.toApp { m[it.to] = a }
        }
        return m
    }

    /// The graph's nodes: you always, everyone in what shows, and (with
    /// `quiet`) every live agent, sent anything or not.
    static func nodes(all: [TrafficItem], shown: [TrafficItem], agents: [Live], quiet: Bool) -> [TrafficNode] {
        let byBlock = Dictionary(agents.map { ($0.block, $0) }, uniquingKeysWith: { a, _ in a })
        let addrs = addressesOf(all)
        let apps = appsOf(all)
        var docketOf: [String: String] = [:]
        for it in all {
            guard let d = it.docket else { continue }
            docketOf[it.from] = d
            if docketOf[it.to] == nil { docketOf[it.to] = d }
        }
        var keys = [you]
        var seen: Set<String> = [you]
        for it in shown {
            if seen.insert(it.from).inserted { keys.append(it.from) }
            if seen.insert(it.to).inserted { keys.append(it.to) }
        }
        if quiet { for a in agents where !a.block.isEmpty && seen.insert(a.block).inserted { keys.append(a.block) } }
        return keys.map { key in
            let a = byBlock[key]
            let mine = key == you || key == hub
            let state = a?.j["state"].str
            // You and Wheelhouse are on every docket: none names you.
            let docket = mine ? nil : a?.docket ?? docketOf[key]
            let st = mine ? "" : (a == nil ? "pane closed" : state ?? "")
            let app = a.flatMap { $0.app.isEmpty ? nil : $0.app } ?? apps[key]
            return TrafficNode(
                key: key,
                name: nameOf(key, addr: addrs[key], agent: a),
                sub: [docket, st].compactMap { $0?.isEmpty == false ? $0 : nil }.joined(separator: " · "),
                app: app,
                state: mine ? "" : a == nil ? nil : (state ?? "idle"),
                note: a?.msg
            )
        }
    }

    /// Replay timing: gaps between sends squeezed `speed` times, each within [min, max] ms.
    static func replayGaps(_ items: [TrafficItem], speed: Double = 40, min lo: Double = 120, max hi: Double = 1400) -> [Double] {
        items.indices.map { i in i == 0 ? 0 : Swift.min(hi, Swift.max(lo, (items[i].created - items[i - 1].created) / speed)) }
    }
}
