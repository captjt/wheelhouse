import Foundation
import Testing
@testable import Wheelhouse

// Traffic: folding the hub's answers, windows, edges, waiting counts, timing,
// names; the same cases as the web app's (web/test/traffic.test.mts).

private let t0 = 1_796_662_800_000.0 // 2026-12-07T17:00:00.000Z

private func iso(_ ms: Double) -> String {
    let f = ISO8601DateFormatter()
    f.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
    return f.string(from: Date(timeIntervalSince1970: ms / 1000))
}

private func m(_ id: Int, _ over: [String: Any] = [:]) -> [String: Any] {
    var o: [String: Any] = [
        "id": id, "docket": "D-1", "from": "s/lead", "from_block": "block:lead", "to": "s/worker", "to_block": "block:worker",
        "excerpt": "message \(id)", "size": 9, "status": "queued",
        "created_at": iso(t0 + Double(id) * 1000), "updated_at": iso(t0 + Double(id) * 1000),
    ]
    for (k, v) in over { o[k] = v }
    return o
}

private func p(_ id: Int, _ over: [String: Any] = [:]) -> [String: Any] {
    var o: [String: Any] = ["id": id, "docket": "D-1", "to_block": "block:worker", "excerpt": "run it", "size": 6, "status": "queued", "created_at": iso(t0 + Double(id) * 1000)]
    for (k, v) in over { o[k] = v }
    return o
}

private func json(_ v: Any) -> JSON {
    try! JSON.parse(JSONSerialization.data(withJSONObject: v))
}

private func answer(_ messages: [[String: Any]], _ prompts: [[String: Any]] = [], more: Bool = false) -> TrafficData.Answer {
    TrafficData.Answer(json(["now": iso(t0), "since": iso(t0 - 3_600_000), "cursor": iso(t0), "whole": false, "more": more, "messages": messages, "prompts": prompts]))
}

private func item(_ o: [String: Any]) -> TrafficItem { TrafficData.fromMessage(json(o))! }

private func live(_ o: [String: Any]) -> Live { Live(j: json(o)) }

@Test func trafficNodeKeys() {
    #expect(TrafficData.keyOf("s/lead", "block:lead") == "block:lead")
    #expect(TrafficData.keyOf("me", nil) == "me")
    #expect(TrafficData.keyOf("wheelhouse", nil) == "wheelhouse")
    #expect(TrafficData.keyOf("@D-12", nil) == "@D-12")
    #expect(TrafficData.keyOf("", nil) == "?")
}

@Test func trafficWholeReadArrivesNothing() {
    var held: [String: TrafficItem] = [:]
    let first = TrafficData.fold(&held, answer([m(1), m(2, ["status": "delivered"])], [p(1)]), first: true)
    #expect(first.arrived.isEmpty)
    #expect(first.changed)
    #expect(held.count == 3)

    let next = TrafficData.fold(&held, answer([m(1, ["status": "delivered", "updated_at": iso(t0 + 5000)]), m(3)], [p(1)]), first: false)
    #expect(next.arrived.map(\.uid) == ["m3"])
    #expect(next.moved.map { [$0.item.uid, $0.was, $0.item.status] } == [["m1", "queued", "delivered"]])
}

@Test func trafficUnchangedRowChangesNothing() {
    var held: [String: TrafficItem] = [:]
    _ = TrafficData.fold(&held, answer([m(1)]), first: true)
    let again = TrafficData.fold(&held, answer([m(1)]), first: false)
    #expect(!again.changed)
    #expect(again.arrived.isEmpty && again.moved.isEmpty)
}

@Test func trafficPromptsComeWhole() {
    // A waiting one missing from an answer was taken back; a done one just left the window.
    var held: [String: TrafficItem] = [:]
    _ = TrafficData.fold(&held, answer([], [p(1), p(2, ["status": "sent", "sent_at": iso(t0 + 3000)])]), first: true)
    let r = TrafficData.fold(&held, answer([], []), first: false)
    #expect(r.moved.map { [$0.item.uid, $0.was, $0.item.status] } == [["p1", "queued", "cancelled"]])
    #expect(TrafficData.phaseOf(held["p1"]!.status) == .failed)
    #expect(held["p2"] == nil)
    // Sent since the cursor, though older than the window: it comes, and moves.
    var again: [String: TrafficItem] = ["p3": TrafficData.fromPrompt(json(p(3)))!]
    let s = TrafficData.fold(&again, answer([], [p(3, ["status": "sent", "sent_at": iso(t0 + 9000)])]), first: false)
    #expect(s.moved.map(\.item.status) == ["sent"])
}

