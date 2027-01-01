import Foundation
import Observation

// Settings (docs/settings.md): what Wheelhouse does on its own, and what you
// can change of it. Values go in settings.json, laid over build.lua and
// review.lua; `null` takes a value set here back out.

/// Building and reading Settings' patches: no window needed.
enum SettingsPatch {
    /// `{part: {a: {b: value}}}`. Nil sends null: the value set here goes,
    /// and the Lua's (or the default) applies again.
    static func make(_ part: String, _ path: [String], _ value: Any?) -> [String: Any] {
        var v: Any = value ?? NSNull()
        for k in path.reversed() { v = [k: v] }
        return [part: v]
    }

    /// Two patches as one, merged key by key.
    static func merge(_ a: [String: Any], _ b: [String: Any]) -> [String: Any] {
        var out = a
        for (k, v) in b {
            if let x = out[k] as? [String: Any], let y = v as? [String: Any] { out[k] = merge(x, y) } else { out[k] = v }
        }
        return out
    }

    /// Whether settings.json (`set`) has a value there: it's set here, not
    /// read from the Lua or the default.
    static func isSet(_ set: JSON, _ part: String, _ path: [String]) -> Bool {
        var j = set[part]
        for k in path { j = j[k] }
        return j.exists
    }

    /// A check as settings.json keeps it: all three, so nothing of the
    /// Lua's shows through.
    static func check(run: String, required: Bool, timeout: Int) -> [String: Any] {
        ["run": run.trimmingCharacters(in: .whitespacesAndNewlines), "required": required, "timeout": min(max(timeout, 10), 7200)]
    }

    /// A posting rule (`{auto: {…}}`) from its form, or what's wrong with
    /// it. Lists are typed comma-separated. docs/review.md#who-posts.
    static func rule(approve: Bool, risk: String, maxLines: String, authors: String, labels: String, notTouching: String) -> (value: [String: Any]?, error: String?) {
        var auto: [String: Any] = [:]
        if approve { auto["verdict"] = "approve" }
        if risk == "low" || risk == "medium" { auto["merge_risk"] = risk }
        let n = maxLines.trimmingCharacters(in: .whitespaces)
        if !n.isEmpty {
            guard let lines = Int(n), lines >= 1, n.allSatisfy(\.isNumber) else { return (nil, "Lines: a whole number, 1 or more.") }
            auto["max_lines"] = lines
        }
        let items = { (s: String) in s.split(whereSeparator: { $0 == "," || $0 == "\n" }).map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty } }
        for (k, v) in [("authors", authors), ("labels", labels), ("not_touching", notTouching)] where !items(v).isEmpty {
            auto[k] = items(v)
        }
        if auto.isEmpty { return (nil, "Pick at least one condition. For a review that always posts itself, choose Auto.") }
        return (["auto": auto], nil)
    }

    /// A check's name: letters, digits, dashes and underscores.
    static func validCheckName(_ s: String) -> Bool {
        !s.isEmpty && s.count <= 40 && s.allSatisfy { $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "-" || $0 == "_") }
    }

    /// A guide's file from what you call it: "API review" → "api-review.md".
    /// Nil when nothing usable is left.
    static func guideFile(_ title: String) -> String? {
        var out = ""
        var dash = false
        for c in title.lowercased().unicodeScalars {
            if ("a" ... "z").contains(c) || ("0" ... "9").contains(c) {
                out.unicodeScalars.append(c)
                dash = false
            } else if !out.isEmpty, !dash {
                out += "-"
                dash = true
            }
        }
        while out.hasSuffix("-") { out.removeLast() }
        guard !out.isEmpty else { return nil }
        return String(out.prefix(60)).trimmingCharacters(in: CharacterSet(charactersIn: "-")) + ".md"
    }

    /// The `{{VARIABLES}}` a brief uses, each once, in order.
    static func variables(_ text: String) -> [String] {
        var out: [String] = []
        var rest = Substring(text)
        while let open = rest.range(of: "{{") {
            let after = rest[open.upperBound...]
            guard let close = after.range(of: "}}") else { break }
            let name = after[..<close.lowerBound]
            if !name.isEmpty, name.allSatisfy({ $0.isUppercase || $0.isNumber || $0 == "_" }) {
                let v = "{{\(name)}}"
                if !out.contains(v) { out.append(v) }
            }
            rest = after[close.upperBound...]
        }
        return out
    }

    /// The variables the built-in uses that `text` leaves out: what the
    /// agents would no longer be told.
    static func dropped(from original: String, in text: String) -> [String] {
        let kept = Set(variables(text))
        return variables(original).filter { !kept.contains($0) }
    }

    /// Where a guide is used, in words.
    static func usedBy(_ s: String) -> String {
        let parts = s.split(separator: ":", maxSplits: 1).map { $0.trimmingCharacters(in: .whitespaces) }
        guard parts.count == 2 else { return s }
        let proto = parts[0] == "build" ? "Build" : parts[0] == "review" ? "Review" : parts[0]
        let key = parts[1]
        if key.hasPrefix("repos.") {
            // repos.<slug>.guides.<slot>: the slug may have dots of its own.
            let body = key.dropFirst("repos.".count)
            if let r = body.range(of: ".guides.", options: .backwards) {
                return "\(body[..<r.lowerBound])'s \(String(body[r.upperBound...]).replacingOccurrences(of: "_", with: " ")) guide"
            }
        }
        if key.hasPrefix("guides.") {
            return "\(proto)'s \(key.dropFirst("guides.".count).replacingOccurrences(of: "_", with: " "))"
        }
        return "\(proto): \(key)"
    }
}

/// One guide or brief, as Settings lists it.
struct SettingsDoc: Hashable, Identifiable {
    let j: JSON
    var id: String { j["id"].str ?? "" }
    /// guide or brief.
    var kind: String { j["kind"].str ?? "guide" }
    /// review, build, or "" for a guide.
    var proto: String { j["protocol"].str ?? "" }
    var title: String { j["title"].str ?? id }
    var about: String? { j["about"].text }
    var builtin: Bool { j["builtin"].bool }
    var overridden: Bool { j["overridden"].bool }
    var path: String { j["path"].str ?? "" }
    var usedBy: [String] { j["used_by"].strings }
    var yours: Bool { !builtin }

