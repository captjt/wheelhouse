import Foundation
import Observation
import os

/// HTTP transport for Fleet v2 owner API reads and commands, mocked in `swift test`.
protocol RunFeedTransport: Sendable {
    func get(_ path: String, longPoll: Bool) async throws -> HubClient.RawResponse
    func post(_ path: String, body: [String: Any], timeout: TimeInterval) async throws -> HubClient.RawResponse
    func put(_ path: String, body: [String: Any], timeout: TimeInterval) async throws -> HubClient.RawResponse
    func patch(_ path: String, body: [String: Any], timeout: TimeInterval) async throws -> HubClient.RawResponse
    func delete(_ path: String, body: [String: Any]?, timeout: TimeInterval) async throws -> HubClient.RawResponse
}

extension RunFeedTransport {
    func put(_ path: String, body: [String: Any], timeout: TimeInterval) async throws -> HubClient.RawResponse {
        HubClient.RawResponse(status: 501, data: Data(), etag: nil)
    }

    func patch(_ path: String, body: [String: Any], timeout: TimeInterval) async throws -> HubClient.RawResponse {
        HubClient.RawResponse(status: 501, data: Data(), etag: nil)
    }

    func delete(_ path: String, body: [String: Any]?, timeout: TimeInterval) async throws -> HubClient.RawResponse {
        HubClient.RawResponse(status: 501, data: Data(), etag: nil)
    }
}

extension HubClient: RunFeedTransport {
    func get(_ path: String, longPoll: Bool) async throws -> HubClient.RawResponse {
        try await rawGet(path, longPoll: longPoll)
    }

    func post(_ path: String, body: [String: Any], timeout: TimeInterval) async throws -> HubClient.RawResponse {
        try await rawPost(path, body, timeout: timeout)
    }

    func put(_ path: String, body: [String: Any], timeout: TimeInterval) async throws -> HubClient.RawResponse {
        try await rawPut(path, body, timeout: timeout)
    }

    func patch(_ path: String, body: [String: Any], timeout: TimeInterval) async throws -> HubClient.RawResponse {
        try await rawPatch(path, body, timeout: timeout)
    }

    func delete(_ path: String, body: [String: Any]?, timeout: TimeInterval) async throws -> HubClient.RawResponse {
        try await rawDelete(path, body, timeout: timeout)
    }
}

/// Result of `POST /api/v1/runs/{run}/commands`.
enum RunCommandOutcome: Equatable, Sendable {
    case done(RunState)
    case stale(message: String, run: RunState?, again: Bool, rereadError: String?)
    case refused(code: String, message: String)
    case unknown(message: String)
}

/// Result of `POST /api/v1/workers/{worker}/commands`.
enum WorkerCommandOutcome: Equatable, Sendable {
    case done(WorkerView)
    case stale(message: String, worker: WorkerView?)
    case refused(code: String, message: String)
    case unknown(message: String)
}

/// The Mac app's single live store of runs, workers and pools on the change
/// feed. Starts from a paginated `/api/v1/snapshot`,
/// then follows `/api/v1/changes` by cursor. On 410 `cursor_expired`, drops
/// all cached objects so nothing stale appears actionable and takes a fresh
/// snapshot. Works both with long polling (`wait_ms=25000`) and with
/// `/api/events`'s `{"type": "changes", "seq": N}` hint once wired.
@Observable @MainActor
final class RunBook {
    private let transport: any RunFeedTransport
    private let longPollWaitMs: Int

    static let feedKinds = "run,worker,provider,pool,effect,lineage"

    private(set) var runs: [String: RunState] = [:]
    private(set) var workers: [String: WorkerView] = [:]
    private(set) var providers: [String: ProviderView] = [:]
    private(set) var pools: [String: PoolView] = [:]
    private(set) var providerPoolsList: [PoolView] = []
    private(set) var effects: [String: EffectView] = [:]
    private(set) var lineages: [String: LineageView] = [:]

    private(set) var cursor: String?
    private(set) var lastSeq: UInt64 = 0
    private(set) var hasSnapshot = false
    /// Increments each time a snapshot installs so open docket pages re-merge older history.
    private(set) var snapshotGeneration: UInt64 = 0
    /// True while recovering from 410 `cursor_expired`: nothing stale is shown as actionable.
    private(set) var resnapshotting = false
    private(set) var error: String?
    /// Bumps on every state change (for views watching a run's explanation).
    private(set) var version = 0

    /// Highest applied change sequence per subject key (`run:<id>`, `worker:<id>`, ...).
    @ObservationIgnored private var subjectSeq: [String: UInt64] = [:]
    /// Per-run version bump whenever a run's stored state changes.
    @ObservationIgnored private var runVersions: [String: Int] = [:]
    /// Per-run version bump strictly when the change feed (snapshot or changes) updates that run.
    @ObservationIgnored private var feedRunVersions: [String: Int] = [:]
    /// Per-effect version bump when the change feed updates that effect.
    @ObservationIgnored private var feedEffectVersions: [String: Int] = [:]
    /// Whether `GET /api/v1/runs?docket=<d>&status=all&limit=200` returned a `next` cursor.
    @ObservationIgnored private var docketHasMore: [String: Bool] = [:]
    /// Per docket, its live runs as last read whole: `live` and a binding's
    /// `blocked_by` aren't in the feed.
    private(set) var liveRuns: [String: [String: RunState]] = [:]
    @ObservationIgnored private var loopTask: Task<Void, Never>?
    @ObservationIgnored private var wakeContinuation: CheckedContinuation<Void, Never>?
    @ObservationIgnored private var pendingWake = false
    /// Monotonic counter bumped on every reset/resnapshot so in-flight reads from an older generation are dropped.
    @ObservationIgnored private var generation: UInt64 = 0
    /// Highest `seq` announced by a `{"type": "changes", "seq": N}` hint.
    @ObservationIgnored private(set) var lastHintSeq: UInt64 = 0
    @ObservationIgnored private var removedEffects: Set<String> = []
    @ObservationIgnored private var removedLineages: Set<String> = []

    static let commandTimeoutSeconds: TimeInterval = 30
    private static let logger = Logger(subsystem: "dev.wheelhouse.app", category: "RunBook")

    init(transport: any RunFeedTransport, longPollWaitMs: Int = 25_000) {
        self.transport = transport
        self.longPollWaitMs = longPollWaitMs
    }

    // MARK: - Queries

    func run(_ id: String) -> RunState? {
        runs[id]
    }

    func runVersion(_ id: String) -> Int {
        _ = version
        return runVersions[id] ?? 0
    }

    func feedRunVersion(_ id: String) -> Int {
        _ = version
        return feedRunVersions[id] ?? 0
    }

    /// Runs for a docket, live first then ended, each newest first.
    func runs(for docket: String) -> [RunState] {
        RunState.order(runs.values.filter { $0.docket == docket })
    }

    func docketHasMoreRuns(_ docket: String) -> Bool {
        _ = version
        return docketHasMore[docket] ?? false
    }

    /// All non-revoked workers ordered with embedded first, then by label.
    var orderedWorkers: [WorkerView] {
        workers.values
            .filter { $0.state != .revoked }
            .sorted { a, b in
                if (a.kind == .embedded) != (b.kind == .embedded) {
                    return a.kind == .embedded
                }
                if a.label != b.label { return a.label.localizedCaseInsensitiveCompare(b.label) == .orderedAscending }
                return a.worker < b.worker
            }
    }

    func worker(_ id: String) -> WorkerView? {
        workers[id]
    }

    var orderedProviders: [ProviderView] {
        providers.values
            .filter { $0.state != .revoked }
            .sorted { a, b in
                if a.label != b.label { return a.label.localizedCaseInsensitiveCompare(b.label) == .orderedAscending }
                return a.provider < b.provider
            }
    }

    func provider(_ id: String) -> ProviderView? {
        providers[id]
    }

    var orderedPools: [PoolView] {
        var merged = pools
        for p in providerPoolsList where merged[p.name] == nil {
            merged[p.name] = p
        }
        return merged.values.sorted { $0.name.localizedCaseInsensitiveCompare($1.name) == .orderedAscending }
    }

    var hostPools: [PoolView] {
        orderedPools.filter { $0.kind == "host" }
    }

    var providerPools: [PoolView] {
        orderedPools.filter { $0.kind == "provider" }
    }

    var orderedEffects: [EffectView] {
        EffectView.order(Array(effects.values))
    }

    func effects(for docket: String) -> [EffectView] {
        EffectView.order(effects.values.filter { $0.docket == docket })
    }

    func effect(_ id: String) -> EffectView? {
        effects[id]
    }

    func feedEffectVersion(_ id: String) -> Int {
        _ = version
        return feedEffectVersions[id] ?? 0
    }

    var effectAttentionCount: Int {
        let all = Array(effects.values)
        return all.filter { $0.needsAttention(in: all) }.count
    }

    var orderedLineages: [LineageView] {
        lineages.values.sorted { $0.lineage < $1.lineage }
    }

    func lineages(for docket: String) -> [LineageView] {
        lineages.values.filter { $0.docket == docket }.sorted { $0.lineage < $1.lineage }
    }

    func lineage(_ name: String) -> LineageView? {
        lineages[name]
    }

    // MARK: - Feed lifecycle

    func start() {
        guard loopTask == nil else { return }
        loopTask = Task { [weak self] in
            await self?.runLoop()
        }
    }

    func stop() {
        loopTask?.cancel()
        loopTask = nil
        resumeWake()
    }

