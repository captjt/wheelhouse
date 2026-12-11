import Foundation
import Testing
@testable import Wheelhouse

// Recap across Macs, as the app says it: each Mac's part, a Mac that's
// missing, and what another Mac counted but doesn't share. The same words
// as the hub's Markdown and the web app (web/src/recapFleet.ts).

private func json(_ s: String) throws -> JSON { try JSON.parse(Data(s.utf8)) }
private func count(_ n: Int) -> String { n >= 1_000_000_000 ? String(format: "%.1fB", Double(n) / 1e9) : n >= 1_000_000 ? "\(n / 1_000_000)M" : "\(n)" }
private func at(_ ms: Double) -> String {
    let f = DateFormatter()
    f.timeZone = TimeZone(identifier: "UTC")
    f.dateFormat = "HH:mm"
    return f.string(from: Date(timeIntervalSince1970: ms / 1000))
}

private let two = #"""
{"macs": [
  {"node": "mbp", "name": "MacBook Pro", "me": true, "tokens": 10100000000, "cost": 4293.12, "unpriced": 0, "reviews": 144, "started": 220, "finished": 76, "turns": 900},
  {"node": "studio", "name": "Mac Studio", "me": false, "tokens": 169000000, "cost": 69, "unpriced": 0, "reviews": 0, "started": 36, "finished": 9, "turns": 1}],
 "missing": [], "unnamed": [], "only": null}
"""#

@Test func eachMacsTokensAndCostWhenMoreThanOneIsIn() throws {
    let rows = RecapFleet.byMac(try json(two), count: count)
    #expect(rows == [
        .init(node: "mbp", name: "MacBook Pro", me: true, tokens: "10.1B tokens", cost: "$4,293", reviews: "144 reviews", work: "76 done · 900 turns"),
        .init(node: "studio", name: "Mac Studio", me: false, tokens: "169M tokens", cost: "$69.00", reviews: "0 reviews", work: "9 done · 1 turn"),
    ])
    let one = try json(#"{"macs": [{"node": "mbp", "name": "MacBook Pro", "me": true, "tokens": 5, "cost": 1}], "missing": [], "unnamed": []}"#)
    #expect(RecapFleet.byMac(one, count: count).isEmpty, "one Mac: nothing to break down")
    #expect(RecapFleet.byMac(try json("{}")["fleet"], count: count).isEmpty, "a hub not in a fleet")
    let unpriced = try json(#"{"macs": [{"node": "a", "name": "A", "tokens": 10, "cost": 0, "unpriced": 10}, {"node": "b", "name": "B", "tokens": 1, "cost": 1}]}"#)
    #expect(RecapFleet.byMac(unpriced, count: count)[0].cost == "unpriced", "never $0 for tokens with no price")
}

@Test func aMacMissingIsNamedAndTheTotalsSayWhose() throws {
    let heard = Date(timeIntervalSince1970: 0).addingTimeInterval(9 * 3600 + 12 * 60).timeIntervalSince1970 * 1000
    let f = try json("""
    {"macs": [{"node": "mbp", "name": "MacBook Pro", "me": true, "tokens": 1, "cost": 0}],
     "missing": [{"node": "studio", "name": "Mac Studio", "why": "asleep", "last_heard": \(Int(heard)), "words": "Mac Studio's part isn't included: asleep, or off the network (last heard 4 min ago)"}],
     "unnamed": [], "only": "These totals are MacBook Pro's only."}
    """)
    #expect(RecapFleet.missingLines(f, at: at) == ["Mac Studio's part isn't included: asleep since 09:12", "These totals are MacBook Pro's only."])
    let never = try json(#"{"node": "studio", "name": "Mac Studio", "why": "asleep", "last_heard": null, "words": "Mac Studio's part isn't included: asleep, or off the network"}"#)
    #expect(RecapFleet.missingWords(never, at: at) == "Mac Studio's part isn't included: asleep, or off the network", "never heard: the hub's words")
    let older = try json(#"{"node": "studio", "name": "Mac Studio", "why": "older", "words": "Mac Studio's part isn't included: it runs an older Wheelhouse; update it to include its part"}"#)
    #expect(RecapFleet.missingWords(older, at: at) == "Mac Studio's part isn't included: it runs an older Wheelhouse; update it to include its part")
    #expect(RecapFleet.missingLines(try json(two), at: at).isEmpty, "every Mac's part in: nothing to say")
    #expect(RecapFleet.missingLines(try json("{}")["fleet"], at: at).isEmpty)
}

@Test func whatAnotherMacDoesntShareUnderEachList() throws {
    let f = try json(#"{"unnamed": [{"node": "studio", "name": "Mac Studio", "prs": {"merged": 12, "open": 0, "closed": 1, "all": 13}, "done": 2, "builds": 0, "decisions": 1}]}"#)
    #expect(RecapFleet.moreLines(f, "merged") == ["… and 12 more on Mac Studio, not shared"])
    #expect(RecapFleet.moreLines(f, "open").isEmpty)
    #expect(RecapFleet.moreLines(f, "closed") == ["… and 1 more on Mac Studio, not shared"])
    #expect(RecapFleet.moreLines(f, "done") == ["… and 2 more on Mac Studio, not shared"])
    #expect(RecapFleet.moreLines(f, "builds").isEmpty)
    #expect(RecapFleet.moreLines(f, "decisions") == ["… and 1 more on Mac Studio, not shared"])
    #expect(RecapFleet.moreCount(f, "merged") == 12)
    #expect(RecapFleet.moreCount(f, "done") == 2)
    #expect(RecapFleet.moreCount(try json("{}"), "done") == 0)
}