    /// Built in, edited, or yours.
    var origin: String { !builtin ? "Yours" : overridden ? "Edited" : "Built in" }
}

/// Pure live-settings helpers (conflict notices, doc changed-on-disk notices,
/// broken-file banner, and `expect` extraction) so Swift tests cover them
/// without a window or hub.
enum SettingsLive {
    struct BrokenInfo: Equatable {
        let file: String
        let heading: String
        let detail: String?
        let canHistory: Bool
    }

    struct FieldConflict: Equatable {
        let key: String
        let now: JSON
        let label: String
        let fullValue: String
    }

    enum DocNotice: Equatable {
        case event
        case conflict(hash: String, text: String)
    }

    static func formatValue(_ v: JSON) -> String {
        switch v {
        case .null: return "default"
        case let .string(s):
            let one = s.replacingOccurrences(of: "\\s+", with: " ", options: .regularExpression).trimmingCharacters(in: .whitespacesAndNewlines)
            if one.isEmpty { return "(empty)" }
            return "\"\(one)\""
        case let .bool(b): return b ? "true" : "false"
        case let .number(n): return n == n.rounded() && abs(n) < 1e15 ? String(Int(n)) : String(n)
        default:
            if let data = try? JSONSerialization.data(withJSONObject: v.any), let s = String(data: data, encoding: .utf8) {
                return s
            }
            return "…"
        }
    }

    static func cleanBrokenDetail(file: String, error: String, line: Int, column: Int) -> String? {
        var d = error.trimmingCharacters(in: .whitespacesAndNewlines)
        let f = NSRegularExpression.escapedPattern(for: file)
        for pat in [
            "^\(f)\\s+(?:doesn't parse|doesn't load|has an error)\\s*:?\\s*",
            "^\(f)\\s*:\\s*",
        ] {
            if let r = d.range(of: pat, options: [.regularExpression, .caseInsensitive]) {
                d.removeSubrange(r)
            }
        }
        if line > 0 {
            if column > 0, let r = d.range(of: "\\s*at line \(line),?\\s+column \(column)\\.?$", options: [.regularExpression, .caseInsensitive]) {
                d.removeSubrange(r)
            }
            if let r = d.range(of: "\\s*at line \(line)\\.?$", options: [.regularExpression, .caseInsensitive]) {
                d.removeSubrange(r)
            }
        }
        d = d.trimmingCharacters(in: .whitespacesAndNewlines)
        return d.isEmpty ? nil : d
    }

    static func brokenInfos(from broken: JSON?) -> [BrokenInfo] {
        guard let broken, broken.exists else { return [] }
        if case .array(let arr) = broken {
            return arr.compactMap { brokenInfo(from: $0) }
        }
        return brokenInfo(from: broken).map { [$0] } ?? []
    }

    static func brokenInfo(from broken: JSON?) -> BrokenInfo? {
        guard let broken, broken.exists, let err = broken["error"].text else { return nil }
        let file = broken["file"].text ?? "settings.json"
        let line = broken["line"].int ?? 0
        let col = broken["column"].int ?? 0
        let loc = line > 0 ? (col > 0 ? " at line \(line), column \(col)" : " at line \(line)") : ""
        let heading = "\(file) has an error\(loc)"
        let cleaned = cleanBrokenDetail(file: file, error: err, line: line, column: col)
        let detail = cleaned.flatMap { $0.lowercased() == heading.lowercased() ? nil : $0 }
        return BrokenInfo(file: file, heading: heading, detail: detail, canHistory: file == "settings.json")
    }

    private static let dbKeys: Set<String> = ["review.paused", "review.enabled", "review.post_override", "build.paused"]

    static func isDbKey(_ key: String) -> Bool {
        dbKeys.contains(key)
    }

    static func controlLockReason(schema: JSON?, broken: [BrokenInfo], key: String, source: String? = nil) -> String? {
        if source == "db" || dbKeys.contains(key) { return nil }
        if schema == nil { return "Loading settings…" }
        return brokenControlReason(broken: broken, key: key, source: source)
    }

    static func captureExpect(schema: JSON?, keys: [String], fallback: Any) -> [String: Any] {
        var out: [String: Any] = [:]
        for k in keys {
            out[k] = schemaValue(in: schema, key: k)?.any ?? fallback
        }
        return out
    }

    static func canSaveDraft(conflict: FieldConflict?, hasExplicitKeepOverride: Bool = false) -> Bool {
        if hasExplicitKeepOverride { return true }
        return conflict == nil
    }

    struct DraftServerUpdate: Equatable {
        let updateDraftTo: String?
        let conflict: FieldConflict?
    }

    /// Reconcile a server value update against a text field's draft using
    /// trimmed comparisons so saving leading/trailing whitespace never flags
    /// a false "Changed elsewhere" conflict.
    static func reconcileTextDraft(keys: [String], draft: String, oldServer: String, newServer: String, focused: Bool = false) -> DraftServerUpdate {
        let trimmedDraft = draft.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedOld = oldServer.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedNew = newServer.trimmingCharacters(in: .whitespacesAndNewlines)
        if !focused, trimmedDraft == trimmedOld {
            return DraftServerUpdate(updateDraftTo: newServer, conflict: nil)
        }
        if trimmedDraft == trimmedNew {
            return DraftServerUpdate(updateDraftTo: nil, conflict: nil)
        }
        return DraftServerUpdate(
            updateDraftTo: nil,
            conflict: fieldConflictOnLiveUpdate(keys: keys, changed: Set(keys), draft: trimmedDraft, serverValue: newServer),
        )
    }

    struct DrainedEvents: Equatable {
        let lastSeq: Int
        let changed: Set<String>
        let reconnected: Bool
    }

