import Foundation
import Testing
@testable import Wheelhouse

// Docket ids and this hub's own (Fleet.swift, as src/fleet.rs and
// web/test/fleet.test.mts). The tests never set Fleet.prefix: they run
// side by side, and other tests read it.

@Test func docketIdsParseInTheirOneSpelling() {
    #expect(Fleet.parse("D-12")! == ("D", 12))
    #expect(Fleet.parse("ACME-0")! == ("ACME", 0))
    for bad in ["", "D", "D-", "d-12", "D-012", "D-1 ", " D-1", "D-1000000000", "D12", "D-1-2", "ABCDEFGHIJK-1", "../D-1", "Ｄ-1", "D-١"] {
        #expect(Fleet.parse(bad) == nil, "\(bad)")
    }
    #expect(Fleet.isFleet("D-1") && Fleet.isFleet("S-3") && !Fleet.isFleet("ACME-3") && !Fleet.isFleet("D-0") && !Fleet.isFleet("F-0"))
}

@Test func aHubsOwnAreItsPrefixsAlone() {
    #expect(Fleet.isOwn("S-3", prefix: "S") && !Fleet.isOwn("D-3", prefix: "S") && !Fleet.isOwn("SAM-3", prefix: "S") && !Fleet.isOwn("s-3", prefix: "S"))
    let letters = "ABCDEFGHIJKLMNOPQRSTUVWXYZ".map(String.init)
    for p in letters {
        for n in [1, 9, 10, 595, 999_999_999] {
            let id = "\(p)-\(n)"
            #expect(Fleet.isOwn(id, prefix: p), "\(id)")
            #expect(letters.filter { $0 != p }.allSatisfy { !Fleet.isOwn(id, prefix: $0) }, "\(id)")
        }
    }
    #expect(Fleet.prefix(of: JSON(any: ["node": "studio", "prefix": "S"])) == "S")
    for odd: Any in ["ACME", "s", "", "D-", 3, NSNull()] {
        #expect(Fleet.prefix(of: JSON(any: ["prefix": odd])) == nil)
    }
    #expect(Fleet.prefix(of: JSON(any: [String: Any]())) == nil, "an older hub says nothing")
}

@Test func onAFleetDocketTheWriterIsAMacNeverATeammate() {
    let e = { (type: String, id: String) in Entry(j: JSON(any: ["seq": 1, "kind": "note", "actor": ["type": type, "id": id]])) }
    #expect(e("agent", "claude-code@studio").mate(on: "S-3") == nil)
    #expect(e("hub", "hub@mbp").mate(on: "D-12") == nil)
    #expect(e("agent", "codex@sam").mate(on: "ACME-3") == "sam")
}

@Test func theFleetLogsPrefixIsNoHubs() {
    #expect(Fleet.isPrefix("D") && Fleet.isPrefix("S") && !Fleet.isPrefix("F") && !Fleet.isPrefix("ACME"))
}