    /// Called when `/api/events` delivers `{"type": "changes", "seq": N}`.
    /// Wakes the feed if the announced sequence is ahead of our cursor.
    func onHint(seq: UInt64?) {
        if let seq {
            if seq <= lastSeq && cursor != nil { return }
            lastHintSeq = max(lastHintSeq, seq)
        }
        nudge()
    }

    /// Wake any sleeping backoff or idle wait so the feed polls immediately.
    func nudge() {
        pendingWake = true
        resumeWake()
    }

    /// Drop cached state and take a fresh snapshot (e.g. hub address changed).
    func resetAndResnapshot() {
        let wasRunning = loopTask != nil
        clearForResnapshot()
        if wasRunning {
            loopTask?.cancel()
            loopTask = nil
            resumeWake()
            start()
        } else {
            nudge()
        }
    }

    private func resumeWake() {
        if let cont = wakeContinuation {
            wakeContinuation = nil
            cont.resume()
        }
    }

    func sleepOrWake(seconds: Double) async {
        if pendingWake {
            pendingWake = false
            return
        }
        var timer: Task<Void, Never>?
        await withTaskCancellationHandler {
            await withCheckedContinuation { (cont: CheckedContinuation<Void, Never>) in
                if self.pendingWake || Task.isCancelled {
                    self.pendingWake = false
                    cont.resume()
                    return
                }
                self.wakeContinuation = cont
                timer = Task { @MainActor [weak self] in
                    try? await Task.sleep(for: .seconds(seconds))
                    self?.resumeWake()
                }
            }
        } onCancel: {
            Task { @MainActor [weak self] in
                self?.resumeWake()
            }
        }
        timer?.cancel()
        pendingWake = false
    }

    /// Compute retry sleep with jitter, honoring a server-supplied `retry_after_ms`.
    static func backoffSeconds(base: Double, retryAfterMs: UInt64?, jitterUnit: Double) -> Double {
        let u = min(max(jitterUnit, 0.0), 1.0)
        if let ms = retryAfterMs, ms > 0 {
            let floor = Double(ms) / 1000.0
            return floor + 0.25 * u
        }
        return base * (0.8 + 0.4 * u)
    }

    private func runLoop() async {
        var backoff = 1.0
        while !Task.isCancelled {
            let gen = generation
            do {
                if cursor == nil {
                    try await takeSnapshot()
                    backoff = 1.0
                } else {
                    let more = try await pollChanges(waitMs: longPollWaitMs)
                    backoff = 1.0
                    if more { continue }
                }
            } catch is CancellationError {
                return
            } catch FeedSyncError.cursorExpired {
                if Task.isCancelled || gen != generation { return }
                clearForResnapshot()
                backoff = 1.0
                // Loop immediately takes a fresh snapshot.
                continue
            } catch {
                if Task.isCancelled || gen != generation { return }
                self.error = Self.errorMessage(error)
                let retryAfterMs: UInt64?
                if case let FeedSyncError.http(status, _, ms) = error, status == 503 || status == 429 {
                    retryAfterMs = ms
                } else {
                    retryAfterMs = nil
                }
                let wait = Self.backoffSeconds(base: backoff, retryAfterMs: retryAfterMs, jitterUnit: Double.random(in: 0 ... 1))
                await sleepOrWake(seconds: wait)
                if Task.isCancelled || gen != generation { return }
                backoff = min(backoff * 2, 10.0)
            }
        }
    }

    /// One deterministic sync step for tests and callers: takes a snapshot when
    /// no cursor is held, else polls changes (draining `more: true` pages and
    /// automatically taking a fresh snapshot on 410 `cursor_expired`).
    @discardableResult
    func syncStep(waitMs: Int = 0) async throws -> Bool {
        if cursor == nil {
            try await takeSnapshot()
            return true
        }
        do {
            var changedAny = false
            while true {
                let (more, applied) = try await pollChangesDetailed(waitMs: waitMs)
                if applied { changedAny = true }
                if !more { break }
            }
            return changedAny
        } catch FeedSyncError.cursorExpired {
            clearForResnapshot()
            try await takeSnapshot()
            return true
        }
    }

    /// Drop every cached object on 410 so nothing stale shows as actionable.
    func clearForResnapshot() {
        generation &+= 1
        runs.removeAll()
        liveRuns.removeAll()
        workers.removeAll()
        providers.removeAll()
        pools.removeAll()
        providerPoolsList.removeAll()
        effects.removeAll()
        lineages.removeAll()
        removedEffects.removeAll()
        removedLineages.removeAll()
        subjectSeq.removeAll()
        runVersions.removeAll()
        feedRunVersions.removeAll()
        feedEffectVersions.removeAll()
        docketHasMore.removeAll()
        cursor = nil
        lastSeq = 0
        hasSnapshot = false
        resnapshotting = true
        bumpVersion()
    }

    /// Walk `/api/v1/snapshot` page by page and install the snapshot state.
    func takeSnapshot() async throws {
        let gen = generation
        var nextPageToken: String?
        var snapCursor: String?
        var stagedRuns: [String: RunState] = [:]
        var stagedWorkers: [String: WorkerView] = [:]
        var stagedProviders: [String: ProviderView] = [:]
        var stagedPools: [String: PoolView] = [:]
        var stagedEffects: [String: EffectView] = [:]
        var stagedLineages: [String: LineageView] = [:]
        var stagedSeq: [String: UInt64] = [:]
        var stagedRunVersions: [String: Int] = [:]
        var stagedFeedRunVersions: [String: Int] = [:]
        var stagedFeedEffectVersions: [String: Int] = [:]

        repeat {
            var path = "/api/v1/snapshot?kinds=\(Self.feedKinds)&limit=200"
            if let token = nextPageToken {
                path += "&page=\(Self.queryEncode(token))"
            }
            let res = try await transport.get(path, longPoll: false)
            guard gen == generation else { return }
            if res.status == 410 {
                throw FeedSyncError.cursorExpired
            }
            guard (200 ..< 300).contains(res.status) else {
                let err = Self.decodeApiError(res)
                throw FeedSyncError.http(status: res.status, message: err.message, retryAfterMs: err.retryAfterMs)
            }
            let page = try await Self.decodeOffMain(FeedSnapshotPage.self, from: res.data)
            guard gen == generation else { return }
            snapCursor = page.cursor
            for item in page.items {
                guard let key = item.subject.key else { continue }
                if let prev = stagedSeq[key], item.seq < prev { continue }
                stagedSeq[key] = item.seq
                switch item.op {
                case .upsert:
                    switch item.object {
                    case let .run(r):
                        stagedRuns[r.run] = r
                        stagedRunVersions[r.run] = (runVersions[r.run] ?? 0) + 1
                        stagedFeedRunVersions[r.run] = (feedRunVersions[r.run] ?? 0) + 1
                    case let .worker(w):
                        stagedWorkers[w.worker] = w
                    case let .provider(p):
                        stagedProviders[p.provider] = p
                    case let .pool(p):
                        stagedPools[p.name] = p
                    case let .effect(e):
                        stagedEffects[e.effect] = e
                        stagedFeedEffectVersions[e.effect] = (feedEffectVersions[e.effect] ?? 0) + 1
                    case let .lineage(l):
                        stagedLineages[l.lineage] = l
                    case .docket, .ignored, nil:
                        break
                    }
                case .remove:
                    switch item.subject {
                    case let .run(id): stagedRuns.removeValue(forKey: id)
                    case let .worker(id): stagedWorkers.removeValue(forKey: id)
                    case let .provider(id): stagedProviders.removeValue(forKey: id)
                    case let .pool(name): stagedPools.removeValue(forKey: name)
                    case let .effect(id): stagedEffects.removeValue(forKey: id)
                    case let .lineage(name): stagedLineages.removeValue(forKey: name)
                    case .docket, .other: break
                    }
                case .other:
                    break
                }
            }
            for bad in page.failedItems {
                Self.logger.error("snapshot skipped undecodable item seq=\(bad.seq ?? 0) subject=\(bad.subject?.key ?? "unknown", privacy: .public): \(bad.message, privacy: .public)")
                if let subject = bad.subject, let key = subject.key {
                    let seq = bad.seq ?? 0
                    if seq == 0 || seq >= (stagedSeq[key] ?? 0) {
                        if seq > 0 { stagedSeq[key] = seq }
                        switch subject {
                        case let .run(id): stagedRuns.removeValue(forKey: id)
                        case let .worker(id): stagedWorkers.removeValue(forKey: id)
                        case let .provider(id): stagedProviders.removeValue(forKey: id)
                        case let .pool(name): stagedPools.removeValue(forKey: name)
                        case let .effect(id): stagedEffects.removeValue(forKey: id)
                        case let .lineage(name): stagedLineages.removeValue(forKey: name)
                        case .docket, .other: break
                        }
                    }
                }
            }
            nextPageToken = page.page
        } while nextPageToken != nil

        runs = stagedRuns
        workers = stagedWorkers
        providers = stagedProviders
        pools = stagedPools
        effects = stagedEffects
        lineages = stagedLineages
        removedEffects.removeAll()
        removedLineages.removeAll()
        subjectSeq = stagedSeq
        runVersions = stagedRunVersions
        feedRunVersions = stagedFeedRunVersions
        feedEffectVersions = stagedFeedEffectVersions
        docketHasMore.removeAll()
        cursor = snapCursor
        lastSeq = snapCursor.flatMap(Self.cursorSeq) ?? 0
        hasSnapshot = true
        snapshotGeneration &+= 1
        resnapshotting = false
        error = nil
        bumpVersion()
    }

