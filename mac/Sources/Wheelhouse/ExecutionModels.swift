import Foundation

// Typed Swift models for Fleet v2 runs, attempts, workers, the change feed,
// placement explanations and attention items. Unknown fields are ignored by JSONDecoder, and enums that
// may gain cases on a newer hub carry an `.other(String)` fallback so newer
// servers never break decoding.

// MARK: - Formatting helpers

private func words(_ s: String) -> String {
    s.replacingOccurrences(of: "_", with: " ")
}

/// Visual tone for a run or worker chip, mapped to Kumo colors in views.
enum ExecutionTone: Equatable, Hashable, Sendable {
    case working, progress, warn, error, done, idle
}

// MARK: - Run & Attempt models

enum Desired: Hashable, Sendable, Codable {
    case run
    case cancel
    case other(String)

    var rawValue: String {
        switch self {
        case .run: "run"
        case .cancel: "cancel"
        case let .other(s): s
        }
    }

    init(from decoder: Decoder) throws {
        let s = try decoder.singleValueContainer().decode(String.self)
        switch s {
        case "run": self = .run
        case "cancel": self = .cancel
        default: self = .other(s)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(rawValue)
    }
}

enum RunStatus: Hashable, Sendable, Codable {
    case queued, placing, starting, running, waiting, suspended, waking, finishing, uncertain, stopping, ended
    case other(String)

    var rawValue: String {
        switch self {
        case .queued: "queued"
        case .placing: "placing"
        case .starting: "starting"
        case .running: "running"
        case .waiting: "waiting"
        case .suspended: "suspended"
        case .waking: "waking"
        case .finishing: "finishing"
        case .uncertain: "uncertain"
        case .stopping: "stopping"
        case .ended: "ended"
        case let .other(s): s
        }
    }

    init(from decoder: Decoder) throws {
        let s = try decoder.singleValueContainer().decode(String.self)
        switch s {
        case "queued": self = .queued
        case "placing": self = .placing
        case "starting": self = .starting
        case "running": self = .running
        case "waiting": self = .waiting
        case "suspended": self = .suspended
        case "waking": self = .waking
        case "finishing": self = .finishing
        case "uncertain": self = .uncertain
        case "stopping": self = .stopping
        case "ended": self = .ended
        default: self = .other(s)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(rawValue)
    }
}

enum AttemptPhase: Hashable, Sendable, Codable {
    case offered, reserved, preparing, starting, running, waiting, suspended, waking, finishing, stopping, unknown, quarantined, ended
    case other(String)

    var rawValue: String {
        switch self {
        case .offered: "offered"
        case .reserved: "reserved"
        case .preparing: "preparing"
        case .starting: "starting"
        case .running: "running"
        case .waiting: "waiting"
        case .suspended: "suspended"
        case .waking: "waking"
        case .finishing: "finishing"
        case .stopping: "stopping"
        case .unknown: "unknown"
        case .quarantined: "quarantined"
        case .ended: "ended"
        case let .other(s): s
        }
    }

    init(from decoder: Decoder) throws {
        let s = try decoder.singleValueContainer().decode(String.self)
        switch s {
        case "offered": self = .offered
        case "reserved": self = .reserved
        case "preparing": self = .preparing
        case "starting": self = .starting
        case "running": self = .running
        case "waiting": self = .waiting
        case "suspended": self = .suspended
        case "waking": self = .waking
        case "finishing": self = .finishing
        case "stopping": self = .stopping
        case "unknown": self = .unknown
        case "quarantined": self = .quarantined
        case "ended": self = .ended
        default: self = .other(s)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(rawValue)
    }
}

enum RunOutcome: Hashable, Sendable, Codable {
    case completed, exited, failed, canceled, notStarted, lost, superseded
    case other(String)

    var rawValue: String {
        switch self {
        case .completed: "completed"
        case .exited: "exited"
        case .failed: "failed"
        case .canceled: "canceled"
        case .notStarted: "not_started"
        case .lost: "lost"
        case .superseded: "superseded"
        case let .other(s): s
        }
    }

    init(from decoder: Decoder) throws {
        let s = try decoder.singleValueContainer().decode(String.self)
        switch s {
        case "completed": self = .completed
        case "exited": self = .exited
        case "failed": self = .failed
        case "canceled": self = .canceled
        case "not_started": self = .notStarted
        case "lost": self = .lost
        case "superseded": self = .superseded
        default: self = .other(s)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(rawValue)
    }
}

enum Priority: Hashable, Sendable, Codable {
    case interactive, normal, background
    case other(String)

    var rawValue: String {
        switch self {
        case .interactive: "interactive"
        case .normal: "normal"
        case .background: "background"
        case let .other(s): s
        }
    }

    init(from decoder: Decoder) throws {
        let s = try decoder.singleValueContainer().decode(String.self)
        switch s {
        case "interactive": self = .interactive
        case "normal": self = .normal
        case "background": self = .background
        default: self = .other(s)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(rawValue)
    }
}

enum ActivationMode: Hashable, Sendable, Codable {
    case required
    case notRequired
    case other(String)

    var rawValue: String {
        switch self {
        case .required: "required"
        case .notRequired: "not_required"
        case let .other(s): s
        }
    }

    init(from decoder: Decoder) throws {
        let s = try decoder.singleValueContainer().decode(String.self)
        switch s {
        case "required": self = .required
        case "not_required": self = .notRequired
        default: self = .other(s)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(rawValue)
    }
}

enum WakePolicy: Hashable, Sendable, Codable {
    case onDemand, onAction, never
    case other(String)

    var rawValue: String {
        switch self {
        case .onDemand: "on_demand"
        case .onAction: "on_action"
        case .never: "never"
        case let .other(s): s
        }
    }

    init(from decoder: Decoder) throws {
        let s = try decoder.singleValueContainer().decode(String.self)
        switch s {
        case "on_demand": self = .onDemand
        case "on_action": self = .onAction
        case "never": self = .never
        default: self = .other(s)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(rawValue)
    }
}

/// How fresh the live view of an attempt or worker is.
enum RunObservation: Hashable, Sendable, Codable {
    case current(ageMs: UInt64?)
    case stale(ageMs: UInt64?, reason: String?)
    case suspended(since: String?, wake: WakePolicy?)
    case waking(since: String?)
    case unreachable(since: String?)
    case unknown(reason: String?)
    case other(quality: String, reason: String?)

    enum CodingKeys: String, CodingKey {
        case quality, reason, since, wake
        case ageMs = "age_ms"
    }

    var quality: String {
        switch self {
        case .current: "current"
        case .stale: "stale"
        case .suspended: "suspended"
        case .waking: "waking"
        case .unreachable: "unreachable"
        case .unknown: "unknown"
        case let .other(q, _): q
        }
    }

    var reason: String? {
        switch self {
        case let .stale(_, r), let .unknown(r), let .other(_, r): r
        default: nil
        }
    }

    var isCurrent: Bool {
        if case .current = self { return true }
        return false
    }

    var isUnreachable: Bool {
        if case .unreachable = self { return true }
        return false
    }

    var isWaking: Bool {
        if case .waking = self { return true }
        return false
    }

    var isSuspended: Bool {
        if case .suspended = self { return true }
        return false
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let q = try c.decode(String.self, forKey: .quality)
        switch q {
        case "current":
            self = .current(ageMs: try c.decodeIfPresent(UInt64.self, forKey: .ageMs))
        case "stale":
            self = .stale(
                ageMs: try c.decodeIfPresent(UInt64.self, forKey: .ageMs),
                reason: try c.decodeIfPresent(String.self, forKey: .reason)
            )
        case "suspended":
            self = .suspended(
                since: try c.decodeIfPresent(String.self, forKey: .since),
                wake: try c.decodeIfPresent(WakePolicy.self, forKey: .wake)
            )
        case "waking":
            self = .waking(since: try c.decodeIfPresent(String.self, forKey: .since))
        case "unreachable":
            self = .unreachable(since: try c.decodeIfPresent(String.self, forKey: .since))
        case "unknown":
            self = .unknown(reason: try c.decodeIfPresent(String.self, forKey: .reason))
        default:
            self = .other(quality: q, reason: try c.decodeIfPresent(String.self, forKey: .reason))
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(quality, forKey: .quality)
        switch self {
        case let .current(ageMs):
            try c.encodeIfPresent(ageMs, forKey: .ageMs)
        case let .stale(ageMs, reason):
            try c.encodeIfPresent(ageMs, forKey: .ageMs)
            try c.encodeIfPresent(reason, forKey: .reason)
        case let .suspended(since, wake):
            try c.encodeIfPresent(since, forKey: .since)
            try c.encodeIfPresent(wake, forKey: .wake)
        case let .waking(since):
            try c.encodeIfPresent(since, forKey: .since)
        case let .unreachable(since):
            try c.encodeIfPresent(since, forKey: .since)
        case let .unknown(reason):
            try c.encodeIfPresent(reason, forKey: .reason)
        case let .other(_, reason):
            try c.encodeIfPresent(reason, forKey: .reason)
        }
    }
}

struct AttemptRef: Hashable, Sendable, Codable {
    let run: String
    let n: Int
}

struct RoleSpec: Hashable, Sendable, Codable {
    let kind: String
    var instance: String?
    var label: String?
    var round: Int?

    var displayText: String {
        if let label = label?.trimmingCharacters(in: .whitespacesAndNewlines), !label.isEmpty {
            return label
        }
        let base = words(kind)
        if let instance, !instance.isEmpty { return "\(base) \(instance)" }
        return base
    }
}

struct QueueReason: Hashable, Sendable, Codable {
    let code: String
    let text: String
    let since: String
    var stage: PlacementStage?
}

struct PlacementNote: Hashable, Sendable, Codable {
    let codes: [String]
    let text: String
}

enum BindingState: Hashable, Sendable, Codable {
    case pending, live, stale, released
    case other(String)

    var rawValue: String {
        switch self {
        case .pending: "pending"
        case .live: "live"
        case .stale: "stale"
        case .released: "released"
        case let .other(s): s
        }
    }

    init(from decoder: Decoder) throws {
        let s = try decoder.singleValueContainer().decode(String.self)
        switch s {
        case "pending": self = .pending
        case "live": self = .live
        case "stale": self = .stale
        case "released": self = .released
        default: self = .other(s)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(rawValue)
    }
}

struct RunBinding: Hashable, Sendable, Codable {
    let binding: String
    let attempt: AttemptRef
    let generation: Int
    let worker: String
    let runtime: String
    let instance: String
    let session: String
    var window: String?
    let block: String
    let label: String
    var agentSession: String?
    var correlation: String?
    let state: BindingState
    /// A message that may have gone in: nothing more is typed until it's resolved.
    var blockedBy: BlockedBy?

    struct BlockedBy: Hashable, Sendable, Codable {
        let delivery: String
        let state: String
    }

    enum CodingKeys: String, CodingKey {
        case binding, attempt, generation, worker, runtime, instance, session, window, block, label, correlation, state
        case agentSession = "agent_session"
        case blockedBy = "blocked_by"
    }
}

struct AttemptEnd: Hashable, Sendable, Codable {
    let outcome: RunOutcome
    let reason: String
    let at: String
    var exit: Int?
    var receipt: String?
    var late: [String]

    enum CodingKeys: String, CodingKey {
        case outcome, reason, at, exit, receipt, late
    }

    init(outcome: RunOutcome, reason: String, at: String, exit: Int? = nil, receipt: String? = nil, late: [String] = []) {
        self.outcome = outcome
        self.reason = reason
        self.at = at
        self.exit = exit
        self.receipt = receipt
        self.late = late
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        outcome = try c.decode(RunOutcome.self, forKey: .outcome)
        reason = try c.decode(String.self, forKey: .reason)
        at = try c.decode(String.self, forKey: .at)
        exit = try c.decodeIfPresent(Int.self, forKey: .exit)
        receipt = try c.decodeIfPresent(String.self, forKey: .receipt)
        late = try c.decodeIfPresent([String].self, forKey: .late) ?? []
    }
}

struct AttemptState: Hashable, Sendable, Codable, Identifiable {
    let attempt: AttemptRef
    let alias: String
    var worker: String?
    var provider: String?
    let workerLabel: String
    var activation: ActivationMode?
    let phase: AttemptPhase
    var priorPhase: AttemptPhase?
    let observation: RunObservation
    let revision: UInt64
    var reason: String?
    var placement: PlacementNote?
    var binding: RunBinding?
    var end: AttemptEnd?
    let createdAt: String

    var id: String { "\(attempt.run):\(attempt.n)" }

    enum CodingKeys: String, CodingKey {
        case attempt, alias, worker, provider, activation, phase, observation, revision, reason, placement, binding, end
        case workerLabel = "worker_label"
        case priorPhase = "prior_phase"
        case createdAt = "created_at"
    }

    /// Short attempt label: `r1.2`.
    var shortAlias: String {
        if let idx = alias.firstIndex(of: "/") {
            return String(alias[alias.index(after: idx)...])
        }
        return alias
    }

