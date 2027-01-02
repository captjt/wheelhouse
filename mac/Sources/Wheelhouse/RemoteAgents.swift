import Foundation

/// What the control plane sees of a run's agent now (`live` on
/// `/api/v1/runs` and `/api/v1/snapshot`, src/control/api.rs).
struct RunLive: Hashable, Sendable, Codable {
    struct Prompt: Hashable, Sendable, Codable {
        var record: String?
        var updatedAt: String?
        var kind: String?
        var words: String?
        var digest: String?
        var options: [PromptOption]?

        enum CodingKeys: String, CodingKey {
            case record, kind, words, digest, options
            case updatedAt = "updated_at"
        }

        init(record: String? = nil, updatedAt: String? = nil, kind: String? = nil, words: String? = nil, digest: String? = nil, options: [PromptOption]? = nil) {
            self.record = record
            self.updatedAt = updatedAt
            self.kind = kind
            self.words = words
            self.digest = digest
            self.options = options
        }
    }

    var state: String?
    var stateSince: String?
    var prompt: Prompt?
    var seen: RunObservation?

    enum CodingKeys: String, CodingKey {
        case state, prompt, seen
        case stateSince = "state_since"
    }

    init(state: String? = nil, stateSince: String? = nil, prompt: Prompt? = nil, seen: RunObservation? = nil) {
        self.state = state
        self.stateSince = stateSince
        self.prompt = prompt
        self.seen = seen
    }
}

/// Format an unreachable timestamp as a short readable phrase (`Not heard from mbp since …`).
func notHeardWords(worker: String, since sinceIso: String?) -> String {
    guard let s = sinceIso?.trimmingCharacters(in: .whitespacesAndNewlines), !s.isEmpty else {
        return "Not heard from \(worker)"
    }
    guard let d = date(s) else {
        return "Not heard from \(worker) since \(s)"
    }
    var cal = Calendar(identifier: .gregorian)
    cal.timeZone = TimeZone(secondsFromGMT: 0) ?? .gmt
    let h = cal.component(.hour, from: d)
    let m = cal.component(.minute, from: d)
    return String(format: "Not heard from %@ since %02d:%02d UTC", worker, h, m)
}

/// A docket's agent that another Mac's worker runs. Its pane isn't this
/// hub's, so its `DocketAgent` has no `live`: what it's doing comes from its
/// run and `/api/state`'s `remote_agents` overlay (mirroring `web/src/bindings.ts`).
struct RemoteAgent: Hashable, Sendable, Identifiable {
    let run: String
    let alias: String
    let binding: String
    let generation: Int
    let block: String
    /// The worker's label: `mbp`.
    let worker: String
    /// Agent app id (`claude-code`, `codex`, `agy`, `pi`), when known.
    let app: String?
    /// Its run is running, its pane bound, and its worker heard from.
    let ready: Bool
    let state: LiveState?
    /// Underlying attempt phase (`running`, `suspended`, `waking`, …), when known.
    let attemptPhase: String?
    /// When `state` began (`state_since` / `since`).
    let stateSince: String?
    /// The full prompt currently waiting in this binding, if any.
    let prompt: RunLive.Prompt?
    let unreachable: Bool
    /// When the worker became unreachable, if known.
    let unreachableSince: String?
    /// Structured T11 block from `binding.blocked_by`, if an unclear delivery blocks typing.
    let blockedBy: RunBinding.BlockedBy?
    /// Whether the worker advertised `"interactive.v1"` (screen, picker, pick, focus, steer).
    let interactive: Bool?

    var id: String { binding }

    /// The kind of prompt it waits on, when it does.
    var asks: String? { prompt.map { $0.kind ?? "permission" } }
    /// A message that may have gone in, and blocks the next until it's resolved.
    var unclear: Bool { blockedBy != nil }