    /// Poll `/api/v1/changes` once from the current cursor. Returns `more`.
    func pollChanges(waitMs: Int = 0) async throws -> Bool {
        let (more, _) = try await pollChangesDetailed(waitMs: waitMs)
        return more
    }

    private func pollChangesDetailed(waitMs: Int) async throws -> (more: Bool, appliedAny: Bool) {
        let gen = generation
        guard let currentCursor = cursor else {
            throw FeedSyncError.cursorExpired
        }
        var path = "/api/v1/changes?cursor=\(Self.queryEncode(currentCursor))&limit=500&kinds=\(Self.feedKinds)"
        if waitMs > 0 {
            path += "&wait_ms=\(min(waitMs, 25_000))"
        }
        let res = try await transport.get(path, longPoll: waitMs > 0)
        guard gen == generation else { return (false, false) }
        if res.status == 410 {
            throw FeedSyncError.cursorExpired
        }
        guard (200 ..< 300).contains(res.status) else {
            let err = Self.decodeApiError(res)
            throw FeedSyncError.http(status: res.status, message: err.message, retryAfterMs: err.retryAfterMs)
        }
        let page = try await Self.decodeOffMain(FeedChangesPage.self, from: res.data)
        guard gen == generation else { return (false, false) }
        var appliedAny = false
        for change in page.changes {
            if apply(change) {
                appliedAny = true
            }
        }
        for bad in page.failedChanges {
            Self.logger.error("changes skipped undecodable item seq=\(bad.seq ?? 0) subject=\(bad.subject?.key ?? "unknown", privacy: .public): \(bad.message, privacy: .public)")
            if dropUndecodableSubject(bad) {
                appliedAny = true
            }
        }
        cursor = page.next
        if let seq = Self.cursorSeq(page.next) {
            lastSeq = max(lastSeq, seq)
        }
        error = nil
        if appliedAny {
            bumpVersion()
        }
        return (page.more, appliedAny)
    }

    /// Apply a single change row. Returns true if state changed; a
    /// repeated or older `seq` for a subject is a strict no-op.
    @discardableResult
    func apply(_ change: FeedChange) -> Bool {
        guard let key = change.subject.key else { return false }
        let held = subjectSeq[key] ?? 0
        guard change.seq > held else { return false }
        subjectSeq[key] = change.seq
        lastSeq = max(lastSeq, change.seq)
        switch change.op {
        case .upsert:
            switch change.object {
            case let .run(r):
                let changed = runs[r.run] != r
                runs[r.run] = r
                if changed {
                    runVersions[r.run, default: 0] += 1
                    feedRunVersions[r.run, default: 0] += 1
                }
                return changed
            case let .worker(w):
                workers[w.worker] = w
                return true
            case let .provider(p):
                providers[p.provider] = p
                return true
            case let .pool(p):
                pools[p.name] = p
                return true
            case let .effect(e):
                removedEffects.remove(e.effect)
                let changed = effects[e.effect] != e
                effects[e.effect] = e
                if changed { feedEffectVersions[e.effect, default: 0] += 1 }
                return changed
            case let .lineage(l):
                removedLineages.remove(l.lineage)
                let changed = lineages[l.lineage] != l
                lineages[l.lineage] = l
                return changed
            case .docket, .ignored, nil:
                return false
            }
        case .remove:
            switch change.subject {
            case let .run(id):
                let removed = runs.removeValue(forKey: id) != nil
                if removed {
                    runVersions[id, default: 0] += 1
                    feedRunVersions[id, default: 0] += 1
                }
                return removed
            case let .worker(id):
                workers.removeValue(forKey: id)
                return true
            case let .provider(id):
                providers.removeValue(forKey: id)
                return true
            case let .pool(name):
                pools.removeValue(forKey: name)
                return true
            case let .effect(id):
                removedEffects.insert(id)
                let removed = effects.removeValue(forKey: id) != nil
                if removed { feedEffectVersions[id, default: 0] += 1 }
                return removed
            case let .lineage(name):
                removedLineages.insert(name)
                return lineages.removeValue(forKey: name) != nil
            case .docket, .other:
                return false
            }
        case .other:
            return false
        }
    }

    private func dropUndecodableSubject(_ bad: FeedDecodeFailure) -> Bool {
        guard let subject = bad.subject, let key = subject.key else { return false }
        if let seq = bad.seq {
            let held = subjectSeq[key] ?? 0
            guard seq > held else { return false }
            subjectSeq[key] = seq
            lastSeq = max(lastSeq, seq)
        }
        switch subject {
        case let .run(id):
            let had = runs.removeValue(forKey: id) != nil
            runVersions[id, default: 0] += 1
            feedRunVersions[id, default: 0] += 1
            return had || true
        case let .worker(id):
            return workers.removeValue(forKey: id) != nil
        case let .provider(id):
            return providers.removeValue(forKey: id) != nil
        case let .pool(name):
            return pools.removeValue(forKey: name) != nil
        case let .effect(id):
            let had = effects.removeValue(forKey: id) != nil
            feedEffectVersions[id, default: 0] += 1
            return had || true
        case let .lineage(name):
            return lineages.removeValue(forKey: name) != nil
        case .docket, .other:
            return false
        }
    }

    /// Merge a run received from a direct GET or command response without
    /// regressing a newer revision or overwriting a feed-held subject at the same revision.
    func mergeRun(_ run: RunState, fromCommand: Bool = false) {
        if let existing = runs[run.run] {
            if existing == run { return }
            if existing.revision > run.revision { return }
            if !fromCommand, subjectSeq["run:\(run.run)"] != nil, existing.revision == run.revision {
                if existing.permitted == nil, let permitted = run.permitted {
                    var updated = existing
                    updated.permitted = permitted
                    runs[run.run] = updated
                    runVersions[run.run, default: 0] += 1
                    bumpVersion()
                }
                return
            }
            if existing.revision == run.revision, existing.permitted != nil, run.permitted == nil {
                return
            }
        }
        runs[run.run] = run
        runVersions[run.run, default: 0] += 1
        bumpVersion()
    }

    /// Merge a worker received from a direct GET or worker command response.
    func mergeWorker(_ worker: WorkerView) {
        if worker.state == .revoked {
            workers.removeValue(forKey: worker.worker)
            bumpVersion()
            return
        }
        if let existing = workers[worker.worker], existing.revision > worker.revision {
            return
        }
        workers[worker.worker] = worker
        bumpVersion()
    }

    /// Merge a provider received from a direct GET or provider command response.
    func mergeProvider(_ provider: ProviderView) {
        if provider.state == .revoked {
            providers.removeValue(forKey: provider.provider)
            bumpVersion()
            return
        }
        if let existing = providers[provider.provider], existing.revision > provider.revision {
            return
        }
        providers[provider.provider] = provider
        bumpVersion()
    }

    // MARK: - Agents on other Macs

    /// The docket's agents that another Mac's worker runs: the feed says
    /// which there are, and the last read plus `/api/state`'s `remote_agents`
    /// overlay says what each is doing.
    func remoteAgents(for docket: String, stateRemotes: [Live] = []) -> [RemoteAgent] {
        let read = liveRuns[docket] ?? [:]
        let merged = runs(for: docket).map { r -> RunState in
            guard let d = read[r.run] else { return r }
            var r = r
            r.live = d.live ?? r.live
            if d.revision >= r.revision { r.attempts = d.attempts }
            return r
        }
        return RemoteAgent.mergeState(RemoteAgent.all(merged, workers: workers), stateRemotes: stateRemotes)
    }

    // MARK: - Interactive remote bindings (answer, deliveries, screen, picker, focus, browse)

    /// Answer a remote binding's permission prompt (`POST /api/v1/bindings/{b}/answer`).
    func answerBinding(_ ask: RemotePromptAsk, choice: RemoteAnswerChoice, nonce: String, option: PromptOption? = nil) async -> RemoteAnswered {
        let path = "/api/v1/bindings/\(Self.pathEncode(ask.binding))/answer"
        var body: [String: Any] = [
            "nonce": nonce,
            "generation": ask.generation,
            "prompt": ask.digest,
            "choice": choice.rawValue,
        ]
        if let option {
            body["option"] = option.n
            body["option_label"] = option.label
        }
        do {
            let res = try await transport.post(path, body: body, timeout: Self.commandTimeoutSeconds)
            return RemoteAnswered.parse(status: res.status, data: res.data, ask: ask, choice: choice, option: option)
        } catch {
            let ns = error as NSError
            let why = (ns.domain == NSURLErrorDomain && ns.code == NSURLErrorTimedOut)
                ? "The hub didn't answer in \(Int(Self.commandTimeoutSeconds)) s."
                : "\(Self.errorMessage(error))."
            return .uncertain(
                headline: "It may have gone in.",
                detail: "\(why) Check again before answering it another way."
            )
        }
    }

    /// Read a delivery's state (`GET /api/v1/bindings/{b}/deliveries/{d}`).
    func readDelivery(binding: String, delivery: String) async -> Result<(state: String, words: String, blocks: Bool), FeedSyncError> {
        let path = "/api/v1/bindings/\(Self.pathEncode(binding))/deliveries/\(Self.pathEncode(delivery))"
        do {
            let res = try await transport.get(path, longPoll: false)
            if res.status == 404 {
                return .success(("missing", "The hub has no such message: nothing of it was typed.", false))
            }
            guard (200 ..< 300).contains(res.status) else {
                let err = Self.decodeApiError(res)
                return .failure(.http(status: res.status, message: err.message, retryAfterMs: err.retryAfterMs))
            }
            let j = (try? JSON.parse(res.data)) ?? JSON(any: NSNull())
            let state = j["state"].str ?? ""
            let desc = RemoteDeliveryState.describe(state)
            return .success((state, desc.words, desc.blocks))
        } catch {
            return .failure(.http(status: 0, message: Self.errorMessage(error)))
        }
    }

