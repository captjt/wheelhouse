import Foundation

/// The hub's HTTP API (src/server.rs), on this Mac by default.
struct HubError: LocalizedError {
    let message: String
    /// The HTTP status it came with (409: refused as things stand).
    var status = 0
    /// Parsed JSON body when the hub returned structured error fields (409 conflicts, hash/text, 422 line/column).
    var body: JSON = .null
    var errorDescription: String? { message }
}

final class HubClient: @unchecked Sendable {
    /// :7500, or the dev hub's for Wheelhouse Dev (Flavor).
    static let defaultAddress = Flavor.defaultHub

    /// Non-empty `WH_APP_HUB` override from process environment, if set.
    var envOverrideAddress: String? {
        guard let raw = ProcessInfo.processInfo.environment["WH_APP_HUB"]?.trimmingCharacters(in: .whitespacesAndNewlines),
              !raw.isEmpty
        else { return nil }
        return raw
    }

    /// True when `WH_APP_HUB` is set in the environment and overrides `@AppStorage("hubAddress")`.
    var isEnvOverride: Bool { envOverrideAddress != nil }

    /// Where the hub answers: Settings › Hub, or `WH_APP_HUB` (for a second hub).
    var base: URL {
        let s = envOverrideAddress ?? UserDefaults.standard.string(forKey: "hubAddress") ?? Self.defaultAddress
        return URL(string: s.trimmingCharacters(in: CharacterSet(charactersIn: "/ "))) ?? URL(string: Self.defaultAddress)!
    }

    /// True iff `url`'s host is loopback (`127.0.0.1`, `localhost`, or `::1`).
    static func isLocal(url: URL) -> Bool {
        guard let host = url.host?.lowercased().trimmingCharacters(in: CharacterSet(charactersIn: "[]")) else {
            return false
        }
        return host == "127.0.0.1" || host == "localhost" || host == "::1"
    }

    /// True when connected to a hub running on this Mac (loopback), false for a remote control plane.
    var isLocalHub: Bool { Self.isLocal(url: base) }

    /// SSE endpoint path: only sends `?client=mac` when connected to a local loopback hub
    /// so a remote MacBook client never suppresses the remote control plane's own notifications.
    static func eventsPath(notifies: Bool, isLocalHub: Bool) -> String {
        (notifies && isLocalHub) ? "/api/events?client=mac" : "/api/events"
    }

    func eventsPath(notifies: Bool) -> String {
        Self.eventsPath(notifies: notifies, isLocalHub: isLocalHub)
    }

    private let session: URLSession = {
        let c = URLSessionConfiguration.ephemeral
        c.timeoutIntervalForRequest = 20
        c.httpAdditionalHeaders = ["Accept": "application/json"]
        return URLSession(configuration: c)
    }()

    /// Writes that take as long as GitHub does (posting a review and its
    /// replies is a call every couple of seconds): the hub finishes them
    /// either way, but the app shouldn't call one failed that isn't.
    private let patient: URLSession = {
        let c = URLSessionConfiguration.ephemeral
        c.timeoutIntervalForRequest = 300
        c.httpAdditionalHeaders = ["Accept": "application/json"]
        return URLSession(configuration: c)
    }()

    /// Reads polled as things change (`fetch`): no cache of its own, so the
    /// hub's 304 comes through as itself, and a big answer isn't kept twice.
    private let fresh: URLSession = {
        let c = URLSessionConfiguration.ephemeral
        c.timeoutIntervalForRequest = 20
        c.urlCache = nil
        c.requestCachePolicy = .reloadIgnoringLocalCacheData
        c.httpAdditionalHeaders = ["Accept": "application/json"]
        return URLSession(configuration: c)
    }()

    /// Long-poll session for `/api/v1/changes?wait_ms=25000` (35 s request timeout).
    private let longPoll: URLSession = {
        let c = URLSessionConfiguration.ephemeral
        c.timeoutIntervalForRequest = 35
        c.urlCache = nil
        c.requestCachePolicy = .reloadIgnoringLocalCacheData
        c.httpAdditionalHeaders = ["Accept": "application/json"]
        return URLSession(configuration: c)
    }()

    /// The event stream waits on the hub's keep-alives; it gets its own session.
    private let streaming: URLSession = {
        let c = URLSessionConfiguration.ephemeral
        c.timeoutIntervalForRequest = 45
        c.timeoutIntervalForResource = .infinity
        return URLSession(configuration: c)
    }()

    func url(_ path: String) -> URL {
        URL(string: base.absoluteString + path) ?? base
    }

    /// `slow`: a read the hub may take a while over (a recap's first read
    /// of the agents' transcripts).
    func data(_ path: String, slow: Bool = false) async throws -> Data {
        let (data, res) = try await (slow ? patient : session).data(from: url(path))
        try check(res, data)
        return data
    }

    func get(_ path: String, slow: Bool = false) async throws -> JSON {
        try JSON.parse(try await data(path, slow: slow))
    }

    func text(_ path: String) async throws -> String {
        String(decoding: try await data(path), as: UTF8.self)
    }

    /// What a read polled as things change found: the same as before (the
    /// hub answered 304 to the last answer's ETag), or an answer.
    enum Fetched: Sendable {
        case same
        case new(Data, tag: String?)
    }

