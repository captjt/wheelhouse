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