    /// Why an attempt is where it is, as `wh run show` says it: `create unknown (was starting)`.
    var whyWords: String? {
        guard let reason, !reason.isEmpty else { return nil }
        if reason == "other" {
            return priorPhase.map { "(was \(words($0.rawValue)))" }
        }
        let base = words(reason)
        if let prior = priorPhase {
            return "\(base) (was \(words(prior.rawValue)))"
        }
        return base
    }

    /// What's seen of a live attempt when it isn't current: `stale: coverage partial`, `unreachable`.
    var seenWords: String? {
        if observation.isCurrent || phase == .ended { return nil }
        let why = observation.reason.map { ": \(words($0))" } ?? ""
        return "\(words(observation.quality))\(why)"
    }

    /// What's seen of a live attempt in a compact list: stale, unreachable, suspended, or waking only.
    var seenNote: String? {
        switch observation {
        case .stale, .unreachable, .suspended, .waking: seenWords
        default: nil
        }
    }

    /// How an attempt ended: `canceled: canceled by owner, exit 0`, or `completed`.
    var endWords: String? {
        guard let end else { return nil }
        let why = end.reason == "other" ? "" : words(end.reason).trimmingCharacters(in: .whitespacesAndNewlines)
        let whyPart = why.isEmpty ? "" : ": \(why)"
        let exitPart = end.exit.map { ", exit \($0)" } ?? ""
        return "\(words(end.outcome.rawValue))\(whyPart)\(exitPart)"
    }

    /// Compact summary line for a docket's run row.
    var summaryLine: String {
        if phase == .ended, let endWords {
            return "\(shortAlias) \(endWords)"
        }
        var parts = ["\(shortAlias) \(words(phase.rawValue))"]
        if let whyWords { parts.append(whyWords) }
        if let seenNote { parts.append("seen: \(seenNote)") }
        return parts.joined(separator: " · ")
    }
}

/// Owner commands a run can permit.
enum RunAction: String, Hashable, Sendable, Codable, CaseIterable, Identifiable {
    case wake
    case cancel
    case retry
    case resolve
    case markLost = "mark_lost"

    var id: String { rawValue }
}

/// Run state as served by `/api/v1/runs`, `/api/v1/runs/{run}`, and the change feed.
struct RunState: Hashable, Sendable, Codable, Identifiable {
    let run: String
    let alias: String
    let docket: String
    let role: RoleSpec
    var specDigest: String?
    let desired: Desired
    let status: RunStatus
    let revision: UInt64
    var queue: QueueReason?
    var current: Int?
    var outcome: RunOutcome?
    var project: String?
    var priority: Priority?
    let createdAt: String
    let updatedAt: String
    var attempts: [AttemptState]
    var results: [ResultView]
    var finishRequestedAt: String?
    var permitted: [RunAction]?
    /// What its agent is doing now. Only a read of the runs has it, not the feed.
    var live: RunLive?

    var id: String { run }

    enum CodingKeys: String, CodingKey {
        case run, alias, docket, role, desired, status, revision, queue, current, outcome, project, priority, attempts, results, permitted, live
        case specDigest = "spec_digest"
        case createdAt = "created_at"
        case updatedAt = "updated_at"
        case finishRequestedAt = "finish_requested_at"
    }

    init(
        run: String,
        alias: String,
        docket: String,
        role: RoleSpec,
        specDigest: String? = nil,
        desired: Desired,
        status: RunStatus,
        revision: UInt64,
        queue: QueueReason? = nil,
        current: Int? = nil,
        outcome: RunOutcome? = nil,
        project: String? = nil,
        priority: Priority? = nil,
        createdAt: String,
        updatedAt: String,
        attempts: [AttemptState] = [],
        results: [ResultView] = [],
        finishRequestedAt: String? = nil,
        permitted: [RunAction]? = nil
    ) {
        self.run = run
        self.alias = alias
        self.docket = docket
        self.role = role
        self.specDigest = specDigest
        self.desired = desired
        self.status = status
        self.revision = revision
        self.queue = queue
        self.current = current
        self.outcome = outcome
        self.project = project
        self.priority = priority
        self.createdAt = createdAt
        self.updatedAt = updatedAt
        self.attempts = attempts
        self.results = results
        self.finishRequestedAt = finishRequestedAt
        self.permitted = permitted
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        run = try c.decode(String.self, forKey: .run)
        alias = try c.decode(String.self, forKey: .alias)
        docket = try c.decode(String.self, forKey: .docket)
        role = try c.decode(RoleSpec.self, forKey: .role)
        specDigest = try c.decodeIfPresent(String.self, forKey: .specDigest)
        desired = try c.decode(Desired.self, forKey: .desired)
        status = try c.decode(RunStatus.self, forKey: .status)
        revision = try c.decode(UInt64.self, forKey: .revision)
        queue = try c.decodeIfPresent(QueueReason.self, forKey: .queue)
        current = try c.decodeIfPresent(Int.self, forKey: .current)
        outcome = try c.decodeIfPresent(RunOutcome.self, forKey: .outcome)
        project = try c.decodeIfPresent(String.self, forKey: .project)
        priority = try c.decodeIfPresent(Priority.self, forKey: .priority)
        createdAt = try c.decode(String.self, forKey: .createdAt)
        updatedAt = try c.decode(String.self, forKey: .updatedAt)
        attempts = try c.decodeIfPresent([AttemptState].self, forKey: .attempts) ?? []
        results = try c.decodeIfPresent([ResultView].self, forKey: .results) ?? []
        finishRequestedAt = try c.decodeIfPresent(String.self, forKey: .finishRequestedAt)
        if let rawPermitted = try c.decodeIfPresent([String].self, forKey: .permitted) {
            // Keep only known actions in server order; ignore future actions gracefully.
            permitted = rawPermitted.compactMap(RunAction.init(rawValue:))
        } else {
            permitted = nil
        }
        live = try? c.decodeIfPresent(RunLive.self, forKey: .live)
    }

    /// Status as `wh run ls` says it: `running`, `uncertain`, `ended: canceled`.
    var statusWord: String {
        if status == .ended {
            return outcome.map { "ended: \(words($0.rawValue))" } ?? "ended"
        }
        return words(status.rawValue)
    }

    /// The attempt that counts now: `current`, else the last.
    var currentAttempt: AttemptState? {
        if let current, let found = attempts.first(where: { $0.attempt.n == current }) {
            return found
        }
        return attempts.last
    }

    /// Short display form of `project`: `owner/name` for `repo:...`, last path
    /// component for `folder:...`, or the raw value if neither prefix is used.
    var shortProject: String? {
        guard let project, !project.isEmpty else { return nil }
        if project.hasPrefix("repo:") {
            let rest = String(project.dropFirst("repo:".count))
            return rest.isEmpty ? nil : rest
        }
        if project.hasPrefix("folder:") {
            let path = String(project.dropFirst("folder:".count))
            let trimmed = path.hasSuffix("/") && path.count > 1 ? String(path.dropLast()) : path
            let name = (trimmed as NSString).lastPathComponent
            return name.isEmpty ? trimmed : name
        }
        return project
    }

    /// Queue explanation line for a queued run, falling back to formatted code words.
    var queueWords: String? {
        guard let queue else { return nil }
        let trimmed = queue.text.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.isEmpty {
            return trimmed
        }
        return "Waiting · \(words(queue.code))"
    }

    var tone: ExecutionTone {
        let a = currentAttempt
        if status == .ended {
            if outcome == .exited || outcome == .completed { return .done }
            if outcome == .failed || outcome == .lost { return .error }
            return .idle
        }
        if a?.phase == .quarantined { return .error }
        if a?.observation.isUnreachable == true { return .warn }
        switch status {
        case .running, .waiting, .finishing: return .working
        case .uncertain: return .warn
        case .suspended: return .idle
        case .waking: return .progress
        default: return .progress
        }
    }

    /// Whether a suspended sandbox run can be woken with one click.
    var canWake: Bool {
        status == .suspended && (permitted == nil || permitted?.contains(.wake) == true)
    }

    /// Whether retrying supersedes the current attempt first (A28).
    var uncertainNow: Bool {
        guard status != .ended, let phase = currentAttempt?.phase else { return false }
        return phase == .unknown || phase == .quarantined
    }

    /// Live runs first, then ended runs, each newest first (matching `orderRuns` in web/src/runs.ts).
    static func order(_ runs: [RunState]) -> [RunState] {
        let newest: (RunState, RunState) -> Bool = { a, b in
            if a.createdAt != b.createdAt { return a.createdAt > b.createdAt }
            return a.run > b.run
        }
        let live = runs.filter { $0.status != .ended }.sorted(by: newest)
        let ended = runs.filter { $0.status == .ended }.sorted(by: newest)
        return live + ended
    }

    func actionView(_ action: RunAction) -> RunActionView {
        let at = currentAttempt?.alias ?? alias
        switch action {
        case .cancel:
            return RunActionView(
                action: action,
                label: "Cancel run",
                ask: "Cancel it now?",
                detail: "\(alias) stops. Its pane closes, unless you keep it.",
                needsReason: false,
                destructive: false
            )
        case .retry:
            if uncertainNow {
                return RunActionView(
                    action: action,
                    label: "Supersede and retry",
                    ask: "Retry it now?",
                    detail: "\(at) ends as superseded, and \(alias) is queued for a new attempt.",
                    needsReason: false,
                    destructive: false
                )
            }
            return RunActionView(
                action: action,
                label: "Retry",
                ask: "Retry it now?",
                detail: "\(alias) is queued for a new attempt.",
                needsReason: false,
                destructive: false
            )
        case .resolve:
            return RunActionView(
                action: action,
                label: "Resolve",
                ask: "Resolve it now?",
                detail: "\(at) ends as lost or canceled, once its pane is shown closed.",
                needsReason: true,
                destructive: false
            )
        case .markLost:
            return RunActionView(
                action: action,
                label: "Mark lost",
                ask: "Mark it lost now?",
                detail: "\(at) ends lost, with no new attempt. Its slot stays held until its pane is shown closed.",
                needsReason: true,
                destructive: true
            )
        case .wake:
            return RunActionView(
                action: action,
                label: "Wake",
                ask: "Wake this sandbox now?",
                detail: "\(alias) resumes its suspended sandbox.",
                needsReason: false,
                destructive: false
            )
        }
    }

    /// Permitted actions in the exact order returned by the hub.
    var permittedActions: [RunActionView] {
        (permitted ?? []).map { actionView($0) }
    }
}

struct RunActionView: Hashable, Sendable, Identifiable {
    let action: RunAction
    let label: String
    let ask: String
    let detail: String
    let needsReason: Bool
    let destructive: Bool

    var id: RunAction { action }
}

enum ResolveOutcome: String, Hashable, Sendable, CaseIterable, Identifiable {
    case lost
    case canceled

    var id: String { rawValue }
    var label: String { "As \(rawValue)" }
}

/// Editable command form state for a run action.
struct RunCommandDraft: Hashable, Sendable {
    let action: RunAction
    var keepPane: Bool
    var supersede: Bool
    var resolveAs: ResolveOutcome?
    var reason: String

    static func initial(for run: RunState, action: RunAction) -> RunCommandDraft {
        RunCommandDraft(
            action: action,
            keepPane: false,
            supersede: action == .retry ? run.uncertainNow : false,
            resolveAs: nil,
            reason: ""
        )
    }

    var isReady: Bool {
        let trimmed = reason.trimmingCharacters(in: .whitespacesAndNewlines)
        switch action {
        case .resolve: return resolveAs != nil && !trimmed.isEmpty
        case .markLost: return !trimmed.isEmpty
        case .cancel, .retry, .wake: return true
        }
    }

    /// JSON request body for `POST /api/v1/runs/{run}/commands`.
    func requestBody(expectedRevision: UInt64, commandId: String, expectedAttempt: Int?) -> [String: Any] {
        var body: [String: Any] = [
            "command_id": commandId,
            "action": action.rawValue,
            "expected_revision": expectedRevision,
        ]
        if let expectedAttempt { body["expected_attempt"] = expectedAttempt }
        let trimmed = reason.trimmingCharacters(in: .whitespacesAndNewlines)
        switch action {
        case .cancel:
            body["keep_pane"] = keepPane
            if !trimmed.isEmpty { body["reason"] = trimmed }
        case .retry:
            body["supersede"] = supersede
        case .resolve:
            if let resolveAs { body["as"] = resolveAs.rawValue }
            body["reason"] = trimmed
        case .markLost:
            body["reason"] = trimmed
        case .wake:
            break
        }
        return body
    }
}

/// Keeps one 32-hex command ID while a form's payload stays unchanged, so
/// retrying after an uncertain response replays safely.
final class StableCommandId {
    private var key: String?
    private var current = ""
    private let make: () -> String

    init(make: @escaping () -> String = { Store.pressNonce() }) {
        self.make = make
    }

    func id(for key: String) -> String {
        if self.key != key {
            self.key = key
            current = make()
        }
        return current
    }