    init(
        run: String,
        alias: String,
        binding: String,
        generation: Int = 1,
        block: String,
        worker: String,
        app: String? = nil,
        ready: Bool,
        state: LiveState?,
        attemptPhase: String? = nil,
        stateSince: String? = nil,
        prompt: RunLive.Prompt? = nil,
        unreachable: Bool,
        unreachableSince: String? = nil,
        blockedBy: RunBinding.BlockedBy? = nil,
        interactive: Bool? = nil
    ) {
        self.run = run
        self.alias = alias
        self.binding = binding
        self.generation = generation
        self.block = block
        self.worker = worker
        self.app = app
        self.ready = ready
        self.state = state
        self.attemptPhase = attemptPhase
        self.stateSince = stateSince
        self.prompt = prompt
        self.unreachable = unreachable
        self.unreachableSince = unreachableSince
        self.blockedBy = blockedBy
        self.interactive = interactive
    }

    /// The live runs bound on a worker that isn't this hub's own. A worker
    /// not known yet gives none: a local agent is never taken for a remote one.
    static func all(_ runs: [RunState], workers: [String: WorkerView]) -> [RemoteAgent] {
        runs.compactMap { r in
            guard r.status != .ended,
                  let a = r.attempts.first(where: { $0.attempt.n == r.current }) ?? r.attempts.last,
                  let b = a.binding, b.state != .released,
                  let w = workers[a.worker ?? b.worker], w.kind != .embedded
            else { return nil }
            let obs = r.live?.seen ?? a.observation
            let unreachable = obs.isUnreachable
            let unreachableSince: String? = {
                if case let .unreachable(since) = obs { return since }
                return nil
            }()
            let waking = r.status == .waking || a.phase == .waking || obs.isWaking
            let suspended = !waking && (r.status == .suspended || a.phase == .suspended || obs.isSuspended)
            let liveState: LiveState? = r.live?.state.flatMap(LiveState.init(rawValue:)) ?? (waking ? .waking : suspended ? .suspended : nil)
            let interactive = w.capabilities.map { $0.features.contains("interactive.v1") }
            return RemoteAgent(
                run: r.run,
                alias: r.alias,
                binding: b.binding,
                generation: b.generation,
                block: b.block,
                worker: w.label.isEmpty ? a.workerLabel : w.label,
                app: nil,
                ready: !unreachable && (a.phase == .running || waking || suspended) && b.state == .live,
                state: liveState,
                attemptPhase: a.phase.rawValue,
                stateSince: r.live?.stateSince,
                prompt: r.live?.prompt,
                unreachable: unreachable,
                unreachableSince: unreachableSince,
                blockedBy: b.blockedBy,
                interactive: interactive
            )
        }
    }

    /// Build a `RemoteAgent` directly from `/api/state`'s `docket.remote_agents` entry.
    static func fromState(_ rl: Live) -> RemoteAgent? {
        guard let binding = rl.binding, !binding.isEmpty,
              let run = rl.run, !run.isEmpty,
              let worker = rl.worker, !worker.isEmpty
        else { return nil }
        let unreachable = rl.unreachable
        return RemoteAgent(
            run: run,
            alias: rl.alias ?? run,
            binding: binding,
            generation: rl.generation ?? 1,
            block: rl.block,
            worker: worker,
            app: rl.app.isEmpty ? nil : rl.app,
            ready: !unreachable,
            state: rl.state,
            attemptPhase: rl.attemptPhase,
            stateSince: rl.stateSince,
            prompt: rl.promptObj,
            unreachable: unreachable,
            unreachableSince: unreachable ? rl.stateSince : nil,
            blockedBy: rl.blockedBy,
            interactive: nil
        )
    }