    static func drainEvents(_ events: [SettingsEvent], afterSeq: Int) -> DrainedEvents {
        var maxSeq = afterSeq
        var changed: Set<String> = []
        var reconnected = false
        for ev in events where ev.seq > afterSeq {
            if ev.seq > maxSeq { maxSeq = ev.seq }
            changed.formUnion(ev.changed)
            if ev.isReconnect { reconnected = true }
        }
        return DrainedEvents(lastSeq: maxSeq, changed: changed, reconnected: reconnected)
    }

    enum ReconnectDocAction: Equatable {
        case none
        case reload
        case notice
    }

    static func reconnectedDocAction(loadedHash: String?, remoteHash: String?, dirty: Bool) -> ReconnectDocAction {
        guard let loadedHash, let remoteHash, loadedHash != remoteHash else { return .none }
        return dirty ? .notice : .reload
    }

    static func brokenControlReason(broken: [BrokenInfo], key: String, source: String? = nil) -> String? {
        if broken.isEmpty { return nil }
        if source == "db" || dbKeys.contains(key) { return nil }
        if broken.contains(where: { $0.file == "settings.json" }) { return "Fix settings.json first" }
        if broken.contains(where: { $0.file == "review.lua" }), key.hasPrefix("review.") { return "Fix review.lua first" }
        if broken.contains(where: { $0.file == "build.lua" }), key.hasPrefix("build.") { return "Fix build.lua first" }
        return nil
    }

    static func brokenControlReason(broken: BrokenInfo?, key: String, source: String? = nil) -> String? {
        brokenControlReason(broken: broken.map { [$0] } ?? [], key: key, source: source)
    }

    static func schemaValue(in schema: JSON?, key: String) -> JSON? {
        guard let items = schema?["settings"].array else { return nil }
        if let hit = items.first(where: { $0["key"].str == key && $0.object?["value"] != nil }) {
            return hit["value"]
        }
        if key.hasPrefix("build.gates.") {
            let gate = String(key.dropFirst("build.gates.".count))
            if let gates = items.first(where: { $0["key"].str == "build.gates" })?["value"], let g = gates.object?[gate] {
                return g
            }
        }
        return nil
    }

    static func isSchemaExpectKey(schema: JSON?, key: String) -> Bool {
        if key.isEmpty || key.hasPrefix("file:") || key.hasPrefix("doc:") { return false }
        guard let items = schema?["settings"].array else { return false }
        if items.contains(where: { $0["key"].str == key && $0.object?["value"] != nil }) {
            return true
        }
        if key.hasPrefix("build.gates.") {
            let gate = String(key.dropFirst("build.gates.".count))
            return items.first(where: { $0["key"].str == "build.gates" })?["value"].object?[gate] != nil
        }
        return false
    }

    static func keepMineExpect(schema: JSON?, conflict: FieldConflict) -> [String: Any]? {
        guard isSchemaExpectKey(schema: schema, key: conflict.key) else { return nil }
        return [conflict.key: conflict.now.any]
    }

    static func extractExpect(schema: JSON?, patch: [String: Any], override: [String: Any]? = nil) -> [String: Any] {
        var out: [String: Any] = [:]
        if let schema {
            let known = Set(schema["settings"].array.compactMap { $0.object?["value"] != nil ? $0["key"].str : nil })
            func walk(_ obj: [String: Any], _ at: [String]) {
                for (k, v) in obj {
                    if at.isEmpty, k == "expect" { continue }
                    let next = at + [k]
                    let key = next.joined(separator: ".")
                    if next.count == 2, next[0] == "build", next[1] == "gates", let gates = v as? [String: Any] {
                        for gk in gates.keys {
                            let gkey = "build.gates.\(gk)"
                            if let cur = schemaValue(in: schema, key: gkey) { out[gkey] = cur.any }
                        }
                        continue
                    }
                    if known.contains(key) {
                        out[key] = (schemaValue(in: schema, key: key) ?? .null).any
                        continue
                    }
                    if let sub = v as? [String: Any], !sub.isEmpty {
                        walk(sub, next)
                    } else if let cur = schemaValue(in: schema, key: key) {
                        out[key] = cur.any
                    }
                }
            }
            walk(patch, [])
        }
        if let override {
            for (k, v) in override where !k.isEmpty && !k.hasPrefix("file:") && !k.hasPrefix("doc:") {
                out[k] = v
            }
        }
        return out
    }

    static func conflictFrom409(_ error: HubError) -> FieldConflict? {
        guard error.status == 409, let first = error.body["conflicts"].array.first, let key = first["key"].str else { return nil }
        let now = first["now"]
        let formatted = formatValue(now)
        return FieldConflict(key: key, now: now, label: "Changed elsewhere to \(formatted)", fullValue: formatted)
    }

    /// When a live `settings` event arrives: if the user is not editing
    /// (`draft == nil`), return nil so the field updates in place; if editing
    /// and the server value differs, return a conflict notice keeping the draft.
    static func fieldConflictOnLiveUpdate(keys: [String], changed: Set<String>, draft: String?, serverValue: String) -> FieldConflict? {
        guard let draft else { return nil }
        guard let hit = keys.first(where: { changed.contains($0) }) else { return nil }
        guard draft != serverValue else { return nil }
        let formatted = formatValue(.string(serverValue))
        return FieldConflict(key: hit, now: .string(serverValue), label: "Changed elsewhere to \(formatted)", fullValue: formatted)
    }

    static func restoreBody(id: String, base: String?) -> [String: Any] {
        var body: [String: Any] = ["id": id]
        if let base { body["base"] = base }
        return body
    }

    static func docChanged(docId: String, in changed: Set<String>) -> Bool {
        changed.contains("doc:\(docId)")
    }

    static func luaChanged(file: String, in changed: Set<String>) -> Bool {
        changed.contains("file:\(file)")
    }

    static func docConflictFrom409(_ error: HubError) -> DocNotice? {
        guard error.status == 409, let hash = error.body["hash"].str, let text = error.body["text"].str else { return nil }
        return .conflict(hash: hash, text: text)
    }

    // ---- registry-driven renderer helpers ----