    func id(runRevision: UInt64, attempt: Int?, draft: RunCommandDraft) -> String {
        let k = "\(runRevision)|\(attempt.map(String.init) ?? "-")|\(draft.action.rawValue)|\(draft.keepPane)|\(draft.supersede)|\(draft.resolveAs?.rawValue ?? "-")|\(draft.reason.trimmingCharacters(in: .whitespacesAndNewlines))"
        return id(for: k)
    }

    func id(worker: String, enrollment: Int, action: WorkerAction, reason: String) -> String {
        let k = "\(worker)|\(enrollment)|\(action.rawValue)|\(reason.trimmingCharacters(in: .whitespacesAndNewlines))"
        return id(for: k)
    }
}

struct RunAllocation: Hashable, Sendable, Codable {
    let attempt: AttemptRef
    let `class`: String
    let amount: Int
    let state: String
}

/// Full response from `GET /api/v1/runs/{run}`.
struct RunDetailResponse: Hashable, Sendable, Codable {
    let run: RunState
    var allocations: [RunAllocation]
    var placement: Explanation?

    enum CodingKeys: String, CodingKey {
        case allocations, placement
    }

    init(run: RunState, allocations: [RunAllocation] = [], placement: Explanation? = nil) {
        self.run = run
        self.allocations = allocations
        self.placement = placement
    }

    init(from decoder: Decoder) throws {
        run = try RunState(from: decoder)
        let c = try decoder.container(keyedBy: CodingKeys.self)
        allocations = try c.decodeIfPresent([RunAllocation].self, forKey: .allocations) ?? []
        placement = try c.decodeIfPresent(Explanation.self, forKey: .placement)
    }
}

struct RunCommandResponse: Hashable, Sendable, Codable {
    let run: RunState
}

/// One run another control plane placed on this Mac, from its worker's journal (`GET /api/v1/runs`'s `elsewhere`).
struct ElsewhereRun: Hashable, Sendable, Codable, Identifiable {
    let control: String
    let name: String
    var endpoint: String?
    let run: String
    let attempt: Int
    var pane: String?
    var block: String?
    let state: String
    var since: String?

    var id: String { "\(control):\(run):\(attempt)" }
    var shortId: String { "\(run.prefix(8)).\(attempt)" }
    var onLabel: String { "on \(name.isEmpty ? "another control plane" : name)" }
    var paneLabel: String? { pane.map { "pane \($0)" } }
}

struct RunsListResponse: Hashable, Sendable, Codable {
    let runs: [RunState]
    var next: String?
    var elsewhere: [ElsewhereRun]

    enum CodingKeys: String, CodingKey { case runs, next, elsewhere }

    init(runs: [RunState], next: String? = nil, elsewhere: [ElsewhereRun] = []) {
        self.runs = runs
        self.next = next
        self.elsewhere = elsewhere
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        runs = try c.decodeIfPresent([RunState].self, forKey: .runs) ?? []
        next = try c.decodeIfPresent(String.self, forKey: .next)
        elsewhere = try c.decodeIfPresent([ElsewhereRun].self, forKey: .elsewhere) ?? []
    }
}

// MARK: - Placement & Explanation models

enum PlacementStage: Hashable, Sendable, Codable {
    case held, eligibility, capacity, permits, queue, provider, preparation, startup, placed, ended
    case other(String)

    var rawValue: String {
        switch self {
        case .held: "held"
        case .eligibility: "eligibility"
        case .capacity: "capacity"
        case .permits: "permits"
        case .queue: "queue"
        case .provider: "provider"
        case .preparation: "preparation"
        case .startup: "startup"
        case .placed: "placed"
        case .ended: "ended"
        case let .other(s): s
        }
    }

    var label: String { words(rawValue) }

    init(from decoder: Decoder) throws {
        let s = try decoder.singleValueContainer().decode(String.self)
        switch s {
        case "held": self = .held
        case "eligibility": self = .eligibility
        case "capacity": self = .capacity
        case "permits": self = .permits
        case "queue": self = .queue
        case "provider": self = .provider
        case "preparation": self = .preparation
        case "startup": self = .startup
        case "placed": self = .placed
        case "ended": self = .ended
        default: self = .other(s)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(rawValue)
    }
}

struct SlotPair: Hashable, Sendable, Codable {
    let used: Int
    let total: Int

    init(used: Int, total: Int) {
        self.used = used
        self.total = total
    }

    init(from decoder: Decoder) throws {
        var c = try decoder.unkeyedContainer()
        used = try c.decode(Int.self)
        total = try c.decode(Int.self)
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.unkeyedContainer()
        try c.encode(used)
        try c.encode(total)
    }

    var displayText: String { "\(used)/\(total)" }
}

struct QueueView: Hashable, Sendable, Codable {
    let priority: Priority
    let effective: Priority
    let waitedMs: UInt64
    let aheadInFlow: Int
    let flows: Int

    enum CodingKeys: String, CodingKey {
        case priority, effective, flows
        case waitedMs = "waited_ms"
        case aheadInFlow = "ahead_in_flow"
    }

    var waitedText: String {
        let secs = Int(waitedMs / 1000)
        if secs < 60 { return "\(secs)s" }
        let mins = secs / 60
        if mins < 60 { return "\(mins)m" }
        let hrs = mins / 60
        let remMins = mins % 60
        return remMins > 0 ? "\(hrs)h \(remMins)m" : "\(hrs)h"
    }
}

struct CandidateRank: Hashable, Sendable, Codable {
    let affinity: Int
    let origin: Bool
    let freePermille: Int
    let tie: String

    enum CodingKeys: String, CodingKey {
        case affinity, origin, tie
        case freePermille = "free_permille"
    }
}

struct CandidateView: Hashable, Sendable, Codable, Identifiable {
    let kind: String
    let label: String
    var worker: String?
    let eligible: Bool
    var reasons: [String]
    var slots: SlotPair?
    var rank: CandidateRank?
    let score: Int
    let chosen: Bool

    var id: String { "\(kind):\(worker ?? label)" }

    enum CodingKeys: String, CodingKey {
        case kind, label, worker, eligible, reasons, slots, rank, score, chosen
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        kind = try c.decode(String.self, forKey: .kind)
        label = try c.decode(String.self, forKey: .label)
        worker = try c.decodeIfPresent(String.self, forKey: .worker)
        eligible = try c.decode(Bool.self, forKey: .eligible)
        reasons = try c.decodeIfPresent([String].self, forKey: .reasons) ?? []
        slots = try c.decodeIfPresent(SlotPair.self, forKey: .slots)
        rank = try c.decodeIfPresent(CandidateRank.self, forKey: .rank)
        score = try c.decode(Int.self, forKey: .score)
        chosen = try c.decode(Bool.self, forKey: .chosen)
    }

    var reasonsText: String {
        reasons.map(words).joined(separator: ", ")
    }
}

struct PermitView: Hashable, Sendable, Codable, Identifiable {
    let account: String
    let charged: Int
    let max: Int

    var id: String { account }
    var atLimit: Bool { charged >= max }
}

struct Explanation: Hashable, Sendable, Codable {
    var run: String?
    var revision: UInt64?
    var status: RunStatus?
    let stage: PlacementStage
    var code: String?
    let text: String
    var queue: QueueView?
    var candidates: [CandidateView]
    var permits: [PermitView]
    let at: String

    enum CodingKeys: String, CodingKey {
        case run, revision, status, stage, code, text, queue, candidates, permits, at
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        run = try c.decodeIfPresent(String.self, forKey: .run)
        revision = try c.decodeIfPresent(UInt64.self, forKey: .revision)
        status = try c.decodeIfPresent(RunStatus.self, forKey: .status)
        stage = try c.decode(PlacementStage.self, forKey: .stage)
        code = try c.decodeIfPresent(String.self, forKey: .code)
        text = try c.decode(String.self, forKey: .text)
        queue = try c.decodeIfPresent(QueueView.self, forKey: .queue)
        candidates = try c.decodeIfPresent([CandidateView].self, forKey: .candidates) ?? []
        permits = try c.decodeIfPresent([PermitView].self, forKey: .permits) ?? []
        at = try c.decode(String.self, forKey: .at)
    }
}

enum TargetKind: Hashable, Sendable, Codable {
    case auto, worker, pool
    case other(String)

    var rawValue: String {
        switch self {
        case .auto: "auto"
        case .worker: "worker"
        case .pool: "pool"
        case let .other(s): s
        }
    }

    init(from decoder: Decoder) throws {
        let s = try decoder.singleValueContainer().decode(String.self)
        switch s {
        case "auto": self = .auto
        case "worker": self = .worker
        case "pool": self = .pool
        default: self = .other(s)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(rawValue)
    }
}

struct PlacementTarget: Hashable, Sendable, Codable {
    let kind: TargetKind
    var worker: String?
    var pool: String?
    let label: String
    let reachable: Bool
    var slots: SlotPair?
    var members: [String]
    let note: String
    var poolKind: String?
    var providerLabel: String?
    var isolation: String?
    var egressProfile: String?
    var activeSandboxes: Int?
    var maxSandboxes: Int?
    var autoEligible: Bool?
    var autoPools: [String]?

    enum CodingKeys: String, CodingKey {
        case kind, worker, pool, label, reachable, slots, members, note, isolation
        case poolKind = "pool_kind"
        case providerLabel = "provider_label"
        case egressProfile = "egress_profile"
        case activeSandboxes = "active_sandboxes"
        case maxSandboxes = "max_sandboxes"
        case autoEligible = "auto_eligible"
        case autoPools = "auto_pools"
    }

    init(
        kind: TargetKind,
        worker: String? = nil,
        pool: String? = nil,
        label: String,
        reachable: Bool,
        slots: SlotPair? = nil,
        members: [String] = [],
        note: String,
        poolKind: String? = nil,
        providerLabel: String? = nil,
        isolation: String? = nil,
        egressProfile: String? = nil,
        activeSandboxes: Int? = nil,
        maxSandboxes: Int? = nil,
        autoEligible: Bool? = nil,
        autoPools: [String]? = nil
    ) {
        self.kind = kind
        self.worker = worker
        self.pool = pool
        self.label = label
        self.reachable = reachable
        self.slots = slots
        self.members = members
        self.note = note
        self.poolKind = poolKind
        self.providerLabel = providerLabel
        self.isolation = isolation
        self.egressProfile = egressProfile
        self.activeSandboxes = activeSandboxes
        self.maxSandboxes = maxSandboxes
        self.autoEligible = autoEligible
        self.autoPools = autoPools
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        kind = try c.decode(TargetKind.self, forKey: .kind)
        worker = try c.decodeIfPresent(String.self, forKey: .worker)
        pool = try c.decodeIfPresent(String.self, forKey: .pool)
        label = try c.decode(String.self, forKey: .label)
        reachable = try c.decode(Bool.self, forKey: .reachable)
        slots = try c.decodeIfPresent(SlotPair.self, forKey: .slots)
        members = try c.decodeIfPresent([String].self, forKey: .members) ?? []
        note = try c.decode(String.self, forKey: .note)
        poolKind = try c.decodeIfPresent(String.self, forKey: .poolKind)
        providerLabel = try c.decodeIfPresent(String.self, forKey: .providerLabel)
        isolation = try c.decodeIfPresent(String.self, forKey: .isolation)
        egressProfile = try c.decodeIfPresent(String.self, forKey: .egressProfile)
        activeSandboxes = try c.decodeIfPresent(Int.self, forKey: .activeSandboxes)
        maxSandboxes = try c.decodeIfPresent(Int.self, forKey: .maxSandboxes)
        autoEligible = try c.decodeIfPresent(Bool.self, forKey: .autoEligible)
        autoPools = try c.decodeIfPresent([String].self, forKey: .autoPools)
    }

    var isSandboxPool: Bool {
        kind == .pool && poolKind == "provider"
    }

    var formattedIsolation: String? {
        guard let raw = isolation?.trimmingCharacters(in: .whitespacesAndNewlines), !raw.isEmpty else { return nil }
        return raw.lowercased() == "gvisor" ? "gVisor" : raw
    }

    var sandboxCapacityLabel: String {
        if let cap = maxSandboxes, cap > 0 {
            let active = max(0, activeSandboxes ?? 0)
            return "\(active)/\(cap)"
        }
        return "elastic"
    }
}

struct PlacementTargetBadge: Equatable, Hashable, Sendable, Identifiable {
    let key: String
    let label: String
    let tone: ExecutionTone
    let help: String?

    var id: String { key }
}

struct PlacementTargetGroup: Equatable, Sendable, Identifiable {
    enum GroupId: String, Equatable, Sendable {
        case auto
        case workers
        case hostPools = "host_pools"
        case sandboxPools = "sandbox_pools"
    }

    let id: GroupId
    let title: String
    let targets: [PlacementTarget]
}

enum PlacementDefault: Hashable, Sendable, Codable {
    case auto
    case worker(String)
    case pool(String)
    case other(String)

