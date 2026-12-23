import Foundation

/// What the control plane sees of a run's agent now (`live` on
/// `/api/v1/runs`, src/control/api.rs). The change feed doesn't carry it.
struct RunLive: Hashable, Sendable, Codable {
    struct Prompt: Hashable, Sendable, Codable {
        var kind: String?
        var words: String?
    }

    var state: String?
    var prompt: Prompt?
    var seen: RunObservation?
}

/// A docket's agent that another Mac's worker runs. Its pane isn't this
/// hub's, so its `DocketAgent` has no `live`: what it's doing comes from its
/// run. As the web app has it (web/src/bindings.ts).
struct RemoteAgent: Hashable, Sendable, Identifiable {
    let run: String
    let alias: String
    let binding: String
    let block: String
    /// The worker's label: `mbp`.
    let worker: String
    /// Its run is running, its pane bound, and its worker heard from.
    let ready: Bool
    let state: LiveState?
    /// The kind of prompt it waits on, when it does.
    let asks: String?
    let unreachable: Bool
    /// A message that may have gone in, and blocks the next until it's looked at.
    let unclear: Bool

    var id: String { binding }

    /// The live runs bound on a worker that isn't this hub's own. A worker
    /// not known yet gives none: a local agent is never taken for a remote one.
    static func all(_ runs: [RunState], workers: [String: WorkerView]) -> [RemoteAgent] {
        runs.compactMap { r in
            guard r.status != .ended,
                  let a = r.attempts.first(where: { $0.attempt.n == r.current }) ?? r.attempts.last,
                  let b = a.binding, b.state != .released,
                  let w = workers[a.worker ?? b.worker], w.kind != .embedded
            else { return nil }
            let unreachable = (r.live?.seen ?? a.observation).isUnreachable
            return RemoteAgent(
                run: r.run,
                alias: r.alias,
                binding: b.binding,
                block: b.block,
                worker: w.label.isEmpty ? a.workerLabel : w.label,
                ready: !unreachable && a.phase == .running && b.state == .live,
                state: r.live?.state.flatMap(LiveState.init(rawValue:)),
                asks: r.live?.prompt.map { $0.kind ?? "permission" },
                unreachable: unreachable,
                unclear: b.blockedBy != nil
            )
        }
    }

    /// The one an agent on a docket is: by its binding or its pane on that
    /// worker, never by the worker alone.
    static func of(_ a: DocketAgent?, in remote: [RemoteAgent]) -> RemoteAgent? {
        guard let a, a.on, a.live == nil, !a.block.isEmpty, let host = a.host, host.hasPrefix("worker:") else { return nil }
        let label = String(host.dropFirst("worker:".count))
        return remote.first { $0.binding == a.block } ?? remote.first { $0.block == a.block && $0.worker == label }
    }

    /// The docket's agents that are on another Mac, by their pane.
    static func byBlock(_ d: Docket, _ remote: [RemoteAgent]) -> [String: RemoteAgent] {
        guard !remote.isEmpty else { return [:] }
        return Dictionary(d.onAgents.compactMap { a in of(a, in: remote).map { (a.block, $0) } }, uniquingKeysWith: { a, _ in a })
    }

    var waiting: Bool { asks != nil || state == .blocked }
    var busy: Bool { state == .working || state == .starting }

    /// For its icon and tint.
    var icon: LiveState {
        if unreachable { return .idle }
        if waiting { return .blocked }
        return state ?? (ready ? .idle : .starting)
    }

    /// What it's doing, and where: "Idle on mbp".
    var words: String {
        if unreachable { return "Not heard from \(worker)" }
        if waiting { return "Needs you on \(worker)" }
        switch state {
        case .working, .starting: return "Working on \(worker)"
        case .error: return "Failed on \(worker)"
        case .done, .idle: return "Idle on \(worker)"
        case .blocked, nil: return ready ? "Running on \(worker)" : "Starting on \(worker)"
        }
    }

    /// Why it takes no message now, or nil when it does. A worker takes one
    /// only between turns, never queued.
    func refuses(_ app: String) -> String? {
        if unreachable { return "\(words): message it once it's back" }
        if unclear { return "An earlier message may have gone in: check it in the web app first" }
        if !ready { return "\(app) isn't ready on \(worker) yet" }
        if waiting { return "\(app) is waiting on you on \(worker): answer it in the web app or its pane" }
        if busy { return Fleet.waitsWords(app, on: worker) }
        if state == .error { return "\(app) stopped with an error on \(worker)" }
        return nil
    }
}