    /// All 22 schema `Kind`s rendered interactively by `RegistryEntryRow`,
    /// including Fleet v2's structured `accounts`, `aging`, and `admission` editors.
    static let supportedSchemaKinds: Set<String> = [
        "bool", "int", "float", "choice", "text", "list",
        "agent", "agent_cfg", "path", "duration",
        "post_rule", "effort_rule", "gates", "checks", "prices",
        "doc", "secret", "lua_file", "saved_views",
        "accounts", "aging", "admission",
    ]

    static let effortLevels: [String] = ["low", "medium", "high", "xhigh", "max"]

    static func canRenderSchemaEntry(_ entry: JSON) -> Bool {
        guard let kind = entry["type"]["kind"].str, supportedSchemaKinds.contains(kind) else { return false }
        if kind == "list", let itemKind = entry["type"]["item"]["kind"].str {
            return supportedSchemaKinds.contains(itemKind)
        }
        return true
    }

    static func envLockReason(for entry: JSON) -> String? {
        guard let envVar = entry["locked_by"].text else { return nil }
        return "Set by \(envVar)"
    }

    /// Build a structured effort rule value (`nil`, fixed level, or `{ by_size, default }`),
    /// rejecting invalid tiers and never writing `$fn`.
    static func effortRuleValue(
        mode: String,
        fixed: String,
        tiers: [(maxLines: String, level: String)],
        fallback: String,
    ) -> (value: Any?, error: String?) {
        switch mode {
        case "default", "none", "":
            return (nil, nil)
        case "fixed":
            guard effortLevels.contains(fixed) else {
                return (nil, "Effort must be one of \(effortLevels.joined(separator: ", ")).")
            }
            return (fixed, nil)
        case "by_size":
            guard !tiers.isEmpty else {
                return (nil, "Add at least one PR size tier.")
            }
            var parsed: [(Int, String)] = []
            for (idx, tier) in tiers.enumerated() {
                let raw = tier.maxLines.trimmingCharacters(in: .whitespacesAndNewlines)
                guard !raw.isEmpty, raw.allSatisfy(\.isNumber), let n = Int(raw), n >= 1 else {
                    return (nil, "Tier \(idx + 1) max lines must be a whole number, 1 or more.")
                }
                guard effortLevels.contains(tier.level) else {
                    return (nil, "Tier \(idx + 1) level must be one of \(effortLevels.joined(separator: ", ")).")
                }
                parsed.append((n, tier.level))
            }
            guard effortLevels.contains(fallback) else {
                return (nil, "Default level must be one of \(effortLevels.joined(separator: ", ")).")
            }
            parsed.sort { $0.0 < $1.0 }
            let encoded: [[String: Any]] = parsed.map { ["max_lines": $0.0, "level": $0.1] }
            return (["by_size": encoded, "default": fallback], nil)
        default:
            return (nil, "Unknown effort mode.")
        }
    }

    /// Split a concrete dotted registry key into nested JSON object segments,
    /// keeping repo slugs with dots (e.g. `build.repos.acme/foo.bar.notes`) intact.
    static func segments(forDottedKey key: String) -> [String] {
        for prefix in ["build.repos.", "review.repos."] where key.hasPrefix(prefix) {
            let part = prefix.hasPrefix("build.") ? "build" : "review"
            let after = String(key.dropFirst(prefix.count))
            for sub in [".effort.", ".guides."] {
                if let r = after.range(of: sub, options: .backwards) {
                    let slug = String(after[..<r.lowerBound])
                    let mid = String(sub.dropFirst().dropLast())
                    let tail = String(after[r.upperBound...])
                    if !slug.isEmpty, !tail.isEmpty, !tail.contains(".") {
                        return [part, "repos", slug, mid, tail]
                    }
                }
            }
            if let dot = after.lastIndex(of: ".") {
                let slug = String(after[..<dot])
                let field = String(after[after.index(after: dot)...])
                if !slug.isEmpty, !field.isEmpty {
                    return [part, "repos", slug, field]
                }
            }
            return [part, "repos", after]
        }
        return key.split(separator: ".").map(String.init)
    }

    /// Build a nested `POST /api/settings` patch for a concrete dotted key,
    /// preserving dotted repo slugs (e.g. `build.repos.acme/foo.bar.notes`).
    static func patchForDottedKey(_ key: String, value: Any?) -> [String: Any] {
        let segs = segments(forDottedKey: key)
        guard let first = segs.first else { return [:] }
        if segs.count == 1 {
            return [first: value ?? NSNull()]
        }
        return SettingsPatch.make(first, Array(segs.dropFirst()), value)
    }

    /// Concrete schema entries in `section` that aren't already rendered by a
    /// bespoke control in `handledKeys`. Ensures any new registry setting renders
    /// automatically with no app code.
    static func unhandledSchemaEntries(in schema: JSON?, section: String, handledKeys: Set<String>) -> [JSON] {
        guard let items = schema?["settings"].array else { return [] }
        return items.filter { entry in
            guard entry["section"].str == section else { return false }
            guard entry["access"].str != "hidden" else { return false }
            guard let key = entry["key"].str, !key.isEmpty, !key.contains("*") else { return false }
            return !handledKeys.contains(key)
        }
    }

    /// Setup's Keep awake row: the word for what the hub holds now
    /// (`power.state` from `/api/setup`), and whether it's a warning. Nil
    /// for a hub too old to say.
    static func powerPill(_ power: JSON) -> (text: String, warn: Bool)? {
        switch power["state"].text {
        case "awake": return ("Awake", false)
        case "battery": return ("On battery", true)
        case "failed": return ("Not held", true)
        case "off": return ("Sleeps as usual", false)
        default: return nil
        }
    }

    static func setupDisabledReason(in setup: JSON?, path: [String]) -> String? {
        guard var node = setup, node.exists else { return nil }
        for seg in path { node = node[seg] }
        return node["disabled_reason"].text
    }

