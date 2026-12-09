import Foundation
import Testing
@testable import Wheelhouse

// Reading the hub's big answers again cheaply (JSON.swift, Models.swift):
// the same value as a whole parse, what changed named, the rest kept.

private func bytes(_ s: String) -> Data { Data(s.utf8) }

private func state(_ dockets: [String], extra: String = #""owner": "jo""#) -> Data {
    bytes(#"{"dockets": ["# + dockets.joined(separator: ", ") + #"], "#+extra+#", "messages": []}"#)
}

private func docket(_ id: String, _ title: String, entries: Int = 1) -> String {
    #"{"id": "\#(id)", "title": "\#(title)", "entries": \#(entries), "live": {"state": "working"}}"#
}

@Test func scanningSplitsAnObjectAsAParserWould() throws {
    let text = #" { "a" : [1, {"b": "}]\"x"}, "é"] , "k\"ey": null, "n": -1.5e3, "t": true, "s": "{" } "#
    let data = bytes(text)
    let parts = try #require(data.withUnsafeBytes { JSONScan.members(of: $0) })
    #expect(parts.map(\.0) == ["a", "k\"ey", "n", "t", "s"])
    let values = parts.map { String(decoding: data[$0.1], as: UTF8.self) }
    #expect(values == [#"[1, {"b": "}]\"x"}, "é"]"#, "null", "-1.5e3", "true", #""{""#])
    let list = try #require(data.withUnsafeBytes { JSONScan.elements(of: $0, in: parts[0].1) })
    #expect(list.map { String(decoding: data[$0], as: UTF8.self) } == ["1", #"{"b": "}]\"x"}"#, #""é""#])
    let (whole, _, _) = try #require(try JSON.parse(data, memo: [:], lists: ["a"]))
    #expect(whole == (try JSON.parse(data)))
}

@Test func whatScanningRefuses() {
    for bad in ["", "[1, 2]", #"{"a": 1"#, #"{"a": 1} x"#, #"{"a" 1}"#, #"{"a": "x}"#, #"{"a": 1,}"#, "{a: 1}"] {
        #expect(bytes(bad).withUnsafeBytes { JSONScan.members(of: $0) } == nil, "\(bad)")
    }
    #expect(bytes("{}").withUnsafeBytes { JSONScan.members(of: $0) }?.isEmpty == true)
    let d = bytes(#"{"a": [1, 2,], "b": []}"#)
    let parts = d.withUnsafeBytes { JSONScan.members(of: $0) } ?? []
    #expect(d.withUnsafeBytes { JSONScan.elements(of: $0, in: parts[0].1) } == nil)
    #expect(d.withUnsafeBytes { JSONScan.elements(of: $0, in: parts[1].1) }?.isEmpty == true)
}

@Test func aStateReadAgainKeepsWhatDidntChange() throws {
    let first = state([docket("D-1", "one"), docket("D-2", "two"), docket("D-3", "three")])
    let (s1, changed1, memo1) = try HubState.read(first, over: nil)
    #expect(changed1 == ["D-1", "D-2", "D-3"])
    #expect(s1 == HubState(try JSON.parse(first)))

    // D-2 changed, D-3 went, D-4 came; D-1 moved.
    let second = state([docket("D-2", "two", entries: 2), docket("D-1", "one"), docket("D-4", "four")])
    let (s2, changed2, memo2) = try HubState.read(second, over: s1, memo: memo1)
    #expect(changed2 == ["D-2", "D-3", "D-4"])
    #expect(s2 == HubState(try JSON.parse(second)), "the same as a whole parse")
    #expect(s2.dockets.map(\.id) == ["D-2", "D-1", "D-4"])
    #expect(s2.byId["D-2"]?.entries == 2)

    // The same again: nothing changed.
    let (s3, changed3, _) = try HubState.read(second, over: s2, memo: memo2)
    #expect(changed3.isEmpty)
    #expect(s3 == s2)

    // Something else changed, the dockets didn't.
    let fourth = state([docket("D-2", "two", entries: 2), docket("D-1", "one"), docket("D-4", "four")], extra: #""owner": "sam""#)
    let (s4, changed4, _) = try HubState.read(fourth, over: s3, memo: memo2)
    #expect(changed4.isEmpty)
    #expect(s4.owner == "sam")
}

@Test func aStateItCantSplitIsReadWhole() throws {
    let (s1, _, _) = try HubState.read(state([docket("D-1", "one"), docket("D-2", "two")]), over: nil)
    // Trailing bytes: not one object to split, so parsed whole (and refused, as before).
    #expect(throws: (any Error).self) { try HubState.read(bytes(#"{"dockets": []} x"#), over: s1) }
    // Pretty-printed, with odd spacing: still the same value.
    let pretty = bytes("{\n  \"dockets\" : [\n    {\"id\": \"D-1\", \"title\": \"one\"}\n  ]\n}\n")
    let (s2, changed, _) = try HubState.read(pretty, over: s1)
    #expect(changed == ["D-1", "D-2"])
    #expect(s2.dockets.map(\.title) == ["one"])
    // Not an object at all.
    let (s3, changed3, _) = try HubState.read(bytes("[]"), over: s2)
    #expect(s3.dockets.isEmpty)
    #expect(changed3 == ["D-1"])
}

@Test func aPageReadAgainKeepsItsEntries() throws {
    func page(_ n: Int) -> Data {
        let es = (1 ... n).map { #"{"seq": \#($0), "kind": "note", "body": "note \#($0)"}"# }
        return bytes(#"{"docket": {"id": "D-9", "entries": \#(n)}, "entries": ["# + es.joined(separator: ",") + #"], "verify": {"ok": true}}"#)
    }
    let (p1, memo) = try DocketPage.read(page(3), over: nil, memo: [:])
    let (p2, _) = try DocketPage.read(page(5), over: p1, memo: memo)
    #expect(p2 == DocketPage(try JSON.parse(page(5))))
    #expect(p2.entries.map(\.seq) == [1, 2, 3, 4, 5])
    #expect(p2.docket.entries == 5)
}

@Test @MainActor func eventsReachOnlyTheirDockets() {
    func ev(_ o: [String: Any]) -> JSON { JSON(any: o) }
    #expect(Store.reach(ev(["type": "docket", "docket": "D-1"])) == .dockets(["D-1"]))
    #expect(Store.reach(ev(["type": "turn", "docket": "D-2", "block": "b"])) == .dockets(["D-2"]))
    #expect(Store.reach(ev(["type": "needs", "docket": "D-3", "block": "b"])) == .dockets(["D-3"]))
    #expect(Store.reach(ev(["type": "build", "docket": "D-4"])) == .dockets(["D-4"]))
    #expect(Store.reach(ev(["type": "docket"])) == .everything, "names none it should")
    #expect(Store.reach(ev(["type": "review", "docket": "D-5"])) == .dockets(["D-5"]))
    #expect(Store.reach(ev(["type": "review", "key": "o/r#1"])) == .dockets([]))
    #expect(Store.reach(ev(["type": "live"])) == .dockets([]), "found by the state's diff")
    #expect(Store.reach(ev(["type": "live", "dockets": ["D-6", "D-7"]])) == .dockets(["D-6", "D-7"]))
    #expect(Store.reach(ev(["type": "message", "id": 4])) == .dockets([]))
    #expect(Store.reach(ev(["type": "notify", "docket": "D-8"])) == .dockets([]))
    #expect(Store.reach(ev(["type": "memory", "repo": "o/r"])) == .memory)
    for odd in [ev(["type": "open"]), ev([:]), .null, ev(["type": "team"]), ev(["type": "something-new"]), .string("x")] {
        #expect(Store.reach(odd) == .everything, "\(odd)")
    }
}

// `?after=N` (src/server.rs): only the entries past N, put on the end of
// the page held when it fits; else the page is read whole.

private func entries(_ r: ClosedRange<Int>) -> String {
    r.map { #"{"seq": \#($0), "kind": "note", "body": "note \#($0)"}"# }.joined(separator: ",")
}

private func pageBytes(_ r: ClosedRange<Int>?, head: Int, after: Int? = nil, title: String = "t") -> Data {
    let a = after.map { #", "after": \#($0)"# } ?? ""
    return bytes(#"{"docket": {"id": "D-9", "title": "\#(title)"}, "entries": [\#(r.map(entries) ?? "")], "head": \#(head)\#(a), "verify": {"ok": true}}"#)
}

@Test func entriesPastTheLastGoOnTheEnd() throws {
    let (held, memo) = try #require(try DocketPage.read(pageBytes(1 ... 3, head: 3), asked: nil, over: nil, memo: [:]))
    let (p, kept) = try #require(try DocketPage.read(pageBytes(4 ... 5, head: 5, after: 3, title: "u"), asked: 3, over: held, memo: memo))
    #expect(p.entries.map(\.seq) == [1, 2, 3, 4, 5])
    #expect(p.docket.title == "u", "the rest of the page is the answer's")
    #expect(!p.j["after"].exists)
    #expect(p == DocketPage(try JSON.parse(pageBytes(1 ... 5, head: 5, title: "u"))), "the same as the whole page")
    #expect(kept == memo, "the whole page's memo stays")
    // Nothing new: the page held, as it was.
    let (same, _) = try #require(try DocketPage.read(pageBytes(nil, head: 5, after: 5, title: "u"), asked: 5, over: p, memo: memo))
    #expect(same.entries.map(\.seq) == [1, 2, 3, 4, 5])
}

@Test func whatDoesntFitIsReadWhole() throws {
    let (held, memo) = try #require(try DocketPage.read(pageBytes(1 ... 3, head: 3), asked: nil, over: nil, memo: [:]))
    // An answer from another `after` than asked.
    #expect(try DocketPage.read(pageBytes(3 ... 5, head: 5, after: 2), asked: 3, over: held, memo: memo) == nil)
    // The page held doesn't end where it asked from.
    #expect(try DocketPage.read(pageBytes(5 ... 6, head: 6, after: 4), asked: 4, over: held, memo: memo) == nil)
    // The head is behind what's held.
    #expect(try DocketPage.read(pageBytes(nil, head: 2, after: 3), asked: 3, over: held, memo: memo) == nil)
    // Nothing held to put them on.
    #expect(try DocketPage.read(pageBytes(4 ... 5, head: 5, after: 3), asked: 3, over: nil, memo: memo) == nil)
    // Out of order.
    let jumbled = bytes(#"{"docket": {"id": "D-9"}, "entries": [{"seq": 5}, {"seq": 4}], "head": 5, "after": 3}"#)
    #expect(try DocketPage.read(jumbled, asked: 3, over: held, memo: memo) == nil)
}

@Test func aWholePageReplacesTheOneHeld() throws {
    let (held, memo) = try #require(try DocketPage.read(pageBytes(1 ... 3, head: 3), asked: nil, over: nil, memo: [:]))
    // A hub that doesn't know `after` (or N past its head) answers whole: it replaces what's held.
    let (p, _) = try #require(try DocketPage.read(pageBytes(1 ... 4, head: 4), asked: 3, over: held, memo: memo))
    #expect(p.entries.map(\.seq) == [1, 2, 3, 4])
    // A record that's shorter now: whole, so it's shorter here too.
    let (q, _) = try #require(try DocketPage.read(pageBytes(1 ... 2, head: 2), asked: 3, over: held, memo: memo))
    #expect(q.entries.map(\.seq) == [1, 2])
    // Asked whole: always the answer.
    let (r, _) = try #require(try DocketPage.read(pageBytes(1 ... 2, head: 2), asked: nil, over: held, memo: memo))
    #expect(r.entries.map(\.seq) == [1, 2])
}

@Test func aListReadTheSameKeepsItsElementsForTheNextAnswer() throws {
    let ds = [docket("D-1", "one"), docket("D-2", "two"), docket("D-3", "three")]
    let (s1, _, memo1) = try HubState.read(state(ds), over: nil)
    // Something else changes (the dockets list is the same, byte for byte)…
    let (s2, changed2, memo2) = try HubState.read(state(ds, extra: #""owner": "sam""#), over: s1, memo: memo1)
    #expect(changed2.isEmpty)
    // …then one docket does: only it is new, the rest still known.
    let third = state([docket("D-1", "one"), docket("D-2", "two", entries: 2), docket("D-3", "three")], extra: #""owner": "sam""#)
    let (s3, changed3, memo3) = try HubState.read(third, over: s2, memo: memo2)
    #expect(changed3 == ["D-2"])
    #expect(s3 == HubState(try JSON.parse(third)))
    // And the same answer again names nothing.
    let (_, changed4, _) = try HubState.read(third, over: s3, memo: memo3)
    #expect(changed4.isEmpty)
}

@Test func anOlderReadDoesntLandAfterANewer() {
    var order = Overtaking()
    let a = order.begin(), b = order.begin()
    var landed = [order.land(b), order.land(a)]
    #expect(landed == [true, false], "one that started before the one that landed doesn't")
    let c = order.begin()
    landed = [order.land(c), order.land(c)]
    #expect(landed == [true, false], "once")
    let d = order.begin(), e = order.begin()
    landed = [order.land(d), order.land(e)]
    #expect(landed == [true, true], "in order, both land")
}

@Test func aMemoryDocketsEventsAreMemorys() throws {
    let s = HubState(try JSON.parse(state([
        #"{"id": "D-1", "title": "Memory: captjt/wheelhouse", "protocol": "none"}"#,
        #"{"id": "D-2", "title": "Memory: but a build", "protocol": "build"}"#,
        #"{"id": "D-3", "title": "Fix the memory view", "protocol": "none"}"#,
    ])))
    #expect(Store.touchesMemory(["D-1"], s))
    #expect(Store.touchesMemory(["D-3", "D-1"], s))
    #expect(!Store.touchesMemory(["D-2", "D-3"], s))
    #expect(!Store.touchesMemory(["D-9"], s), "not known")
    #expect(!Store.touchesMemory(["D-1"], nil))
    #expect(!Store.touchesMemory([], s))
}

// ---- the state by what changed (src/listing.rs) ----

private func cursored(_ dockets: [String], cursor: String, extra: String = #""owner": "jo""#) -> Data {
    bytes(#"{"dockets": ["# + dockets.joined(separator: ", ") + #"], "#+extra+#", "messages": [], "cursor": "\#(cursor)"}"#)
}

@Test func aDeltaLaidOverTheStateIsTheWholeState() throws {
    let (s1, _, _) = try HubState.read(cursored([docket("D-3", "three"), docket("D-2", "two"), docket("D-1", "one")], cursor: "e.1"), over: nil)
    #expect(s1.cursor == "e.1")

    // Nothing changed.
    let (same, none) = try #require(try HubState.fold(bytes(#"{"dockets": [], "delta": true, "cursor": "e.1"}"#), over: s1))
    #expect(none.isEmpty)
    #expect(same == s1)

    // D-2 changed and the owner: those only; the rest kept as they were.
    let d = bytes(#"{"dockets": [\#(docket("D-2", "two", entries: 4))], "owner": "sam", "delta": true, "cursor": "e.2"}"#)
    let (s2, changed) = try #require(try HubState.fold(d, over: s1))
    #expect(changed == ["D-2"])
    let whole = cursored([docket("D-3", "three"), docket("D-2", "two", entries: 4), docket("D-1", "one")], cursor: "e.2", extra: #""owner": "sam""#)
    #expect(s2 == HubState(try JSON.parse(whole)), "the same as the whole state")
    #expect(s2.byId["D-2"]?.entries == 4)
    #expect(s2.j["messages"] == s1.j["messages"])

    // D-4 came, D-1 went: the hub's order.
    let moved = bytes(#"{"dockets": [\#(docket("D-4", "four"))], "ids": ["D-4", "D-3", "D-2"], "delta": true, "cursor": "e.3"}"#)
    let (s3, changed3) = try #require(try HubState.fold(moved, over: s2))
    #expect(changed3 == ["D-4", "D-1"])
    #expect(s3.dockets.map(\.id) == ["D-4", "D-3", "D-2"])
    #expect(s3.cursor == "e.3")
}

@Test func aWholeAnswerIsntFoldedAndAnUnplaceableOneIsRefused() throws {
    let (s1, _, _) = try HubState.read(cursored([docket("D-1", "one")], cursor: "e.1"), over: nil)
    // The whole state (the hub restarted): read, not folded.
    #expect(try HubState.fold(cursored([docket("D-1", "one")], cursor: "f.1"), over: s1) == nil)
    // A delta naming a docket the state doesn't hold.
    #expect(throws: HubState.Unplaceable.self) {
        try HubState.fold(bytes(#"{"dockets": [], "ids": ["D-9", "D-1"], "delta": true, "cursor": "e.2"}"#), over: s1)
    }
}

@Test func aWholeReadAfterDeltasNamesEveryRowThatMoved() throws {
    // A whole read (its memo), a delta that changes D-1, then a whole read
    // (the hub restarted) where D-1 is back to what the first read had:
    // D-1 changed from what's held, so it's named.
    let first = cursored([docket("D-1", "one"), docket("D-2", "two")], cursor: "e.1")
    let (s1, _, m1) = try HubState.answer(first, since: nil, over: nil, memo: [:])
    let d = bytes(#"{"dockets": [\#(docket("D-1", "uno"))], "delta": true, "cursor": "e.2"}"#)
    let (s2, c2, m2) = try HubState.answer(d, since: "e.1", over: s1, memo: m1)
    #expect(c2 == ["D-1"])
    #expect(s2.dockets.first { $0.id == "D-1" }?.title == "uno")
    let (s3, c3, _) = try HubState.answer(cursored([docket("D-1", "one"), docket("D-2", "two")], cursor: "f.1"), since: "e.2", over: s2, memo: m2)
    #expect(c3.contains("D-1"))
    #expect(s3.dockets.first { $0.id == "D-1" }?.title == "one")
}
