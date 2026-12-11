import Foundation

/// Recap across Macs (src/fleet/recap.rs): each Mac's part of the totals,
/// the Macs whose part isn't in them and why, and what another Mac counted
/// but doesn't share. The same words as the hub's Markdown and the web app
/// (web/src/recapFleet.ts).
enum RecapFleet {
    /// One Mac's own part, as its row under the tiles says it.
    struct Row: Equatable {
        let node: String
        let name: String
        let me: Bool
        let tokens: String
        let cost: String
        let reviews: String
        let work: String
    }

    /// Each Mac's tokens and cost, when more than one Mac's part is in the recap.
    static func byMac(_ fleet: JSON, count: (Int) -> String) -> [Row] {
        let macs = fleet["macs"].array
        guard macs.count > 1 else { return [] }
        return macs.map { m in
            let reviews = m["reviews"].int ?? 0, finished = m["finished"].int ?? 0, turns = m["turns"].int ?? 0
            return Row(node: m["node"].str ?? "", name: m["name"].str ?? "", me: m["me"].bool,
                       tokens: "\(count(m["tokens"].int ?? 0)) tokens", cost: Cost.of(m),
                       reviews: "\(reviews) review\(reviews == 1 ? "" : "s")",
                       work: "\(finished) done · \(turns) turn\(turns == 1 ? "" : "s")")
        }
    }

    /// A time today as the clock shows it, else with its day.
    static func clock(_ ms: Double, now: Date = Date()) -> String {
        let t = Date(timeIntervalSince1970: ms / 1000)
        let time = t.formatted(date: .omitted, time: .shortened)
        return Calendar.current.isDate(t, inSameDayAs: now) ? time : "\(t.formatted(.dateTime.weekday(.abbreviated).month(.abbreviated).day())) \(time)"
    }

    /// Why a Mac's part isn't in the recap. A Mac asleep says since when, in
    /// this Mac's time; the rest as the hub says it.
    static func missingWords(_ m: JSON, at: (Double) -> String = { clock($0) }) -> String {
        if m["why"].str == "asleep", let heard = m["last_heard"].double, heard.isFinite {
            return "\(m["name"].str ?? "")'s part isn't included: asleep since \(at(heard))"
        }
        return m["words"].str ?? ""
    }

    /// The lines above the tiles: each Mac missing, then whose the totals
    /// are. None when every Mac's part is in.
    static func missingLines(_ fleet: JSON, at: (Double) -> String = { clock($0) }) -> [String] {
        var lines = fleet["missing"].array.map { missingWords($0, at: at) }
        if let only = fleet["only"].str { lines.append(only) }
        return lines
    }

    /// Under a list (`merged`, `open`, `closed`, `done`, `builds`,
    /// `decisions`): what each other Mac counted in it but doesn't share.
    static func moreLines(_ fleet: JSON, _ what: String) -> [String] {
        fleet["unnamed"].array.compactMap { u in
            let n = ["merged", "open", "closed"].contains(what) ? u["prs"][what].int ?? 0 : u[what].int ?? 0
            return n > 0 ? "… and \(n) more on \(u["name"].str ?? "another Mac"), not shared" : nil
        }
    }

    /// How many a list's "… and N more" lines add to it.
    static func moreCount(_ fleet: JSON, _ what: String) -> Int {
        fleet["unnamed"].array.reduce(0) { a, u in a + (["merged", "open", "closed"].contains(what) ? u["prs"][what].int ?? 0 : u[what].int ?? 0) }
    }
}