    static func secretDisabledReason(entry: JSON, setup: JSON?, secretName: String) -> String? {
        if setup?["via_tailnet"].bool == true {
            return "Secrets can only be changed on this Mac, never over the tailnet."
        }
        if let env = envLockReason(for: entry) {
            return env
        }
        return setupDisabledReason(in: setup, path: ["secrets", secretName])
    }

    /// Footer lock reason shown under a secret row. Omits `Set by <ENV>` when
    /// the row header already renders the `EnvLockBadge` for that env var.
    static func secretFooterReason(entry: JSON, setup: JSON?, secretName: String) -> String? {
        guard let reason = secretDisabledReason(entry: entry, setup: setup, secretName: secretName) else {
            return nil
        }
        let source = entry["value"]["source"].str ?? "none"
        let envVar = entry["locked_by"].text ?? setup?["secrets"][secretName]["locked_by"].text ?? entry["env"].text
        if source == "env", let envVar, reason == "Set by \(envVar)" {
            return nil
        }
        return reason
    }

    // ---- Conditional handled-keys & Hub split helpers ----

    static func handledReviewKeys(reviewExists: Bool) -> Set<String> {
        guard reviewExists else { return [] }
        return ["review.enabled", "review.paused", "review.post_override", "review.post", "review.max_rounds"]
    }

    static func handledBuildKeys(buildExists: Bool) -> Set<String> {
        guard buildExists else { return [] }
        return [
            "build.paused", "build.gates",
            "build.prereview.loops", "build.fix_loops", "build.max_tasks",
            "build.pr.draft", "build.update",
        ]
    }

    static func handledAgentKeys(buildExists: Bool, reviewExists: Bool) -> Set<String> {
        var keys: Set<String> = []
        if buildExists {
            keys.formUnion(["build.builder", "build.checker", "build.prereview.reviewers"])
        }
        if reviewExists {
            keys.formUnion(["review.reviewers", "review.checker"])
        }
        return keys
    }

    /// Separate `Hub` section entries into editable settings (e.g. `fleet.*`) and read-only startup env vars.
    static func splitHubEntries(_ entries: [JSON]) -> (editable: [JSON], readOnly: [JSON]) {
        var editable: [JSON] = []
        var readOnly: [JSON] = []
        for entry in entries {
            if entry["access"].str == "edit" {
                editable.append(entry)
            } else {
                readOnly.append(entry)
            }
        }
        return (editable, readOnly)
    }

    // ---- Fleet v2 structured execution editors (`accounts`, `aging`, `admission`) ----

    static let execAgentApps: [(key: String, label: String)] = [
        ("claude-code", "Claude Code"),
        ("codex", "Codex"),
        ("agy", "Antigravity"),
        ("pi", "Pi"),
    ]

    private static let execAgentAppSet: Set<String> = Set(execAgentApps.map(\.key))

    struct ExecAccountRow: Equatable, Hashable, Identifiable, Sendable {
        let name: String
        let apps: [String]
        let workers: [String]
        let max: Int

        var id: String { name }

        var jsonValue: [String: Any] {
            ["name": name, "apps": apps, "workers": workers, "max": max]
        }
    }

    struct ExecAccountDraft: Equatable, Sendable {
        var name: String = ""
        var apps: Set<String> = ["claude-code"]
        var workersText: String = "*"
        var maxText: String = "4"

        static func from(_ row: ExecAccountRow?) -> ExecAccountDraft {
            guard let row else { return ExecAccountDraft() }
            return ExecAccountDraft(
                name: row.name,
                apps: Set(row.apps),
                workersText: row.workers.joined(separator: ", "),
                maxText: String(row.max)
            )
        }
    }

    /// Account slug rule matching Rust `registry::name_ok`: `^[a-z0-9][a-z0-9-]{0,31}$`.
    static func accountNameOk(_ name: String) -> Bool {
        let s = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !s.isEmpty, s.count <= 32, let first = s.unicodeScalars.first else { return false }
        let firstOk = (first.value >= 97 && first.value <= 122) || (first.value >= 48 && first.value <= 57)
        guard firstOk else { return false }
        return s.unicodeScalars.allSatisfy {
            ($0.value >= 97 && $0.value <= 122) || ($0.value >= 48 && $0.value <= 57) || $0 == "-"
        }
    }