    enum CodingKeys: String, CodingKey { case kind, worker, pool }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try c.decode(String.self, forKey: .kind)
        switch kind {
        case "auto": self = .auto
        case "worker": self = .worker(try c.decode(String.self, forKey: .worker))
        case "pool": self = .pool(try c.decode(String.self, forKey: .pool))
        default: self = .other(kind)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .auto: try c.encode("auto", forKey: .kind)
        case let .worker(w):
            try c.encode("worker", forKey: .kind)
            try c.encode(w, forKey: .worker)
        case let .pool(p):
            try c.encode("pool", forKey: .kind)
            try c.encode(p, forKey: .pool)
        case let .other(k):
            try c.encode(k, forKey: .kind)
        }
    }
}

struct PlacementTargets: Hashable, Sendable, Codable {
    let targets: [PlacementTarget]
    let `default`: PlacementDefault
}

/// One repo returned by `GET /api/v1/placement/repos`.
struct PlacementRepoInfo: Hashable, Sendable, Codable, Identifiable {
    let repo: String
    let configured: Bool
    let mirror: Bool
    var workers: [String]
    var defaultBranch: String?

    var id: String { repo }

    enum CodingKeys: String, CodingKey {
        case repo, configured, mirror, workers
        case defaultBranch = "default_branch"
    }

    init(repo: String, configured: Bool = false, mirror: Bool = false, workers: [String] = [], defaultBranch: String? = nil) {
        self.repo = repo
        self.configured = configured
        self.mirror = mirror
        self.workers = workers
        self.defaultBranch = defaultBranch
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        repo = try c.decode(String.self, forKey: .repo)
        configured = try c.decodeIfPresent(Bool.self, forKey: .configured) ?? false
        mirror = try c.decodeIfPresent(Bool.self, forKey: .mirror) ?? false
        workers = try c.decodeIfPresent([String].self, forKey: .workers) ?? []
        defaultBranch = try c.decodeIfPresent(String.self, forKey: .defaultBranch)
    }
}

struct PlacementReposResponse: Hashable, Sendable, Codable {
    let repos: [PlacementRepoInfo]
}

/// One branch returned by `GET /api/v1/placement/refs?repo=owner/name`.
struct PlacementBranchRef: Hashable, Sendable, Codable, Identifiable {
    let name: String
    let head: String

    var id: String { name }
}

/// Response of `GET /api/v1/placement/refs?repo=owner/name`.
struct PlacementRepoRefs: Hashable, Sendable, Codable {
    let repo: String
    var defaultBranch: String?
    var head: String?
    var branches: [PlacementBranchRef]

    enum CodingKeys: String, CodingKey {
        case repo, head, branches
        case defaultBranch = "default_branch"
    }

    init(repo: String, defaultBranch: String? = nil, head: String? = nil, branches: [PlacementBranchRef] = []) {
        self.repo = repo
        self.defaultBranch = defaultBranch
        self.head = head
        self.branches = branches
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        repo = try c.decode(String.self, forKey: .repo)
        defaultBranch = try c.decodeIfPresent(String.self, forKey: .defaultBranch)
        head = try c.decodeIfPresent(String.self, forKey: .head)
        branches = try c.decodeIfPresent([PlacementBranchRef].self, forKey: .branches) ?? []
    }
}

// MARK: - Worker, Capabilities, Pool models

enum WorkerKind: Hashable, Sendable, Codable {
    case embedded, host, sandbox
    case other(String)

    var rawValue: String {
        switch self {
        case .embedded: "embedded"
        case .host: "host"
        case .sandbox: "sandbox"
        case let .other(s): s
        }
    }

    var wordsText: String {
        switch self {
        case .embedded: "this Mac's own"
        case .host: "a Mac"
        case .sandbox: "a sandbox"
        case let .other(s): words(s)
        }
    }

    init(from decoder: Decoder) throws {
        let s = try decoder.singleValueContainer().decode(String.self)
        switch s {
        case "embedded": self = .embedded
        case "host": self = .host
        case "sandbox": self = .sandbox
        default: self = .other(s)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(rawValue)
    }
}

enum WorkerState: Hashable, Sendable, Codable {
    case active, draining, revoked, quarantined
    case other(String)

    var rawValue: String {
        switch self {
        case .active: "active"
        case .draining: "draining"
        case .revoked: "revoked"
        case .quarantined: "quarantined"
        case let .other(s): s
        }
    }

    init(from decoder: Decoder) throws {
        let s = try decoder.singleValueContainer().decode(String.self)
        switch s {
        case "active": self = .active
        case "draining": self = .draining
        case "revoked": self = .revoked
        case "quarantined": self = .quarantined
        default: self = .other(s)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(rawValue)
    }
}

struct ProtocolRange: Hashable, Sendable, Codable {
    let major: Int
    let minorMin: Int
    let minorMax: Int

    enum CodingKeys: String, CodingKey {
        case major
        case minorMin = "minor_min"
        case minorMax = "minor_max"
    }
}

struct InputCaps: Hashable, Sendable, Codable {
    let readiness: Bool
    let paste: Bool
    let keys: Bool
    var answers: [String]

    enum CodingKeys: String, CodingKey { case readiness, paste, keys, answers }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        readiness = try c.decode(Bool.self, forKey: .readiness)
        paste = try c.decode(Bool.self, forKey: .paste)
        keys = try c.decode(Bool.self, forKey: .keys)
        answers = try c.decodeIfPresent([String].self, forKey: .answers) ?? []
    }
}

struct RuntimeCap: Hashable, Sendable, Codable {
    let kind: String
    let version: String
    let instance: String
    let boot: String
    let createIdempotency: String
    let coverage: Bool
    var input: InputCaps?

    enum CodingKeys: String, CodingKey {
        case kind, version, instance, boot, coverage, input
        case createIdempotency = "create_idempotency"
    }
}

struct AgentCap: Hashable, Sendable, Codable {
    let app: String
    var version: String?
    let hooks: Bool
    var models: [String]

    enum CodingKeys: String, CodingKey { case app, version, hooks, models }

    init(app: String, version: String? = nil, hooks: Bool = true, models: [String] = []) {
        self.app = app
        self.version = version
        self.hooks = hooks
        self.models = models
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        app = try c.decode(String.self, forKey: .app)
        version = try c.decodeIfPresent(String.self, forKey: .version)
        hooks = try c.decode(Bool.self, forKey: .hooks)
        models = try c.decodeIfPresent([String].self, forKey: .models) ?? []
    }

    var displayText: String {
        let name = appName(app)
        if let version, !version.isEmpty { return "\(name) \(version)" }
        return name
    }
}

struct WorkspaceCaps: Hashable, Sendable, Codable {
    let folder: Bool
    var modes: [String]
    let localClone: Bool
    let bundles: Bool
    var repos: [String]

    enum CodingKeys: String, CodingKey {
        case folder, modes, bundles, repos
        case localClone = "local_clone"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        folder = try c.decode(Bool.self, forKey: .folder)
        modes = try c.decodeIfPresent([String].self, forKey: .modes) ?? []
        localClone = try c.decode(Bool.self, forKey: .localClone)
        bundles = try c.decode(Bool.self, forKey: .bundles)
        repos = try c.decodeIfPresent([String].self, forKey: .repos) ?? []
    }
}

struct WorkerLimits: Hashable, Sendable, Codable {
    let slots: UInt32
    let diskFreeMb: UInt64
    let maxBundleMb: UInt32

    enum CodingKeys: String, CodingKey {
        case slots
        case diskFreeMb = "disk_free_mb"
        case maxBundleMb = "max_bundle_mb"
    }
}

struct Capabilities: Hashable, Sendable, Codable {
    let protocolRange: ProtocolRange
    var features: [String]
    let os: String
    let arch: String
    var runtimes: [RuntimeCap]
    var agents: [AgentCap]
    var tools: [String]
    let workspace: WorkspaceCaps
    let limits: WorkerLimits
    let ephemeral: Bool

    enum CodingKeys: String, CodingKey {
        case features, os, arch, runtimes, agents, tools, workspace, limits, ephemeral
        case protocolRange = "protocol"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        protocolRange = try c.decode(ProtocolRange.self, forKey: .protocolRange)
        features = try c.decodeIfPresent([String].self, forKey: .features) ?? []
        os = try c.decode(String.self, forKey: .os)
        arch = try c.decode(String.self, forKey: .arch)
        runtimes = try c.decodeIfPresent([RuntimeCap].self, forKey: .runtimes) ?? []
        agents = try c.decodeIfPresent([AgentCap].self, forKey: .agents) ?? []
        tools = try c.decodeIfPresent([String].self, forKey: .tools) ?? []
        workspace = try c.decode(WorkspaceCaps.self, forKey: .workspace)
        limits = try c.decode(WorkerLimits.self, forKey: .limits)
        ephemeral = try c.decode(Bool.self, forKey: .ephemeral)
    }
}

struct WorkerGrant: Hashable, Sendable, Codable {
    let revision: UInt64
    var projects: [String]
    var roles: [String]
    var pools: [String]
    let maxSlots: UInt32
    let trust: String
    var labels: [String]

    enum CodingKeys: String, CodingKey {
        case revision, projects, roles, pools, trust, labels
        case maxSlots = "max_slots"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        revision = try c.decode(UInt64.self, forKey: .revision)
        projects = try c.decodeIfPresent([String].self, forKey: .projects) ?? []
        roles = try c.decodeIfPresent([String].self, forKey: .roles) ?? []
        pools = try c.decodeIfPresent([String].self, forKey: .pools) ?? []
        maxSlots = try c.decode(UInt32.self, forKey: .maxSlots)
        trust = try c.decode(String.self, forKey: .trust)
        labels = try c.decodeIfPresent([String].self, forKey: .labels) ?? []
    }
}

struct CapacityNow: Hashable, Sendable, Codable {
    let slotsFree: UInt32
    let slotsTotal: UInt32
    var unmanagedAgents: UInt32
    var diskFreeMb: UInt64
    var draining: Bool

    enum CodingKeys: String, CodingKey {
        case draining
        case slotsFree = "slots_free"
        case slotsTotal = "slots_total"
        case unmanagedAgents = "unmanaged_agents"
        case diskFreeMb = "disk_free_mb"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        slotsFree = try c.decode(UInt32.self, forKey: .slotsFree)
        slotsTotal = try c.decode(UInt32.self, forKey: .slotsTotal)
        unmanagedAgents = try c.decodeIfPresent(UInt32.self, forKey: .unmanagedAgents) ?? 0
        diskFreeMb = try c.decodeIfPresent(UInt64.self, forKey: .diskFreeMb) ?? 0
        draining = try c.decodeIfPresent(Bool.self, forKey: .draining) ?? false
    }
}

enum RuntimeCoverage: Hashable, Sendable, Codable {
    case complete
    case partial(missing: [String])
    case failed(why: String)
    case other(kind: String, why: String?)

    enum CodingKeys: String, CodingKey { case coverage, missing, why }

    var label: String {
        switch self {
        case .complete: return "complete"
        case let .partial(missing):
            return missing.isEmpty ? "partial" : "partial: missing \(missing.joined(separator: ", "))"
        case let .failed(why): return why.isEmpty ? "failed" : "failed: \(why)"
        case let .other(kind, why):
            if let why, !why.isEmpty { return "\(kind): \(why)" }
            return kind
        }
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try c.decode(String.self, forKey: .coverage)
        switch kind {
        case "complete": self = .complete
        case "partial": self = .partial(missing: try c.decodeIfPresent([String].self, forKey: .missing) ?? [])
        case "failed": self = .failed(why: try c.decodeIfPresent(String.self, forKey: .why) ?? "")
        default: self = .other(kind: kind, why: try c.decodeIfPresent(String.self, forKey: .why))
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .complete:
            try c.encode("complete", forKey: .coverage)
        case let .partial(missing):
            try c.encode("partial", forKey: .coverage)
            try c.encode(missing, forKey: .missing)
        case let .failed(why):
            try c.encode("failed", forKey: .coverage)
            try c.encode(why, forKey: .why)
        case let .other(kind, why):
            try c.encode(kind, forKey: .coverage)
            try c.encodeIfPresent(why, forKey: .why)
        }
    }
}

struct RuntimeView: Hashable, Sendable, Codable, Identifiable {
    let instance: String
    let boot: String
    let backend: String
    let coverage: RuntimeCoverage
    let quarantined: Bool

    var id: String { instance }
}

struct LinkView: Hashable, Sendable, Codable {
    let connection: Int
    let sessionAgeMs: UInt64
    let minor: Int
    var features: [String]
    let commandsPending: Int
    let eventsHeld: Int
    let streamsStopped: Int
    let inventoryRev: UInt64
    var lastRegisterAt: String?