    /// Resolve a T11 unclear delivery (`POST /api/v1/bindings/{b}/deliveries/{d}/resolve`).
    func resolveDelivery(binding: String, delivery: String) async -> Result<String?, FeedSyncError> {
        let path = "/api/v1/bindings/\(Self.pathEncode(binding))/deliveries/\(Self.pathEncode(delivery))/resolve"
        do {
            let res = try await transport.post(path, body: [:], timeout: Self.commandTimeoutSeconds)
            if (200 ..< 300).contains(res.status) {
                let j = (try? JSON.parse(res.data)) ?? JSON(any: NSNull())
                return .success(j["note"].text)
            }
            let err = Self.decodeApiError(res)
            if err.code == "invalid_state", err.message.contains("nothing to resolve") {
                return .success(err.message)
            }
            if res.status == 404 {
                return .success("The hub has no such message: nothing of it was typed.")
            }
            return .failure(.http(status: res.status, message: err.message, retryAfterMs: err.retryAfterMs))
        } catch {
            return .failure(.http(status: 0, message: "\(Self.errorMessage(error)). Try again."))
        }
    }

    /// Send or steer a message to a remote binding (`POST /api/dockets/{id}/send`), returning structured T11 outcomes.
    func sendRemote(docket: String, to remote: RemoteAgent, text: String, nonce: String, steer: Bool = false) async -> RemoteDelivered {
        let path = "/api/dockets/\(Self.pathEncode(docket))/send"
        var body: [String: Any] = [
            "text": text,
            "block": remote.binding,
            "nonce": nonce,
            "queue": false,
        ]
        if steer { body["steer"] = true }
        do {
            let res = try await transport.post(path, body: body, timeout: Self.commandTimeoutSeconds)
            return RemoteDelivered.parse(status: res.status, data: res.data, binding: remote.binding, nonce: nonce)
        } catch {
            let ns = error as NSError
            let why = (ns.domain == NSURLErrorDomain && ns.code == NSURLErrorTimedOut)
                ? "The hub didn't answer in \(Int(Self.commandTimeoutSeconds)) s"
                : Self.errorMessage(error)
            return .unclear(
                words: "\(why). It may have gone in: look at the pane.",
                binding: remote.binding,
                delivery: nonce
            )
        }
    }

    /// Capture a remote binding's pane screen (`GET /api/v1/bindings/{b}/screen?lines=...`).
    func remoteScreen(binding: String, lines: Int = 400) async throws -> JSON {
        let path = "/api/v1/bindings/\(Self.pathEncode(binding))/screen?lines=\(max(1, min(600, lines)))"
        let res = try await transport.get(path, longPoll: false)
        guard (200 ..< 300).contains(res.status) else {
            let err = Self.decodeApiError(res)
            throw FeedSyncError.http(status: res.status, message: err.message, retryAfterMs: err.retryAfterMs)
        }
        return try JSON.parse(res.data)
    }

    /// Read a remote binding's question picker (`GET /api/v1/bindings/{b}/picker`).
    func remotePicker(binding: String) async -> JSON? {
        let path = "/api/v1/bindings/\(Self.pathEncode(binding))/picker"
        guard let res = try? await transport.get(path, longPoll: false),
              (200 ..< 300).contains(res.status)
        else { return nil }
        return try? JSON.parse(res.data)
    }

    /// Answer a remote binding's question picker (`POST /api/v1/bindings/{b}/pick`).
    func remotePick(binding: String, body: [String: Any]) async throws -> JSON {
        let path = "/api/v1/bindings/\(Self.pathEncode(binding))/pick"
        let res = try await transport.post(path, body: body, timeout: 20)
        guard (200 ..< 300).contains(res.status) else {
            let err = Self.decodeApiError(res)
            throw FeedSyncError.http(status: res.status, message: err.message, retryAfterMs: err.retryAfterMs)
        }
        return try JSON.parse(res.data)
    }

    /// Focus a remote binding's pane on its worker (`POST /api/v1/bindings/{b}/focus`).
    func remoteFocus(binding: String) async -> Result<Void, FeedSyncError> {
        let path = "/api/v1/bindings/\(Self.pathEncode(binding))/focus"
        do {
            let res = try await transport.post(path, body: [:], timeout: 15)
            if (200 ..< 300).contains(res.status) { return .success(()) }
            let err = Self.decodeApiError(res)
            return .failure(.http(status: res.status, message: err.message, retryAfterMs: err.retryAfterMs))
        } catch {
            return .failure(.http(status: 0, message: Self.errorMessage(error)))
        }
    }

    /// Browse directories on an enrolled worker (`GET /api/v1/workers/{worker}/browse[?path=...]`).
    func browseWorker(worker: String, path dir: String? = nil) async throws -> JSON {
        var path = "/api/v1/workers/\(Self.pathEncode(worker))/browse"
        if let dir, !dir.isEmpty {
            var comps = URLComponents()
            comps.queryItems = [URLQueryItem(name: "path", value: dir)]
            let q = (comps.percentEncodedQuery ?? "").replacingOccurrences(of: "+", with: "%2B")
            path += "?\(q)"
        }
        let res = try await transport.get(path, longPoll: false)
        guard (200 ..< 300).contains(res.status) else {
            let err = Self.decodeApiError(res)
            throw FeedSyncError.http(status: res.status, message: err.message, retryAfterMs: err.retryAfterMs)
        }
        return try JSON.parse(res.data)
    }

    /// Read what they're doing now. Nothing is asked for a docket with none.
    func loadLiveRuns(_ docket: String) async {
        guard !RemoteAgent.all(runs(for: docket), workers: workers).isEmpty else {
            if liveRuns[docket] != nil { liveRuns[docket] = nil }
            return
        }
        let gen = generation
        let path = "/api/v1/runs?docket=\(Self.queryEncode(docket))&status=live"
        guard let res = try? await transport.get(path, longPoll: false),
              !Task.isCancelled, gen == generation,
              (200 ..< 300).contains(res.status),
              let page = try? await Self.decodeOffMain(RunsListResponse.self, from: res.data),
              !Task.isCancelled, gen == generation
        else { return }
        let next = Dictionary(page.runs.map { ($0.run, $0) }, uniquingKeysWith: { a, _ in a })
        if liveRuns[docket] != next { liveRuns[docket] = next }
    }

    // MARK: - Detail reads & periodic worker refresh

    /// Load a docket's full run history (`status=all&limit=200`) when its page
    /// opens so runs older than the 7-day feed snapshot still appear. Never
    /// overwrites subjects already held by the change feed.
    func loadDocketRuns(_ docket: String) async {
        let gen = generation
        let seqsBefore = subjectSeq
        let path = "/api/v1/runs?docket=\(Self.queryEncode(docket))&status=all&limit=200"
        guard let res = try? await transport.get(path, longPoll: false),
              gen == generation,
              (200 ..< 300).contains(res.status),
              let page = try? await Self.decodeOffMain(RunsListResponse.self, from: res.data),
              gen == generation
        else { return }
        var changed = false
        for r in page.runs {
            let key = "run:\(r.run)"
            if subjectSeq[key] != nil || (subjectSeq[key] ?? 0) > (seqsBefore[key] ?? 0) {
                continue
            }
            if let existing = runs[r.run] {
                if existing == r || existing.revision > r.revision { continue }
            }
            runs[r.run] = r
            runVersions[r.run, default: 0] += 1
            changed = true
        }
        let hasMore = page.next != nil
        if docketHasMore[docket] != hasMore {
            docketHasMore[docket] = hasMore
            changed = true
        }
        if changed { bumpVersion() }
    }

    /// Read one run in full (`GET /api/v1/runs/{run}`), including its M3
    /// placement `Explanation` and `allocations`.
    func fetchRunDetail(_ id: String) async throws -> RunDetailResponse {
        let gen = generation
        let seqBefore = subjectSeq["run:\(id)"] ?? 0
        let path = "/api/v1/runs/\(Self.pathEncode(id))"
        let res = try await transport.get(path, longPoll: false)
        guard (200 ..< 300).contains(res.status) else {
            let err = Self.decodeApiError(res)
            throw FeedSyncError.http(status: res.status, message: err.message, retryAfterMs: err.retryAfterMs)
        }
        let detail = try await Self.decodeOffMain(RunDetailResponse.self, from: res.data)
        if gen == generation, (subjectSeq["run:\(id)"] ?? 0) == seqBefore {
            mergeRun(detail.run, fromCommand: false)
        }
        return detail
    }

    /// Fetch one worker's full detail (`GET /api/v1/workers/{worker}`), including `live` attempts,
    /// `link`, and `capacity`, and merge into the book.
    func fetchWorkerDetail(_ id: String) async -> WorkerView? {
        let gen = generation
        let path = "/api/v1/workers/\(Self.pathEncode(id))"
        guard let res = try? await transport.get(path, longPoll: false),
              gen == generation,
              (200 ..< 300).contains(res.status),
              let detail = try? await Self.decodeOffMain(WorkerView.self, from: res.data),
              gen == generation
        else { return nil }
        if let existing = workers[detail.worker] {
            var merged = existing
            if detail.revision >= existing.revision {
                merged = detail
            } else {
                merged.live = detail.live
                merged.link = detail.link ?? existing.link
                merged.capacity = detail.capacity ?? existing.capacity
            }
            if merged != existing {
                workers[detail.worker] = merged
                bumpVersion()
            }
        } else if detail.state != .revoked {
            workers[detail.worker] = detail
            bumpVersion()
        }
        return detail
    }