    static func parseAccountRows(_ value: JSON) -> [ExecAccountRow] {
        value.array.compactMap { item in
            guard let name = item["name"].str, !name.isEmpty else { return nil }
            let apps = item["apps"].strings.filter { execAgentAppSet.contains($0) }
            let workers = item["workers"].strings.map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }.filter { !$0.isEmpty }
            let maxVal = max(1, item["max"].int ?? 1)
            return ExecAccountRow(name: name, apps: apps, workers: workers, max: maxVal)
        }
    }

    static func validateAccountDraft(
        _ draft: ExecAccountDraft,
        existingNames: [String],
        editingName: String? = nil
    ) -> (value: ExecAccountRow?, error: String?) {
        let name = draft.name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard accountNameOk(name) else {
            return (nil, "Account name must be 1–32 lowercase letters, digits, or dashes.")
        }
        if name != editingName, existingNames.contains(name) {
            return (nil, "An account named \"\(name)\" already exists.")
        }
        let orderedApps = execAgentApps.map(\.key).filter { draft.apps.contains($0) }
        guard !orderedApps.isEmpty else {
            return (nil, "Pick at least one agent app for this account.")
        }
        var workers: [String] = []
        for raw in draft.workersText.split(whereSeparator: { $0 == "," || $0.isWhitespace }) {
            let t = String(raw).trimmingCharacters(in: .whitespacesAndNewlines)
            if !t.isEmpty, !workers.contains(t) { workers.append(t) }
        }
        guard !workers.isEmpty else {
            return (nil, "Enter * for all workers, or one or more worker labels.")
        }
        let maxStr = draft.maxText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !maxStr.isEmpty, maxStr.allSatisfy(\.isNumber), let maxVal = Int(maxStr), maxVal >= 1 else {
            return (nil, "Max concurrent agents must be a whole number of at least 1.")
        }
        return (ExecAccountRow(name: name, apps: orderedApps, workers: workers, max: maxVal), nil)
    }

    /// Parse a duration string (`90s`, `10m`, `2h`, `7d`) or whole seconds, matching Rust `duration_secs`.
    static func parseDurationSeconds(_ raw: String) -> Int? {
        let s = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !s.isEmpty else { return nil }
        if s.allSatisfy(\.isNumber) {
            guard let n = Int(s), n > 0 else { return nil }
            return n
        }
        guard let unit = s.last, let numPart = Int(s.dropLast()), numPart > 0, s.dropLast().allSatisfy(\.isNumber) else {
            return nil
        }
        let mult: Int
        switch unit {
        case "s": mult = 1
        case "m": mult = 60
        case "h": mult = 3600
        case "d": mult = 86_400
        default: return nil
        }
        let (prod, overflow) = numPart.multipliedReportingOverflow(by: mult)
        return overflow ? nil : prod
    }

    static func formatDurationToken(_ v: JSON, fallback: String) -> String {
        if let s = v.str?.trimmingCharacters(in: .whitespacesAndNewlines), !s.isEmpty {
            return s
        }
        if let n = v.int, n > 0 {
            if n % 86_400 == 0 { return "\(n / 86_400)d" }
            if n % 3600 == 0 { return "\(n / 3600)h" }
            if n % 60 == 0 { return "\(n / 60)m" }
            return "\(n)s"
        }
        return fallback
    }

    struct ExecAgingDraft: Equatable, Sendable {
        var normal: String
        var background: String

        static func from(value: JSON, fallback: JSON) -> ExecAgingDraft {
            ExecAgingDraft(
                normal: SettingsLive.formatDurationToken(value["normal"], fallback: SettingsLive.formatDurationToken(fallback["normal"], fallback: "10m")),
                background: SettingsLive.formatDurationToken(value["background"], fallback: SettingsLive.formatDurationToken(fallback["background"], fallback: "30m"))
            )
        }
    }

    static func validateAgingDraft(_ draft: ExecAgingDraft) -> (value: [String: String]?, error: String?) {
        let normRaw = draft.normal.trimmingCharacters(in: .whitespacesAndNewlines)
        let bgRaw = draft.background.trimmingCharacters(in: .whitespacesAndNewlines)
        guard parseDurationSeconds(normRaw) != nil else {
            return (nil, "Normal aging \"\(normRaw)\" must be a positive duration such as 10m or 2h.")
        }
        guard parseDurationSeconds(bgRaw) != nil else {
            return (nil, "Background aging \"\(bgRaw)\" must be a positive duration such as 30m or 2h.")
        }
        let normalize: (String) -> String = { $0.allSatisfy(\.isNumber) ? "\($0)s" : $0 }
        return (["normal": normalize(normRaw), "background": normalize(bgRaw)], nil)
    }

    struct ExecAdmissionDraft: Equatable, Sendable {
        var submitPerS: String
        var submitBurst: String
        var queuedMax: String
        var queuedPerProject: String

        static func from(value: JSON, fallback: JSON) -> ExecAdmissionDraft {
            func pick(_ k: String) -> String {
                if let n = value[k].int { return String(n) }
                if let n = fallback[k].int { return String(n) }
                return "0"
            }
            return ExecAdmissionDraft(
                submitPerS: pick("submit_per_s"),
                submitBurst: pick("submit_burst"),
                queuedMax: pick("queued_max"),
                queuedPerProject: pick("queued_per_project")
            )
        }
    }

    static func validateAdmissionDraft(_ draft: ExecAdmissionDraft) -> (value: [String: Int]?, error: String?) {
        let fields: [(key: String, label: String, raw: String)] = [
            ("submit_per_s", "Submits / sec", draft.submitPerS),
            ("submit_burst", "Submit burst", draft.submitBurst),
            ("queued_max", "Max queued (total)", draft.queuedMax),
            ("queued_per_project", "Max queued / project", draft.queuedPerProject),
        ]
        var out: [String: Int] = [:]
        for f in fields {
            let trimmed = f.raw.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !trimmed.isEmpty, trimmed.allSatisfy(\.isNumber), let n = Int(trimmed), n >= 0 else {
                return (nil, "\(f.label) must be a whole number (0 turns the limit off).")
            }
            out[f.key] = n
        }
        return (out, nil)
    }
}

/// One check's dry-run result from `POST /api/settings/repos/test-checks`.
struct RepoCheckTestItem: Hashable, Identifiable {
    let name: String
    let command: String
    let required: Bool
    let ok: Bool
    let exit: Int?
    let ms: Int
    let output: String
    let head: String
    let dirty: Bool

    var id: String { name }
    var timedOut: Bool { exit == nil }
    var shortHead: String { String(head.prefix(7)) }
    var outcome: String {
        if ok { return "passed" }
        if timedOut { return "timed out" }
        return "failed\(exit.map { ", exit \($0)" } ?? "")"
    }
}

/// Settings' state: the hub's view of it, and what each change said.
@Observable @MainActor
final class SettingsModel {
    private(set) var view: JSON?
    private(set) var schema: JSON?
    private(set) var setup: JSON?
    private(set) var loadError: String?
    /// A change's error, by what caused it: shown beside that control.
    var errors: [String: String] = [:]
    /// Per-control compare-and-set conflict notices ("Changed elsewhere to X: Keep mine / Use theirs").
    var conflicts: [String: (conflict: SettingsLive.FieldConflict, retryPatch: [String: Any]?)] = [:]
    /// What a change did that's worth a word, by key.
    var notes: [String: String] = [:]
    /// Active dry-run check test per repo (`slug -> checkName` or `"__all__"`).
    var testingChecks: [String: String] = [:]
    /// Dry-run check test results per repo (`slug -> [checkName: item]`).
    var checkTestResults: [String: [String: RepoCheckTestItem]] = [:]
    /// Dry-run check test errors per repo.
    var checkTestErrors: [String: String] = [:]
    /// Keys from the most recent live `settings` event, with a monotonic sequence counter
    /// and a bounded log so consumers never miss keys across overlapping reloads.
    private(set) var lastChanged: Set<String> = []
    private(set) var lastEventSeq = 0
    private(set) var deliveredEvents: [SettingsEvent] = []
    private var seenStoreSeq = 0
    private var drainingEvents = false
    private var pendingStoreEvents: [SettingsEvent] = []
    private(set) var busy: Set<String> = []
    private let hub: HubClient

