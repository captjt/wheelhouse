import Foundation

// M4 typed Swift models for Effects, Lineages & Checkpoints,
// Results, and M3 Pools/Grants/Invites parity.
// All enums carry `.other(String)` fallbacks so newer hubs never fail decoding.

// MARK: - Role results

struct FileRef: Hashable, Sendable, Codable, Identifiable {
    let path: String
    let digest: String
    let bytes: UInt64

    var id: String { "\(path):\(digest)" }

    var formattedBytes: String {
        if bytes < 1024 { return "\(bytes) B" }
        if bytes < 1024 * 1024 {
            let kb = Double(bytes) / 1024.0
            let s = String(format: "%.1f", kb)
            return "\(s.hasSuffix(".0") ? String(s.dropLast(2)) : s) KB"
        }
        let mb = Double(bytes) / (1024.0 * 1024.0)
        let s = String(format: "%.1f", mb)
        return "\(s.hasSuffix(".0") ? String(s.dropLast(2)) : s) MB"
    }
}

struct ResultView: Hashable, Sendable, Codable, Identifiable {
    let attempt: AttemptRef
    let name: String
    let version: UInt32
    let marker: String
    var files: [FileRef]
    let at: String

    var id: String { "\(attempt.run):\(attempt.n):\(name):\(version)" }

    enum CodingKeys: String, CodingKey { case attempt, name, version, marker, files, at }

    init(attempt: AttemptRef, name: String, version: UInt32, marker: String, files: [FileRef], at: String) {
        self.attempt = attempt
        self.name = name
        self.version = version
        self.marker = marker
        self.files = files
        self.at = at
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        attempt = try c.decode(AttemptRef.self, forKey: .attempt)
        name = try c.decode(String.self, forKey: .name)
        version = try c.decode(UInt32.self, forKey: .version)
        marker = try c.decode(String.self, forKey: .marker)
        files = try c.decodeIfPresent([FileRef].self, forKey: .files) ?? []
        at = try c.decode(String.self, forKey: .at)
    }
}

/// Grouping of runs on a docket by round (Review / Build address rounds).
struct RunGroup: Hashable, Sendable, Identifiable {
    let key: String
    let label: String?
    let round: Int?
    let runs: [RunState]

    var id: String { key }
}

extension RunState {
    /// Group runs by `role.round` when any run has a round (newest round first, reviewers before checker).
    static func groupedByRound(_ runs: [RunState]) -> [RunGroup] {
        let ordered = RunState.order(runs)
        guard ordered.contains(where: { $0.role.round != nil }) else {
            return ordered.isEmpty ? [] : [RunGroup(key: "all", label: nil, round: nil, runs: ordered)]
        }
        var byRound: [Int: [RunState]] = [:]
        var other: [RunState] = []
        for r in ordered {
            if let round = r.role.round {
                byRound[round, default: []].append(r)
            } else {
                other.append(r)
            }
        }
        func roleRank(_ kind: String) -> Int {
            switch kind {
            case "builder": 0
            case "reviewer": 1
            case "checker": 2
            default: 3
            }
        }
        var groups: [RunGroup] = byRound.keys.sorted(by: >).map { round in
            let list = (byRound[round] ?? []).sorted { a, b in
                let ra = roleRank(a.role.kind)
                let rb = roleRank(b.role.kind)
                if ra != rb { return ra < rb }
                return a.alias < b.alias
            }
            return RunGroup(key: "r\(round)", label: "Round \(round)", round: round, runs: list)
        }
        if !other.isEmpty {
            groups.append(RunGroup(key: "other", label: "Other runs", round: nil, runs: other))
        }
        return groups
    }
}

// MARK: - Effect ledger

enum EffectKind: Hashable, Sendable, Codable {
    case push, prCreate, reviewPost, commentReply, issueComment, reviewersRequest
    case other(String)

    var rawValue: String {
        switch self {
        case .push: "push"
        case .prCreate: "pr_create"
        case .reviewPost: "review_post"
        case .commentReply: "comment_reply"
        case .issueComment: "issue_comment"
        case .reviewersRequest: "reviewers_request"
        case let .other(s): s
        }
    }

    var label: String {
        switch self {
        case .push: "Push branch"
        case .prCreate: "Open pull request"
        case .reviewPost: "Post review"
        case .commentReply: "Reply to comment"
        case .issueComment: "Post comment"
        case .reviewersRequest: "Request reviewers"
        case let .other(s): s.replacingOccurrences(of: "_", with: " ")
        }
    }

    init(from decoder: Decoder) throws {
        let s = try decoder.singleValueContainer().decode(String.self)
        switch s {
        case "push": self = .push
        case "pr_create": self = .prCreate
        case "review_post": self = .reviewPost
        case "comment_reply": self = .commentReply
        case "issue_comment": self = .issueComment
        case "reviewers_request": self = .reviewersRequest
        default: self = .other(s)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(rawValue)
    }
}

enum EffectState: Hashable, Sendable, Codable {
    case proposed, authorized, sending, confirmed, unknown, denied, invalidated, failed
    case other(String)

    var rawValue: String {
        switch self {
        case .proposed: "proposed"
        case .authorized: "authorized"
        case .sending: "sending"
        case .confirmed: "confirmed"
        case .unknown: "unknown"
        case .denied: "denied"
        case .invalidated: "invalidated"
        case .failed: "failed"
        case let .other(s): s
        }
    }

    var isTerminal: Bool {
        switch self {
        case .confirmed, .denied, .invalidated, .failed: true
        default: false
        }
    }

    var tone: ExecutionTone {
        switch self {
        case .confirmed: .working
        case .sending, .authorized: .progress
        case .proposed, .unknown: .warn
        case .failed: .error
        case .denied, .invalidated, .other: .idle
        }
    }

    var sortRank: Int {
        switch self {
        case .unknown: 0
        case .failed: 1
        case .proposed: 2
        case .sending: 3
        case .authorized: 4
        case .invalidated: 5
        case .denied: 6
        case .confirmed: 7
        case .other: 8
        }
    }