    /// Fetch runs placed on this Mac by another control plane (`GET /api/v1/runs?status=live&limit=1`'s `elsewhere`).
    func fetchElsewhereRuns() async -> [ElsewhereRun] {
        guard let res = try? await transport.get("/api/v1/runs?status=live&limit=1", longPoll: false),
              (200 ..< 300).contains(res.status),
              let list = try? await Self.decodeOffMain(RunsListResponse.self, from: res.data)
        else { return [] }
        return list.elsewhere
    }

    /// Fetch the decoded outward write payload for an effect (`GET /api/v1/effects/{id}/payload`).
    func fetchEffectPayload(_ id: String) async -> Result<EffectPayloadResponse, FeedSyncError> {
        let path = "/api/v1/effects/\(Self.pathEncode(id))/payload"
        do {
            let res = try await transport.get(path, longPoll: false)
            if (200 ..< 300).contains(res.status),
               let payload = try? await Self.decodeOffMain(EffectPayloadResponse.self, from: res.data)
            {
                return .success(payload)
            }
            let err = Self.decodeApiError(res)
            return .failure(.http(status: res.status, message: err.message, retryAfterMs: err.retryAfterMs))
        } catch {
            return .failure(.http(status: 0, message: Self.errorMessage(error)))
        }
    }

    /// Refresh workers via `GET /api/v1/workers` so `capacity`, `link` and
    /// observation ages stay fresh while Settings › Workers is open.
    /// Never overwrites feed-tracked worker state or observation quality flips.
    func refreshWorkers() async {
        guard !resnapshotting else { return }
        let gen = generation
        let seqsBefore = subjectSeq
        guard let res = try? await transport.get("/api/v1/workers", longPoll: false),
              gen == generation,
              (200 ..< 300).contains(res.status),
              let list = try? await Self.decodeOffMain(WorkersListResponse.self, from: res.data),
              gen == generation
        else { return }
        var changed = false
        for w in list.workers {
            let key = "worker:\(w.worker)"
            if (subjectSeq[key] ?? 0) > (seqsBefore[key] ?? 0) { continue }
            if let existing = workers[w.worker], subjectSeq[key] != nil {
                guard w.revision >= existing.revision else { continue }
                var merged = existing
                if existing.observation.quality == w.observation.quality {
                    merged.observation = w.observation
                    merged.capacity = w.capacity
                    merged.link = w.link
                    merged.config = w.config
                    merged.configReport = w.configReport
                    merged.capabilities = w.capabilities
                    if let seen = w.lastSeenAt, existing.lastSeenAt == nil || seen > existing.lastSeenAt! {
                        merged.lastSeenAt = seen
                    }
                }
                if merged != existing {
                    workers[w.worker] = merged
                    changed = true
                }
            } else if w.state != .revoked {
                if let existing = workers[w.worker], existing.revision > w.revision { continue }
                if workers[w.worker] != w {
                    workers[w.worker] = w
                    changed = true
                }
            }
        }
        if changed { bumpVersion() }
    }

    // MARK: - Owner commands

    /// Send a run command (`POST /api/v1/runs/{run}/commands`) with optimistic
    /// concurrency (`expected_revision`, `expected_attempt`) and stale-revision
    /// recovery matching `wh run` and `web/src/runs.ts`.
    func sendRunCommand(
        run: RunState,
        draft: RunCommandDraft,
        commandId: String,
        expectedAttempt: Int?
    ) async -> RunCommandOutcome {
        let path = "/api/v1/runs/\(Self.pathEncode(run.run))/commands"
        let body = draft.requestBody(expectedRevision: run.revision, commandId: commandId, expectedAttempt: expectedAttempt)
        let res: HubClient.RawResponse
        do {
            res = try await transport.post(path, body: body, timeout: Self.commandTimeoutSeconds)
        } catch {
            let ns = error as NSError
            let why = (ns.domain == NSURLErrorDomain && ns.code == NSURLErrorTimedOut)
                ? "The hub didn't answer in \(Int(Self.commandTimeoutSeconds)) s"
                : Self.errorMessage(error)
            return .unknown(message: "\(why). It may have gone through: look at \(run.alias) again.")
        }
        if (200 ..< 300).contains(res.status) {
            if let decoded = try? JSONDecoder().decode(RunCommandResponse.self, from: res.data) {
                mergeRun(decoded.run, fromCommand: true)
                return .done(decoded.run)
            }
            return .unknown(message: "The hub's answer had no run: look at \(run.alias) again.")
        }
        let err = Self.decodeApiError(res)
        if err.code != "stale_revision" {
            return .refused(code: err.code, message: err.message)
        }
        // 409 stale_revision: re-read the run so the user sees the new state and is asked again.
        do {
            let detail = try await fetchRunDetail(run.run)
            let again = detail.run.permitted?.contains(draft.action) == true
            return .stale(message: err.message, run: detail.run, again: again, rereadError: nil)
        } catch {
            return .stale(message: err.message, run: nil, again: false, rereadError: Self.errorMessage(error))
        }
    }

    /// One-click Wake command for a suspended sandbox run (`POST /api/v1/runs/{run}/commands`
    /// with `{ command_id, action: "wake", expected_revision }`).
    func wakeRun(_ run: RunState, commandId: String = Store.pressNonce()) async -> RunCommandOutcome {
        let draft = RunCommandDraft.initial(for: run, action: .wake)
        return await sendRunCommand(run: run, draft: draft, commandId: commandId, expectedAttempt: nil)
    }

    /// Send drain, undrain or revoke (`POST /api/v1/workers/{worker}/commands`)
    /// checked against `expected_enrollment`.
    func sendWorkerCommand(
        worker: WorkerView,
        action: WorkerAction,
        reason: String,
        commandId: String
    ) async -> WorkerCommandOutcome {
        let path = "/api/v1/workers/\(Self.pathEncode(worker.worker))/commands"
        let body = action.requestBody(enrollment: worker.enrollment, reason: reason, commandId: commandId)
        let res: HubClient.RawResponse
        do {
            res = try await transport.post(path, body: body, timeout: Self.commandTimeoutSeconds)
        } catch {
            let ns = error as NSError
            let why = (ns.domain == NSURLErrorDomain && ns.code == NSURLErrorTimedOut)
                ? "The hub didn't answer in \(Int(Self.commandTimeoutSeconds)) s"
                : Self.errorMessage(error)
            return .unknown(message: "\(why). It may have gone through: look at \(worker.label) again.")
        }
        if (200 ..< 300).contains(res.status),
           let updated = try? JSONDecoder().decode(WorkerView.self, from: res.data)
        {
            mergeWorker(updated)
            return .done(updated)
        }
        let err = Self.decodeApiError(res)
        if err.code != "stale_revision" {
            return .refused(code: err.code, message: err.message)
        }
        let rereadPath = "/api/v1/workers/\(Self.pathEncode(worker.worker))"
        if let reread = try? await transport.get(rereadPath, longPoll: false),
           (200 ..< 300).contains(reread.status),
           let fresh = try? JSONDecoder().decode(WorkerView.self, from: reread.data)
        {
            mergeWorker(fresh)
            return .stale(message: err.message, worker: fresh)
        }
        return .stale(message: err.message, worker: nil)
    }

    // MARK: - M4 Effects & Lineages

    func mergeEffect(_ effect: EffectView, fromCommand: Bool = false) {
        if removedEffects.contains(effect.effect) { return }
        if let existing = effects[effect.effect] {
            if existing == effect { return }
            if existing.revision > effect.revision { return }
            if !fromCommand, subjectSeq["effect:\(effect.effect)"] != nil, existing.revision == effect.revision { return }
        }
        effects[effect.effect] = effect
        bumpVersion()
    }

    func mergeLineage(_ lineage: LineageView, fromCommand: Bool = false) {
        if removedLineages.contains(lineage.lineage) { return }
        if let existing = lineages[lineage.lineage] {
            if existing == lineage { return }
            if existing.revision > lineage.revision { return }
            if !fromCommand, subjectSeq["lineage:\(lineage.lineage)"] != nil, existing.revision == lineage.revision { return }
        }
        lineages[lineage.lineage] = lineage
        bumpVersion()
    }

    /// Load effects from `GET /api/v1/effects` following `next` cursors, without clobbering feed-owned rows.
    func loadEffects(docket: String? = nil) async {
        let gen = generation
        let seqsBefore = subjectSeq
        var basePath = "/api/v1/effects?limit=200"
        if let docket { basePath += "&docket=\(Self.queryEncode(docket))" }
        var cursorToken: String?
        var seenCursors: Set<String> = []
        var changed = false
        for _ in 0 ..< 20 {
            var path = basePath
            if let cursorToken { path += "&after=\(Self.queryEncode(cursorToken))" }
            guard let res = try? await transport.get(path, longPoll: false),
                  gen == generation,
                  (200 ..< 300).contains(res.status),
                  let page = try? await Self.decodeOffMain(EffectsListResponse.self, from: res.data),
                  gen == generation
            else { break }
            for e in page.effects {
                if removedEffects.contains(e.effect) { continue }
                let key = "effect:\(e.effect)"
                if subjectSeq[key] != nil || (subjectSeq[key] ?? 0) > (seqsBefore[key] ?? 0) { continue }
                if let existing = effects[e.effect], existing == e || existing.revision > e.revision { continue }
                effects[e.effect] = e
                changed = true
            }
            guard let next = page.next, !next.isEmpty, !seenCursors.contains(next) else { break }
            seenCursors.insert(next)
            cursorToken = next
        }
        if changed { bumpVersion() }
    }