    /// Merge RunBook's `RemoteAgent.all` with fresh live overlays from `/api/state`'s `docket.remote_agents`.
    static func mergeState(_ base: [RemoteAgent], stateRemotes: [Live]) -> [RemoteAgent] {
        guard !stateRemotes.isEmpty else { return base }
        var byBinding: [String: Live] = [:]
        for rl in stateRemotes {
            if let b = rl.binding, !b.isEmpty { byBinding[b] = rl }
        }
        var seen = Set<String>()
        var out: [RemoteAgent] = []
        for r in base {
            seen.insert(r.binding)
            guard let rl = byBinding[r.binding] else {
                out.append(r)
                continue
            }
            let unreachable = rl.unreachable || r.unreachable
            let nextState = rl.j["state"].exists ? rl.state : r.state
            let nextPhase = rl.attemptPhase ?? r.attemptPhase
            let waking = nextState == .waking || nextPhase == "waking"
            let suspended = !waking && (nextState == .suspended || nextPhase == "suspended")
            let nextPrompt: RunLive.Prompt? = rl.j["prompt"].exists ? rl.promptObj : r.prompt
            let nextBlockedBy: RunBinding.BlockedBy? = rl.j["blocked_by"].exists ? rl.blockedBy : r.blockedBy
            out.append(RemoteAgent(
                run: r.run,
                alias: r.alias,
                binding: r.binding,
                generation: rl.generation ?? r.generation,
                block: r.block.isEmpty ? rl.block : r.block,
                worker: r.worker,
                app: rl.app.isEmpty ? r.app : rl.app,
                ready: !unreachable && (waking || suspended || r.ready),
                state: nextState,
                attemptPhase: nextPhase,
                stateSince: rl.stateSince ?? r.stateSince,
                prompt: nextPrompt,
                unreachable: unreachable,
                unreachableSince: r.unreachableSince ?? (unreachable ? rl.stateSince : nil),
                blockedBy: nextBlockedBy,
                interactive: r.interactive
            ))
        }
        for rl in stateRemotes {
            if let b = rl.binding, !seen.contains(b), let ra = fromState(rl) {
                out.append(ra)
            }
        }
        return out
    }

    /// The one an agent on a docket is: by its binding or its pane on that
    /// worker, never by the worker alone.
    static func of(_ a: DocketAgent?, in remote: [RemoteAgent]) -> RemoteAgent? {
        guard let a, a.on, a.live == nil, !a.block.isEmpty, let host = a.host, host.hasPrefix("worker:") else { return nil }
        let label = String(host.dropFirst("worker:".count))
        return remote.first { $0.binding == a.block } ?? remote.first { $0.block == a.block && $0.worker == label }
    }

    /// The docket's agents that are on another Mac, by their pane (or binding).
    static func byBlock(_ d: Docket, _ remote: [RemoteAgent]) -> [String: RemoteAgent] {
        guard !remote.isEmpty else { return [:] }
        return Dictionary(d.onAgents.compactMap { a in of(a, in: remote).map { (a.block, $0) } }, uniquingKeysWith: { a, _ in a })
    }

    /// Most urgent remote agent for a docket's pill and inspector (blocked > error > working > unreachable > idle).
    static func mostUrgent(in remote: [RemoteAgent]) -> RemoteAgent? {
        remote.max { urgency($0) < urgency($1) }
    }

    private static func urgency(_ r: RemoteAgent) -> Int {
        if r.unreachable { return 3 }
        if r.waiting { return 7 }
        if r.state == .error { return 6 }
        if r.isWaking { return 5 }
        if r.busy { return 4 }
        if r.isSuspended { return 2 }
        if r.ready { return 1 }
        return 0
    }

    var isWaking: Bool { state == .waking || attemptPhase == "waking" }
    var isSuspended: Bool { !isWaking && (state == .suspended || attemptPhase == "suspended") }
    var waiting: Bool { asks != nil || state == .blocked }
    var busy: Bool { state == .working || state == .starting }

    /// Whether this remote agent supports mid-turn steering (`Send now` with `steer: true`).
    func canSteer(fallbackApp: String? = nil) -> Bool {
        guard ready, !unreachable, !unclear, !waiting, !isWaking, !isSuspended, busy, interactive != false else { return false }
        return supportsSteer(app ?? fallbackApp)
    }

    /// For its icon and tint.
    var icon: LiveState {
        if unreachable { return .idle }
        if waiting { return .blocked }
        if isWaking { return .waking }
        if isSuspended { return .suspended }
        return state ?? (ready ? .idle : .starting)
    }

