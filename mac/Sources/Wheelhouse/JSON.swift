import Foundation

/// A JSON value from the hub, read leniently: a missing or mistyped field
/// reads as nil (or empty), never as a failure that loses the whole answer.
enum JSON: Hashable, @unchecked Sendable {
    case null
    case bool(Bool)
    case number(Double)
    case string(String)
    case array([JSON])
    case object([String: JSON])

    init(any: Any?) {
        switch any {
        case nil, is NSNull: self = .null
        case let n as NSNumber:
            self = CFGetTypeID(n) == CFBooleanGetTypeID() ? .bool(n.boolValue) : .number(n.doubleValue)
        case let s as String: self = .string(s)
        case let a as [Any]: self = .array(a.map { JSON(any: $0) })
        case let o as [String: Any]: self = .object(o.mapValues { JSON(any: $0) })
        default: self = .null
        }
    }

    static func parse(_ data: Data) throws -> JSON {
        JSON(any: try JSONSerialization.jsonObject(with: data, options: [.fragmentsAllowed]))
    }

    subscript(key: String) -> JSON {
        if case let .object(o) = self { return o[key] ?? .null }
        return .null
    }

    subscript(i: Int) -> JSON {
        if case let .array(a) = self, a.indices.contains(i) { return a[i] }
        return .null
    }

    var str: String? {
        switch self {
        case let .string(s): s
        case let .number(n): n == n.rounded() ? String(Int(n)) : String(n)
        default: nil
        }
    }

    /// A string that's there and not blank.
    var text: String? { str.flatMap { $0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : $0 } }

    var int: Int? {
        switch self {
        case let .number(n): Int(n)
        case let .string(s): Int(s)
        default: nil
        }
    }

    var double: Double? {
        if case let .number(n) = self { return n }
        return nil
    }

    var bool: Bool {
        if case let .bool(b) = self { return b }
        return false
    }

    var array: [JSON] {
        if case let .array(a) = self { return a }
        return []
    }

    var object: [String: JSON]? {
        if case let .object(o) = self { return o }
        return nil
    }

    var isNull: Bool { self == .null }
    var exists: Bool { !isNull }
    var strings: [String] { array.compactMap(\.str) }

    /// Back to Foundation's types, to serialize.
    var any: Any {
        switch self {
        case .null: NSNull()
        case let .bool(b): b
        case let .number(n): n == n.rounded() && abs(n) < 1e15 ? Int(n) as Any : n
        case let .string(s): s
        case let .array(a): a.map(\.any)
        case let .object(o): o.mapValues(\.any)
        }
    }

    /// Indented, keys sorted: for reading.
    var pretty: String {
        guard JSONSerialization.isValidJSONObject(any) else { return str ?? "" }
        let data = (try? JSONSerialization.data(withJSONObject: any, options: [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes])) ?? Data()
        return String(decoding: data, as: UTF8.self)
    }
}

// ---- reading a big answer again, cheaply ----

/// The parsed values of the last answer's parts, by their bytes: a part of
/// the next answer with the same bytes is the same value, kept (not parsed
/// again, and equal to the last at once, its storage being the same).
typealias JSONMemo = [Data: JSON]

extension JSON {
    /// Parse `bytes`, a JSON object, reusing `memo`'s values for the parts
    /// that didn't change: each member of the object, and each element of
    /// the members named in `lists` (the dockets in /api/state, the entries
    /// on a docket's page). Returns the value, the next memo (this answer's
    /// parts), and the elements of `lists` that weren't in the memo, parsed
    /// anew. Nil when the bytes aren't an object it can split: parse them
    /// whole then.
    static func parse(_ bytes: Data, memo: JSONMemo, lists: Set<String>) throws -> (value: JSON, memo: JSONMemo, fresh: [JSON])? {
        let data = bytes.startIndex == 0 ? bytes : Data(bytes)
        guard let top = data.withUnsafeBytes({ JSONScan.members(of: $0) }) else { return nil }
        var next = JSONMemo(minimumCapacity: memo.count)
        var fresh: [JSON] = []
        var o: [String: JSON] = [:]
        for (key, r) in top {
            let slice = data[r]
            // A list goes element by element even when it's the same as
            // before, so its elements stay in the memo for the next answer.
            if !lists.contains(key), let v = memo[slice] {
                next[slice] = v
                o[key] = v
                continue
            }
            if lists.contains(key), let items = data.withUnsafeBytes({ JSONScan.elements(of: $0, in: r) }) {
                var list: [JSON] = []
                list.reserveCapacity(items.count)
                for i in items {
                    let part = data[i]
                    if let v = memo[part] {
                        list.append(v)
                        next[part] = v
                    } else {
                        let v = try JSON.parse(part)
                        list.append(v)
                        fresh.append(v)
                        next[part] = v
                    }
                }
                // Unchanged as a whole: its value from before (equal at once).
                let v = memo[slice] ?? JSON.array(list)
                next[slice] = v
                o[key] = v
                continue
            }
            let v = try JSON.parse(slice)
            next[slice] = v
            o[key] = v
        }
        return (.object(o), next, fresh)
    }
}