    /// Read one effect in full with its last 10 lookups (`GET /api/v1/effects/{id}`).
    func fetchEffectDetail(_ id: String) async throws -> EffectDetailResponse {
        let gen = generation
        let seqBefore = subjectSeq["effect:\(id)"] ?? 0
        let path = "/api/v1/effects/\(Self.pathEncode(id))"
        let res = try await transport.get(path, longPoll: false)
        guard (200 ..< 300).contains(res.status) else {
            let err = Self.decodeApiError(res)
            throw FeedSyncError.http(status: res.status, message: err.message, retryAfterMs: err.retryAfterMs)
        }
        let detail = try await Self.decodeOffMain(EffectDetailResponse.self, from: res.data)
        if gen == generation, (subjectSeq["effect:\(id)"] ?? 0) == seqBefore {
            mergeEffect(detail.effect, fromCommand: false)
        }
        return detail
    }

    /// Send an owner command on an effect (`POST /api/v1/effects/{id}/commands`).
    func sendEffectCommand(
        effect: EffectView,
        draft: EffectCommandDraft,
        commandId: String
    ) async -> EffectCommandOutcome {
        let path = "/api/v1/effects/\(Self.pathEncode(effect.effect))/commands"
        let body = draft.requestBody(for: effect, commandId: commandId)
        let res: HubClient.RawResponse
        do {
            res = try await transport.post(path, body: body, timeout: Self.commandTimeoutSeconds)
        } catch {
            let ns = error as NSError
            let why = (ns.domain == NSURLErrorDomain && ns.code == NSURLErrorTimedOut)
                ? "The hub didn't answer in \(Int(Self.commandTimeoutSeconds)) s"
                : Self.errorMessage(error)
            return .unknown(message: "\(why). It may have gone through: look at effect \(effect.effect.prefix(8)) again.")
        }
        if (200 ..< 300).contains(res.status),
           let updated = try? JSONDecoder().decode(EffectView.self, from: res.data)
        {
            mergeEffect(updated, fromCommand: true)
            return .done(updated)
        }
        let err = Self.decodeApiError(res)
        if err.code != "stale_revision" {
            return .refused(code: err.code, message: err.message)
        }
        if let fresh = try? await fetchEffectDetail(effect.effect) {
            let again = fresh.effect.permitted.contains(draft.action)
            return .stale(message: err.message, detail: fresh, again: again)
        }
        return .stale(message: err.message, detail: nil, again: false)
    }

    /// Read one lineage (`GET /api/v1/lineages/{name}`).
    func fetchLineage(_ name: String) async -> LineageView? {
        let gen = generation
        let seqBefore = subjectSeq["lineage:\(name)"] ?? 0
        let path = "/api/v1/lineages/\(Self.pathEncode(name))"
        guard let res = try? await transport.get(path, longPoll: false),
              gen == generation,
              (200 ..< 300).contains(res.status),
              let view = try? await Self.decodeOffMain(LineageView.self, from: res.data),
              gen == generation
        else { return nil }
        if (subjectSeq["lineage:\(name)"] ?? 0) == seqBefore {
            mergeLineage(view, fromCommand: false)
        }
        return view
    }

    /// Preview moving a lineage (`action: "preview_move"`, writes nothing; omits `to` per `control/lineages.rs`).
    func previewLineageMove(lineage: LineageView, commandId: String) async -> PreviewMoveOutcome {
        let path = "/api/v1/lineages/\(Self.pathEncode(lineage.lineage))/commands"
        let body: [String: Any] = [
            "command_id": commandId,
            "action": "preview_move",
            "expected_revision": lineage.revision,
            "reason": "",
        ]
        do {
            let res = try await transport.post(path, body: body, timeout: Self.commandTimeoutSeconds)
            if (200 ..< 300).contains(res.status),
               let preview = try? JSONDecoder().decode(PreviewMove.self, from: res.data)
            {
                return .ok(preview)
            }
            let err = Self.decodeApiError(res)
            return .refused(code: err.code, message: err.message)
        } catch {
            return .refused(code: "unavailable", message: Self.errorMessage(error))
        }
    }

    /// Commit moving a lineage (`action: "move"`).
    func sendLineageMove(
        lineage: LineageView,
        expectedCheckpoint: String,
        expectedRevision: UInt64? = nil,
        acceptLoss: AcceptLoss?,
        reason: String,
        commandId: String
    ) async -> LineageCommandOutcome {
        var body: [String: Any] = [
            "command_id": commandId,
            "action": "move",
            "expected_checkpoint": expectedCheckpoint,
            "expected_revision": expectedRevision ?? lineage.revision,
            "reason": reason.trimmingCharacters(in: .whitespacesAndNewlines),
        ]
        if let acceptLoss {
            body["accept_loss"] = acceptLoss.jsonObject
        }
        return await sendLineageWrite(lineageName: lineage.lineage, body: body)
    }

    /// Restore a parked lineage from a remote branch (`action: "restore_from_branch"`).
    func sendRestoreFromBranch(
        lineage: LineageView,
        branch: String?,
        acceptLoss: AcceptLoss,
        reason: String,
        commandId: String
    ) async -> LineageCommandOutcome {
        var body: [String: Any] = [
            "command_id": commandId,
            "action": "restore_from_branch",
            "accept_loss": acceptLoss.jsonObject,
            "expected_revision": lineage.revision,
            "reason": reason.trimmingCharacters(in: .whitespacesAndNewlines),
        ]
        if let b = branch?.trimmingCharacters(in: .whitespacesAndNewlines), !b.isEmpty {
            body["branch"] = b
        }
        return await sendLineageWrite(lineageName: lineage.lineage, body: body)
    }

    private func sendLineageWrite(lineageName: String, body: [String: Any]) async -> LineageCommandOutcome {
        let path = "/api/v1/lineages/\(Self.pathEncode(lineageName))/commands"
        let res: HubClient.RawResponse
        do {
            res = try await transport.post(path, body: body, timeout: Self.commandTimeoutSeconds)
        } catch {
            let ns = error as NSError
            let why = (ns.domain == NSURLErrorDomain && ns.code == NSURLErrorTimedOut)
                ? "The hub didn't answer in \(Int(Self.commandTimeoutSeconds)) s"
                : Self.errorMessage(error)
            return .unknown(message: "\(why). It may have gone through: look at \(lineageName) again.")
        }
        if (200 ..< 300).contains(res.status),
           let view = try? JSONDecoder().decode(LineageView.self, from: res.data)
        {
            mergeLineage(view, fromCommand: true)
            return .done(view)
        }
        let err = Self.decodeApiError(res)
        if err.code != "stale_revision" {
            return .refused(code: err.code, message: err.message)
        }
        let fresh = await fetchLineage(lineageName)
        return .stale(message: err.message, lineage: fresh)
    }

    // MARK: - M3 Parity: Pools, Grants, Invites & Placement

    func refreshPools() async {
        guard !resnapshotting else { return }
        let gen = generation
        guard let res = try? await transport.get("/api/v1/pools", longPoll: false),
              gen == generation,
              (200 ..< 300).contains(res.status),
              let list = try? await Self.decodeOffMain(PoolsListResponse.self, from: res.data),
              gen == generation
        else { return }
        var changed = false
        let prov = list.pools.filter { $0.kind == "provider" }
        if providerPoolsList != prov {
            providerPoolsList = prov
            changed = true
        }
        for p in list.pools where p.kind == "host" {
            if subjectSeq["pool:\(p.name)"] != nil { continue }
            if let existing = pools[p.name], existing.revision > p.revision { continue }
            if pools[p.name] != p {
                pools[p.name] = p
                changed = true
            }
        }
        if changed { bumpVersion() }
    }

    func putPool(draft: PoolDraft, expectedRevision: UInt64?, editing: Bool, commandId: String) async -> PoolCommandOutcome {
        let name = draft.name.trimmingCharacters(in: .whitespacesAndNewlines)
        let path = "/api/v1/pools/\(Self.pathEncode(name))"
        let body = draft.requestBody(commandId: commandId, expectedRevision: expectedRevision, editing: editing)
        do {
            let res = try await transport.put(path, body: body, timeout: Self.commandTimeoutSeconds)
            if (200 ..< 300).contains(res.status),
               let pool = try? JSONDecoder().decode(PoolView.self, from: res.data)
            {
                pools[pool.name] = pool
                bumpVersion()
                return .done(pool)
            }
            let err = Self.decodeApiError(res)
            if err.code == "stale_revision" {
                await refreshPools()
                return .stale(message: err.message)
            }
            return .refused(code: err.code, message: err.message)
        } catch {
            return .unknown(message: Self.errorMessage(error))
        }
    }

    func deletePool(name: String, expectedRevision: UInt64, commandId: String) async -> PoolCommandOutcome {
        let path = "/api/v1/pools/\(Self.pathEncode(name))"
        let body: [String: Any] = ["command_id": commandId, "expected_revision": expectedRevision]
        do {
            let res = try await transport.delete(path, body: body, timeout: Self.commandTimeoutSeconds)
            if (200 ..< 300).contains(res.status) {
                pools.removeValue(forKey: name)
                bumpVersion()
                return .done(nil)
            }
            let err = Self.decodeApiError(res)
            if err.code == "stale_revision" {
                await refreshPools()
                return .stale(message: err.message)
            }
            return .refused(code: err.code, message: err.message)
        } catch {
            return .unknown(message: Self.errorMessage(error))
        }
    }

