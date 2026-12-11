import Foundation

/// Docket ids and this hub's fleet identity (src/fleet.rs, docs/fleet.md).
///
/// An id's shape says whose it is: `X-n`, one capital letter, is a fleet
/// node's docket (`D-12` the MacBook Pro's, `S-3` the Studio's); `ACME-n`,
/// 2 to 10 capitals and digits, is a Teams workspace's shared docket. A hub
/// numbers its own under its prefix, which `/api/state` says (`fleet`).
enum Fleet {
    /// The prefix this hub numbers its own dockets under, set as state
    /// arrives. An older hub says nothing: `D`.
    nonisolated(unsafe) static var prefix = "D"

    /// Keep the hub's prefix from `/api/state`'s `fleet`. Anything but one
    /// capital letter is ignored.
    static func set(_ j: JSON) {
        if let p = prefix(of: j) { prefix = p }
        if let n = names(of: j) { names = n }
    }

    /// Each Mac's name to show, as the hub has it (`fleet.names`): "on
    /// MacBook Pro's pen". An older hub says none: they stay as they were.
    nonisolated(unsafe) static var names: [String: String] = [:]

    /// The names `fleet` says: strings only, one line, at most 40 characters.
    static func names(of j: JSON) -> [String: String]? {
        guard let o = j["names"].object else { return nil }
        var out: [String: String] = [:]
        for (node, v) in o {
            if case let .string(name) = v, !name.isEmpty, name.count <= 40, !name.unicodeScalars.contains(where: { $0.properties.generalCategory == .control }) {
                out[node] = name
            }
        }
        return out
    }

    /// The prefix `fleet` says, when it's one a hub can have.
    static func prefix(of j: JSON) -> String? {
        j["prefix"].str.flatMap { isPrefix($0) ? $0 : nil }
    }

    static func isPrefix(_ p: String) -> Bool {
        // F is the fleet log's (`F-0`), never a hub's own.
        p.unicodeScalars.count == 1 && p.unicodeScalars.allSatisfy { ("A"..."Z").contains($0) } && p != "F"
    }

    /// A docket id in its one spelling: `PREFIX-n`, the prefix a capital
    /// then up to nine capitals and digits, `n` with no leading zero and at
    /// most nine digits (0 only for a log, `ACME-0`).
    static func parse(_ id: String) -> (prefix: String, n: Int)? {
        let parts = id.split(separator: "-", maxSplits: 1, omittingEmptySubsequences: false)
        guard parts.count == 2 else { return nil }
        let (p, n) = (parts[0].unicodeScalars, parts[1].unicodeScalars)
        let upper: (Unicode.Scalar) -> Bool = { ("A"..."Z").contains($0) }
        let digit: (Unicode.Scalar) -> Bool = { ("0"..."9").contains($0) }
        guard let first = p.first, upper(first), p.count <= 10, p.allSatisfy({ upper($0) || digit($0) }) else { return nil }
        guard !n.isEmpty, n.count <= 9, n.allSatisfy(digit), n.count == 1 || n.first != "0", let num = Int(String(n)) else { return nil }
        return (String(p), num)
    }

    /// Any fleet node's docket (`D-12`, `S-3`): never a Teams shared docket or a log.
    static func isFleet(_ id: String) -> Bool {
        guard let d = parse(id) else { return false }
        return d.prefix.count == 1 && d.n >= 1
    }

    /// The Mac a docket is on, when it's another Mac's: by its prefix, from
    /// `presence` in /api/state. Nil for this hub's own and a team's.
    static func node(of id: String, presence: JSON) -> String? {
        guard let d = parse(id), d.prefix.count == 1, d.prefix != prefix else { return nil }
        return presence.array.first { $0["prefix"].str == d.prefix }?["node"].text
    }

    /// "Mac Studio asleep": the badge on an item on a Mac that isn't heard
    /// from, by its name (its node id when the hub has none).
    static func asleepBadge(_ node: String?) -> String { "\(node.map(macName) ?? "Other Mac") asleep" }
    /// "waiting on Mac Studio (asleep)".
    static func waitingOn(_ node: String?) -> String { "waiting on \(node.map(macName) ?? "the other Mac") (asleep)" }

    /// What a message to an agent in `state` does on a docket whose pen is
    /// `penAway` (nil: this Mac's): sent, queued for the turn's end, or, to
    /// an agent at work on another Mac, it waits: that Mac's hub takes one
    /// from here only between turns, never queued (Send now still steers).
    enum Compose: Equatable { case send, queue, wait }
    static func compose(_ state: LiveState?, penAway: String?) -> Compose {
        guard state == .working || state == .starting || state == .blocked else { return .send }
        return penAway == nil ? .queue : .wait
    }
    /// The box's hint while it waits.
    static func waitsWords(_ app: String, on node: String) -> String { "\(app) is busy on \(macName(node)): message it when its turn ends" }

    /// What an agent did when it came off a docket: "left", with the reason
    /// when it gave one (`wh leave --reason`). With none, the hub writes "left".
    static func leftWords(_ reason: String?) -> String {
        let r = reason?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return r.isEmpty || r == "left" ? "left" : "left: \(r)"
    }

    /// One of this hub's own dockets: a fleet docket under its prefix.
    static func isOwn(_ id: String, prefix: String = Fleet.prefix) -> Bool {
        guard let d = parse(id) else { return false }
        return d.prefix.count == 1 && d.prefix == prefix && d.n >= 1
    }
}
