import Foundation
import Testing
@testable import Wheelhouse

// Run milestones in the Activity (docs/fleet-v2.md §6.5): one short line
// each, as the hub's `wh show` and the web app say them.

@Test func runMilestonesReadAsOneShortLine() throws {
    let url = URL(fileURLWithPath: #filePath).deletingLastPathComponent().appendingPathComponent("../../../tests/fixtures/execution/v1/record.json").standardized
    let record = try JSON.parse(Data(contentsOf: url))
    let lines = record["entries"].array.compactMap { runLine($0["data"], alias: "D-57/r1") }
    #expect(lines == [
        "Run D-57/r1 requested",
        "Run D-57/r1.1 uncertain: coverage partial",
        "Run D-57/r1.1 reconciled",
        "Run D-57/r1.1 suspended",
        "Run D-57/r1.1 resumed",
        "Run D-57/r1.1 quarantined: identity conflict",
        "Run D-57/r1 ended: superseded, by you",
        "Run D-57/r1 retried: attempt 2, by you",
        "Run D-57/r1 cancel requested, by you",
        "Run D-57/r1 ended: exited",
    ])
    #expect(runLine(JSON(any: ["what": "run", "event": "ended", "run": "8a0c2e4a6c8e0a2c", "attempt": 1, "outcome": "exited"])) == "Run 8a0c2e4a ended: exited")
    #expect(runLine(JSON(any: ["what": "blocked"])) == nil)
}

// E5 (review r1): a run milestone's line in a docket's Activity is named by
// its run's alias, from the page's entries: the row, as DocketView makes it.
@Test func aRunMilestoneInTheActivityIsNamedByItsRunsAlias() throws {
    let url = URL(fileURLWithPath: #filePath).deletingLastPathComponent().appendingPathComponent("../../../tests/fixtures/execution/v1/record.json").standardized
    let record = try JSON.parse(Data(contentsOf: url))
    let entries = record["entries"].array.map { Entry(j: $0) }
    let d = Docket(j: JSON(any: ["id": "D-57", "status": "in_progress", "protocol": "agent", "agents": [Any]()]))
    let uncertain = try #require(entries.first { $0.data["event"].str == "uncertain" })
    let row = ActivityRow(e: uncertain, d: d, owner: "you", aliases: runAliases(entries))
    guard case let .sys(_, text, _) = row.shape else {
        Issue.record("a run milestone is a quiet line")
        return
    }
    #expect(String(text.characters) == "Run D-57/r1.1 uncertain: coverage partial")
    #expect(runAliases(entries) == ["7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c": "D-57/r1"])
}