@Test func trafficPruneKeepsWhatsInFlight() {
    // Prune forgets what's done and out of the window, never what's in flight.
    var held: [String: TrafficItem] = [:]
    _ = TrafficData.fold(&held, answer([m(1, ["status": "delivered"]), m(2), m(50, ["status": "delivered"])]), first: true)
    #expect(TrafficData.prune(&held, now: t0 + 60000, windowMs: 30000) == 1)
    #expect(held.keys.sorted() == ["m2", "m50"])
}

@Test func trafficMoreSaysReadOn() {
    #expect(answer([], more: true).more)
    #expect(!answer([]).more)
}

@Test func trafficRowsWithoutIdsAreSkipped() {
    let a = answer([["from": "x", "to": "y", "status": "queued"]], [["id": 4, "status": "queued"]])
    #expect(a.items.isEmpty)
    #expect(a.cursor == iso(t0))
}

@Test func trafficPhases() {
    #expect(["queued", "open", "waiting", "sending"].map(TrafficData.phaseOf) == Array(repeating: .flight, count: 4))
    #expect(["delivered", "read", "answered", "done", "sent"].map(TrafficData.phaseOf) == Array(repeating: .landed, count: 5))
    #expect(["failed", "dropped", "cancelled"].map(TrafficData.phaseOf) == Array(repeating: .failed, count: 3))
    #expect(TrafficData.phaseOf("remote") == .elsewhere)
}

@Test func trafficWindowShowsSentAndInFlight() {
    let now = t0 + 7_200_000
    let old = item(m(1, ["status": "delivered"]))
    let oldWaiting = item(m(2))
    let fresh = item(m(3, ["created_at": iso(now - 1000), "status": "delivered"]))
    #expect(!TrafficData.shows(old, now: now, windowMs: 3_600_000, prompts: true))
    #expect(TrafficData.shows(oldWaiting, now: now, windowMs: 3_600_000, prompts: true))
    #expect(TrafficData.shows(fresh, now: now, windowMs: 3_600_000, prompts: true))
    var held: [String: TrafficItem] = [:]
    _ = TrafficData.fold(&held, answer([], [p(9, ["created_at": iso(now)])]), first: true)
    let prompt = held["p9"]!
    #expect(prompt.from == TrafficData.you && prompt.to == "block:worker")
    #expect(TrafficData.shows(prompt, now: now, windowMs: 3_600_000, prompts: true))
    #expect(!TrafficData.shows(prompt, now: now, windowMs: 3_600_000, prompts: false))
}

@Test func trafficEdgesAndWaiting() {
    let items = [
        m(1),
        m(2, ["from": "s/worker", "from_block": "block:worker", "to": "s/lead", "to_block": "block:lead", "status": "delivered"]),
        m(3, ["to": "me", "to_block": NSNull(), "status": "open"]),
    ].map(item)
    let edges = TrafficData.edgesOf(items)
    #expect(edges.first { $0.key == "block:lead|block:worker" }?.n == 2)
    #expect(edges.count == 2)
    let w = TrafficData.waitingBy(items)
    #expect(w["block:worker"] == 1)
    #expect(w["me"] == 1)
    #expect(w["block:lead"] == nil)
}

@Test func trafficMedianDelivery() {
    func d(_ id: Int, _ took: Double) -> TrafficItem { item(m(id, ["status": "delivered", "updated_at": iso(t0 + Double(id) * 1000 + took)])) }
    #expect(TrafficData.medianDelivery([d(1, 100), d(2, 300), d(3, 2000)]) == 300)
    #expect(TrafficData.medianDelivery([d(1, 100), d(2, 300)]) == 200)
    #expect(TrafficData.medianDelivery([item(m(4))]) == nil)
}