    /// What it's doing, and where: "Idle on mbp", "Waking sandbox on yard…", "Suspended on yard", or unreachable.
    var words: String {
        if unreachable { return notHeardWords(worker: worker, since: unreachableSince) }
        if waiting {
            if isWaking { return "Waiting · waking sandbox on \(worker)…" }
            if isSuspended { return "Waiting (suspended) on \(worker)" }
            return "Needs you on \(worker)"
        }
        if isWaking { return "Waking sandbox on \(worker)…" }
        if isSuspended { return "Suspended on \(worker)" }
        switch state {
        case .working, .starting: return "Working on \(worker)"
        case .waking: return "Waking sandbox on \(worker)…"
        case .suspended: return "Suspended on \(worker)"
        case .error: return "Failed on \(worker)"
        case .done, .idle: return "Idle on \(worker)"
        case .blocked, nil: return ready ? "Running on \(worker)" : "Starting on \(worker)"
        }
    }

    /// Helpful status copy for Chat (`RemoteNowLine`), noting wake-on-message for suspended/waking sandboxes.
    var chatStatusWords: String {
        if isWaking { return "Waking sandbox on \(worker)… · send a message to queue it" }
        if isSuspended { return "Suspended on \(worker) · send a message to wake it" }
        return words
    }

    /// Why it takes no message now, or nil when it does. A worker takes one
    /// between turns, never queued (unless steered mid-turn); suspended/waking
    /// sandboxes accept messages and wake automatically on delivery.
    func refuses(_ app: String) -> String? {
        if unreachable { return "\(words): message it once it's back" }
        if unclear { return "An earlier message may have gone in: resolve it above first" }
        if !ready { return "\(app) isn't ready on \(worker) yet" }
        if waiting {
            if prompt?.kind == "question" {
                return "\(app) has a question on \(worker): answer it above or in its pane"
            }
            return "\(app) is waiting on you on \(worker): approve or deny above"
        }
        if busy { return "\(app) is busy on \(worker): message it when its turn ends" }
        if state == .error { return "\(app) stopped with an error on \(worker)" }
        return nil
    }

    /// Build an answerable permission prompt ask from this remote agent, when reachable and permission-kind.
    func promptAsk(docket: String) -> RemotePromptAsk? {
        guard !unreachable,
              let p = prompt,
              let digest = p.digest, !digest.isEmpty,
              (p.kind ?? "permission") == "permission"
        else { return nil }
        return RemotePromptAsk(
            docket: docket,
            run: run,
            alias: alias,
            binding: binding,
            generation: generation,
            worker: worker,
            prompt: RunLive.Prompt(
                record: p.record ?? "",
                updatedAt: p.updatedAt ?? "",
                kind: p.kind ?? "permission",
                words: p.words,
                digest: digest,
                options: p.options
            ),
            at: p.updatedAt
        )
    }

    /// Build a T11 delivery block callout from `binding.blocked_by`, if present.
    var deliveryBlock: RemoteDeliveryBlock? {
        guard let b = blockedBy, !b.delivery.isEmpty else { return nil }
        return RemoteDeliveryBlock(
            binding: binding,
            delivery: b.delivery,
            alias: alias,
            worker: worker,
            words: RemoteDeliveryState.describe(b.state).words
        )
    }

    /// Build a projected `Live` for `QuestionPicker` when this remote agent is asking a question.
    func pickerLive(fallbackApp: String? = nil) -> Live? {
        guard !unreachable, state == .blocked, prompt?.kind == "question" else { return nil }
        var obj: [String: JSON] = [
            "block": .string(block),
            "binding": .string(binding),
            "worker": .string(worker),
            "host": .string("worker:\(worker)"),
            "run": .string(run),
            "alias": .string(alias),
            "generation": .number(Double(generation)),
            "remote": .bool(true),
            "runtime": .string("rex"),
            "app": .string(app ?? fallbackApp ?? "claude-code"),
            "state": .string("blocked"),
            "kind": .string("question"),
            "pickable": .bool(true),
            "answerable": .bool(false),
            "short": .bool(false),
            "stale": .bool(false),
            "unreachable": .bool(false),
        ]
        if let w = prompt?.words { obj["msg"] = .string(w) }
        if let since = prompt?.updatedAt ?? stateSince { obj["since"] = .string(since) }
        return Live(j: .object(obj))
    }
}

// MARK: - Remote permission prompt answering (`POST /api/v1/bindings/{b}/answer`)

