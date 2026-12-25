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

@Test func structuredExecutionEditorsAndHubSplitHelpers() {
    // 1. splitHubEntries separates editable fleet.* keys from read-only hub.* env vars
    let hubEntries = [
        JSON(any: ["key": "fleet.node", "access": "edit"]),
        JSON(any: ["key": "hub.http", "access": "read_only"]),
        JSON(any: ["key": "fleet.serve", "access": "edit"]),
    ]
    let split = SettingsLive.splitHubEntries(hubEntries)
    #expect(split.editable.compactMap { $0["key"].str } == ["fleet.node", "fleet.serve"])
    #expect(split.readOnly.compactMap { $0["key"].str } == ["hub.http"])

    // 2. Conditional handled keys keep Build/Review settings visible when Lua files do not exist
    #expect(SettingsLive.handledReviewKeys(reviewExists: false).isEmpty)
    #expect(SettingsLive.handledReviewKeys(reviewExists: true).contains("review.paused"))
    #expect(SettingsLive.handledBuildKeys(buildExists: false).isEmpty)
    #expect(SettingsLive.handledBuildKeys(buildExists: true).contains("build.gates"))
    #expect(SettingsLive.handledAgentKeys(buildExists: false, reviewExists: false) == ["runtime"])
    #expect(SettingsLive.handledAgentKeys(buildExists: true, reviewExists: false).contains("build.builder"))
    #expect(!SettingsLive.handledAgentKeys(buildExists: true, reviewExists: false).contains("review.checker"))

    // 3. execution.accounts draft validation
    var acct = SettingsLive.ExecAccountDraft(name: "claude-pro", apps: ["claude-code", "codex"], workersText: "studio, mbp", maxText: "3")
    let okAcct = SettingsLive.validateAccountDraft(acct, existingNames: [])
    #expect(okAcct.error == nil)
    #expect(okAcct.value?.name == "claude-pro")
    #expect(okAcct.value?.apps == ["claude-code", "codex"])
    #expect(okAcct.value?.workers == ["studio", "mbp"])
    #expect(okAcct.value?.max == 3)

    #expect(SettingsLive.validateAccountDraft(acct, existingNames: ["claude-pro"]).error != nil)
    #expect(SettingsLive.validateAccountDraft(acct, existingNames: ["claude-pro"], editingName: "claude-pro").error == nil)
    acct.name = "Bad_Name"
    #expect(SettingsLive.validateAccountDraft(acct, existingNames: []).error != nil)

    // 4. execution.aging validation
    let agingOk = SettingsLive.validateAgingDraft(SettingsLive.ExecAgingDraft(normal: "10m", background: "1800"))
    #expect(agingOk.error == nil)
    #expect(agingOk.value?["normal"] == "10m")
    #expect(agingOk.value?["background"] == "1800s")
    #expect(SettingsLive.validateAgingDraft(SettingsLive.ExecAgingDraft(normal: "0m", background: "30m")).error != nil)

    // 5. execution.admission validation
    let admOk = SettingsLive.validateAdmissionDraft(SettingsLive.ExecAdmissionDraft(submitPerS: "20", submitBurst: "100", queuedMax: "0", queuedPerProject: "200"))
    #expect(admOk.error == nil)
    #expect(admOk.value?["submit_per_s"] == 20)
    #expect(admOk.value?["queued_max"] == 0)
    #expect(SettingsLive.validateAdmissionDraft(SettingsLive.ExecAdmissionDraft(submitPerS: "-1", submitBurst: "100", queuedMax: "1000", queuedPerProject: "200")).error != nil)
}