    init(hub: HubClient? = nil) {
        self.hub = hub ?? Store.shared.hub
    }

    var set: JSON { view?["set"] ?? .null }
    var build: JSON { view?["build"]["config"] ?? .null }
    var review: JSON { view?["review"]["config"] ?? .null }
    var orders: [JSON] { view?["orders"].array ?? [] }
    var docs: [SettingsDoc] { (view?["docs"].array ?? []).map(SettingsDoc.init) }
    func doc(_ id: String?) -> SettingsDoc? { docs.first { $0.id == id } }

    var brokenList: [SettingsLive.BrokenInfo] {
        let fromSchema = SettingsLive.brokenInfos(from: schema?["broken"])
        if !fromSchema.isEmpty { return fromSchema }
        var out: [SettingsLive.BrokenInfo] = []
        if let e = view?["set_error"].text, let info = SettingsLive.brokenInfo(from: .object(["file": .string("settings.json"), "error": .string(e)])) {
            out.append(info)
        }
        if let e = view?["review"]["error"].text, let info = SettingsLive.brokenInfo(from: .object(["file": .string("review.lua"), "error": .string(e)])) {
            out.append(info)
        }
        if let e = view?["build"]["error"].text, let info = SettingsLive.brokenInfo(from: .object(["file": .string("build.lua"), "error": .string(e)])) {
            out.append(info)
        }
        return out
    }

    var broken: SettingsLive.BrokenInfo? { brokenList.first }

    func lockReason(for key: String) -> String? {
        SettingsLive.controlLockReason(schema: schema, broken: brokenList, key: key)
    }

    /// build.lua or review.lua, by name.
    func lua(_ part: String) -> String {
        (view?[part]["lua"].str).map { URL(fileURLWithPath: $0).lastPathComponent } ?? "\(part).lua"
    }

    func luaExists(_ part: String) -> Bool { view?[part]["lua_exists"].bool ?? false }

    /// Going back: to the Lua's value, or the default without one.
    func revertLabel(_ part: String) -> String { luaExists(part) ? "Use \(lua(part))'s" : "Use the default" }

    func isSet(_ part: String, _ path: [String]) -> Bool { SettingsPatch.isSet(set, part, path) }

    func isSetDotted(_ key: String) -> Bool {
        let segs = SettingsLive.segments(forDottedKey: key)
        guard let first = segs.first else { return false }
        return SettingsPatch.isSet(set, first, Array(segs.dropFirst()))
    }

    func schemaEntry(_ key: String) -> JSON? {
        schema?["settings"].array.first { $0["key"].str == key }
    }

    func schemaEntries(section: String) -> [JSON] {
        SettingsLive.unhandledSchemaEntries(in: schema, section: section, handledKeys: [])
    }

    func unhandledEntries(section: String, handledKeys: Set<String>) -> [JSON] {
        SettingsLive.unhandledSchemaEntries(in: schema, section: section, handledKeys: handledKeys)
    }

    func extraSections(excluding known: Set<String>) -> [String] {
        guard let items = schema?["settings"].array else { return [] }
        var seen: Set<String> = []
        var out: [String] = []
        for entry in items {
            guard entry["access"].str != "hidden" else { continue }
            guard let key = entry["key"].str, !key.isEmpty, !key.contains("*") else { continue }
            guard let sec = entry["section"].str, !sec.isEmpty, !known.contains(sec) else { continue }
            if seen.insert(sec).inserted { out.append(sec) }
        }
        return out
    }

    func load() async {
        do {
            async let v = hub.get("/api/settings")
            async let s = try? hub.get("/api/settings/schema")
            async let u = try? hub.get("/api/setup")
            view = try await v
            schema = await s
            setup = await u
            loadError = nil
        } catch {
            loadError = Store.words(error)
        }
    }

    /// Drain queued `settings` and reconnect events from the store serially,
    /// merging any events that arrive while `load()` is in flight so no
    /// changed key or reconnect flag is ever dropped.
    func consumeEvents(_ events: [SettingsEvent]) async {
        pendingStoreEvents = events
        guard !drainingEvents else { return }
        drainingEvents = true
        defer { drainingEvents = false }
        while true {
            let batch = SettingsLive.drainEvents(pendingStoreEvents, afterSeq: seenStoreSeq)
            guard batch.lastSeq > seenStoreSeq else { break }
            seenStoreSeq = batch.lastSeq
            await load()
            lastEventSeq += 1
            lastChanged = batch.changed
            deliveredEvents.append(SettingsEvent(
                seq: lastEventSeq,
                version: 0,
                changed: batch.changed,
                broken: nil,
                isReconnect: batch.reconnected,
            ))
            if deliveredEvents.count > 64 {
                deliveredEvents.removeFirst(deliveredEvents.count - 64)
            }
        }
    }

    func eventsSince(_ seq: Int) -> SettingsLive.DrainedEvents {
        SettingsLive.drainEvents(deliveredEvents, afterSeq: seq)
    }

    /// Change settings with compare-and-set `expect`; on 409 conflict, record a
    /// `ConflictNotice` instead of a generic error.
    @discardableResult
    func change(_ key: String, _ patch: [String: Any], expectOverride: [String: Any]? = nil) async -> Bool {
        if schema == nil, expectOverride == nil {
            errors[key] = "Loading settings…"
            return false
        }
        busy.insert(key)
        defer { busy.remove(key) }
        var body = patch
        let expect = SettingsLive.extractExpect(schema: schema, patch: patch, override: expectOverride)
        if !expect.isEmpty { body["expect"] = expect }
        do {
            let r = try await hub.post("/api/settings", body)
            if r["orders"].exists { view = r }
            async let nextSchema = try? hub.get("/api/settings/schema")
            async let nextSetup = try? hub.get("/api/setup")
            schema = await nextSchema
            setup = await nextSetup
            errors[key] = nil
            conflicts[key] = nil
            Store.shared.reload()
            return true
        } catch let e as HubError {
            if let c = SettingsLive.conflictFrom409(e) {
                errors[key] = nil
                conflicts[key] = (c, patch)
                await load()
            } else {
                errors[key] = Store.words(e)
            }
            return false
        } catch {
            errors[key] = Store.words(error)
            return false
        }
    }