    init(from decoder: Decoder) throws {
        let s = try decoder.singleValueContainer().decode(String.self)
        switch s {
        case "proposed": self = .proposed
        case "authorized": self = .authorized
        case "sending": self = .sending
        case "confirmed": self = .confirmed
        case "unknown": self = .unknown
        case "denied": self = .denied
        case "invalidated": self = .invalidated
        case "failed": self = .failed
        default: self = .other(s)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(rawValue)
    }
}

enum EffectAction: String, Hashable, Sendable, Codable, Identifiable {
    case authorize, deny, resolve, lookup, retry
    var id: String { rawValue }
}

enum EffectFilter: String, CaseIterable, Identifiable {
    case all, attention, pending, settled
    var id: String { rawValue }
    var label: String {
        switch self {
        case .all: "All"
        case .attention: "Needs attention"
        case .pending: "Pending"
        case .settled: "Settled"
        }
    }
}

struct EffectBasis: Hashable, Sendable, Codable {
    let kind: String
    var entry: String?
    let detail: String
}

enum ProviderReceipt: Hashable, Sendable, Codable {
    case pushed(branch: String, sha: String)
    case pr(number: UInt64, url: String, reused: Bool)
    case review(id: UInt64, url: String, state: String)
    case comment(id: UInt64, url: String)
    case requested(reviewers: [String])
    case other(kind: String)

    enum CodingKeys: String, CodingKey { case kind, branch, sha, number, url, reused, id, state, reviewers }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try c.decode(String.self, forKey: .kind)
        switch kind {
        case "pushed":
            self = .pushed(branch: try c.decode(String.self, forKey: .branch), sha: try c.decode(String.self, forKey: .sha))
        case "pr":
            self = .pr(
                number: try c.decode(UInt64.self, forKey: .number),
                url: try c.decode(String.self, forKey: .url),
                reused: try c.decodeIfPresent(Bool.self, forKey: .reused) ?? false
            )
        case "review":
            self = .review(
                id: try c.decode(UInt64.self, forKey: .id),
                url: try c.decode(String.self, forKey: .url),
                state: try c.decode(String.self, forKey: .state)
            )
        case "comment":
            self = .comment(id: try c.decode(UInt64.self, forKey: .id), url: try c.decode(String.self, forKey: .url))
        case "requested":
            self = .requested(reviewers: try c.decodeIfPresent([String].self, forKey: .reviewers) ?? [])
        default:
            self = .other(kind: kind)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case let .pushed(branch, sha):
            try c.encode("pushed", forKey: .kind)
            try c.encode(branch, forKey: .branch)
            try c.encode(sha, forKey: .sha)
        case let .pr(number, url, reused):
            try c.encode("pr", forKey: .kind)
            try c.encode(number, forKey: .number)
            try c.encode(url, forKey: .url)
            try c.encode(reused, forKey: .reused)
        case let .review(id, url, state):
            try c.encode("review", forKey: .kind)
            try c.encode(id, forKey: .id)
            try c.encode(url, forKey: .url)
            try c.encode(state, forKey: .state)
        case let .comment(id, url):
            try c.encode("comment", forKey: .kind)
            try c.encode(id, forKey: .id)
            try c.encode(url, forKey: .url)
        case let .requested(reviewers):
            try c.encode("requested", forKey: .kind)
            try c.encode(reviewers, forKey: .reviewers)
        case let .other(kind):
            try c.encode(kind, forKey: .kind)
        }
    }

    var summaryText: String {
        switch self {
        case let .pushed(branch, sha): "Pushed \(branch) at \(sha.prefix(7))"
        case let .pr(number, _, reused): reused ? "PR #\(number) (reused)" : "PR #\(number)"
        case let .review(id, _, state): "Review #\(id) (\(state))"
        case let .comment(id, _): "Comment #\(id)"
        case let .requested(reviewers): "Requested \(reviewers.joined(separator: ", "))"
        case let .other(kind): kind
        }
    }

    var linkURL: URL? {
        switch self {
        case let .pr(_, url, _), let .review(_, url, _), let .comment(_, url):
            URL(string: url)
        default:
            nil
        }
    }
}

struct LookupRecord: Hashable, Sendable, Codable, Identifiable {
    let at: String
    let found: String
    var detail: String?

    var id: String { "\(at):\(found):\(detail ?? "")" }
}

struct EffectGuidance: Hashable, Sendable {
    let tone: ExecutionTone
    let headline: String
    let body: String
    let next: String
}

struct EffectView: Hashable, Sendable, Codable, Identifiable {
    let effect: String
    let opKey: String
    let kind: EffectKind
    let controller: String
    let docket: String
    var run: String?
    let repo: String
    let target: String
    let payload: String
    let state: EffectState
    var basis: EffectBasis?
    let sends: UInt32
    var receipt: ProviderReceipt?
    var reason: String?
    var detail: String?
    var resolvedBy: String?
    var parent: String?
    var handledAt: String?
    let revision: UInt64
    var permitted: [EffectAction]
    let createdAt: String
    let updatedAt: String

    var id: String { effect }

    enum CodingKeys: String, CodingKey {
        case effect, kind, controller, docket, run, repo, target, payload, state, basis, sends, receipt, reason, detail, parent, revision, permitted
        case opKey = "op_key"
        case resolvedBy = "resolved_by"
        case handledAt = "handled_at"
        case createdAt = "created_at"
        case updatedAt = "updated_at"
    }