    func sendGrantCommand(worker: WorkerView, draft: GrantDraft, commandId: String) async -> WorkerCommandOutcome {
        let path = "/api/v1/workers/\(Self.pathEncode(worker.worker))/commands"
        let body = draft.requestBody(worker: worker, commandId: commandId)
        do {
            let res = try await transport.post(path, body: body, timeout: Self.commandTimeoutSeconds)
            if (200 ..< 300).contains(res.status),
               let updated = try? JSONDecoder().decode(WorkerView.self, from: res.data)
            {
                mergeWorker(updated)
                return .done(updated)
            }
            let err = Self.decodeApiError(res)
            if err.code != "stale_revision" {
                return .refused(code: err.code, message: err.message)
            }
            let rereadPath = "/api/v1/workers/\(Self.pathEncode(worker.worker))"
            if let reread = try? await transport.get(rereadPath, longPoll: false),
               (200 ..< 300).contains(reread.status),
               let fresh = try? JSONDecoder().decode(WorkerView.self, from: reread.data)
            {
                mergeWorker(fresh)
                return .stale(message: err.message, worker: fresh)
            }
            return .stale(message: err.message, worker: nil)
        } catch {
            return .unknown(message: Self.errorMessage(error))
        }
    }

    /// Refresh providers via `GET /api/v1/providers`.
    func refreshProviders() async {
        guard !resnapshotting else { return }
        let gen = generation
        let seqsBefore = subjectSeq
        guard let res = try? await transport.get("/api/v1/providers", longPoll: false),
              gen == generation,
              (200 ..< 300).contains(res.status),
              let list = try? await Self.decodeOffMain(ProvidersListResponse.self, from: res.data),
              gen == generation
        else { return }
        var changed = false
        for p in list.providers {
            let key = "provider:\(p.provider)"
            if (subjectSeq[key] ?? 0) > (seqsBefore[key] ?? 0) { continue }
            if let existing = providers[p.provider], existing.revision > p.revision { continue }
            if p.state != .revoked, providers[p.provider] != p {
                providers[p.provider] = p
                changed = true
            }
        }
        if changed { bumpVersion() }
    }

    /// Send drain, undrain, or revoke on a provider (`POST /api/v1/providers/{id}/commands`, checked against `expected_revision`).
    func sendProviderCommand(
        provider: ProviderView,
        action: WorkerAction,
        reason: String,
        commandId: String
    ) async -> ProviderCommandOutcome {
        let path = "/api/v1/providers/\(Self.pathEncode(provider.provider))/commands"
        let trimmed = reason.trimmingCharacters(in: .whitespacesAndNewlines)
        let body: [String: Any] = [
            "command_id": commandId,
            "action": action.rawValue,
            "expected_revision": provider.revision,
            "reason": trimmed.isEmpty ? NSNull() : trimmed,
        ]
        return await postProviderCommand(provider: provider, path: path, body: body)
    }

    /// Update a provider's grant (`POST /api/v1/providers/{id}/commands` with `action: "grant"` and `expected_revision`).
    func sendProviderGrantCommand(
        provider: ProviderView,
        projects: [String],
        roles: [String],
        pools: [String],
        labels: [String],
        maxSlots: UInt32?,
        reason: String = "",
        commandId: String
    ) async -> ProviderCommandOutcome {
        let path = "/api/v1/providers/\(Self.pathEncode(provider.provider))/commands"
        var grant: [String: Any] = [
            "projects": projects,
            "roles": roles,
            "pools": pools,
            "labels": labels,
        ]
        if let maxSlots { grant["max_slots"] = maxSlots }
        var body: [String: Any] = [
            "command_id": commandId,
            "action": "grant",
            "expected_revision": provider.revision,
            "grant": grant,
        ]
        let trimmedReason = reason.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmedReason.isEmpty { body["reason"] = trimmedReason }
        return await postProviderCommand(provider: provider, path: path, body: body)
    }

    private func postProviderCommand(provider: ProviderView, path: String, body: [String: Any]) async -> ProviderCommandOutcome {
        let res: HubClient.RawResponse
        do {
            res = try await transport.post(path, body: body, timeout: Self.commandTimeoutSeconds)
        } catch {
            let ns = error as NSError
            let why = (ns.domain == NSURLErrorDomain && ns.code == NSURLErrorTimedOut)
                ? "The hub didn't answer in \(Int(Self.commandTimeoutSeconds)) s"
                : Self.errorMessage(error)
            return .unknown(message: "\(why). It may have gone through: look at \(provider.label) again.")
        }
        if (200 ..< 300).contains(res.status),
           let updated = try? JSONDecoder().decode(ProviderView.self, from: res.data)
        {
            mergeProvider(updated)
            return .done(updated)
        }
        let err = Self.decodeApiError(res)
        if err.code != "stale_revision" {
            return .refused(code: err.code, message: err.message)
        }
        let rereadPath = "/api/v1/providers/\(Self.pathEncode(provider.provider))"
        if let reread = try? await transport.get(rereadPath, longPoll: false),
           (200 ..< 300).contains(reread.status),
           let fresh = try? JSONDecoder().decode(ProviderView.self, from: reread.data)
        {
            mergeProvider(fresh)
            return .stale(message: err.message, provider: fresh)
        }
        return .stale(message: err.message, provider: nil)
    }

    /// Create an invite for a host worker or sandbox provider (`POST /api/v1/workers/invites`).
    func createInvite(
        label: String,
        kind: String = "host",
        projects: [String],
        roles: [String],
        pools: [String],
        labels: [String],
        maxSlots: UInt32?,
        ttlSeconds: Int,
        rotate: Bool = false
    ) async -> Result<WorkerInviteResponse, FeedSyncError> {
        var body: [String: Any] = [
            "label": label.trimmingCharacters(in: .whitespacesAndNewlines),
            "kind": kind,
            "ttl_s": ttlSeconds,
        ]
        if rotate {
            body["rotate"] = true
        } else {
            var grant: [String: Any] = [:]
            if !projects.isEmpty { grant["projects"] = projects }
            if !roles.isEmpty { grant["roles"] = roles }
            if !pools.isEmpty { grant["pools"] = pools }
            if !labels.isEmpty { grant["labels"] = labels }
            if let maxSlots { grant["max_slots"] = maxSlots }
            body["grant"] = grant
        }
        do {
            let res = try await transport.post("/api/v1/workers/invites", body: body, timeout: Self.commandTimeoutSeconds)
            if (200 ..< 300).contains(res.status),
               let invited = try? JSONDecoder().decode(WorkerInviteResponse.self, from: res.data)
            {
                return .success(invited)
            }
            let err = Self.decodeApiError(res)
            return .failure(.http(status: res.status, message: err.message, retryAfterMs: err.retryAfterMs))
        } catch {
            return .failure(.http(status: 0, message: Self.errorMessage(error)))
        }
    }

    func fetchPlacementTargets(docket: String?) async -> PlacementTargets? {
        var path = "/api/v1/placement/targets"
        if let docket, !docket.isEmpty {
            path += "?docket=\(Self.queryEncode(docket))"
        }
        guard let res = try? await transport.get(path, longPoll: false),
              (200 ..< 300).contains(res.status),
              let targets = try? await Self.decodeOffMain(PlacementTargets.self, from: res.data)
        else { return nil }
        return targets
    }

    func fetchPlacementRepos() async -> [PlacementRepoInfo] {
        guard let res = try? await transport.get("/api/v1/placement/repos", longPoll: false),
              (200 ..< 300).contains(res.status),
              let list = try? await Self.decodeOffMain(PlacementReposResponse.self, from: res.data)
        else { return [] }
        return list.repos
    }

    func fetchPlacementRefs(repo: String) async -> PlacementRepoRefs? {
        let path = "/api/v1/placement/refs?repo=\(Self.queryEncode(repo))"
        guard let res = try? await transport.get(path, longPoll: false),
              (200 ..< 300).contains(res.status),
              let refs = try? await Self.decodeOffMain(PlacementRepoRefs.self, from: res.data)
        else { return nil }
        return refs
    }

    func previewPlacement(spec: [String: Any]) async -> Result<Explanation, FeedSyncError> {
        do {
            let res = try await transport.post("/api/v1/placement/preview", body: ["spec": spec], timeout: 10)
            if (200 ..< 300).contains(res.status),
               let exp = try? await Self.decodeOffMain(Explanation.self, from: res.data)
            {
                return .success(exp)
            }
            let err = Self.decodeApiError(res)
            return .failure(.http(status: res.status, message: err.message, retryAfterMs: err.retryAfterMs))
        } catch {
            return .failure(.http(status: 0, message: Self.errorMessage(error)))
        }
    }

    func submitRun(spec: [String: Any], requestId: String) async -> Result<RunState, FeedSyncError> {
        let body: [String: Any] = [
            "v": 1,
            "request_id": requestId,
            "spec": spec,
        ]
        do {
            let res = try await transport.post("/api/v1/runs", body: body, timeout: Self.commandTimeoutSeconds)
            if (200 ..< 300).contains(res.status),
               let accepted = try? JSONDecoder().decode(RunAcceptedResponse.self, from: res.data)
            {
                mergeRun(accepted.run, fromCommand: true)
                return .success(accepted.run)
            }
            let err = Self.decodeApiError(res)
            return .failure(.http(status: res.status, message: err.message, retryAfterMs: err.retryAfterMs))
        } catch {
            return .failure(.http(status: 0, message: Self.errorMessage(error)))
        }
    }