@Test func trafficSpansAndTiming() {
    let spans: [Double] = [340, 2100, 240_000, 5_400_000, .nan]
    #expect(spans.map(TrafficData.span) == ["340 ms", "2.1 s", "4 min", "1.5 h", ""])
    let waiting = item(m(1))
    #expect(TrafficData.timing(waiting, now: waiting.created + 90000) == "waiting 2 min")
    let done = item(m(2, ["status": "delivered", "updated_at": iso(t0 + 2000 + 900)]))
    #expect(TrafficData.timing(done, now: t0) == "in after 900 ms")
    #expect(TrafficData.timing(item(m(3, ["status": "failed"])), now: t0) == "")
}

@Test func trafficNames() {
    let items = [m(1), m(2, ["to": "s/worker-renamed", "updated_at": iso(t0 + 9000), "created_at": iso(t0 + 9000)])].map(item)
    let addrs = TrafficData.addressesOf(items)
    #expect(addrs["block:worker"] == "s/worker-renamed")
    #expect(TrafficData.nameOf("block:worker", addr: addrs["block:worker"], agent: nil) == "s/worker-renamed")
    #expect(TrafficData.nameOf("block:x", addr: nil, agent: live(["block": "block:x", "rex_session": "guardian", "pane": "lead"])) == "guardian/lead")
    #expect(TrafficData.nameOf("herdr:t2n", addr: nil, agent: live(["block": "herdr:t2n", "pane": "audit-lead"])) == "audit-lead")
    #expect(TrafficData.nameOf("block:01a2516b-89f2", addr: nil, agent: nil) == "01a2516b")
    #expect(TrafficData.nameOf("me", addr: nil, agent: nil) == "You")
    // @D-12 rows (only teammates' agents) never name a pane.
    #expect(TrafficData.addressesOf([item(m(5, ["to": "@D-1", "to_block": NSNull()]))])["@D-1"] == nil)
}

@Test func trafficAppsFromRows() {
    let apps = TrafficData.appsOf([item(m(1, ["from_app": "claude-code", "to_app": "codex"]))])
    #expect(apps["block:lead"] == "claude-code")
    #expect(apps["block:worker"] == "codex")
    // The names people see read as the same ids.
    let named = TrafficData.appsOf([item(m(2, ["from_app": "Claude Code", "to_app": "Antigravity"]))])
    #expect(named["block:lead"] == "claude-code")
    #expect(named["block:worker"] == "agy")
    #expect(TrafficData.appId(" ") == nil)
}

@Test func trafficReplayGaps() {
    #expect(TrafficData.replayGaps([m(1), m(2), m(400)].map(item), speed: 40, min: 120, max: 1400) == [0, 120, 1400])
}

@Test func trafficGraphNodes() {
    let items = [m(1, ["status": "delivered"]), m(2, ["from": "wheelhouse", "from_block": NSNull(), "to": "s/gone", "to_block": "block:gone"])].map(item)
    let agents = [
        live(["block": "block:lead", "app": "claude-code", "state": "working", "docket": "D-1", "msg": "reading"]),
        live(["block": "block:worker", "app": "codex", "state": "idle"]),
        live(["block": "block:quiet", "app": "pi", "state": "idle", "pane": "quiet"]),
    ]
    let nodes = TrafficData.nodes(all: items, shown: items, agents: agents, quiet: false)
    #expect(nodes.map(\.key) == ["me", "block:lead", "block:worker", "wheelhouse", "block:gone"])
    let byKey = Dictionary(uniqueKeysWithValues: nodes.map { ($0.key, $0) })
    #expect(byKey["me"]?.state == "")
    #expect(byKey["wheelhouse"]?.state == "")
    // You and Wheelhouse are on every docket: no line names one.
    #expect(byKey["me"]?.sub == "")
    #expect(byKey["wheelhouse"]?.sub == "")
    #expect(byKey["block:lead"]?.state == "working")
    #expect(byKey["block:lead"]?.sub == "D-1 · working")
    #expect(byKey["block:lead"]?.note == "reading")
    // Its pane is gone: no state, and it says so.
    #expect(byKey["block:gone"]?.state == nil)
    #expect(byKey["block:gone"]?.sub == "D-1 · pane closed")
    #expect(byKey["block:gone"]?.name == "s/gone")
    // Quiet agents: every live agent, sent anything or not.
    let all = TrafficData.nodes(all: items, shown: items, agents: agents, quiet: true)
    #expect(all.last?.key == "block:quiet")
    #expect(all.last?.name == "quiet")
    #expect(all.last?.app == "pi")
}