    init(
        effect: String,
        opKey: String,
        kind: EffectKind,
        controller: String,
        docket: String,
        run: String? = nil,
        repo: String,
        target: String,
        payload: String,
        state: EffectState,
        basis: EffectBasis? = nil,
        sends: UInt32 = 0,
        receipt: ProviderReceipt? = nil,
        reason: String? = nil,
        detail: String? = nil,
        resolvedBy: String? = nil,
        parent: String? = nil,
        handledAt: String? = nil,
        revision: UInt64 = 1,
        permitted: [EffectAction] = [],
        createdAt: String,
        updatedAt: String
    ) {
        self.effect = effect
        self.opKey = opKey
        self.kind = kind
        self.controller = controller
        self.docket = docket
        self.run = run
        self.repo = repo
        self.target = target
        self.payload = payload
        self.state = state
        self.basis = basis
        self.sends = sends
        self.receipt = receipt
        self.reason = reason
        self.detail = detail
        self.resolvedBy = resolvedBy
        self.parent = parent
        self.handledAt = handledAt
        self.revision = revision
        self.permitted = permitted
        self.createdAt = createdAt
        self.updatedAt = updatedAt
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        effect = try c.decode(String.self, forKey: .effect)
        opKey = try c.decode(String.self, forKey: .opKey)
        kind = try c.decode(EffectKind.self, forKey: .kind)
        controller = try c.decode(String.self, forKey: .controller)
        docket = try c.decode(String.self, forKey: .docket)
        run = try c.decodeIfPresent(String.self, forKey: .run)
        repo = try c.decode(String.self, forKey: .repo)
        target = try c.decode(String.self, forKey: .target)
        payload = try c.decode(String.self, forKey: .payload)
        state = try c.decode(EffectState.self, forKey: .state)
        basis = try c.decodeIfPresent(EffectBasis.self, forKey: .basis)
        sends = try c.decodeIfPresent(UInt32.self, forKey: .sends) ?? 0
        receipt = try c.decodeIfPresent(ProviderReceipt.self, forKey: .receipt)
        reason = try c.decodeIfPresent(String.self, forKey: .reason)
        detail = try c.decodeIfPresent(String.self, forKey: .detail)
        resolvedBy = try c.decodeIfPresent(String.self, forKey: .resolvedBy)
        parent = try c.decodeIfPresent(String.self, forKey: .parent)
        handledAt = try c.decodeIfPresent(String.self, forKey: .handledAt)
        revision = try c.decode(UInt64.self, forKey: .revision)
        let rawPermitted = try c.decodeIfPresent([String].self, forKey: .permitted) ?? []
        permitted = rawPermitted.compactMap(EffectAction.init(rawValue:))
        createdAt = try c.decode(String.self, forKey: .createdAt)
        updatedAt = try c.decode(String.self, forKey: .updatedAt)
    }

    static let suppressedReasons: Set<String> = [
        "retried",
        "newer_version",
        "draft_changed",
        "docket_closed",
        "head_moved",
        "parent_failed",
    ]

    /// Parse a versioned `op_key` (`<base>:v<n>` with canonical positive integer `n`).
    static func parseOpKey(_ opKey: String) -> (base: String, version: Int)? {
        guard let range = opKey.range(of: ":v", options: .backwards) else { return nil }
        let base = String(opKey[..<range.lowerBound])
        let ver = String(opKey[range.upperBound...])
        guard !base.isEmpty, !ver.isEmpty, let n = Int(ver), n >= 1, String(n) == ver else { return nil }
        return (base, n)
    }

    func isSuperseded(in all: [EffectView]) -> Bool {
        guard let parsed = Self.parseOpKey(opKey), !all.isEmpty else { return false }
        return all.contains { other in
            guard other.effect != effect, let o = Self.parseOpKey(other.opKey) else { return false }
            return o.base == parsed.base && o.version > parsed.version
        }
    }

    func hasChildren(in all: [EffectView]) -> Bool {
        all.contains { $0.parent == effect }
    }

    private var isSuppressedReason: Bool {
        (state == .failed || state == .invalidated) && reason.map { Self.suppressedReasons.contains($0) } == true
    }

    func effectivePermitted(in all: [EffectView] = []) -> [EffectAction] {
        let suppressRetry = isSuperseded(in: all) || isSuppressedReason
        return permitted.filter { !($0 == .retry && suppressRetry) }
    }

    func needsAttention(in all: [EffectView]) -> Bool {
        if isSuperseded(in: all) || isSuppressedReason { return false }
        if state == .invalidated { return permitted.contains(.retry) }
        return state == .unknown || state == .failed || state == .proposed
    }

    var needsAttention: Bool {
        needsAttention(in: [])
    }

    func matches(_ filter: EffectFilter, in all: [EffectView] = []) -> Bool {
        switch filter {
        case .all: true
        case .attention: needsAttention(in: all)
        case .pending: state == .proposed || state == .authorized || state == .sending || state == .unknown
        case .settled: state.isTerminal
        }
    }

    var guidance: EffectGuidance? {
        let what = kind.label.lowercased()
        let reasonWords = reason?.replacingOccurrences(of: "_", with: " ")
        switch state {
        case .unknown:
            let mayHave: String = switch kind {
            case .prCreate: "The pull request for \(target) may have opened on GitHub."
            case .push: "The push to \(target) may have reached GitHub."
            case .reviewPost: "The review on \(target) may have posted to GitHub."
            default: "The \(what) on \(target) may have reached GitHub."
            }
            let why: String = switch reason {
            case "publisher_restarted": "The publisher restarted while this request was in flight."
            case "restored": "This store was restored from backup, so Wheelhouse must check GitHub before sending again."
            default: "GitHub did not answer in time or the connection dropped."
            }
            let next = permitted.contains(.retry)
                ? "Absence was proved after \(sends) sends. Check GitHub, then Retry to propose a fresh version, Look again, or Resolve with what you see."
                : "Look on GitHub first. Run Look again to re-check GitHub now, or Resolve as confirmed or failed once you know what landed."
            return EffectGuidance(tone: .warn, headline: "Outcome unknown", body: "\(mayHave) \(why)", next: next)
        case .failed:
            let why = detail?.trimmingCharacters(in: .whitespacesAndNewlines).nilIfEmpty
                ?? (reasonWords.map { "Refused (\($0))." } ?? "GitHub refused this write.")
            let next = permitted.contains(.retry)
                ? (kind == .push
                    ? "Nothing was overwritten. Check the remote branch, rebase if needed, then Retry to propose a new version."
                    : "Nothing was written. Review the refusal above, then Retry to propose a fresh version.")
                : "Nothing was written. Check the docket for the next step."
            return EffectGuidance(tone: .error, headline: "Failed", body: why, next: next)
        case .proposed:
            return EffectGuidance(
                tone: .progress,
                headline: "Waiting for your approval",
                body: "Ready to \(what) on \(target). Nothing goes to GitHub until you authorize it.",
                next: "Review the target and payload digest, then Authorize to send or Deny to cancel."
            )
        case .invalidated:
            let why = detail?.trimmingCharacters(in: .whitespacesAndNewlines).nilIfEmpty
                ?? (reasonWords.map { "Invalidated: \($0)." } ?? "Preconditions changed before sending.")
            let next = permitted.contains(.retry)
                ? "Retry to re-render and propose a new version against the current state."
                : "This version was superseded or is no longer needed."
            return EffectGuidance(tone: .idle, headline: "Invalidated", body: why, next: next)
        default:
            return nil
        }
    }