    enum CodingKeys: String, CodingKey {
        case connection, minor, features
        case sessionAgeMs = "session_age_ms"
        case commandsPending = "commands_pending"
        case eventsHeld = "events_held"
        case streamsStopped = "streams_stopped"
        case inventoryRev = "inventory_rev"
        case lastRegisterAt = "last_register_at"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        connection = try c.decode(Int.self, forKey: .connection)
        sessionAgeMs = try c.decode(UInt64.self, forKey: .sessionAgeMs)
        minor = try c.decode(Int.self, forKey: .minor)
        features = try c.decodeIfPresent([String].self, forKey: .features) ?? []
        commandsPending = try c.decode(Int.self, forKey: .commandsPending)
        eventsHeld = try c.decode(Int.self, forKey: .eventsHeld)
        streamsStopped = try c.decode(Int.self, forKey: .streamsStopped)
        inventoryRev = try c.decode(UInt64.self, forKey: .inventoryRev)
        lastRegisterAt = try c.decodeIfPresent(String.self, forKey: .lastRegisterAt)
    }
}

struct AttemptBrief: Hashable, Sendable, Codable, Identifiable {
    let attempt: AttemptRef
    let alias: String
    let phase: AttemptPhase
    let observation: RunObservation
    let held: Bool

    var id: String { "\(attempt.run):\(attempt.n)" }

    var shortAlias: String {
        if let idx = alias.firstIndex(of: "/") {
            return String(alias[alias.index(after: idx)...])
        }
        return alias
    }

    var docketId: String? {
        guard let idx = alias.firstIndex(of: "/") else { return nil }
        return String(alias[..<idx])
    }

    var seenNote: String? {
        switch observation {
        case .stale, .unreachable, .suspended, .waking:
            let why = observation.reason.map { ": \(words($0))" } ?? ""
            return "\(words(observation.quality))\(why)"
        default:
            return nil
        }
    }
}

/// Complete worker view served by `GET /api/v1/workers`, `GET /api/v1/workers/{worker}`,
/// and the change feed.
struct WorkerView: Hashable, Sendable, Codable, Identifiable {
    let worker: String
    let label: String
    let kind: WorkerKind
    let state: WorkerState
    let enrollment: Int
    let revision: UInt64
    var observation: RunObservation
    var capacity: CapacityNow?
    let charged: Int
    var slots: UInt32?
    var capabilities: Capabilities?
    let grant: WorkerGrant
    var pools: [String]
    var runtimes: [RuntimeView]
    var link: LinkView?
    var attempts: [AttemptBrief]
    var quarantineReason: String?
    var lastSeenAt: String?
    /// Present only on `GET /api/v1/workers/{worker}`.
    var live: [AttemptState]?
    /// Control-plane managed config overrides (Sprint 3 `config.v1`).
    var config: WorkerConfig?
    /// Worker-reported applied revision, local overrides, locks, and runtime info.
    var configReport: WorkerConfigReport?
    /// Signing key algorithm (`mldsa65` or legacy `ed25519`).
    var keyAlgorithm: String?

    var id: String { worker }

    enum CodingKeys: String, CodingKey {
        case worker, label, kind, state, enrollment, revision, observation, capacity, charged, slots, capabilities, grant, pools, runtimes, link, attempts, live, config
        case quarantineReason = "quarantine_reason"
        case lastSeenAt = "last_seen_at"
        case configReport = "config_report"
        case keyAlgorithm = "key_algorithm"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        worker = try c.decode(String.self, forKey: .worker)
        label = try c.decode(String.self, forKey: .label)
        kind = try c.decode(WorkerKind.self, forKey: .kind)
        state = try c.decode(WorkerState.self, forKey: .state)
        enrollment = try c.decode(Int.self, forKey: .enrollment)
        revision = try c.decode(UInt64.self, forKey: .revision)
        observation = try c.decode(RunObservation.self, forKey: .observation)
        capacity = try c.decodeIfPresent(CapacityNow.self, forKey: .capacity)
        charged = try c.decodeIfPresent(Int.self, forKey: .charged) ?? 0
        slots = try c.decodeIfPresent(UInt32.self, forKey: .slots)
        capabilities = try c.decodeIfPresent(Capabilities.self, forKey: .capabilities)
        grant = try c.decode(WorkerGrant.self, forKey: .grant)
        pools = try c.decodeIfPresent([String].self, forKey: .pools) ?? []
        runtimes = try c.decodeIfPresent([RuntimeView].self, forKey: .runtimes) ?? []
        link = try c.decodeIfPresent(LinkView.self, forKey: .link)
        attempts = try c.decodeIfPresent([AttemptBrief].self, forKey: .attempts) ?? []
        quarantineReason = try c.decodeIfPresent(String.self, forKey: .quarantineReason)
        lastSeenAt = try c.decodeIfPresent(String.self, forKey: .lastSeenAt)
        live = try c.decodeIfPresent([AttemptState].self, forKey: .live)
        config = try c.decodeIfPresent(WorkerConfig.self, forKey: .config)
        configReport = try c.decodeIfPresent(WorkerConfigReport.self, forKey: .configReport)
        keyAlgorithm = try c.decodeIfPresent(String.self, forKey: .keyAlgorithm)
    }

    var configSyncStatus: WorkerConfigSyncStatus {
        WorkerConfigSyncStatus.from(desired: config, report: configReport)
    }

    func buildSkew(against controlCommit: String?) -> WorkerBuildSkew {
        let cc = WorkerConfigReport.usableCommit(controlCommit)
        if kind == .embedded {
            return .current
        }
        guard let cc, let report = configReport else {
            return .unknown
        }
        guard let rawCommit = report.commit else {
            return .legacy(controlCommit: cc)
        }
        guard let wc = WorkerConfigReport.usableCommit(rawCommit) else {
            return .unknown
        }
        if WorkerConfigReport.commitsDiffer(wc, cc) {
            return .skewed(workerCommit: wc, controlCommit: cc)
        }
        return .current
    }

    var seenWords: String {
        let why = observation.reason.map { ": \(words($0))" } ?? ""
        return "\(words(observation.quality))\(why)"
    }

    /// Slot availability words matching `wh workers ls` and `web/src/runs.ts`.
    var slotsWords: String {
        if let cap = capacity {
            if cap.slotsTotal >= UInt32.max { return "no slot limit" }
            let total = Int(cap.slotsTotal)
            return "\(cap.slotsFree) of \(total) slot\(total == 1 ? "" : "s") free"
        }
        guard let slots, slots < UInt32.max, slots > 0 else {
            return "no slot limit"
        }
        let total = Int(slots)
        let free = max(0, total - charged)
        return "\(free) of \(total) slot\(total == 1 ? "" : "s") free"
    }

    var tone: ExecutionTone {
        if state == .revoked || state == .quarantined { return .error }
        if state == .draining { return .progress }
        switch observation {
        case .unreachable: return .warn
        case .current: return .working
        default: return .idle
        }
    }

    var allowedActions: [WorkerAction] {
        if kind == .embedded || state == .revoked { return [] }
        if state == .quarantined { return [.revoke] }
        return state == .draining ? [.undrain, .revoke] : [.drain, .revoke]
    }

    func actionView(_ action: WorkerAction) -> WorkerActionView {
        let count = attempts.count
        let runsText: String
        if count == 0 {
            runsText = "No run is live on it."
        } else if count == 1 {
            runsText = "Its 1 live run goes uncertain until it's settled."
        } else {
            runsText = "Its \(count) live runs go uncertain until they're settled."
        }
        switch action {
        case .drain:
            let on = count == 0 ? "Nothing runs on it now." : "Its \(count) live run\(count == 1 ? "" : "s") go\(count == 1 ? "es" : "") on."
            return WorkerActionView(
                action: action,
                label: "Drain",
                ask: "Drain \(label)?",
                detail: "It gets no new runs. \(on)",
                needsReason: false,
                destructive: false
            )
        case .undrain:
            return WorkerActionView(
                action: action,
                label: "Undrain",
                ask: "Let \(label) take runs again?",
                detail: "New runs can be placed on it again.",
                needsReason: false,
                destructive: false
            )
        case .revoke:
            return WorkerActionView(
                action: action,
                label: "Revoke",
                ask: "Revoke \(label)?",
                detail: "Its key stops working at once, and it can't come back without a new invite. \(runsText)",
                needsReason: true,
                destructive: true
            )
        }
    }
}

enum WorkerAction: String, Hashable, Sendable, Codable, CaseIterable, Identifiable {
    case drain
    case undrain
    case revoke

    var id: String { rawValue }

    func isReady(reason: String) -> Bool {
        self != .revoke || !reason.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    func doneWords(label: String) -> String {
        switch self {
        case .drain: "\(label) is draining: it gets no new runs."
        case .undrain: "\(label) takes runs again."
        case .revoke: "\(label) is revoked: its key stops working, and its live runs go uncertain until they're settled."
        }
    }

    func requestBody(enrollment: Int, reason: String, commandId: String) -> [String: Any] {
        let trimmed = reason.trimmingCharacters(in: .whitespacesAndNewlines)
        return [
            "command_id": commandId,
            "action": rawValue,
            "expected_enrollment": enrollment,
            "reason": trimmed.isEmpty ? NSNull() : trimmed,
        ]
    }
}

struct WorkerActionView: Hashable, Sendable, Identifiable {
    let action: WorkerAction
    let label: String
    let ask: String
    let detail: String
    let needsReason: Bool
    let destructive: Bool

    var id: WorkerAction { action }
}

struct WorkersListResponse: Hashable, Sendable, Codable {
    let workers: [WorkerView]
    var controlCommit: String?

    enum CodingKeys: String, CodingKey {
        case workers
        case controlCommit = "control_commit"
    }

    init(workers: [WorkerView], controlCommit: String? = nil) {
        self.workers = workers
        self.controlCommit = controlCommit
    }
}

extension Collection where Element == WorkerView {
    /// Control-plane build commit derived from the embedded worker's `config_report.commit`.
    var controlPlaneCommit: String? {
        first(where: { $0.kind == .embedded }).flatMap { WorkerConfigReport.usableCommit($0.configReport?.commit) }
    }
}

enum WorkerBuildSkew: Equatable, Sendable {
    case current
    case skewed(workerCommit: String, controlCommit: String)
    case legacy(controlCommit: String)
    case unknown

    static let updateCommand = "git pull && just update"

    var isOutdated: Bool {
        switch self {
        case .skewed, .legacy: true
        case .current, .unknown: false
        }
    }
}

// MARK: - Centralized per-worker configuration (`config.v1`) & local worker enroll/leave

enum WorkerConfigKey: String, Hashable, Sendable, CaseIterable, Identifiable {
    case slots
    case minDiskMb = "min_disk_mb"
    case registerDeadlineS = "register_deadline_s"
    case rex
    case powerKeepAwake = "power_keep_awake"
    case powerOnBattery = "power_on_battery"
    case reportUnmanaged = "report_unmanaged"
    case checkouts
    case allowedFolders = "allowed_folders"
    case pathDirs = "path_dirs"

    var id: String { rawValue }
}

enum WorkerConfigSource: Hashable, Sendable {
    case locked
    case controlPlane
    case workerLocal
    case `default`

    var label: String {
        switch self {
        case .locked: "Locked"
        case .controlPlane: "Control plane"
        case .workerLocal: "Worker local"
        case .default: "Default"
        }
    }

    var tone: ExecutionTone {
        switch self {
        case .locked: .warn
        case .controlPlane: .progress
        case .workerLocal: .working
        case .default: .idle
        }
    }
}

struct WorkerConfig: Hashable, Sendable, Codable {
    var revision: UInt64
    var slots: UInt32?
    var minDiskMb: UInt64?
    var registerDeadlineS: UInt64?
    var rex: String?
    var powerKeepAwake: Bool?
    var powerOnBattery: Bool?
    var reportUnmanaged: Bool?
    var checkouts: [String: String]?
    var allowedFolders: [String]?
    var pathDirs: [String]?

    enum CodingKeys: String, CodingKey {
        case revision, slots, rex, checkouts
        case minDiskMb = "min_disk_mb"
        case registerDeadlineS = "register_deadline_s"
        case powerKeepAwake = "power_keep_awake"
        case powerOnBattery = "power_on_battery"
        case reportUnmanaged = "report_unmanaged"
        case allowedFolders = "allowed_folders"
        case pathDirs = "path_dirs"
    }

    init(
        revision: UInt64 = 0,
        slots: UInt32? = nil,
        minDiskMb: UInt64? = nil,
        registerDeadlineS: UInt64? = nil,
        rex: String? = nil,
        powerKeepAwake: Bool? = nil,
        powerOnBattery: Bool? = nil,
        reportUnmanaged: Bool? = nil,
        checkouts: [String: String]? = nil,
        allowedFolders: [String]? = nil,
        pathDirs: [String]? = nil
    ) {
        self.revision = revision
        self.slots = slots
        self.minDiskMb = minDiskMb
        self.registerDeadlineS = registerDeadlineS
        self.rex = rex
        self.powerKeepAwake = powerKeepAwake
        self.powerOnBattery = powerOnBattery
        self.reportUnmanaged = reportUnmanaged
        self.checkouts = checkouts
        self.allowedFolders = allowedFolders
        self.pathDirs = pathDirs
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        revision = try c.decodeIfPresent(UInt64.self, forKey: .revision) ?? 0
        slots = try c.decodeIfPresent(UInt32.self, forKey: .slots)
        minDiskMb = try c.decodeIfPresent(UInt64.self, forKey: .minDiskMb)
        registerDeadlineS = try c.decodeIfPresent(UInt64.self, forKey: .registerDeadlineS)
        rex = try c.decodeIfPresent(String.self, forKey: .rex)
        powerKeepAwake = try c.decodeIfPresent(Bool.self, forKey: .powerKeepAwake)
        powerOnBattery = try c.decodeIfPresent(Bool.self, forKey: .powerOnBattery)
        reportUnmanaged = try c.decodeIfPresent(Bool.self, forKey: .reportUnmanaged)
        checkouts = try c.decodeIfPresent([String: String].self, forKey: .checkouts)
        allowedFolders = try c.decodeIfPresent([String].self, forKey: .allowedFolders)
        pathDirs = try c.decodeIfPresent([String].self, forKey: .pathDirs)
    }