enum RemoteAnswerChoice: String, Hashable, Sendable, Codable {
    case approve
    case deny
}

/// A remote binding's permission prompt, with everything `/api/v1/bindings/{b}/answer` needs.
struct RemotePromptAsk: Hashable, Sendable, Identifiable {
    let docket: String
    let run: String
    let alias: String
    let binding: String
    let generation: Int
    let worker: String
    let prompt: RunLive.Prompt
    let at: String?

    var id: String { "\(binding):\(generation):\(prompt.digest ?? "")" }

    var digest: String { prompt.digest ?? "" }

    /// Whether the prompt looks like a workspace trust dialog (Claude Code, Codex, or Antigravity).
    var isTrustDialog: Bool {
        if prompt.kind == "trust" || prompt.record == "startup/trust" { return true }
        let w = (prompt.words ?? "").lowercased()
        return w.contains("trust this folder")
            || w.contains("do you trust the files")
            || w.contains("do you trust the contents")
            || w.contains("folder access")
    }

    var wordsText: String {
        let trimmed = prompt.words?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return trimmed.isEmpty ? "A permission prompt with no words: look at its pane before approving." : trimmed
    }

    /// Build a `RemotePromptAsk` from a remote `Ask` in `/api/state`'s `asks[]` (or nil if unreachable/incomplete).
    static func fromAsk(_ a: Ask, docket d: Docket? = nil) -> RemotePromptAsk? {
        guard a.remote, !a.unreachable,
              let binding = a.binding, !binding.isEmpty,
              let run = a.run, !run.isEmpty,
              let generation = a.generation
        else { return nil }
        let fromDocket = d?.remoteAgents.first(where: { $0.binding == binding })
        guard let digest = a.promptDigest ?? fromDocket?.promptDigest, !digest.isEmpty else { return nil }
        let updatedAt = a.updatedAt ?? fromDocket?.updatedAt ?? a.since ?? ""
        let kind = a.kind ?? fromDocket?.kind ?? "permission"
        guard kind == "permission" || kind == "trust" else { return nil }
        let opts = !a.options.isEmpty ? a.options : (fromDocket?.options ?? [])
        return RemotePromptAsk(
            docket: a.docket,
            run: run,
            alias: a.alias ?? a.docket,
            binding: binding,
            generation: generation,
            worker: a.worker ?? "another Mac",
            prompt: RunLive.Prompt(
                record: a.record ?? fromDocket?.record ?? "",
                updatedAt: updatedAt,
                kind: kind,
                words: a.msg ?? fromDocket?.msg,
                digest: digest,
                options: opts.isEmpty ? nil : opts
            ),
            at: updatedAt.isEmpty ? nil : updatedAt
        )
    }

    /// Prompts and read-only notices for `RunDetailView`, matching `runDetailPrompts` in `web/src/bindings.ts`.
    static func forRunDetail(_ run: RunState?, attention: [Concern]) -> (asks: [RemotePromptAsk], notices: [String]) {
        var asks: [RemotePromptAsk] = []
        var notices: [String] = []
        guard let run else { return (asks, notices) }
        var covered = Set<String>()
        for c in attention where c.kind == "prompt" && c.run == run.run {
            if let b = c.binding, !b.isEmpty { covered.insert(b) }
            if let ask = c.promptAsk {
                asks.append(ask)
            } else {
                let text = c.text.trimmingCharacters(in: .whitespacesAndNewlines)
                if !text.isEmpty { notices.append(text) }
            }
        }
        guard let cur = run.currentAttempt,
              let binding = cur.binding?.binding, !binding.isEmpty,
              cur.binding?.state != .released,
              run.status != .ended,
              !covered.contains(binding),
              cur.phase == .running || cur.phase == .waiting
        else { return (asks, notices) }

        let obs = run.live?.seen ?? cur.observation
        let worker = cur.workerLabel.isEmpty ? "another Mac" : cur.workerLabel
        let lp = run.live?.prompt
        let blocked = run.live?.state == "blocked"
        if case let .unreachable(since) = obs {
            if lp != nil || blocked {
                notices.append(notHeardWords(worker: worker, since: since))
            }
            return (asks, notices)
        }
        if let lp, let digest = lp.digest, !digest.isEmpty, (lp.kind ?? "permission") == "permission" {
            asks.append(RemotePromptAsk(
                docket: run.docket,
                run: run.run,
                alias: run.alias,
                binding: binding,
                generation: cur.binding?.generation ?? 1,
                worker: worker,
                prompt: RunLive.Prompt(
                    record: lp.record ?? "",
                    updatedAt: lp.updatedAt ?? "",
                    kind: lp.kind ?? "permission",
                    words: lp.words,
                    digest: digest,
                    options: lp.options
                ),
                at: lp.updatedAt
            ))
        } else if blocked {
            notices.append("\(run.alias) on \(worker) is waiting: answer it in its pane")
        }
        return (asks, notices)
    }
}