    static func order(_ list: [EffectView]) -> [EffectView] {
        list.sorted { a, b in
            if a.state.sortRank != b.state.sortRank { return a.state.sortRank < b.state.sortRank }
            if a.createdAt != b.createdAt { return a.createdAt > b.createdAt }
            return a.effect > b.effect
        }
    }

    func actionLabel(_ action: EffectAction) -> String {
        switch action {
        case .authorize: "Authorize"
        case .deny: "Deny"
        case .lookup: "Look again"
        case .resolve: "Resolve"
        case .retry: "Retry"
        }
    }
}

struct EffectDetailResponse: Hashable, Sendable, Decodable {
    let effect: EffectView
    let lookups: [LookupRecord]

    enum CodingKeys: String, CodingKey { case lookups }

    init(effect: EffectView, lookups: [LookupRecord] = []) {
        self.effect = effect
        self.lookups = lookups
    }

    init(from decoder: Decoder) throws {
        effect = try EffectView(from: decoder)
        let c = try decoder.container(keyedBy: CodingKeys.self)
        lookups = try c.decodeIfPresent([LookupRecord].self, forKey: .lookups) ?? []
    }
}

struct EffectsListResponse: Hashable, Sendable, Decodable {
    let effects: [EffectView]
    var next: String?
}

// MARK: - Effect payload preview (`GET /api/v1/effects/{effect}/payload`)

struct ReviewInlineComment: Hashable, Sendable, Codable, Identifiable {
    var path: String?
    var line: Int?
    var startLine: Int?
    var side: String?
    var body: String?

    var id: String { "\(path ?? ""):\(startLine ?? 0):\(line ?? 0):\(body ?? "")" }

    enum CodingKeys: String, CodingKey {
        case path, line, side, body
        case startLine = "start_line"
    }
}

struct EffectReviewBody: Hashable, Sendable, Codable {
    var event: String?
    var body: String?
    var commitId: String?
    var comments: [ReviewInlineComment]

    enum CodingKeys: String, CodingKey {
        case event, body, comments
        case commitId = "commit_id"
    }

    init(event: String? = nil, body: String? = nil, commitId: String? = nil, comments: [ReviewInlineComment] = []) {
        self.event = event
        self.body = body
        self.commitId = commitId
        self.comments = comments
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        event = try c.decodeIfPresent(String.self, forKey: .event)
        body = try c.decodeIfPresent(String.self, forKey: .body)
        commitId = try c.decodeIfPresent(String.self, forKey: .commitId)
        comments = try c.decodeIfPresent([ReviewInlineComment].self, forKey: .comments) ?? []
    }

    var eventLabel: (label: String, tone: ExecutionTone) {
        switch (event ?? "").uppercased() {
        case "APPROVE": ("Approve", .working)
        case "REQUEST_CHANGES": ("Request changes", .warn)
        case "COMMENT": ("Comment", .progress)
        default: ((event?.isEmpty == false ? event! : "Review"), .idle)
        }
    }
}

enum EffectReviewersPr: Hashable, Sendable, Decodable {
    case number(UInt64)
    case fromParent(String)
    case unknown

    enum CodingKeys: String, CodingKey {
        case number
        case fromParent = "from_parent"
    }

    init(from decoder: Decoder) throws {
        if let single = try? decoder.singleValueContainer(), let n = try? single.decode(UInt64.self) {
            self = .number(n)
            return
        }
        if let c = try? decoder.container(keyedBy: CodingKeys.self) {
            if let n = try? c.decodeIfPresent(UInt64.self, forKey: .number) {
                self = .number(n)
                return
            }
            if let p = try? c.decodeIfPresent(String.self, forKey: .fromParent), !p.isEmpty {
                self = .fromParent(p)
                return
            }
        }
        self = .unknown
    }

    var displayLabel: String {
        switch self {
        case let .number(n): "#\(n)"
        case .fromParent: "PR opened by parent effect"
        case .unknown: "PR"
        }
    }
}

enum EffectPayload: Hashable, Sendable, Decodable {
    case push(repo: String, branch: String, newSha: String, bundle: String, lease: String?, rewrite: Bool)
    case prCreate(repo: String, base: String, branch: String, head: String, title: String, bodyDigest: String, draft: Bool, bodyText: String?, bodyMissing: Bool, bodyTruncated: Bool)
    case reviewPost(repo: String, pr: UInt64, head: String, marker: String, review: EffectReviewBody)
    case commentReply(repo: String, pr: UInt64, replyTo: UInt64, body: String)
    case issueComment(repo: String, number: UInt64, body: String)
    case reviewersRequest(repo: String, pr: EffectReviewersPr, reviewers: [String])
    case other(kind: String)