    func hasValue(for key: WorkerConfigKey) -> Bool {
        switch key {
        case .slots: slots != nil
        case .minDiskMb: minDiskMb != nil
        case .registerDeadlineS: registerDeadlineS != nil
        case .rex: rex != nil
        case .powerKeepAwake: powerKeepAwake != nil
        case .powerOnBattery: powerOnBattery != nil
        case .reportUnmanaged: reportUnmanaged != nil
        case .checkouts: checkouts.map { !$0.isEmpty } ?? false
        case .allowedFolders: allowedFolders != nil
        case .pathDirs: pathDirs != nil
        }
    }
}

struct WorkerConfigReport: Hashable, Sendable, Codable {
    let appliedRevision: UInt64
    let local: WorkerConfig
    let effective: WorkerConfig
    var lockedKeys: [String]
    var slotsCeiling: UInt32?
    var version: String?
    var commit: String?
    var branch: String?
    var rexBackend: String?
    var rexReason: String?

    enum CodingKeys: String, CodingKey {
        case local, effective, version, commit, branch
        case appliedRevision = "applied_revision"
        case lockedKeys = "locked_keys"
        case slotsCeiling = "slots_ceiling"
        case rexBackend = "rex_backend"
        case rexReason = "rex_reason"
    }

    init(
        appliedRevision: UInt64 = 0,
        local: WorkerConfig = WorkerConfig(),
        effective: WorkerConfig = WorkerConfig(),
        lockedKeys: [String] = [],
        slotsCeiling: UInt32? = nil,
        version: String? = nil,
        commit: String? = nil,
        branch: String? = nil,
        rexBackend: String? = nil,
        rexReason: String? = nil
    ) {
        self.appliedRevision = appliedRevision
        self.local = local
        self.effective = effective
        self.lockedKeys = lockedKeys
        self.slotsCeiling = slotsCeiling
        self.version = version
        self.commit = commit
        self.branch = branch
        self.rexBackend = rexBackend
        self.rexReason = rexReason
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        appliedRevision = try c.decodeIfPresent(UInt64.self, forKey: .appliedRevision) ?? 0
        local = try c.decodeIfPresent(WorkerConfig.self, forKey: .local) ?? WorkerConfig()
        effective = try c.decodeIfPresent(WorkerConfig.self, forKey: .effective) ?? WorkerConfig()
        lockedKeys = try c.decodeIfPresent([String].self, forKey: .lockedKeys) ?? []
        slotsCeiling = try c.decodeIfPresent(UInt32.self, forKey: .slotsCeiling)
        version = try c.decodeIfPresent(String.self, forKey: .version)
        commit = try c.decodeIfPresent(String.self, forKey: .commit)
        branch = try c.decodeIfPresent(String.self, forKey: .branch)
        rexBackend = try c.decodeIfPresent(String.self, forKey: .rexBackend)
        rexReason = try c.decodeIfPresent(String.self, forKey: .rexReason)
    }

    static func usableCommit(_ raw: String?) -> String? {
        guard let trimmed = raw?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmed.isEmpty else { return nil }
        return trimmed.lowercased() == "unknown" ? nil : trimmed
    }

    static func shortCommit(_ raw: String?) -> String? {
        usableCommit(raw).map { String($0.prefix(7)) }
    }

    static func commitsDiffer(_ workerCommit: String?, _ controlCommit: String?) -> Bool {
        guard let w = usableCommit(workerCommit)?.lowercased(),
              let c = usableCommit(controlCommit)?.lowercased()
        else { return false }
        if w == c { return false }
        let isHex: (String) -> Bool = { s in
            s.count >= 7 && s.unicodeScalars.allSatisfy {
                ($0 >= "0" && $0 <= "9") || ($0 >= "a" && $0 <= "f")
            }
        }
        if isHex(w) && isHex(c) && (w.hasPrefix(c) || c.hasPrefix(w)) {
            return false
        }
        return true
    }

    var shortCommit: String? {
        Self.shortCommit(commit)
    }

    var versionDisplay: String? {
        let ver = version?.trimmingCharacters(in: .whitespacesAndNewlines)
        let verPart = (ver?.isEmpty == false) ? ver : nil
        let shaPart = shortCommit
        let br = Self.usableCommit(branch)
        let base: String?
        switch (verPart, shaPart) {
        case let (v?, s?): base = "\(v) (\(s))"
        case let (v?, nil): base = v
        case let (nil, s?): base = s
        case (nil, nil): base = nil
        }
        guard let base else { return nil }
        if let br { return "\(base) · \(br)" }
        return base
    }
}

struct WorkerConfigSyncStatus: Equatable, Sendable {
    let synced: Bool
    let tone: ExecutionTone
    let label: String
    let detail: String?

    static func from(desired: WorkerConfig?, report: WorkerConfigReport?) -> WorkerConfigSyncStatus {
        let desiredRev = desired?.revision ?? 0
        guard let report else {
            if desiredRev > 0 {
                return WorkerConfigSyncStatus(
                    synced: false,
                    tone: .warn,
                    label: "Pending sync…",
                    detail: "desired rev \(desiredRev), awaiting worker report"
                )
            }
            return WorkerConfigSyncStatus(synced: true, tone: .idle, label: "Not reported yet", detail: nil)
        }
        if report.appliedRevision >= desiredRev {
            return WorkerConfigSyncStatus(synced: true, tone: .working, label: "Applied rev \(report.appliedRevision)", detail: nil)
        }
        return WorkerConfigSyncStatus(
            synced: false,
            tone: .warn,
            label: "Pending sync…",
            detail: "applied rev \(report.appliedRevision) · desired rev \(desiredRev)"
        )
    }
}

struct WorkerConfigView: Hashable, Sendable, Codable {
    let worker: String
    let label: String
    let revision: UInt64
    let desired: WorkerConfig
    var report: WorkerConfigReport?
    let effective: WorkerConfig
    var lockedKeys: [String]
    var capabilities: Capabilities?

    enum CodingKeys: String, CodingKey {
        case worker, label, revision, desired, report, effective, capabilities
        case lockedKeys = "locked_keys"
    }

    init(
        worker: String,
        label: String,
        revision: UInt64,
        desired: WorkerConfig,
        report: WorkerConfigReport? = nil,
        effective: WorkerConfig,
        lockedKeys: [String] = [],
        capabilities: Capabilities? = nil
    ) {
        self.worker = worker
        self.label = label
        self.revision = revision
        self.desired = desired
        self.report = report
        self.effective = effective
        self.lockedKeys = lockedKeys
        self.capabilities = capabilities
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        worker = try c.decode(String.self, forKey: .worker)
        label = try c.decode(String.self, forKey: .label)
        revision = try c.decode(UInt64.self, forKey: .revision)
        desired = try c.decode(WorkerConfig.self, forKey: .desired)
        report = try c.decodeIfPresent(WorkerConfigReport.self, forKey: .report)
        effective = try c.decode(WorkerConfig.self, forKey: .effective)
        lockedKeys = try c.decodeIfPresent([String].self, forKey: .lockedKeys) ?? []
        capabilities = try c.decodeIfPresent(Capabilities.self, forKey: .capabilities)
    }

    var syncStatus: WorkerConfigSyncStatus {
        WorkerConfigSyncStatus.from(desired: desired, report: report)
    }

    func isLocked(_ key: WorkerConfigKey) -> Bool {
        lockedKeys.contains(key.rawValue)
    }

    func source(for key: WorkerConfigKey) -> WorkerConfigSource {
        if isLocked(key) { return .locked }
        if desired.hasValue(for: key) { return .controlPlane }
        if report?.local.hasValue(for: key) == true { return .workerLocal }
        return .default
    }
}

struct WorkerCheckoutEntry: Hashable, Sendable, Identifiable {
    var id = UUID()
    var repo: String
    var path: String
}

struct WorkerStringRow: Hashable, Sendable, Identifiable {
    var id = UUID()
    var value: String
}

struct WorkerConfigDraft: Equatable, Sendable {
    var slots: String
    var minDiskMb: String
    var registerDeadlineS: String
    var rex: String
    var powerKeepAwake: Bool
    var powerOnBattery: Bool
    var reportUnmanaged: Bool
    var checkouts: [WorkerCheckoutEntry]
    var allowedFolders: [WorkerStringRow]
    var pathDirs: [WorkerStringRow]

    static func from(_ view: WorkerConfigView) -> WorkerConfigDraft {
        let eff = view.effective
        let desCheckouts = (view.desired.checkouts ?? [:])
            .sorted { $0.key < $1.key }
            .map { WorkerCheckoutEntry(repo: $0.key, path: $0.value) }
        return WorkerConfigDraft(
            slots: String(eff.slots ?? 0),
            minDiskMb: String(eff.minDiskMb ?? 2048),
            registerDeadlineS: String(eff.registerDeadlineS ?? 60),
            rex: eff.rex ?? "auto",
            powerKeepAwake: eff.powerKeepAwake ?? true,
            powerOnBattery: eff.powerOnBattery ?? false,
            reportUnmanaged: eff.reportUnmanaged ?? true,
            checkouts: desCheckouts,
            allowedFolders: (eff.allowedFolders ?? []).map { WorkerStringRow(value: $0) },
            pathDirs: (eff.pathDirs ?? []).map { WorkerStringRow(value: $0) }
        )
    }

    static func checkoutSlugOk(_ raw: String) -> Bool {
        let s = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        let parts = s.split(separator: "/", omittingEmptySubsequences: false)
        guard parts.count == 2 else { return false }
        func partOk(_ p: Substring) -> Bool {
            guard !p.isEmpty, p.count <= 100, p != ".", p != ".." else { return false }
            return p.unicodeScalars.allSatisfy {
                CharacterSet.alphanumerics.contains($0) || $0 == "." || $0 == "_" || $0 == "-"
            }
        }
        return partOk(parts[0]) && partOk(parts[1])
    }