/// What a remote permission answer came to (mirroring `Answered` in `web/src/bindings.ts`).
enum RemoteAnswered: Equatable, Sendable {
    case confirmed(cleared: Bool, headline: String, detail: String?)
    case stale(headline: String, detail: String?)
    case unavailable(headline: String, detail: String?)
    case uncertain(headline: String, detail: String?)
    case error(headline: String)

    var headline: String {
        switch self {
        case let .confirmed(_, h, _), let .stale(h, _), let .unavailable(h, _), let .uncertain(h, _), let .error(h):
            h
        }
    }

    var detail: String? {
        switch self {
        case let .confirmed(_, _, d), let .stale(_, d), let .unavailable(_, d), let .uncertain(_, d):
            d
        case .error:
            nil
        }
    }

    var isSettled: Bool {
        switch self {
        case .confirmed, .unavailable: true
        default: false
        }
    }

    static func parse(status: Int, data: Data, ask: RemotePromptAsk, choice: RemoteAnswerChoice, option: PromptOption? = nil) -> RemoteAnswered {
        let j = (try? JSON.parse(data)) ?? JSON(any: NSNull())
        let verb = choice == .approve ? "Approved" : "Denied"
        let why = j["why"].text?.trimmingCharacters(in: .whitespacesAndNewlines)
        switch j["result"].str {
        case "confirmed":
            let cleared = j["cleared"].exists ? j["cleared"].bool : true
            let words = ask.prompt.words?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            if !cleared {
                return .confirmed(cleared: false, headline: "\(verb), but the prompt is still showing.", detail: "Look at the pane.")
            }
            if let option, option.kind != "approve", option.kind != "deny" {
                return .confirmed(cleared: true, headline: "\(verb) (\(option.label))", detail: nil)
            }
            return .confirmed(cleared: true, headline: words.isEmpty ? "\(verb)." : "\(verb): \(words)", detail: nil)
        case "stale":
            return .stale(headline: "It changed: look again.", detail: why ?? "Nothing was sent.")
        case "unavailable":
            return .unavailable(headline: why ?? "Wheelhouse can't answer that prompt. Answer it in Rex.", detail: nil)
        case "uncertain":
            return .uncertain(
                headline: "It may have gone in.",
                detail: "\(why ?? "Its Mac hasn't said whether the key went in.") Check again before answering it another way."
            )
        default:
            let err = RunBook.decodeApiError(HubClient.RawResponse(status: status, data: data, etag: nil))
            return .error(headline: err.message)
        }
    }
}

/// One nonce per tap: prevents double-tap sends and lets "Check again" replay the exact same nonce
/// after an uncertain answer so the worker never presses a key twice.
struct PromptTaps: Sendable {
    private var curKey: String?
    private var curNonce: String?
    private(set) var flying = false
    private let makeNonce: @Sendable () -> String

    init(makeNonce: @escaping @Sendable () -> String = { Store.pressNonce() }) {
        self.makeNonce = makeNonce
    }

    private func key(for ask: RemotePromptAsk, choice: RemoteAnswerChoice, option: PromptOption? = nil) -> String {
        "\(ask.binding)|\(ask.generation)|\(ask.digest)|\(choice.rawValue)|\(option.map { "\($0.n):\($0.label)" } ?? "")"
    }