    enum CodingKeys: String, CodingKey {
        case kind, repo, branch, new, bundle, lease, rewrite
        case base, head, title, body, draft
        case bodyText = "body_text"
        case bodyMissing = "body_missing"
        case bodyTruncated = "body_truncated"
        case pr, marker, review
        case replyTo = "reply_to"
        case number, reviewers
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try c.decode(String.self, forKey: .kind)
        switch kind {
        case "push":
            self = .push(
                repo: try c.decode(String.self, forKey: .repo),
                branch: try c.decode(String.self, forKey: .branch),
                newSha: try c.decode(String.self, forKey: .new),
                bundle: try c.decodeIfPresent(String.self, forKey: .bundle) ?? "",
                lease: try c.decodeIfPresent(String.self, forKey: .lease),
                rewrite: try c.decodeIfPresent(Bool.self, forKey: .rewrite) ?? false
            )
        case "pr_create":
            self = .prCreate(
                repo: try c.decode(String.self, forKey: .repo),
                base: try c.decode(String.self, forKey: .base),
                branch: try c.decode(String.self, forKey: .branch),
                head: try c.decode(String.self, forKey: .head),
                title: try c.decode(String.self, forKey: .title),
                bodyDigest: try c.decodeIfPresent(String.self, forKey: .body) ?? "",
                draft: try c.decodeIfPresent(Bool.self, forKey: .draft) ?? false,
                bodyText: try c.decodeIfPresent(String.self, forKey: .bodyText),
                bodyMissing: try c.decodeIfPresent(Bool.self, forKey: .bodyMissing) ?? false,
                bodyTruncated: try c.decodeIfPresent(Bool.self, forKey: .bodyTruncated) ?? false
            )
        case "review_post":
            self = .reviewPost(
                repo: try c.decode(String.self, forKey: .repo),
                pr: try c.decode(UInt64.self, forKey: .pr),
                head: try c.decodeIfPresent(String.self, forKey: .head) ?? "",
                marker: try c.decodeIfPresent(String.self, forKey: .marker) ?? "",
                review: try c.decodeIfPresent(EffectReviewBody.self, forKey: .review) ?? EffectReviewBody()
            )
        case "comment_reply":
            self = .commentReply(
                repo: try c.decode(String.self, forKey: .repo),
                pr: try c.decode(UInt64.self, forKey: .pr),
                replyTo: try c.decode(UInt64.self, forKey: .replyTo),
                body: try c.decodeIfPresent(String.self, forKey: .body) ?? ""
            )
        case "issue_comment":
            self = .issueComment(
                repo: try c.decode(String.self, forKey: .repo),
                number: try c.decode(UInt64.self, forKey: .number),
                body: try c.decodeIfPresent(String.self, forKey: .body) ?? ""
            )
        case "reviewers_request":
            self = .reviewersRequest(
                repo: try c.decode(String.self, forKey: .repo),
                pr: try c.decode(EffectReviewersPr.self, forKey: .pr),
                reviewers: try c.decodeIfPresent([String].self, forKey: .reviewers) ?? []
            )
        default:
            self = .other(kind: kind)
        }
    }
}

struct EffectPayloadResponse: Hashable, Sendable, Decodable {
    let effect: String
    let kind: EffectKind
    let docket: String
    let repo: String
    let target: String
    let state: EffectState
    let digest: String
    let payload: EffectPayload
}

enum EffectResolveAs: String, Hashable, Sendable, CaseIterable, Identifiable {
    case confirmed, failed
    var id: String { rawValue }
    var label: String { "As \(rawValue)" }
}

struct EffectCommandDraft: Hashable, Sendable {
    let action: EffectAction
    var resolveAs: EffectResolveAs?
    var reason = ""
    var prNumber = ""
    var prUrl = ""

    var isReady: Bool {
        isReady(requirePrReceipt: false)
    }

    func isReady(for effect: EffectView, hasChildren: Bool) -> Bool {
        isReady(requirePrReceipt: effect.kind == .prCreate && hasChildren)
    }

    func isReady(requirePrReceipt: Bool) -> Bool {
        guard action == .resolve else { return true }
        guard let resolveAs else { return false }
        let trimmed = reason.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return false }
        if resolveAs == .confirmed {
            let numStr = prNumber.trimmingCharacters(in: .whitespacesAndNewlines)
            if requirePrReceipt, numStr.isEmpty { return false }
            if !numStr.isEmpty {
                guard let n = UInt64(numStr), n > 0 else { return false }
            }
        }
        return true
    }

    func requestBody(for effect: EffectView, commandId: String) -> [String: Any] {
        var body: [String: Any] = [
            "command_id": commandId,
            "action": action.rawValue,
            "expected_revision": effect.revision,
        ]
        let trimmedReason = reason.trimmingCharacters(in: .whitespacesAndNewlines)
        if action == .authorize, !trimmedReason.isEmpty {
            body["reason"] = trimmedReason
        }
        if action == .resolve, let resolveAs {
            body["as"] = resolveAs.rawValue
            body["reason"] = trimmedReason
            if resolveAs == .confirmed, effect.kind == .prCreate {
                let numStr = prNumber.trimmingCharacters(in: .whitespacesAndNewlines)
                if let n = UInt64(numStr), n > 0 {
                    let urlStr = prUrl.trimmingCharacters(in: .whitespacesAndNewlines).nilIfEmpty
                        ?? "https://github.com/\(effect.repo)/pull/\(n)"
                    body["receipt"] = [
                        "kind": "pr",
                        "number": n,
                        "url": urlStr,
                        "reused": false,
                    ] as [String: Any]
                }
            }
        }
        return body
    }
}

enum EffectCommandOutcome: Equatable, Sendable {
    case done(EffectView)
    case stale(message: String, detail: EffectDetailResponse?, again: Bool)
    case refused(code: String, message: String)
    case unknown(message: String)
}

// MARK: - Lineages & Checkpoints

enum LineageState: Hashable, Sendable, Codable {
    case live, moving, parked, ended
    case other(String)

    var rawValue: String {
        switch self {
        case .live: "live"
        case .moving: "moving"
        case .parked: "parked"
        case .ended: "ended"
        case let .other(s): s
        }
    }

    var tone: ExecutionTone {
        switch self {
        case .live: .working
        case .moving: .progress
        case .parked: .warn
        case .ended, .other: .idle
        }
    }

    init(from decoder: Decoder) throws {
        let s = try decoder.singleValueContainer().decode(String.self)
        switch s {
        case "live": self = .live
        case "moving": self = .moving
        case "parked": self = .parked
        case "ended": self = .ended
        default: self = .other(s)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(rawValue)
    }
}

struct ExcludedFile: Hashable, Sendable, Codable, Identifiable {
    let path: String
    let why: String

    var id: String { "\(path):\(why)" }
    var isNonIgnored: Bool { why != "ignored" }

    var whyLabel: String {
        switch why {
        case "ignored": "ignored by git"
        case "oversized": "over 25 MiB limit"
        case "symlink_outside": "symlink outside workspace"
        case "lfs": "Git LFS object"
        case "submodule": "submodule"
        case "hard_link": "hard link"
        case "special_file": "special file"
        case "unsafe_path": "unsafe path"
        default: why.replacingOccurrences(of: "_", with: " ")
        }
    }
}

struct LineageCheckpoint: Hashable, Sendable, Codable {
    let digest: String
    let tip: String
    let tree: String
    var excluded: [ExcludedFile]
    let creator: AttemptRef
    let at: String

