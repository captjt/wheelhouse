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

    static func docConflictFrom409(_ error: HubError) -> DocNotice? {
        guard error.status == 409, let hash = error.body["hash"].str, let text = error.body["text"].str else { return nil }
        return .conflict(hash: hash, text: text)
    }
}

/// Settings' state: the hub's view of it, and what each change said.
@Observable @MainActor
final class SettingsModel {
    private(set) var view: JSON?
    private(set) var schema: JSON?
    private(set) var loadError: String?
    /// A change's error, by what caused it: shown beside that control.
    var errors: [String: String] = [:]
    /// Per-control compare-and-set conflict notices ("Changed elsewhere to X: Keep mine / Use theirs").
    var conflicts: [String: (conflict: SettingsLive.FieldConflict, retryPatch: [String: Any]?)] = [:]
    /// What a change did that's worth a word, by key.
    var notes: [String: String] = [:]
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

    func load() async {
        do {
            async let v = hub.get("/api/settings")
            async let s = try? hub.get("/api/settings/schema")
            view = try await v
            schema = await s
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
            schema = try? await hub.get("/api/settings/schema")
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
}
