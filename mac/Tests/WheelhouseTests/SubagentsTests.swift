import Foundation
import Testing
@testable import Wheelhouse

private func parseJSON(_ s: String) throws -> JSON { try JSON.parse(Data(s.utf8)) }

@Test func subagentTokensMatchWebRoundingAndFormatting() {
    #expect(SubagentsSection.tokens(0) == "")
    #expect(SubagentsSection.tokens(-5) == "")
    #expect(SubagentsSection.tokens(950) == "950")
    #expect(SubagentsSection.tokens(1000) == "1k")
    #expect(SubagentsSection.tokens(1900) == "2k")
    #expect(SubagentsSection.tokens(12_400) == "12k")
    #expect(SubagentsSection.tokens(1_500_000) == "1.5M")
}

@Test func visibleAgentsKeepsSubagentsAndPiTrackingNotes() throws {
    let raw = try parseJSON("""
    [
      {"app": "claude", "label": "lead", "session": "s1", "subagents": [{"id": "a", "name": "research", "state": "done"}]},
      {"app": "pi", "label": "pi-lead", "session": "s2", "tracking": "extension", "tracking_note": "Pi doesn't record subagents natively unless an extension logs them.", "subagents": []},
      {"app": "codex", "label": "codex", "session": "s3", "subagents": []},
      {"app": "pi", "label": "blank", "session": "s4", "tracking_note": "   ", "subagents": []}
    ]
    """).array
    let kept = SubagentsSection.visibleAgents(raw)
    #expect(kept.compactMap { $0["session"].str } == ["s1", "s2"])
}

@Test func callerNameResolvesDirectNestedAndMissingParents() throws {
    let agent = try parseJSON("""
    {
      "app": "claude",
      "label": "s145-lead",
      "session": "sess-1",
      "subagents": [
        {"id": "root-1", "name": "Queue Auditor", "depth": 1, "parent": "sess-1"},
        {"id": "kid-2", "name": "Lock Auditor", "depth": 2, "parent": "root-1"},
        {"id": "grand-3", "name": "Leaf Check", "depth": 3, "parent": "kid-2"},
        {"id": "orph-4", "name": "Orphan", "depth": 2, "parent": "missing-parent"}
      ]
    }
    """)
    let subs = agent["subagents"].array
    #expect(SubagentsSection.callerName(agent: agent, sub: subs[0]) == "s145-lead")
    #expect(SubagentsSection.callerName(agent: agent, sub: subs[1]) == "Queue Auditor")
    #expect(SubagentsSection.callerName(agent: agent, sub: subs[2]) == "Lock Auditor")
    #expect(SubagentsSection.callerName(agent: agent, sub: subs[3]) == "missing-parent")
}

@Test func groupAndAgentKeyHandleRoundsAndAnonymousRemoteWorkers() throws {
    let agents = try parseJSON("""
    [
      {"app": "claude", "label": "rev", "round": 2, "session": "s-r2a", "subagents": [{"id": "a"}]},
      {"app": "codex", "label": "rev", "round": 2, "session": null, "worker": "mbp", "subagents": [{"id": "b"}]},
      {"app": "claude", "label": "rev", "round": 1, "session": "s-r1", "subagents": [{"id": "c"}]},
      {"app": "pi", "label": "pi-lead", "round": null, "session": "s-now", "subagents": []}
    ]
    """).array
    let groups = SubagentsSection.group(agents)
    #expect(groups.map(\.id) == ["r2", "r1", "now"])
    #expect(groups[0].agents.count == 2)
    #expect(groups[1].round == 1)
    #expect(groups[2].round == nil)

    #expect(SubagentsSection.agentKey(agents[0]) == "s-r2a:r2")
    #expect(SubagentsSection.agentKey(agents[1]) == "codex:rev:mbp:2")
    #expect(SubagentsSection.agentKey(agents[3]) == "s-now")
}

@Test func summaryAndEarlierRoundWordingHandleSingularPluralAndEmpty() throws {
    let empty = try parseJSON(#"{"running": 0, "total": 0, "tokens": 0}"#)
    let active = try parseJSON(#"{"running": 1, "total": 3, "tokens": 1900}"#)
    let quiet = try parseJSON(#"{"running": 0, "total": 2, "tokens": 0}"#)

    #expect(SubagentsSection.summaryText(empty) == "")
    #expect(SubagentsSection.summaryText(active) == "1 running · 3 in all · 2k tokens")
    #expect(SubagentsSection.summaryText(quiet) == "2 in all")

    #expect(SubagentsSection.earlierLabel(earlier: false, earlierRounds: 1, restSubagents: 1) == "Show 1 earlier round · 1 subagent")
    #expect(SubagentsSection.earlierLabel(earlier: false, earlierRounds: 2, restSubagents: 5) == "Show 2 earlier rounds · 5 subagents")
    #expect(SubagentsSection.earlierLabel(earlier: true, earlierRounds: 2, restSubagents: 5) == "Show the latest only")
}