    func keepMine(_ key: String) async {
        guard let item = conflicts[key], let patch = item.retryPatch else {
            conflicts[key] = nil
            return
        }
        if let ov = SettingsLive.keepMineExpect(schema: schema, conflict: item.conflict) {
            await change(key, patch, expectOverride: ov)
            return
        }
        // File-level conflict (e.g. `file:settings.json`): re-read schema and re-pin patched keys.
        await load()
        await change(key, patch)
    }

    func useTheirs(_ key: String) {
        conflicts[key] = nil
    }

    /// Review's and Build's own switches (posting, pausing), as before.
    func toggle(_ key: String, _ path: String, _ body: [String: Any]) async {
        busy.insert(key)
        defer { busy.remove(key) }
        do {
            try await hub.post(path, body)
            errors[key] = nil
        } catch {
            errors[key] = Store.words(error)
        }
        Store.shared.reload()
        await load()
    }

    func isBusy(_ key: String) -> Bool { busy.contains(key) }

    // ---- guides and briefs ----

    func text(of id: String) async throws -> JSON {
        try await hub.get("/api/settings/doc?id=\(id.addingPercentEncoding(withAllowedCharacters: .urlQueryAllowed) ?? id)")
    }

    func save(_ id: String, _ text: String, base: String? = nil) async throws -> JSON {
        var body: [String: Any] = ["id": id, "text": text]
        if let base { body["base"] = base }
        let r = try await hub.post("/api/settings/doc", body)
        await load()
        return r
    }

    func reset(_ id: String, base: String? = nil) async throws -> JSON {
        var body: [String: Any] = ["id": id]
        if let base { body["base"] = base }
        let r = try await hub.post("/api/settings/doc/reset", body)
        await load()
        return r
    }

    // ---- history ----

    func history(file: String?) async throws -> [JSON] {
        let q = file.map { "?file=\($0.addingPercentEncoding(withAllowedCharacters: .urlQueryAllowed) ?? $0)" } ?? ""
        return try await hub.get("/api/settings/history\(q)").array
    }

    func historyText(id: String) async throws -> String {
        let enc = id.split(separator: "/").map { String($0).addingPercentEncoding(withAllowedCharacters: .urlPathAllowed) ?? String($0) }.joined(separator: "/")
        return try await hub.text("/api/settings/history/\(enc)")
    }

    func restoreHistory(id: String, base: String? = nil) async throws -> JSON {
        let body = SettingsLive.restoreBody(id: id, base: base)
        let r = try await hub.post("/api/settings/history/restore", body)
        await load()
        Store.shared.reload()
        return r
    }

    // ---- lua viewer & migration ----

    func readLua(_ file: String) async throws -> JSON {
        let q = file.addingPercentEncoding(withAllowedCharacters: .urlQueryAllowed) ?? file
        return try await hub.get("/api/settings/lua?file=\(q)")
    }

    func migratePreview() async throws -> JSON {
        try await hub.post("/api/settings/migrate", ["apply": false])
    }

    func migrateApply(settingsBase: String, luaBase: String) async throws -> JSON {
        let r = try await hub.post("/api/settings/migrate", [
            "apply": true,
            "settings_base": settingsBase,
            "lua_base": luaBase,
        ])
        await load()
        Store.shared.reload()
        return r
    }

    // ---- setup & write-only secrets ----

    func setSecret(name: String, value: String?, clear: Bool) async throws -> JSON {
        var body: [String: Any] = ["name": name, "clear": clear]
        if let value, !clear { body["value"] = value }
        let r = try await hub.post("/api/setup/secret", body)
        await load()
        Store.shared.reload()
        return r
    }

    func setupAction(_ path: String, body: [String: Any]) async throws -> JSON {
        let r = try await hub.post(path, body)
        await load()
        Store.shared.reload()
        return r
    }

    // ---- repo witnessed check dry-run ----

    func clearRepoCheckResult(slug: String, name: String) {
        checkTestResults[slug]?.removeValue(forKey: name)
    }

    func testRepoChecks(slug: String, check: String? = nil) async {
        guard testingChecks[slug] == nil else { return }
        testingChecks[slug] = check ?? "__all__"
        checkTestErrors[slug] = nil
        defer { testingChecks[slug] = nil }
        var body: [String: Any] = ["repo": slug]
        if let check { body["check"] = check }
        do {
            let raw = try await hub.rawPost("/api/settings/repos/test-checks", body, timeout: 1800)
            let parsed = (try? JSON.parse(raw.data)) ?? .null
            guard (200 ..< 300).contains(raw.status) else {
                let msg = parsed["error"]["message"].text ?? parsed["error"].text ?? String(decoding: raw.data, as: UTF8.self)
                checkTestErrors[slug] = msg.isEmpty ? "The hub answered \(raw.status)" : msg
                return
            }
            let head = parsed["head"].str ?? ""
            let dirty = parsed["dirty"].bool
            var byName = checkTestResults[slug] ?? [:]
            for item in parsed["results"].array {
                guard let name = item["name"].str else { continue }
                byName[name] = RepoCheckTestItem(
                    name: name,
                    command: item["command"].str ?? "",
                    required: item["required"].exists ? item["required"].bool : true,
                    ok: item["ok"].bool,
                    exit: item["exit"].int,
                    ms: item["ms"].int ?? 0,
                    output: item["output"].str ?? "",
                    head: head,
                    dirty: dirty,
                )
            }
            checkTestResults[slug] = byName
        } catch {
            checkTestErrors[slug] = Store.words(error)
        }
    }
}
