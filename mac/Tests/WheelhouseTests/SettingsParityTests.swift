import Foundation
import Testing
@testable import Wheelhouse

// Parity test: every Kind emitted by Rust's `src/settings/registry.rs`
// (`Kind::type_json`) is supported by Mac's `SettingsLive.supportedSchemaKinds`
// and `SettingsLive.canRenderSchemaEntry`.
@Test func macSettingsRendererSupportsEveryRegistryKind() throws {
    let here = URL(fileURLWithPath: #filePath)
    let repoRoot = here
        .deletingLastPathComponent() // WheelhouseTests
        .deletingLastPathComponent() // Tests
        .deletingLastPathComponent() // mac
        .deletingLastPathComponent() // repo root
    let regURL = repoRoot.appendingPathComponent("src/settings/registry.rs")
    let src = try String(contentsOf: regURL, encoding: .utf8)

    guard let fnStart = src.range(of: "pub fn type_json(&self)")?.lowerBound,
          let fnEnd = src.range(of: "pub fn validate(", range: fnStart ..< src.endIndex)?.lowerBound
    else {
        Issue.record("Could not locate Kind::type_json in src/settings/registry.rs")
        return
    }
    let body = String(src[fnStart ..< fnEnd])
    let regex = try NSRegularExpression(pattern: #""kind":\s*"([a-z_]+)""#)
    let matches = regex.matches(in: body, range: NSRange(body.startIndex..., in: body))
    var kinds = Set<String>()
    for m in matches {
        if let r = Range(m.range(at: 1), in: body) {
            kinds.insert(String(body[r]))
        }
    }
    #expect(kinds.count >= 18)

    for kind in kinds.sorted() {
        #expect(SettingsLive.supportedSchemaKinds.contains(kind), "Mac supportedSchemaKinds missing kind \"\(kind)\"")
        let entry = JSON(any: [
            "key": "test.\(kind)",
            "section": "Hub",
            "label": "Test \(kind)",
            "help": "Parity check",
            "type": ["kind": kind],
            "default": NSNull(),
            "access": "edit",
            "restart": false,
            "value": NSNull(),
            "source": "default",
        ])
        #expect(SettingsLive.canRenderSchemaEntry(entry), "Mac canRenderSchemaEntry returned false for \"\(kind)\"")
    }
}