    enum CodingKeys: String, CodingKey { case digest, tip, tree, excluded, creator, at }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        digest = try c.decode(String.self, forKey: .digest)
        tip = try c.decode(String.self, forKey: .tip)
        tree = try c.decode(String.self, forKey: .tree)
        excluded = try c.decodeIfPresent([ExcludedFile].self, forKey: .excluded) ?? []
        creator = try c.decode(AttemptRef.self, forKey: .creator)
        at = try c.decode(String.self, forKey: .at)
    }
}

struct LineageView: Hashable, Sendable, Codable, Identifiable {
    let lineage: String
    let repo: String
    let docket: String
    var worker: String?
    var label: String?
    let generation: UInt32
    let state: LineageState
    var reason: String?
    var lastWriter: AttemptRef?
    var checkpoint: LineageCheckpoint?
    let revision: UInt64

    var id: String { lineage }

    enum CodingKeys: String, CodingKey {
        case lineage, repo, docket, worker, label, generation, state, reason, checkpoint, revision
        case lastWriter = "last_writer"
    }

    var canMove: Bool { state == .live || state == .parked }
    var canRestoreFromBranch: Bool { state == .parked }
}

struct PreviewMove: Hashable, Sendable, Codable {
    let checkpoint: String
    let tip: String
    var excluded: [ExcludedFile]
    var lostAttempt: AttemptRef?
    let expectedCheckpoint: String

    enum CodingKeys: String, CodingKey {
        case checkpoint, tip, excluded
        case lostAttempt = "lost_attempt"
        case expectedCheckpoint = "expected_checkpoint"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        checkpoint = try c.decode(String.self, forKey: .checkpoint)
        tip = try c.decode(String.self, forKey: .tip)
        excluded = try c.decodeIfPresent([ExcludedFile].self, forKey: .excluded) ?? []
        lostAttempt = try c.decodeIfPresent(AttemptRef.self, forKey: .lostAttempt)
        expectedCheckpoint = try c.decode(String.self, forKey: .expectedCheckpoint)
    }
}

struct AcceptLoss: Hashable, Sendable, Codable {
    var checkpoint: String?
    let lostAttempt: AttemptRef

    enum CodingKeys: String, CodingKey {
        case checkpoint
        case lostAttempt = "lost_attempt"
    }

    var jsonObject: [String: Any] {
        var obj: [String: Any] = [
            "lost_attempt": ["run": lostAttempt.run, "n": lostAttempt.n],
        ]
        if let checkpoint { obj["checkpoint"] = checkpoint }
        return obj
    }
}

struct LostAttemptInfo: Hashable, Sendable {
    let attempt: AttemptRef
    let alias: String
    let owner: String
    let summary: String

    static func describe(_ attempt: AttemptRef, lineage: LineageView, runs: [RunState]) -> LostAttemptInfo {
        let run = runs.first { $0.run == attempt.run }
        let att = run?.attempts.first { $0.attempt.n == attempt.n }
        let alias = att?.alias ?? (run.map { "\($0.alias).\(attempt.n)" } ?? "\(attempt.run.prefix(8)).\(attempt.n)")
        let role = run?.role.displayText
        let worker = att?.workerLabel.nilIfEmpty ?? lineage.label?.nilIfEmpty ?? lineage.worker.map { String($0.prefix(8)) }
        let parts = [role, worker.map { "on \($0)" }].compactMap { $0 }
        let owner = parts.isEmpty ? "run \(attempt.run.prefix(8))" : parts.joined(separator: " ")
        return LostAttemptInfo(attempt: attempt, alias: alias, owner: owner, summary: "Attempt \(alias) (\(owner))")
    }
}

enum PreviewMoveOutcome: Equatable, Sendable {
    case ok(PreviewMove)
    case refused(code: String, message: String)
}

enum LineageCommandOutcome: Equatable, Sendable {
    case done(LineageView)
    case stale(message: String, lineage: LineageView?)
    case refused(code: String, message: String)
    case unknown(message: String)
}

struct LineageMoveState: Equatable, Sendable {
    static let refreshedNotice = "The lineage changed; the preview is refreshed."

    var preview: PreviewMove?
    var previewedRevision: UInt64?
    var acceptLossChecked = false
    var reason = ""
    var notice: String?

    var needsLossAck: Bool { preview?.lostAttempt != nil }
    var trimmedReason: String { reason.trimmingCharacters(in: .whitespacesAndNewlines) }

    mutating func recordPreview(_ preview: PreviewMove, forRevision revision: UInt64, keepNotice: Bool) {
        self.preview = preview
        previewedRevision = revision
        acceptLossChecked = false
        if !keepNotice { notice = nil }
    }

    mutating func clearPreview(keepNotice: Bool) {
        preview = nil
        previewedRevision = nil
        acceptLossChecked = false
        if !keepNotice { notice = nil }
    }

    /// Returns true when a held preview became stale and should be re-fetched.
    @discardableResult
    mutating func handleRevisionChange(to newRevision: UInt64) -> Bool {
        if let held = previewedRevision, held != newRevision {
            preview = nil
            previewedRevision = nil
            acceptLossChecked = false
            notice = Self.refreshedNotice
            return true
        }
        if previewedRevision == nil, acceptLossChecked {
            acceptLossChecked = false
        }
        return false
    }

    mutating func handleStaleMove() {
        preview = nil
        previewedRevision = nil
        acceptLossChecked = false
        notice = Self.refreshedNotice
    }

    func canSubmit(currentRevision: UInt64, loadingPreview: Bool, submitting: Bool) -> Bool {
        guard preview != nil,
              previewedRevision == currentRevision,
              !loadingPreview,
              !submitting,
              !trimmedReason.isEmpty
        else { return false }
        return !needsLossAck || acceptLossChecked
    }

    static func offersRestoreFromBranch(for lineage: LineageView, previewErrorCode _: String, previewErrorMessage _: String) -> Bool {
        lineage.canRestoreFromBranch
    }
}