    /// Build a minimal JSON patch relative to `view`, returning a validation problem or the patch dictionary.
    func buildPatch(against view: WorkerConfigView) -> (patch: [String: Any], problem: String?) {
        let base = Self.from(view)
        var patch: [String: Any] = [:]

        if !view.isLocked(.slots), slots.trimmingCharacters(in: .whitespacesAndNewlines) != base.slots {
            guard let n = Int(slots.trimmingCharacters(in: .whitespacesAndNewlines)), n >= 0, n <= 10_000 else {
                return (patch, "Slots must be a whole number between 0 (unlimited) and 10,000.")
            }
            patch["slots"] = n
        }
        if !view.isLocked(.minDiskMb), minDiskMb.trimmingCharacters(in: .whitespacesAndNewlines) != base.minDiskMb {
            guard let n = Int(minDiskMb.trimmingCharacters(in: .whitespacesAndNewlines)), n >= 0, n <= 1_048_576 else {
                return (patch, "Min free disk must be a whole number between 0 and 1,048,576 MB.")
            }
            patch["min_disk_mb"] = n
        }
        if !view.isLocked(.registerDeadlineS), registerDeadlineS.trimmingCharacters(in: .whitespacesAndNewlines) != base.registerDeadlineS {
            guard let n = Int(registerDeadlineS.trimmingCharacters(in: .whitespacesAndNewlines)), n >= 10, n <= 600 else {
                return (patch, "Register deadline must be a whole number between 10 and 600 seconds.")
            }
            patch["register_deadline_s"] = n
        }
        if !view.isLocked(.rex), rex != base.rex {
            let v = rex.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            guard v == "auto" || v == "api" || v == "cli" else {
                return (patch, "Rex backend must be auto, api, or cli.")
            }
            patch["rex"] = v
        }
        if !view.isLocked(.powerKeepAwake), powerKeepAwake != base.powerKeepAwake {
            patch["power_keep_awake"] = powerKeepAwake
        }
        if !view.isLocked(.powerOnBattery), powerOnBattery != base.powerOnBattery {
            patch["power_on_battery"] = powerOnBattery
        }
        if !view.isLocked(.reportUnmanaged), reportUnmanaged != base.reportUnmanaged {
            patch["report_unmanaged"] = reportUnmanaged
        }
        if !view.isLocked(.checkouts) {
            let clean = checkouts
                .map { ($0.repo.trimmingCharacters(in: .whitespacesAndNewlines).lowercased(), $0.path.trimmingCharacters(in: .whitespacesAndNewlines)) }
                .filter { !$0.0.isEmpty || !$0.1.isEmpty }
            let baseClean = base.checkouts.map { ($0.repo.lowercased(), $0.path) }
            if clean.count != baseClean.count || zip(clean, baseClean).contains(where: { $0.0 != $1.0 || $0.1 != $1.1 }) {
                if clean.isEmpty {
                    patch["checkouts"] = NSNull()
                } else {
                    var map: [String: String] = [:]
                    for (repo, path) in clean {
                        guard Self.checkoutSlugOk(repo) else {
                            return (patch, "\"\(repo)\" is not a valid owner/name repo slug.")
                        }
                        guard !path.isEmpty else {
                            return (patch, "Checkout path for \"\(repo)\" cannot be empty.")
                        }
                        map[repo] = path
                    }
                    patch["checkouts"] = map
                }
            }
        }
        if !view.isLocked(.allowedFolders) {
            let clean = allowedFolders.map { $0.value.trimmingCharacters(in: .whitespacesAndNewlines) }.filter { !$0.isEmpty }
            let baseClean = base.allowedFolders.map { $0.value.trimmingCharacters(in: .whitespacesAndNewlines) }.filter { !$0.isEmpty }
            if clean != baseClean {
                patch["allowed_folders"] = clean
            }
        }
        if !view.isLocked(.pathDirs) {
            let clean = pathDirs.map { $0.value.trimmingCharacters(in: .whitespacesAndNewlines) }.filter { !$0.isEmpty }
            let baseClean = base.pathDirs.map { $0.value.trimmingCharacters(in: .whitespacesAndNewlines) }.filter { !$0.isEmpty }
            if clean != baseClean {
                patch["path_dirs"] = clean
            }
        }
        return (patch, nil)
    }
}

enum WorkerConfigOutcome: Equatable, Sendable {
    case done(WorkerConfigView)
    case stale(message: String, view: WorkerConfigView?)
    case refused(code: String, message: String)
    case unknown(message: String)
}

/// Local worker Rex telemetry returned inside `GET /api/v1/worker/status`.
struct LocalWorkerRexStatus: Hashable, Sendable, Codable {
    let instance: String
    let boot: String
    let backend: String
    let why: String
    let setting: String
}

/// One remote control-plane link from `GET /api/v1/worker/status`.
struct LocalWorkerLinkStatus: Hashable, Sendable, Codable, Identifiable {
    let control: String
    let endpoint: String
    let label: String
    let worker: String
    let enrollment: Int
    let state: String
    var why: String?
    let connection: UInt64
    var lastExchangeAt: String?
    let unackedEvents: UInt32
    let outboxFull: Bool
    let draining: Bool
    var keyAlgorithm: String?

    var id: String { control }

    enum CodingKeys: String, CodingKey {
        case control, endpoint, label, worker, enrollment, state, why, connection, draining
        case lastExchangeAt = "last_exchange_at"
        case unackedEvents = "unacked_events"
        case outboxFull = "outbox_full"
        case keyAlgorithm = "key_algorithm"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        control = try c.decode(String.self, forKey: .control)
        endpoint = try c.decode(String.self, forKey: .endpoint)
        label = try c.decode(String.self, forKey: .label)
        worker = try c.decode(String.self, forKey: .worker)
        enrollment = try c.decode(Int.self, forKey: .enrollment)
        state = try c.decode(String.self, forKey: .state)
        why = try c.decodeIfPresent(String.self, forKey: .why)
        connection = try c.decodeIfPresent(UInt64.self, forKey: .connection) ?? 0
        lastExchangeAt = try c.decodeIfPresent(String.self, forKey: .lastExchangeAt)
        unackedEvents = try c.decodeIfPresent(UInt32.self, forKey: .unackedEvents) ?? 0
        outboxFull = try c.decodeIfPresent(Bool.self, forKey: .outboxFull) ?? false
        draining = try c.decodeIfPresent(Bool.self, forKey: .draining) ?? false
        keyAlgorithm = try c.decodeIfPresent(String.self, forKey: .keyAlgorithm)
    }

    var tone: ExecutionTone {
        switch state {
        case "linked": .working
        case "registering": .progress
        case "backing_off": .warn
        case "stopped": .error
        default: .idle
        }
    }
}

/// Subset of `GET /api/v1/worker/status` needed by the Mac enroll/leave UI.
struct LocalWorkerStatus: Hashable, Sendable, Codable {
    let worker: String
    let key: String
    var keyAlgorithm: String?
    let boot: String
    var version: String?
    var commit: String?
    var branch: String?
    let backend: String
    var rex: LocalWorkerRexStatus?
    var links: [LocalWorkerLinkStatus]
    let live: UInt64

    enum CodingKeys: String, CodingKey {
        case worker, key, boot, version, commit, branch, backend, rex, links, live
        case keyAlgorithm = "key_algorithm"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        worker = try c.decode(String.self, forKey: .worker)
        key = try c.decode(String.self, forKey: .key)
        keyAlgorithm = try c.decodeIfPresent(String.self, forKey: .keyAlgorithm)
        boot = try c.decode(String.self, forKey: .boot)
        version = try c.decodeIfPresent(String.self, forKey: .version)
        commit = try c.decodeIfPresent(String.self, forKey: .commit)
        branch = try c.decodeIfPresent(String.self, forKey: .branch)
        backend = try c.decode(String.self, forKey: .backend)
        rex = try c.decodeIfPresent(LocalWorkerRexStatus.self, forKey: .rex)
        links = try c.decodeIfPresent([LocalWorkerLinkStatus].self, forKey: .links) ?? []
        live = try c.decodeIfPresent(UInt64.self, forKey: .live) ?? 0
    }
}

struct LocalWorkerPin: Hashable, Sendable, Codable {
    let control: String
    let endpoint: String
    let label: String
    let worker: String
    let enrollment: Int
}

struct EnrollWorkerResponse: Hashable, Sendable, Codable {
    let pin: LocalWorkerPin
    let controlSet: Bool
    var controlError: String?

    enum CodingKeys: String, CodingKey {
        case pin
        case controlSet = "control_set"
        case controlError = "control_error"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        pin = try c.decode(LocalWorkerPin.self, forKey: .pin)
        controlSet = try c.decodeIfPresent(Bool.self, forKey: .controlSet) ?? false
        controlError = try c.decodeIfPresent(String.self, forKey: .controlError)
    }
}

struct LeaveWorkerResponse: Hashable, Sendable, Codable {
    var left: LocalWorkerPin?
    var key: String?
}

// MARK: - Providers

/// Optional health telemetry reported on `ProviderView.health` (`GET /api/v1/providers`).
struct ProviderHealth: Hashable, Sendable, Codable {
    var yardOk: Bool?
    var yardError: String?
    var codexAuth: String?
    var codexAuthDetail: String?
    var tailscaleSocks5Ok: Bool?
    var tailscaleError: String?
    var checkedAt: String?

    enum CodingKeys: String, CodingKey {
        case yardOk = "yard_ok"
        case yardError = "yard_error"
        case codexAuth = "codex_auth"
        case codexAuthDetail = "codex_auth_detail"
        case tailscaleSocks5Ok = "tailscale_socks5_ok"
        case tailscaleError = "tailscale_error"
        case checkedAt = "checked_at"
    }

    struct ChipItem: Equatable, Hashable, Sendable, Identifiable {
        let key: String
        let label: String
        let tone: ExecutionTone
        let help: String
        var id: String { key }
    }

    struct BannerItem: Equatable, Hashable, Sendable, Identifiable {
        let key: String
        let tone: ExecutionTone
        let headline: String
        let detail: String
        var id: String { key }
    }

    struct Summary: Equatable, Sendable {
        let ok: Bool
        let chips: [ChipItem]
        let banners: [BannerItem]
    }

    var summary: Summary {
        var chips: [ChipItem] = []
        var banners: [BannerItem] = []

        if yardOk == false {
            let err = yardError?.trimmingCharacters(in: .whitespacesAndNewlines)
            let msg = (err?.isEmpty == false ? err! : "Yard API is unreachable.")
            chips.append(ChipItem(key: "yard", label: "Yard unreachable", tone: .error, help: msg))
            banners.append(BannerItem(key: "yard", tone: .error, headline: "Yard API unreachable", detail: msg))
        }

        if codexAuth == "permanently_invalid" {
            let det = codexAuthDetail?.trimmingCharacters(in: .whitespacesAndNewlines)
            let msg = (det?.isEmpty == false)
                ? "\(det!) Re-seed Codex credentials in the Yard cluster secret."
                : "Re-seed Codex OAuth credentials in the Yard cluster secret and restart the provider."
            chips.append(ChipItem(key: "codex", label: "Codex auth invalid", tone: .error, help: msg))
            banners.append(BannerItem(key: "codex", tone: .error, headline: "Codex auth invalid", detail: msg))
        } else if codexAuth == "expiring" {
            let det = codexAuthDetail?.trimmingCharacters(in: .whitespacesAndNewlines)
            let msg = (det?.isEmpty == false ? det! : "Refresh or re-seed Codex OAuth credentials before expiry.")
            chips.append(ChipItem(key: "codex", label: "Codex auth expiring", tone: .warn, help: msg))
            banners.append(BannerItem(key: "codex", tone: .warn, headline: "Codex auth expiring", detail: msg))
        }

        if tailscaleSocks5Ok == false {
            let err = tailscaleError?.trimmingCharacters(in: .whitespacesAndNewlines)
            let msg = (err?.isEmpty == false ? err! : "Tailscale SOCKS5 proxy is unreachable.")
            chips.append(ChipItem(key: "tailscale", label: "Tailscale SOCKS5 down", tone: .error, help: msg))
            banners.append(BannerItem(key: "tailscale", tone: .error, headline: "Tailscale SOCKS5 down", detail: msg))
        }

        if chips.isEmpty {
            let help = checkedAt.map { "Yard provider healthy · checked \($0)" } ?? "Yard provider healthy"
            chips.append(ChipItem(key: "ok", label: "Yard OK", tone: .working, help: help))
            return Summary(ok: true, chips: chips, banners: [])
        }
        return Summary(ok: false, chips: chips, banners: banners)
    }
}

/// Complete provider view served by `GET /api/v1/providers`, `GET /api/v1/providers/{provider}`,
/// and the change feed (`subject.kind == "provider"`).
struct ProviderView: Hashable, Sendable, Codable, Identifiable {
    let provider: String
    let label: String
    let kind: String
    let state: WorkerState
    let enrollment: Int
    let revision: UInt64
    var observation: RunObservation
    let grant: WorkerGrant
    var pools: [PoolView]
    var link: LinkView?
    var attempts: [AttemptBrief]
    var quarantineReason: String?
    var lastSeenAt: String?
    var keyAlgorithm: String?
    var health: ProviderHealth?

    var id: String { provider }

    enum CodingKeys: String, CodingKey {
        case provider, label, kind, state, enrollment, revision, observation, grant, pools, link, attempts, health
        case quarantineReason = "quarantine_reason"
        case lastSeenAt = "last_seen_at"
        case keyAlgorithm = "key_algorithm"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        provider = try c.decode(String.self, forKey: .provider)
        label = try c.decode(String.self, forKey: .label)
        kind = try c.decode(String.self, forKey: .kind)
        state = try c.decode(WorkerState.self, forKey: .state)
        enrollment = try c.decode(Int.self, forKey: .enrollment)
        revision = try c.decode(UInt64.self, forKey: .revision)
        observation = try c.decode(RunObservation.self, forKey: .observation)
        grant = try c.decode(WorkerGrant.self, forKey: .grant)
        pools = try c.decodeIfPresent([PoolView].self, forKey: .pools) ?? []
        link = try c.decodeIfPresent(LinkView.self, forKey: .link)
        attempts = try c.decodeIfPresent([AttemptBrief].self, forKey: .attempts) ?? []
        quarantineReason = try c.decodeIfPresent(String.self, forKey: .quarantineReason)
        lastSeenAt = try c.decodeIfPresent(String.self, forKey: .lastSeenAt)
        keyAlgorithm = try c.decodeIfPresent(String.self, forKey: .keyAlgorithm)
        health = try c.decodeIfPresent(ProviderHealth.self, forKey: .health)
    }

    var seenWords: String {
        let why = observation.reason.map { ": \(words($0))" } ?? ""
        return "\(words(observation.quality))\(why)"
    }

    var tone: ExecutionTone {
        if state == .revoked || state == .quarantined { return .error }
        if state == .draining { return .progress }
        switch observation {
        case .unreachable: return .warn
        case .current: return .working
        default: return .idle
        }
    }

    var allowedActions: [WorkerAction] {
        if state == .revoked { return [] }
        if state == .quarantined { return [.revoke] }
        return state == .draining ? [.undrain, .revoke] : [.drain, .revoke]
    }