    mutating func tap(_ ask: RemotePromptAsk, choice: RemoteAnswerChoice, option: PromptOption? = nil) -> String? {
        guard !flying else { return nil }
        flying = true
        let n = makeNonce()
        curKey = key(for: ask, choice: choice, option: option)
        curNonce = n
        return n
    }

    mutating func again(_ ask: RemotePromptAsk, choice: RemoteAnswerChoice, option: PromptOption? = nil) -> String? {
        guard !flying, let curKey, let curNonce, curKey == key(for: ask, choice: choice, option: option) else { return nil }
        flying = true
        return curNonce
    }

    mutating func done() {
        flying = false
    }
}

// MARK: - T11 delivery block & remote send outcomes

struct RemoteDeliveryBlock: Hashable, Sendable, Identifiable {
    let binding: String
    let delivery: String?
    let alias: String
    let worker: String
    let words: String

    var id: String { "\(binding):\(delivery ?? "unknown")" }
}

enum RemoteDelivered: Equatable, Sendable {
    case delivered(delivery: String, steered: Bool)
    case refused(words: String)
    case unclear(words: String, binding: String, delivery: String)
    case blocked(words: String, binding: String, delivery: String?)

    var isDelivered: Bool {
        if case .delivered = self { return true }
        return false
    }

    /// Parse `POST /api/dockets/{id}/send`'s response for a remote binding: 200, 409 (refused or T11 blocked), 502 (unclear).
    static func parse(status: Int, data: Data, binding: String, nonce: String) -> RemoteDelivered {
        let j = (try? JSON.parse(data)) ?? JSON(any: NSNull())
        if (200 ..< 300).contains(status) {
            let del = j["delivery"].text ?? nonce
            return .delivered(delivery: del, steered: j["steered"].bool)
        }
        let words = RunBook.decodeApiError(HubClient.RawResponse(status: status, data: data, etag: nil)).message
        let structDelivery = j["delivery"].text ?? j["error"]["delivery"].text
        let structBinding = j["binding"].text ?? j["error"]["binding"].text
        if status == 502 {
            return .unclear(words: words, binding: structBinding ?? binding, delivery: structDelivery ?? nonce)
        }
        let blockedDelivery = structDelivery ?? extractBlockedDelivery(words)
        if status == 409, let blockedDelivery {
            return .blocked(words: words, binding: structBinding ?? binding, delivery: blockedDelivery)
        }
        return .refused(words: words)
    }

    /// Fallback regex for older hubs naming a T11 delivery in plain text.
    static func extractBlockedDelivery(_ words: String) -> String? {
        let pattern = #"\(([0-9a-f]{32})\) (?:may have gone in|is still being typed)"#
        guard let re = try? NSRegularExpression(pattern: pattern),
              let match = re.firstMatch(in: words, range: NSRange(words.startIndex..., in: words)),
              let range = Range(match.range(at: 1), in: words)
        else { return nil }
        return String(words[range])
    }

    /// Human-readable cause sentence for a T11 block card.
    var blockDetailWords: String? {
        switch self {
        case .blocked:
            return "Nothing was sent just now: that one comes first."
        case let .unclear(words, _, _):
            let cause = words.components(separatedBy: " It may have gone in").first?.trimmingCharacters(in: .whitespacesAndNewlines) ?? words
            let trimmed = cause.hasSuffix(".") ? String(cause.dropLast()) : cause
            return (!trimmed.isEmpty && cause != words.trimmingCharacters(in: .whitespacesAndNewlines)) ? "Why: \(trimmed)." : words
        default:
            return nil
        }
    }
}

enum RemoteDeliveryState {
    static func describe(_ state: String) -> (words: String, blocks: Bool) {
        switch state {
        case "delivered": ("It went in.", false)
        case "queued": ("Its Mac hasn't said yet.", true)
        case "expired": ("Its Mac didn't take it in time, and may still type it.", true)
        case "uncertain": ("It may have gone in.", true)
        case "refused": ("Nothing was typed.", false)
        case "stale": ("Its agent moved on: nothing was typed.", false)
        case "resolved": ("Resolved: you looked at the pane.", false)
        default: ("It's \(state).", true)
        }
    }
}