struct LineageRestoreState: Equatable, Sendable {
    var branch = ""
    var reason = ""
    var acceptLossChecked = false
    var trackedRevision: UInt64
    var trackedLastWriter: AttemptRef?

    init(lineage: LineageView) {
        trackedRevision = lineage.revision
        trackedLastWriter = lineage.lastWriter
    }

    /// Only the lineage's recorded `last_writer` may be named as the lost attempt.
    static func lostAttempt(for lineage: LineageView) -> AttemptRef? {
        lineage.lastWriter
    }

    var trimmedReason: String { reason.trimmingCharacters(in: .whitespacesAndNewlines) }

    /// Reset loss acceptance whenever revision or last writer changes.
    mutating func sync(with lineage: LineageView) {
        if lineage.revision != trackedRevision || lineage.lastWriter != trackedLastWriter {
            trackedRevision = lineage.revision
            trackedLastWriter = lineage.lastWriter
            acceptLossChecked = false
        }
    }

    func canSubmit(for lineage: LineageView, submitting: Bool) -> Bool {
        guard lineage.lastWriter != nil,
              lineage.revision == trackedRevision,
              lineage.lastWriter == trackedLastWriter,
              acceptLossChecked,
              !trimmedReason.isEmpty,
              !submitting
        else { return false }
        return true
    }
}

// MARK: - M3 Parity: Pools, Grants, Invites & Placement submission

struct PoolsListResponse: Hashable, Sendable, Decodable {
    let pools: [PoolView]
}

struct PoolDraft: Hashable, Sendable {
    var name = ""
    var description = ""
    var projects = ""
    var roles: Set<String> = []

    static let allRoles = ["agent", "reviewer", "checker", "builder", "helper"]

    static func poolNameOk(_ name: String) -> Bool {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed.count <= 32, let first = trimmed.unicodeScalars.first else { return false }
        let firstOk = (first.value >= 97 && first.value <= 122) || (first.value >= 48 && first.value <= 57)
        guard firstOk else { return false }
        return trimmed.unicodeScalars.allSatisfy {
            ($0.value >= 97 && $0.value <= 122) || ($0.value >= 48 && $0.value <= 57) || $0 == "-"
        }
    }

    static func projectPatternOk(_ pattern: String) -> Bool {
        let s = pattern.trimmingCharacters(in: .whitespacesAndNewlines)
        if s == "*" { return true }
        let parts = s.split(separator: "/", omittingEmptySubsequences: false)
        guard parts.count == 2 else { return false }
        let owner = String(parts[0])
        let name = String(parts[1])
        func partOk(_ x: String) -> Bool {
            !x.isEmpty && x.count <= 100 && x.unicodeScalars.allSatisfy {
                CharacterSet.alphanumerics.contains($0) || $0 == "." || $0 == "_" || $0 == "-"
            }
        }
        return partOk(owner) && (name == "*" || partOk(name))
    }

    static func from(_ pool: PoolView) -> PoolDraft {
        PoolDraft(
            name: pool.name,
            description: pool.description ?? "",
            projects: pool.projects.joined(separator: ", "),
            roles: Set(pool.roles)
        )
    }

    func problem(editing: Bool) -> String? {
        if !editing {
            let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
            if trimmed.isEmpty { return "Enter a pool name." }
            if !Self.poolNameOk(trimmed) {
                return "Pool names use 1 to 32 lowercase letters, digits, and dashes."
            }
        }
        if let bad = parsedProjects.first(where: { !Self.projectPatternOk($0) }) {
            return "\"\(bad)\" is not a project pattern: use *, owner/*, or owner/name."
        }
        return nil
    }

    var parsedProjects: [String] {
        projects
            .split(whereSeparator: { $0 == "," || $0.isWhitespace })
            .map { String($0).trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
    }

    func requestBody(commandId: String, expectedRevision: UInt64?, editing: Bool) -> [String: Any] {
        var body: [String: Any] = [
            "command_id": commandId,
            "projects": parsedProjects,
            "roles": Self.allRoles.filter { roles.contains($0) },
        ]
        let desc = description.trimmingCharacters(in: .whitespacesAndNewlines)
        if editing {
            body["description"] = desc
        } else if !desc.isEmpty {
            body["description"] = desc
        }
        if let expectedRevision {
            body["expected_revision"] = expectedRevision
        }
        return body
    }
}

enum PoolCommandOutcome: Equatable, Sendable {
    case done(PoolView?)
    case stale(message: String)
    case refused(code: String, message: String)
    case unknown(message: String)
}

struct GrantDraft: Hashable, Sendable {
    var projects = ""
    var roles: Set<String> = []
    var pools: Set<String> = []
    var labels = ""
    var maxSlots = ""
    var reason = ""

    static func from(_ grant: WorkerGrant) -> GrantDraft {
        let slotsStr = (grant.maxSlots == 0 || grant.maxSlots >= 4_294_967_295) ? "0" : "\(grant.maxSlots)"
        return GrantDraft(
            projects: grant.projects.joined(separator: ", "),
            roles: Set(grant.roles.isEmpty ? ["agent"] : grant.roles),
            pools: Set(grant.pools),
            labels: grant.labels.joined(separator: ", "),
            maxSlots: slotsStr,
            reason: ""
        )
    }

    var problem: String? {
        if roles.isEmpty {
            return "Pick at least one role this worker may run."
        }
        if let badProj = Self.splitList(projects).first(where: { !PoolDraft.projectPatternOk($0) }) {
            return "\"\(badProj)\" is not a project pattern: use *, owner/*, or owner/name."
        }
        if let badLabel = Self.splitList(labels).first(where: { !PoolDraft.poolNameOk($0) }) {
            return "\"\(badLabel)\" is not a label: 1 to 32 lowercase letters, digits, and dashes."
        }
        let trimmed = maxSlots.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.isEmpty {
            guard let n = Int(trimmed), n >= 0, n <= 256 else {
                return "Slot limit must be a whole number from 0 to 256 (0 for no limit)."
            }
        }
        return nil
    }