/// Finding the parts of JSON bytes without parsing them: where each member
/// of an object starts and ends, or each element of an array. Strings are
/// skipped whole (escapes and all), so a brace inside one is no brace.
enum JSONScan {
    private static let quote = UInt8(ascii: "\""), backslash = UInt8(ascii: "\\")
    private static let open = UInt8(ascii: "{"), close = UInt8(ascii: "}")
    private static let openList = UInt8(ascii: "["), closeList = UInt8(ascii: "]")
    private static let comma = UInt8(ascii: ","), colon = UInt8(ascii: ":")

    private static func space(_ c: UInt8) -> Bool { c == 0x20 || c == 0x0A || c == 0x0D || c == 0x09 }

    private static func skipSpace(_ b: UnsafeRawBufferPointer, _ i: inout Int, _ end: Int) {
        while i < end, space(b[i]) { i += 1 }
    }

    /// Just past the string starting at `i` (its opening quote).
    private static func stringEnd(_ b: UnsafeRawBufferPointer, _ i: Int, _ end: Int) -> Int? {
        var j = i + 1
        while j < end {
            let c = b[j]
            if c == backslash { j += 2; continue }
            if c == quote { return j + 1 }
            j += 1
        }
        return nil
    }

    /// Just past the value starting at `i`.
    static func valueEnd(_ b: UnsafeRawBufferPointer, _ i: Int, _ end: Int) -> Int? {
        guard i < end else { return nil }
        let c = b[i]
        if c == quote { return stringEnd(b, i, end) }
        if c == open || c == openList {
            var depth = 0
            var j = i
            while j < end {
                let x = b[j]
                if x == quote {
                    guard let e = stringEnd(b, j, end) else { return nil }
                    j = e
                    continue
                }
                if x == open || x == openList {
                    depth += 1
                } else if x == close || x == closeList {
                    depth -= 1
                    if depth == 0 { return j + 1 }
                }
                j += 1
            }
            return nil
        }
        // A number, true, false or null: up to what ends it.
        var j = i
        while j < end, !space(b[j]), b[j] != comma, b[j] != close, b[j] != closeList { j += 1 }
        return j > i ? j : nil
    }

    /// The members of the object that is the whole of `b`: each key, and
    /// where its value is. Nil if `b` isn't one object (and only that).
    static func members(of b: UnsafeRawBufferPointer) -> [(String, Range<Int>)]? {
        let end = b.count
        var i = 0
        skipSpace(b, &i, end)
        guard i < end, b[i] == open else { return nil }
        i += 1
        var out: [(String, Range<Int>)] = []
        skipSpace(b, &i, end)
        if i < end, b[i] == close {
            i += 1
        } else {
            while true {
                skipSpace(b, &i, end)
                guard i < end, b[i] == quote, let ke = stringEnd(b, i, end) else { return nil }
                let raw = UnsafeRawBufferPointer(rebasing: b[i ..< ke])
                let key: String
                if raw.contains(backslash) {
                    // An escaped key: as the parser reads it.
                    guard let k = (try? JSONSerialization.jsonObject(with: Data(raw), options: [.fragmentsAllowed])) as? String else { return nil }
                    key = k
                } else {
                    key = String(decoding: UnsafeRawBufferPointer(rebasing: b[i + 1 ..< ke - 1]), as: UTF8.self)
                }
                i = ke
                skipSpace(b, &i, end)
                guard i < end, b[i] == colon else { return nil }
                i += 1
                skipSpace(b, &i, end)
                guard let ve = valueEnd(b, i, end) else { return nil }
                out.append((key, i ..< ve))
                i = ve
                skipSpace(b, &i, end)
                guard i < end else { return nil }
                if b[i] == comma { i += 1; continue }
                guard b[i] == close else { return nil }
                i += 1
                break
            }
        }
        skipSpace(b, &i, end)
        return i == end ? out : nil
    }

    /// Where each element of the array at `r` in `b` is. Nil if it isn't one.
    static func elements(of b: UnsafeRawBufferPointer, in r: Range<Int>) -> [Range<Int>]? {
        let end = r.upperBound
        var i = r.lowerBound
        guard i < end, b[i] == openList else { return nil }
        i += 1
        var out: [Range<Int>] = []
        skipSpace(b, &i, end)
        if i < end, b[i] == closeList { return i + 1 == end ? out : nil }
        while true {
            skipSpace(b, &i, end)
            guard let ve = valueEnd(b, i, end) else { return nil }
            out.append(i ..< ve)
            i = ve
            skipSpace(b, &i, end)
            guard i < end else { return nil }
            if b[i] == comma { i += 1; continue }
            guard b[i] == closeList else { return nil }
            return i + 1 == end ? out : nil
        }
    }
}