    /// Read `path` again, sending the last answer's ETag: a hub that keeps
    /// them answers 304 when nothing changed. One that doesn't answers in
    /// full, and the caller compares the bytes with the last.
    func fetch(_ path: String, etag: String?) async throws -> Fetched {
        var req = URLRequest(url: url(path))
        if let etag { req.setValue(etag, forHTTPHeaderField: "If-None-Match") }
        let (data, res) = try await fresh.data(for: req)
        let h = res as? HTTPURLResponse
        if h?.statusCode == 304 { return .same }
        try check(res, data)
        return .new(data, tag: h?.value(forHTTPHeaderField: "ETag"))
    }

    @discardableResult
    func post(_ path: String, _ body: [String: Any] = [:], slow: Bool = false) async throws -> JSON {
        var req = URLRequest(url: url(path))
        req.httpMethod = "POST"
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        // Writes must carry this header; it's how the hub refuses other sites.
        req.setValue("mac", forHTTPHeaderField: "X-Wheelhouse")
        req.httpBody = try Self.encodeJSONBody(body)
        let (data, res) = try await (slow ? patient : session).data(for: req)
        try check(res, data)
        return (try? JSON.parse(data)) ?? .null
    }

    private func check(_ res: URLResponse, _ data: Data) throws {
        guard let h = res as? HTTPURLResponse, !(200 ..< 300).contains(h.statusCode) else { return }
        let parsed = (try? JSON.parse(data)) ?? .null
        let msg = parsed["error"]["message"].text ?? parsed["error"].text ?? String(decoding: data, as: UTF8.self)
        throw HubError(message: msg.isEmpty ? "The hub answered \(h.statusCode)" : msg, status: h.statusCode, body: parsed)
    }

    /// Raw HTTP response for typed owner-API v1 calls that inspect status codes
    /// directly (410 cursor_expired, 409 stale_revision, 422 invalid_spec).
    struct RawResponse: Sendable {
        let status: Int
        let data: Data
        let etag: String?
    }

    func rawGet(_ path: String, longPoll isLongPoll: Bool = false) async throws -> RawResponse {
        var req = URLRequest(url: url(path))
        req.httpMethod = "GET"
        req.setValue("application/json", forHTTPHeaderField: "Accept")
        let (data, res) = try await (isLongPoll ? longPoll : fresh).data(for: req)
        let h = res as? HTTPURLResponse
        return RawResponse(status: h?.statusCode ?? 0, data: data, etag: h?.value(forHTTPHeaderField: "ETag"))
    }

    func rawPost(_ path: String, _ body: [String: Any], timeout: TimeInterval = 30) async throws -> RawResponse {
        try await rawWrite(method: "POST", path: path, body: body, timeout: timeout)
    }

    func rawPut(_ path: String, _ body: [String: Any], timeout: TimeInterval = 30) async throws -> RawResponse {
        try await rawWrite(method: "PUT", path: path, body: body, timeout: timeout)
    }

    func rawPatch(_ path: String, _ body: [String: Any], timeout: TimeInterval = 30) async throws -> RawResponse {
        try await rawWrite(method: "PATCH", path: path, body: body, timeout: timeout)
    }

    func rawDelete(_ path: String, _ body: [String: Any]? = nil, timeout: TimeInterval = 30) async throws -> RawResponse {
        try await rawWrite(method: "DELETE", path: path, body: body, timeout: timeout)
    }

    private func rawWrite(method: String, path: String, body: [String: Any]?, timeout: TimeInterval) async throws -> RawResponse {
        var req = URLRequest(url: url(path))
        req.httpMethod = method
        req.timeoutInterval = timeout
        req.setValue("application/json", forHTTPHeaderField: "Accept")
        req.setValue("mac", forHTTPHeaderField: "X-Wheelhouse")
        if let body {
            req.setValue("application/json", forHTTPHeaderField: "Content-Type")
            req.httpBody = try Self.encodeJSONBody(body)
        }
        let (data, res) = try await fresh.data(for: req)
        let h = res as? HTTPURLResponse
        return RawResponse(status: h?.statusCode ?? 0, data: data, etag: h?.value(forHTTPHeaderField: "ETag"))
    }

    nonisolated static func encodeJSONBody(_ body: [String: Any]) throws -> Data {
        try JSONSerialization.data(withJSONObject: body, options: [.sortedKeys])
    }

    /// What changes, as it happens: the hub's server-sent events, one JSON
    /// value each. `notifies`: the app posts the Mac's notifications (macOS
    /// lets it, and they're on), so the hub posts none of its own.
    func events(notifies: Bool) -> AsyncThrowingStream<JSON, Error> {
        let path = eventsPath(notifies: notifies)
        return AsyncThrowingStream { cont in
            let task = Task {
                do {
                    var req = URLRequest(url: url(path))
                    req.setValue("text/event-stream", forHTTPHeaderField: "Accept")
                    let (bytes, res) = try await streaming.bytes(for: req)
                    if let h = res as? HTTPURLResponse, h.statusCode != 200 {
                        throw HubError(message: "The hub answered \(h.statusCode)")
                    }
                    cont.yield(.object(["type": .string("open")]))
                    for try await line in bytes.lines {
                        guard line.hasPrefix("data:") else { continue }
                        let payload = line.dropFirst(5).trimmingCharacters(in: .whitespaces)
                        cont.yield((try? JSON.parse(Data(payload.utf8))) ?? .null)
                    }
                    cont.finish()
                } catch {
                    cont.finish(throwing: error)
                }
            }
            cont.onTermination = { _ in task.cancel() }
        }
    }
}