    static func splitList(_ s: String) -> [String] {
        var seen = Set<String>()
        return s
            .split(whereSeparator: { $0 == "," || $0.isWhitespace })
            .map { String($0).trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty && seen.insert($0).inserted }
    }

    func requestBody(worker: WorkerView, commandId: String) -> [String: Any] {
        let parsedSlots = UInt32(maxSlots.trimmingCharacters(in: .whitespacesAndNewlines)) ?? 0
        let grantObj: [String: Any] = [
            "projects": Self.splitList(projects),
            "roles": PoolDraft.allRoles.filter { roles.contains($0) },
            "pools": pools.sorted(),
            "labels": Self.splitList(labels),
            "max_slots": parsedSlots,
        ]
        var body: [String: Any] = [
            "command_id": commandId,
            "action": "grant",
            "expected_enrollment": worker.enrollment,
            "grant": grantObj,
        ]
        let trimmedReason = reason.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmedReason.isEmpty {
            body["reason"] = trimmedReason
        }
        return body
    }
}

/// Validation and normalization for sandbox provider grants and invites
/// (pools are `<label>:<template>` or bare `<template>` normalized to `<label>:<template>`).
struct ProviderGrantDraft: Hashable, Sendable {
    var projects = ""
    var roles: Set<String> = ["agent"]
    var pools = ""
    var labels = ""
    var maxSlots = ""
    var reason = ""

    static func from(_ grant: WorkerGrant) -> ProviderGrantDraft {
        let slotsStr = (grant.maxSlots == 0 || grant.maxSlots >= 4_294_967_295) ? "0" : "\(grant.maxSlots)"
        return ProviderGrantDraft(
            projects: grant.projects.joined(separator: ", "),
            roles: Set(grant.roles.isEmpty ? ["agent"] : grant.roles),
            pools: grant.pools.joined(separator: ", "),
            labels: grant.labels.joined(separator: ", "),
            maxSlots: slotsStr,
            reason: ""
        )
    }

    /// Check one provider pool token (`<label>:<template>` or bare `<template>`).
    static func parsePoolToken(providerLabel: String, raw: String) -> Result<String, PoolTokenError> {
        let lbl = providerLabel.trimmingCharacters(in: .whitespacesAndNewlines)
        let tok = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !tok.isEmpty else { return .failure(PoolTokenError("Pool name cannot be empty.")) }
        if let colon = tok.firstIndex(of: ":") {
            let prov = String(tok[..<colon])
            let tpl = String(tok[tok.index(after: colon)...])
            if lbl.isEmpty || prov != lbl || !PoolDraft.poolNameOk(tpl) {
                let shown = lbl.isEmpty ? "<name>" : lbl
                return .failure(PoolTokenError("\"\(tok)\" is not a pool of provider \(shown): use \(shown):<template>."))
            }
            return .success("\(prov):\(tpl)")
        }
        guard PoolDraft.poolNameOk(tok) else {
            return .failure(PoolTokenError("\"\(tok)\" is not a pool template: 1 to 32 lowercase letters, digits, and dashes."))
        }
        return .success(lbl.isEmpty ? tok : "\(lbl):\(tok)")
    }

    struct PoolTokenError: Error, Equatable, Sendable {
        let message: String
        init(_ message: String) { self.message = message }
    }

    static func normalizePools(providerLabel: String, raw: String) -> [String] {
        var out: [String] = []
        for tok in GrantDraft.splitList(raw) {
            if case let .success(pool) = parsePoolToken(providerLabel: providerLabel, raw: tok),
               !out.contains(pool)
            {
                out.append(pool)
            }
        }
        return out
    }

    func problem(providerLabel: String) -> String? {
        if roles.isEmpty {
            return "Pick at least one role this provider may run."
        }
        if let badProj = GrantDraft.splitList(projects).first(where: { !PoolDraft.projectPatternOk($0) }) {
            return "\"\(badProj)\" is not a project pattern: use *, owner/*, or owner/name."
        }
        for tok in GrantDraft.splitList(pools) {
            if case let .failure(err) = Self.parsePoolToken(providerLabel: providerLabel, raw: tok) {
                return err.message
            }
        }
        if let badLabel = GrantDraft.splitList(labels).first(where: { !PoolDraft.poolNameOk($0) }) {
            return "\"\(badLabel)\" is not a label: 1 to 32 lowercase letters, digits, and dashes."
        }
        let trimmed = maxSlots.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.isEmpty {
            guard let n = Int(trimmed), n >= 0 else {
                return "Slots must be 0 (unlimited) or a positive whole number."
            }
        }
        return nil
    }
}

struct InviteControlInfo: Hashable, Sendable, Codable {
    var id: String?
    var fingerprint: String?
    var endpoint: String?
}

struct WorkerInviteResponse: Hashable, Sendable, Codable {
    let invite: String
    let code: String
    let expiresAt: String
    var control: InviteControlInfo?
    var controlUrl: String?
    var controlFingerprint: String?
    var rotates: String?

    enum CodingKeys: String, CodingKey {
        case invite, code, control, rotates
        case expiresAt = "expires_at"
        case controlUrl = "control_url"
        case controlFingerprint = "control_fingerprint"
    }

    var resolvedEndpoint: String {
        control?.endpoint?.trimmingCharacters(in: .whitespacesAndNewlines).nilIfEmpty
            ?? controlUrl?.trimmingCharacters(in: .whitespacesAndNewlines).nilIfEmpty
            ?? ""
    }

    var resolvedFingerprint: String {
        control?.fingerprint?.trimmingCharacters(in: .whitespacesAndNewlines).nilIfEmpty
            ?? controlFingerprint?.trimmingCharacters(in: .whitespacesAndNewlines).nilIfEmpty
            ?? ""
    }

    var cliCommand: String {
        if rotates != nil {
            return "wh worker rotate"
        }
        let ep = resolvedEndpoint.isEmpty ? "https://<this Mac>.<tailnet>.ts.net:7500" : resolvedEndpoint
        return "wh worker enroll --server \(ep)"
    }
}

struct RunAcceptedResponse: Hashable, Sendable, Codable {
    let run: RunState
}

private extension String {
    var nilIfEmpty: String? {
        isEmpty ? nil : self
    }
}