@Test func trafficLabelsKeepTheirEnd() {
    #expect(TrafficSim.label("short") == "short")
    let long = String(repeating: "a", count: 40) + "-tail"
    let cut = TrafficSim.label(long)
    #expect(cut.count == 30)
    #expect(cut.hasPrefix("…") && cut.hasSuffix("-tail"))
    #expect(TrafficSim.appTag("claude") == "claude-code")
    #expect(TrafficSim.appTag("antigravity") == "agy")
    #expect(TrafficSim.appTag(nil) == "other")
}

@Test func trafficEventsThatMoveIt() {
    for t in ["message", "live", "docket", "turn", "needs", "notify"] {
        #expect(Store.movesTraffic(json(["type": t])))
    }
    for t in ["memory", "settings", "review", "open"] {
        #expect(!Store.movesTraffic(json(["type": t])))
    }
}

@Test func trafficIsGoOnly() {
    // A tenth ⌘ number would be "⌘10": Traffic is G then F, and in the sidebar after Agents.
    #expect(Place.order.count <= 9)
    #expect(Place.forGoKey("f") == .traffic)
    #expect(Keymap.goMap["f"] == .traffic)
    #expect(!Place.order.contains { $0.0 == .traffic })
    let order = DesktopUiPrefs.defaultSidebarOrder
    #expect(order.firstIndex(of: "traffic") == order.firstIndex(of: "agents").map { $0 + 1 })
}

@MainActor @Test func trafficGraphDots() {
    let sim = TrafficSim()
    let failed = item(m(1, ["status": "failed"]))
    // Settled when read: it lands, or fails red, a moment after arriving.
    sim.send(failed, settleIn: 250, fail: true)
    #expect(sim.packets.last?.final == .fail)
    sim.send(item(m(2, ["status": "remote"])), settleIn: 250)
    #expect(sim.packets.last?.final == .land)
    // Parked once, however often asked; dropped with no ring.
    let waiting = item(m(3))
    sim.park(waiting)
    sim.park(waiting)
    #expect(sim.packets.filter { $0.uid == "m3" }.count == 1)
    sim.drop("m3")
    #expect(!sim.packets.contains { $0.uid == "m3" })
    // Past the cap, settled ones go before those still on their way.
    sim.clearPackets()
    sim.park(waiting)
    for i in 0 ..< TrafficSim.most { sim.send(item(m(100 + i)), settleIn: 250) }
    #expect(sim.packets.count == TrafficSim.most)
    #expect(sim.packets.first?.uid == "m3")
}

@MainActor @Test func trafficGraphRetiresSettledDotsOfGoneNodes() {
    let sim = TrafficSim()
    // Neither end is in the graph, and it settled long ago: it goes.
    sim.send(item(m(1, ["status": "delivered"])), settleIn: 0, delay: -5000)
    // One still waiting stays, for when its node comes back.
    sim.park(item(m(2)))
    sim.frame(CGSize(width: 800, height: 500), now: TrafficSim.now())
    #expect(sim.packets.map(\.uid) == ["m2"])
}

@MainActor @Test func trafficGraphForgetsNodesGoneTenMinutes() {
    let sim = TrafficSim()
    let a = TrafficNode(key: "block:a", name: "a", sub: "", app: nil, state: "idle", note: nil)
    let b = TrafficNode(key: "block:b", name: "b", sub: "", app: nil, state: "idle", note: nil)
    sim.update(nodes: [a, b], edges: [], waiting: [:], focus: nil, at: 0)
    sim.update(nodes: [a], edges: [], waiting: [:], focus: nil, at: 1000)
    // Gone a moment: it keeps its place, should it come back.
    #expect(sim.node("block:b") != nil)
    sim.update(nodes: [a], edges: [], waiting: [:], focus: nil, at: 1000 + TrafficSim.forget + 1)
    #expect(sim.node("block:b") == nil)
    #expect(sim.node("block:a") != nil)
}