    func actionView(_ action: WorkerAction) -> WorkerActionView {
        let count = attempts.count
        let runsText: String
        if count == 0 {
            runsText = "No sandbox attempt is live on it."
        } else if count == 1 {
            runsText = "Its 1 live sandbox attempt will be released and marked uncertain."
        } else {
            runsText = "Its \(count) live sandbox attempts will be released and marked uncertain."
        }
        switch action {
        case .drain:
            return WorkerActionView(
                action: action,
                label: "Drain",
                ask: "Drain \(label)?",
                detail: "It gets no new sandbox placements. Active sandboxes keep running.",
                needsReason: false,
                destructive: false
            )
        case .undrain:
            return WorkerActionView(
                action: action,
                label: "Undrain",
                ask: "Let \(label) take sandboxes again?",
                detail: "New runs can place onto \(label)'s pools again.",
                needsReason: false,
                destructive: false
            )
        case .revoke:
            return WorkerActionView(
                action: action,
                label: "Revoke",
                ask: "Revoke \(label)?",
                detail: "Its key stops working at once, and it can't come back without a new invite. \(runsText)",
                needsReason: true,
                destructive: true
            )
        }
    }
}

struct ProvidersListResponse: Hashable, Sendable, Codable {
    let providers: [ProviderView]
}

/// Result of `POST /api/v1/providers/{provider}/commands`.
enum ProviderCommandOutcome: Equatable, Sendable {
    case done(ProviderView)
    case stale(message: String, provider: ProviderView?)
    case refused(code: String, message: String)
    case unknown(message: String)
}

// MARK: - Pools & Docket hints

struct PoolMember: Hashable, Sendable, Codable {
    let worker: String
    let label: String
    let state: WorkerState
}

struct PoolOffer: Hashable, Sendable, Codable {
    let pool: String
    let template: String
    let capabilities: Capabilities
    let affinity: String
    var max: UInt32?

    var summaryText: String {
        var parts = ["template \(template)", "affinity \(affinity)"]
        if let max { parts.append("max \(max)") }
        let agents = capabilities.agents.map(\.displayText).joined(separator: ", ")
        let tools = capabilities.tools.joined(separator: ", ")
        let capsBits = ["\(capabilities.os)/\(capabilities.arch)", agents, tools].filter { !$0.isEmpty }
        if !capsBits.isEmpty { parts.append(capsBits.joined(separator: " · ")) }
        return parts.joined(separator: " · ")
    }
}

struct PoolView: Hashable, Sendable, Codable, Identifiable {
    let name: String
    let kind: String
    let generation: UInt64
    var provider: String?
    var description: String?
    var projects: [String]
    var roles: [String]
    var members: [PoolMember]
    var offer: PoolOffer?
    let revision: UInt64

    var id: String { name }

    enum CodingKeys: String, CodingKey {
        case name, kind, generation, provider, description, projects, roles, members, offer, revision
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        name = try c.decode(String.self, forKey: .name)
        kind = try c.decode(String.self, forKey: .kind)
        generation = try c.decode(UInt64.self, forKey: .generation)
        provider = try c.decodeIfPresent(String.self, forKey: .provider)
        description = try c.decodeIfPresent(String.self, forKey: .description)
        projects = try c.decodeIfPresent([String].self, forKey: .projects) ?? []
        roles = try c.decodeIfPresent([String].self, forKey: .roles) ?? []
        members = try c.decodeIfPresent([PoolMember].self, forKey: .members) ?? []
        offer = try c.decodeIfPresent(PoolOffer.self, forKey: .offer)
        revision = try c.decode(UInt64.self, forKey: .revision)
    }
}

struct DocketHint: Hashable, Sendable, Codable {
    let docket: String
    let head: UInt64
    let status: String
}

// MARK: - Change feed

enum FeedSubject: Hashable, Sendable, Codable {
    case run(String)
    case worker(String)
    case provider(String)
    case pool(String)
    case docket(String)
    case effect(String)
    case lineage(String)
    case other(String)

    enum CodingKeys: String, CodingKey { case kind, run, worker, provider, pool, docket, effect, lineage }

    var key: String? {
        switch self {
        case let .run(id): "run:\(id)"
        case let .worker(id): "worker:\(id)"
        case let .provider(id): "provider:\(id)"
        case let .pool(name): "pool:\(name)"
        case let .docket(id): "docket:\(id)"
        case let .effect(id): "effect:\(id)"
        case let .lineage(name): "lineage:\(name)"
        case .other: nil
        }
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try c.decode(String.self, forKey: .kind)
        switch kind {
        case "run": self = .run(try c.decode(String.self, forKey: .run))
        case "worker": self = .worker(try c.decode(String.self, forKey: .worker))
        case "provider": self = .provider(try c.decode(String.self, forKey: .provider))
        case "pool": self = .pool(try c.decode(String.self, forKey: .pool))
        case "docket": self = .docket(try c.decode(String.self, forKey: .docket))
        case "effect": self = .effect(try c.decode(String.self, forKey: .effect))
        case "lineage": self = .lineage(try c.decode(String.self, forKey: .lineage))
        default: self = .other(kind)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case let .run(id):
            try c.encode("run", forKey: .kind)
            try c.encode(id, forKey: .run)
        case let .worker(id):
            try c.encode("worker", forKey: .kind)
            try c.encode(id, forKey: .worker)
        case let .provider(id):
            try c.encode("provider", forKey: .kind)
            try c.encode(id, forKey: .provider)
        case let .pool(name):
            try c.encode("pool", forKey: .kind)
            try c.encode(name, forKey: .pool)
        case let .docket(id):
            try c.encode("docket", forKey: .kind)
            try c.encode(id, forKey: .docket)
        case let .effect(id):
            try c.encode("effect", forKey: .kind)
            try c.encode(id, forKey: .effect)
        case let .lineage(name):
            try c.encode("lineage", forKey: .kind)
            try c.encode(name, forKey: .lineage)
        case let .other(kind):
            try c.encode(kind, forKey: .kind)
        }
    }
}

enum FeedChangeOp: Hashable, Sendable, Codable {
    case upsert
    case remove
    case other(String)

    var rawValue: String {
        switch self {
        case .upsert: "upsert"
        case .remove: "remove"
        case let .other(s): s
        }
    }

    init(from decoder: Decoder) throws {
        let s = try decoder.singleValueContainer().decode(String.self)
        switch s {
        case "upsert": self = .upsert
        case "remove": self = .remove
        default: self = .other(s)
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(rawValue)
    }
}

/// Decoded payload of a `FeedChange.object`, typed according to its `subject`.
enum FeedObject: Hashable, Sendable {
    case run(RunState)
    case worker(WorkerView)
    case provider(ProviderView)
    case pool(PoolView)
    case docket(DocketHint)
    case effect(EffectView)
    case lineage(LineageView)
    case ignored
}

struct FeedChange: Hashable, Sendable, Decodable {
    let seq: UInt64
    let subject: FeedSubject
    let op: FeedChangeOp
    let revision: UInt64
    let object: FeedObject?

    enum CodingKeys: String, CodingKey { case seq, subject, op, revision, object }

    init(seq: UInt64, subject: FeedSubject, op: FeedChangeOp, revision: UInt64, object: FeedObject? = nil) {
        self.seq = seq
        self.subject = subject
        self.op = op
        self.revision = revision
        self.object = object
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        seq = try c.decode(UInt64.self, forKey: .seq)
        subject = try c.decode(FeedSubject.self, forKey: .subject)
        op = try c.decode(FeedChangeOp.self, forKey: .op)
        revision = try c.decode(UInt64.self, forKey: .revision)
        guard op == .upsert, c.contains(.object), !(try c.decodeNil(forKey: .object)) else {
            object = nil
            return
        }
        switch subject {
        case .run:
            object = .run(try c.decode(RunState.self, forKey: .object))
        case .worker:
            object = .worker(try c.decode(WorkerView.self, forKey: .object))
        case .provider:
            object = .provider(try c.decode(ProviderView.self, forKey: .object))
        case .pool:
            object = .pool(try c.decode(PoolView.self, forKey: .object))
        case .docket:
            object = .docket(try c.decode(DocketHint.self, forKey: .object))
        case .effect:
            object = .effect(try c.decode(EffectView.self, forKey: .object))
        case .lineage:
            object = .lineage(try c.decode(LineageView.self, forKey: .object))
        case .other:
            object = .ignored
        }
    }
}

struct FeedDecodeFailure: Hashable, Sendable {
    let seq: UInt64?
    let subject: FeedSubject?
    let message: String
}

private struct FeedChangeStub: Decodable {
    let seq: UInt64?
    let subject: FeedSubject?

    enum CodingKeys: String, CodingKey { case seq, subject }

    init(from decoder: Decoder) {
        let c = try? decoder.container(keyedBy: CodingKeys.self)
        seq = try? c?.decodeIfPresent(UInt64.self, forKey: .seq)
        subject = try? c?.decodeIfPresent(FeedSubject.self, forKey: .subject)
    }
}

/// Decodes one feed element without failing its enclosing page when a single
/// object has an unexpected shape on a newer hub.
private enum DecodedFeedEntry: Decodable {
    case ok(FeedChange)
    case failed(FeedDecodeFailure)

    init(from decoder: Decoder) {
        do {
            self = .ok(try FeedChange(from: decoder))
        } catch {
            let stub = FeedChangeStub(from: decoder)
            self = .failed(FeedDecodeFailure(seq: stub.seq, subject: stub.subject, message: String(describing: error)))
        }
    }
}

struct FeedSnapshotPage: Hashable, Sendable, Decodable {
    let cursor: String
    let items: [FeedChange]
    var page: String?
    let failedItems: [FeedDecodeFailure]

    enum CodingKeys: String, CodingKey { case cursor, items, page }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        cursor = try c.decode(String.self, forKey: .cursor)
        page = try c.decodeIfPresent(String.self, forKey: .page)
        let entries = try c.decode([DecodedFeedEntry].self, forKey: .items)
        var ok: [FeedChange] = []
        var failed: [FeedDecodeFailure] = []
        for entry in entries {
            switch entry {
            case let .ok(change): ok.append(change)
            case let .failed(err): failed.append(err)
            }
        }
        items = ok
        failedItems = failed
    }
}

struct FeedChangesPage: Hashable, Sendable, Decodable {
    let changes: [FeedChange]
    let next: String
    let more: Bool
    let failedChanges: [FeedDecodeFailure]

    enum CodingKeys: String, CodingKey { case changes, next, more }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        next = try c.decode(String.self, forKey: .next)
        more = try c.decode(Bool.self, forKey: .more)
        let entries = try c.decode([DecodedFeedEntry].self, forKey: .changes)
        var ok: [FeedChange] = []
        var failed: [FeedDecodeFailure] = []
        for entry in entries {
            switch entry {
            case let .ok(change): ok.append(change)
            case let .failed(err): failed.append(err)
            }
        }
        changes = ok
        failedChanges = failed
    }
}

// MARK: - API Errors

struct ApiErrorBody: Hashable, Sendable, Codable {
    let code: String
    let message: String
    var retry: String?
    var correlation: String?
    var revision: UInt64?
    var run: String?
    var docket: String?
    var retryAfterMs: UInt64?

    enum CodingKeys: String, CodingKey {
        case code, message, retry, correlation, revision, run, docket
        case retryAfterMs = "retry_after_ms"
    }
}

struct ApiErrorEnvelope: Hashable, Sendable, Codable {
    let error: ApiErrorBody
}

// MARK: - Attention items

/// Typed model for quarantined-run, quarantined-worker, and fleet attention items.
struct FleetAttentionItem: Hashable, Sendable, Codable {
    var docket: String?
    var title: String?
    let kind: String
    var run: String?
    var alias: String?
    var worker: String?
    var check: String?
    var subject: String?
    let text: String
    var at: String?
    var actions: [String]

    enum CodingKeys: String, CodingKey {
        case docket, title, kind, run, alias, worker, check, subject, text, at, actions
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        docket = try c.decodeIfPresent(String.self, forKey: .docket)
        title = try c.decodeIfPresent(String.self, forKey: .title)
        kind = try c.decode(String.self, forKey: .kind)
        run = try c.decodeIfPresent(String.self, forKey: .run)
        alias = try c.decodeIfPresent(String.self, forKey: .alias)
        worker = try c.decodeIfPresent(String.self, forKey: .worker)
        check = try c.decodeIfPresent(String.self, forKey: .check)
        subject = try c.decodeIfPresent(String.self, forKey: .subject)
        text = try c.decode(String.self, forKey: .text)
        at = try c.decodeIfPresent(String.self, forKey: .at)
        actions = try c.decodeIfPresent([String].self, forKey: .actions) ?? []
    }

    var targetWorkerId: String? {
        if let worker, !worker.isEmpty { return worker }
        if let subject, subject.hasPrefix("worker:") {
            let id = String(subject.dropFirst("worker:".count))
            return id.isEmpty ? nil : id
        }
        return nil
    }

    var targetRunId: String? {
        if let run, !run.isEmpty { return run }
        if let subject, subject.hasPrefix("run:") {
            let id = String(subject.dropFirst("run:".count))
            return id.isEmpty ? nil : id
        }
        return nil
    }
}
