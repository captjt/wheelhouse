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

// Another Mac's items (fleet_items, presence in /api/state): its node by
// prefix, asleep said plainly, nothing to press while it is, and the Inbox
// lists them with their node. This hub numbers D- (the default prefix).
@Test func anotherMacsItemsCarryTheirNodeAndWaitWhileItsAsleep() throws {
    let presence = JSON(any: [["node": "studio", "prefix": "S", "awake": false]])
    #expect(Fleet.node(of: "S-3", presence: presence) == "studio")
    #expect(Fleet.node(of: "D-3", presence: presence) == nil)
    #expect(Fleet.node(of: "ACME-3", presence: presence) == nil)
    #expect(Fleet.node(of: "Q-3", presence: presence) == nil)
    #expect(Fleet.asleepBadge("studio") == "studio asleep")
    #expect(Fleet.waitingOn("mbp") == "waiting on mbp (asleep)")

    let entry = "sha256:" + String(repeating: "ab", count: 32)
    let state = HubState(try JSON.parse(Data("""
    {"dockets": [{"id": "S-1", "title": "Release", "status": "in_progress",
                  "live": {"block": "b1", "runtime": "rex", "state": "blocked", "msg": "Run it?", "answerable": true, "stale": true, "away": true, "host": "studio"}}],
     "messages": [], "presence": [{"node": "studio", "prefix": "S", "awake": false}],
     "fleet_items": {"messages": [{"node": "studio", "entry": "\(entry)", "docket": "S-1", "from": "studio/agent", "from_app": "claude-code", "body": "Merge?", "options": ["Yes", "Wait"], "away": true},
                                  {"node": "studio", "entry": "", "docket": "S-1", "body": "no entry: dropped"}],
                     "reviews": [{"node": "studio", "docket": "S-2", "key": "o/r#1", "title": "A PR", "attention": {"kind": "ready", "round": 2, "text": "ready to post"}}]}}
    """.utf8)))
    let live = try #require(state.dockets.first?.live)
    #expect(live.away && live.stale && live.host == "studio")
    #expect(live.staleBadge == "studio asleep")
    #expect(state.staleReason(for: live) == "waiting on studio (asleep): answer it once it's back")
    #expect(state.staleAnswerReason(for: live) == "waiting on studio (asleep): you can answer once it's back.")
    #expect(!state.paneActions(for: live).canApprove)

    let inbox = Store.inbox(state)
    let fm = try #require(inbox.first { $0.fleetMsg != nil })
    #expect(fm.id == "fm:studio:\(entry)" && fm.kind == .message && fm.node == "studio" && fm.away)
    #expect(fm.title == "Release" && fm.line == "Claude Code on studio: Merge?")
    #expect(inbox.filter { $0.fleetMsg != nil }.count == 1, "a message with no entry can't be answered: not listed")
    let fr = try #require(inbox.first { $0.fleetReview != nil })
    #expect(fr.kind == .review && fr.node == "studio" && fr.line == "Ready to post (round 2): ready to post · answer on studio")
    let ask = try #require(inbox.first { $0.kind == .blocked })
    #expect(ask.node == "studio" && ask.away)
}

@Test func aPermissionPromptWithNoWordsSaysSoPlainly() {
    let ask = { (extra: [String: Any]) in Live(j: JSON(any: ["block": "b", "state": "blocked", "kind": "permission", "app": "claude-code"].merging(extra) { $1 })) }
    #expect(ask(["host": "studio"]).wordlessAsk() == "studio's agent asks permission; it didn't say for what")
    #expect(ask(["msg": "  "]).wordlessAsk() == "Claude Code asks permission; it didn't say for what")
    #expect(ask(["msg": "Bash: ls"]).wordlessAsk() == nil)
    #expect(ask(["kind": "question"]).wordlessAsk() == nil)
}