    // MARK: - Centralized worker configuration & local worker enrollment

    /// Read a worker's full desired/local/effective/locked config (`GET /api/v1/workers/{worker}/config`).
    func fetchWorkerConfig(_ id: String) async -> Result<WorkerConfigView, FeedSyncError> {
        let path = "/api/v1/workers/\(Self.pathEncode(id))/config"
        do {
            let res = try await transport.get(path, longPoll: false)
            if (200 ..< 300).contains(res.status),
               let view = try? await Self.decodeOffMain(WorkerConfigView.self, from: res.data)
            {
                return .success(view)
            }
            let err = Self.decodeApiError(res)
            return .failure(.http(status: res.status, message: err.message, retryAfterMs: err.retryAfterMs))
        } catch {
            return .failure(.http(status: 0, message: Self.errorMessage(error)))
        }
    }

    /// Update a worker's control-plane config overrides (`PATCH /api/v1/workers/{worker}/config`)
    /// with CAS `expected_revision` and optional `command_id`; automatically reloads on `409 stale_revision`.
    func patchWorkerConfig(
        worker id: String,
        expectedRevision: UInt64,
        patch: [String: Any],
        commandId: String? = nil
    ) async -> WorkerConfigOutcome {
        let path = "/api/v1/workers/\(Self.pathEncode(id))/config"
        var body: [String: Any] = [
            "expected_revision": expectedRevision,
            "patch": patch,
        ]
        if let commandId, !commandId.isEmpty {
            body["command_id"] = commandId
        }
        let res: HubClient.RawResponse
        do {
            res = try await transport.patch(path, body: body, timeout: Self.commandTimeoutSeconds)
        } catch {
            let ns = error as NSError
            let why = (ns.domain == NSURLErrorDomain && ns.code == NSURLErrorTimedOut)
                ? "The hub didn't answer in \(Int(Self.commandTimeoutSeconds)) s"
                : Self.errorMessage(error)
            return .unknown(message: "\(why). It may have gone through: reload and check the configuration.")
        }
        if (200 ..< 300).contains(res.status),
           let updated = try? JSONDecoder().decode(WorkerConfigView.self, from: res.data)
        {
            return .done(updated)
        }
        let err = Self.decodeApiError(res)
        if err.code != "stale_revision" {
            return .refused(code: err.code, message: err.message)
        }
        if case let .success(fresh) = await fetchWorkerConfig(id) {
            return .stale(message: err.message, view: fresh)
        }
        return .stale(message: err.message, view: nil)
    }

    /// Read this Mac's local worker status (`GET /api/v1/worker/status`).
    func fetchLocalWorkerStatus() async -> Result<LocalWorkerStatus, FeedSyncError> {
        do {
            let res = try await transport.get("/api/v1/worker/status", longPoll: false)
            if (200 ..< 300).contains(res.status),
               let status = try? await Self.decodeOffMain(LocalWorkerStatus.self, from: res.data)
            {
                return .success(status)
            }
            let err = Self.decodeApiError(res)
            return .failure(.http(status: res.status, message: err.message, retryAfterMs: err.retryAfterMs))
        } catch {
            return .failure(.http(status: 0, message: Self.errorMessage(error)))
        }
    }

    /// Enroll this Mac's local worker with a control plane (`POST /api/v1/worker/enroll`).
    func enrollThisWorker(server: String, code: String, name: String? = nil) async -> Result<EnrollWorkerResponse, FeedSyncError> {
        var body: [String: Any] = [
            "server": server.trimmingCharacters(in: .whitespacesAndNewlines),
            "code": code.trimmingCharacters(in: .whitespacesAndNewlines),
        ]
        if let name = name?.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty {
            body["name"] = name
        }
        do {
            let res = try await transport.post("/api/v1/worker/enroll", body: body, timeout: Self.commandTimeoutSeconds)
            if (200 ..< 300).contains(res.status),
               let enrolled = try? JSONDecoder().decode(EnrollWorkerResponse.self, from: res.data)
            {
                return .success(enrolled)
            }
            let err = Self.decodeApiError(res)
            return .failure(.http(status: res.status, message: err.message, retryAfterMs: err.retryAfterMs))
        } catch {
            return .failure(.http(status: 0, message: Self.errorMessage(error)))
        }
    }

    /// Leave a remote control plane from this Mac's local worker (`POST /api/v1/worker/leave`).
    func leaveControlPlane(control: String? = nil, newKey: Bool = false) async -> Result<LeaveWorkerResponse, FeedSyncError> {
        var body: [String: Any] = ["new_key": newKey]
        if let control = control?.trimmingCharacters(in: .whitespacesAndNewlines), !control.isEmpty {
            body["control"] = control
        }
        do {
            let res = try await transport.post("/api/v1/worker/leave", body: body, timeout: Self.commandTimeoutSeconds)
            if (200 ..< 300).contains(res.status),
               let left = try? JSONDecoder().decode(LeaveWorkerResponse.self, from: res.data)
            {
                return .success(left)
            }
            let err = Self.decodeApiError(res)
            return .failure(.http(status: res.status, message: err.message, retryAfterMs: err.retryAfterMs))
        } catch {
            return .failure(.http(status: 0, message: Self.errorMessage(error)))
        }
    }

    // MARK: - Per-docket usage & budget override

    /// Fetch current per-docket usage & budget summary (`GET /api/v1/dockets/{id}/usage`).
    func fetchDocketUsage(docket: String) async -> Result<DocketUsage, FeedSyncError> {
        let path = "/api/v1/dockets/\(Self.pathEncode(docket))/usage"
        do {
            let res = try await transport.get(path, longPoll: false)
            if (200 ..< 300).contains(res.status),
               let usage = try? await Self.decodeOffMain(DocketUsage.self, from: res.data)
            {
                return .success(usage)
            }
            let err = Self.decodeApiError(res)
            return .failure(.http(status: res.status, message: err.message, retryAfterMs: err.retryAfterMs))
        } catch {
            return .failure(.http(status: 0, message: Self.errorMessage(error)))
        }
    }

    /// Update a docket's owner cost-cap override (`POST /api/v1/dockets/{id}/budget-override`).
    func setDocketBudgetOverride(
        docket: String,
        capUsd: Double?,
        unlimited: Bool
    ) async -> Result<DocketUsage, FeedSyncError> {
        let path = "/api/v1/dockets/\(Self.pathEncode(docket))/budget-override"
        let body: [String: Any] = [
            "cap_usd": capUsd.map { $0 as Any } ?? NSNull(),
            "unlimited": unlimited,
        ]
        do {
            let res = try await transport.post(path, body: body, timeout: Self.commandTimeoutSeconds)
            if (200 ..< 300).contains(res.status),
               let usage = try? JSONDecoder().decode(DocketUsage.self, from: res.data)
            {
                return .success(usage)
            }
            let err = Self.decodeApiError(res)
            return .failure(.http(status: res.status, message: err.message, retryAfterMs: err.retryAfterMs))
        } catch {
            return .failure(.http(status: 0, message: Self.errorMessage(error)))
        }
    }

    // MARK: - Helpers

    private func bumpVersion() {
        version += 1
    }

    static func cursorSeq(_ cursor: String) -> UInt64? {
        let parts = cursor.split(separator: ".")
        guard parts.count == 3, parts[0] == "c1" else { return nil }
        return UInt64(parts[2])
    }

    nonisolated static func decodeApiError(_ res: HubClient.RawResponse) -> ApiErrorBody {
        if let env = try? JSONDecoder().decode(ApiErrorEnvelope.self, from: res.data) {
            return env.error
        }
        if let j = try? JSON.parse(res.data), let msg = j["error"].text, !msg.isEmpty {
            return ApiErrorBody(code: j["code"].text ?? "unknown", message: msg)
        }
        let raw = String(decoding: res.data, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
        return ApiErrorBody(code: "unknown", message: raw.isEmpty ? "The hub answered \(res.status)." : raw)
    }

    private nonisolated static func decodeOffMain<T: Decodable & Sendable>(_ type: T.Type, from data: Data) async throws -> T {
        try await Task.detached(priority: .userInitiated) {
            try JSONDecoder().decode(type, from: data)
        }.value
    }

    private static func errorMessage(_ error: Error) -> String {
        if case let FeedSyncError.http(_, msg, _) = error { return msg }
        if let h = error as? HubError { return h.message }
        let ns = error as NSError
        if ns.domain == NSURLErrorDomain, [NSURLErrorCannotConnectToHost, NSURLErrorNetworkConnectionLost, NSURLErrorCannotFindHost].contains(ns.code) {
            return "The hub didn't answer"
        }
        return error.localizedDescription
    }

    private static func pathEncode(_ s: String) -> String {
        s.addingPercentEncoding(withAllowedCharacters: .alphanumerics.union(CharacterSet(charactersIn: "-_."))) ?? s
    }

    private static func queryEncode(_ s: String) -> String {
        s.addingPercentEncoding(withAllowedCharacters: .alphanumerics.union(CharacterSet(charactersIn: "-_."))) ?? s
    }
}

enum FeedSyncError: Error, Equatable {
    case cursorExpired
    case http(status: Int, message: String, retryAfterMs: UInt64? = nil)
}
