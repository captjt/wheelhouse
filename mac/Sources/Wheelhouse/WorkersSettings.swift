import SwiftUI

// Settings › Workers (docs/fleet-v2.md §23.2, §24.3): WorkerView from the
// change feed (state, link, slots, pools, runtimes, capabilities, attempts)
// with drain, undrain and revoke (with a reason). Pools and grants wait for M4.

struct WorkersSettings: View {
    @Environment(Store.self) private var store
    @State private var expanded: Set<String> = []
    @State private var inspectingRun: RunInspectTarget?

    var body: some View {
        let workers = store.runBook.orderedWorkers
        let selected = WorkersNav.shared.selectedWorkerId

        Form {
            Section {
                Text("Where runs go: each worker drives its own Rex. On one Mac, it's this Mac's own.")
                    .font(.system(size: 12))
                    .foregroundStyle(K.muted)

                if store.runBook.resnapshotting {
                    HStack(spacing: 8) {
                        ProgressView().controlSize(.small)
                        Text("Syncing workers from the hub…")
                            .font(.system(size: 12))
                            .foregroundStyle(K.muted)
                    }
                } else if !store.runBook.hasSnapshot && workers.isEmpty {
                    HStack(spacing: 8) {
                        ProgressView().controlSize(.small)
                        Text("Reading the workers…")
                            .font(.system(size: 12))
                            .foregroundStyle(K.muted)
                    }
                } else if workers.isEmpty {
                    Text("No workers yet: this hub's own starts when it does.")
                        .font(.system(size: 12))
                        .foregroundStyle(K.muted)
                } else {
                    ForEach(workers) { worker in
                        WorkerCard(
                            worker: worker,
                            isExpanded: expanded.contains(worker.worker) || workers.count == 1,
                            onToggle: {
                                if expanded.contains(worker.worker) {
                                    expanded.remove(worker.worker)
                                } else {
                                    expanded.insert(worker.worker)
                                }
                            },
                            onOpenRun: { runId in
                                inspectingRun = RunInspectTarget(runId: runId)
                            }
                        )
                    }
                }
            } header: {
                HStack {
                    Text("Workers")
                    Spacer()
                    if !workers.isEmpty {
                        Text("\(workers.count) \(workers.count == 1 ? "worker" : "workers")")
                            .font(.system(size: 11.5))
                            .foregroundStyle(K.muted)
                    }
                }
            }
        }
        .formStyle(.grouped)
        .frame(width: 680, height: 560)
        .onAppear {
            if let selected {
                expanded.insert(selected)
            }
        }
        .onChange(of: selected) { _, next in
            if let next {
                expanded.insert(next)
            }
        }
        .task {
            // §21.1: the feed does not emit rows for heartbeat capacity, link age,
            // or observation age; refresh every 10 s while Workers is open.
            while !Task.isCancelled {
                await store.runBook.refreshWorkers()
                try? await Task.sleep(for: .seconds(10))
            }
        }
        .sheet(item: $inspectingRun) { target in
            RunDetailSheet(target: target)
                .environment(store)
        }
    }
}

private struct WorkerCard: View {
    let worker: WorkerView
    let isExpanded: Bool
    let onToggle: () -> Void
    let onOpenRun: (String) -> Void

    @Environment(Store.self) private var store
    @State private var asking: WorkerAction?

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Button(action: onToggle) {
                VStack(alignment: .leading, spacing: 4) {
                    HStack(spacing: 8) {
                        Image(systemName: isExpanded ? "chevron.down" : "chevron.right")
                            .font(.system(size: 10, weight: .semibold))
                            .foregroundStyle(K.muted)
                            .frame(width: 12)
                        Text(worker.label)
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(K.text)
                            .lineLimit(1)
                        Chip(text: worker.state.rawValue, color: K.execution(worker.tone))
                        ForEach(worker.pools, id: \.self) { pool in
                            Chip(text: pool, color: K.accent)
                        }
                        Spacer(minLength: 8)
                        Text("\(worker.attempts.count) live")
                            .font(.system(size: 11.5).monospacedDigit())
                            .foregroundStyle(K.muted)
                    }
                    HStack(spacing: 4) {
                        Text(summaryLine)
                            .font(.system(size: 11.5))
                            .foregroundStyle(K.muted)
                            .lineLimit(2)
                    }
                    .padding(.leading, 20)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if isExpanded {
                VStack(alignment: .leading, spacing: 10) {
                    if worker.state == .quarantined {
                        Callout(tone: .error) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Quarantined").font(.system(size: 12.5, weight: .semibold)).foregroundStyle(K.text)
                                Text(worker.quarantineReason ?? "Contradictory evidence. Revoke this worker, then run wh worker leave --new-key on that Mac.")
                                    .font(.system(size: 12))
                                    .foregroundStyle(K.text2)
                            }
                        }
                    }

                    factsGrid
                    attemptsList
                    actionsArea
                }
                .padding(.leading, 20)
                .padding(.top, 2)
            }
        }
        .padding(.vertical, 4)
    }

    private var summaryLine: String {
        var seen = "seen: \(worker.seenWords)"
        if worker.observation.isUnreachable, let last = worker.lastSeenAt {
            seen += ", last heard \(agoLong(last))"
        }
        return [worker.kind.wordsText, seen, worker.slotsWords].joined(separator: " · ")
    }

    private var factsGrid: some View {
        Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 12, verticalSpacing: 4) {
            factRow("kind", kindDetail)
            factRow("slots", slotsDetail)
            if !worker.pools.isEmpty {
                factRow("pools", worker.pools.joined(separator: ", "))
            }
            factRow("link", linkDetail)
            if !worker.runtimes.isEmpty {
                let rt = worker.runtimes.map { "\($0.backend) · \($0.coverage.label)" }.joined(separator: "; ")
                factRow("runtimes", rt)
            }
            if let caps = worker.capabilities {
                let agents = caps.agents.map(\.displayText).joined(separator: ", ")
                let tools = caps.tools.joined(separator: ", ")
                let bits = ["\(caps.os)/\(caps.arch)", agents, tools].filter { !$0.isEmpty }
                if !bits.isEmpty {
                    factRow("runs on", bits.joined(separator: " · "))
                }
            }
            factRow("heard", worker.lastSeenAt.map(agoLong) ?? (worker.observation.isCurrent ? "just now" : "never"))
            factRow("worker", worker.worker, mono: true)
        }
    }

    private var kindDetail: String {
        var parts = [worker.kind.rawValue, "trust \(worker.grant.trust)"]
        if worker.kind != .embedded {
            parts.append("enrollment \(worker.enrollment)")
        }
        return parts.joined(separator: " · ")
    }

    private var slotsDetail: String {
        var parts = [worker.slotsWords, "\(worker.charged) charged"]
        if let cap = worker.capacity {
            if cap.unmanagedAgents > 0 { parts.append("\(cap.unmanagedAgents) unmanaged") }
            if cap.diskFreeMb > 0 {
                let gb = Double(cap.diskFreeMb) / 1024.0
                parts.append(String(format: "%.1f GB free", gb))
            }
        }
        return parts.joined(separator: " · ")
    }

    private var linkDetail: String {
        if worker.kind == .embedded { return "embedded (in-process)" }
        guard let link = worker.link else { return "not connected" }
        var parts = ["connected", "gen \(link.connection)", "minor \(link.minor)", "inv rev \(link.inventoryRev)"]
        if link.commandsPending > 0 { parts.append("\(link.commandsPending) pending") }
        if link.eventsHeld > 0 { parts.append("\(link.eventsHeld) held") }
        if link.streamsStopped > 0 { parts.append("\(link.streamsStopped) stopped") }
        return parts.joined(separator: " · ")
    }

    @ViewBuilder
    private func factRow(_ label: String, _ value: String, mono: Bool = false) -> some View {
        GridRow {
            Text(label)
                .font(.system(size: 11.5))
                .foregroundStyle(K.muted)
                .gridColumnAlignment(.trailing)
            Text(value)
                .font(mono ? .system(size: 11, design: .monospaced) : .system(size: 12))
                .foregroundStyle(K.text2)
                .textSelection(.enabled)
        }
    }

    @ViewBuilder
    private var attemptsList: some View {
        VStack(alignment: .leading, spacing: 5) {
            Text("Attempts").sectionLabel()
            if worker.attempts.isEmpty {
                Text("Nothing runs on it now.")
                    .font(.system(size: 12))
                    .foregroundStyle(K.muted)
            } else {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(worker.attempts) { a in
                        Button { onOpenRun(a.attempt.run) } label: {
                            HStack(spacing: 8) {
                                Text(a.alias)
                                    .font(.system(size: 12, weight: .medium, design: .monospaced))
                                    .foregroundStyle(K.link)
                                Chip(text: a.phase.rawValue.replacingOccurrences(of: "_", with: " "), color: phaseColor(a.phase))
                                if a.held {
                                    Chip(text: "held", color: K.blocked)
                                }
                                if let seen = a.seenNote {
                                    Text("seen: \(seen)")
                                        .font(.system(size: 11.5))
                                        .foregroundStyle(K.blocked)
                                }
                                Spacer(minLength: 4)
                                Image(systemName: "chevron.right")
                                    .font(.system(size: 10))
                                    .foregroundStyle(K.faint)
                            }
                            .padding(.horizontal, 8)
                            .padding(.vertical, 5)
                            .background(K.recessed, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                    }
                }
            }
        }
    }

    @ViewBuilder
    private var actionsArea: some View {
        let actions = worker.allowedActions
        if !actions.isEmpty {
            if store.runBook.resnapshotting {
                Text("Syncing with the hub…").font(.system(size: 11.5)).foregroundStyle(K.muted)
            } else if let action = asking {
                WorkerCommandForm(worker: worker, action: action, onBack: { asking = nil }, onDone: { asking = nil })
                    .id("\(worker.worker):\(action.rawValue)")
            } else {
                HStack(spacing: 8) {
                    ForEach(actions) { action in
                        let view = worker.actionView(action)
                        if view.destructive {
                            Button(role: .destructive) { asking = action } label: {
                                Text(view.label).foregroundStyle(K.error)
                            }
                            .controlSize(.small)
                        } else {
                            Button(view.label) { asking = action }
                                .controlSize(.small)
                        }
                    }
                }
            }
        }
    }

    private func phaseColor(_ phase: AttemptPhase) -> Color {
        switch phase {
        case .running, .waiting, .finishing: K.working
        case .quarantined: K.error
        case .unknown, .stopping: K.blocked
        case .ended, .suspended: K.muted
        default: K.progress
        }
    }
}

private struct WorkerCommandForm: View {
    let worker: WorkerView
    let action: WorkerAction
    let onBack: () -> Void
    let onDone: () -> Void

    @Environment(Store.self) private var store
    @State private var currentWorker: WorkerView
    @State private var reason = ""
    @State private var busy = false
    @State private var outcome: WorkerCommandOutcome?
    @State private var commandIds = StableCommandId()

    init(worker: WorkerView, action: WorkerAction, onBack: @escaping () -> Void, onDone: @escaping () -> Void) {
        self.worker = worker
        self.action = action
        self.onBack = onBack
        self.onDone = onDone
        _currentWorker = State(initialValue: worker)
    }

    var body: some View {
        let view = currentWorker.actionView(action)
        let ready = action.isReady(reason: reason) && !busy

        VStack(alignment: .leading, spacing: 8) {
            if case let .stale(msg, fresh) = outcome {
                Callout(tone: .blocked) {
                    Text(fresh != nil ? msg : "\(msg) Reading it again failed: close and reopen this worker.")
                        .font(.system(size: 12))
                        .foregroundStyle(K.text)
                }
            } else if case let .refused(_, msg) = outcome {
                Text(msg).font(.system(size: 12)).foregroundStyle(K.error)
            } else if case let .unknown(msg) = outcome {
                Text(msg).font(.system(size: 12)).foregroundStyle(K.blocked)
            }

            VStack(alignment: .leading, spacing: 2) {
                Text(view.ask).font(.system(size: 12.5, weight: .semibold)).foregroundStyle(K.text)
                Text(view.detail).font(.system(size: 11.5)).foregroundStyle(K.muted)
            }

            VStack(alignment: .leading, spacing: 4) {
                Text(view.needsReason ? "Why (kept in the audit log)" : "Reason (optional)")
                    .font(.system(size: 11.5))
                    .foregroundStyle(K.muted)
                TextField(action == .revoke ? "Sold the Mac" : "Why", text: $reason)
                    .textFieldStyle(.roundedBorder)
                    .onSubmit { if ready { Task { await submit() } } }
            }

            if view.needsReason && !action.isReady(reason: reason) {
                Text("Say why it's revoked.")
                    .font(.system(size: 11.5))
                    .foregroundStyle(K.muted)
            }

            HStack(spacing: 8) {
                Button("Back", action: onBack)
                    .controlSize(.small)
                    .disabled(busy)
                Spacer()
                if view.destructive {
                    Button(busy ? "Sending…" : "Revoke \(currentWorker.label)", role: .destructive) {
                        Task { await submit() }
                    }
                    .buttonStyle(.borderedProminent)
                    .tint(K.error)
                    .controlSize(.small)
                    .disabled(!ready)
                } else {
                    Button(busy ? "Sending…" : view.label) {
                        Task { await submit() }
                    }
                    .buttonStyle(.borderedProminent)
                    .tint(K.accent)
                    .controlSize(.small)
                    .disabled(!ready)
                }
            }
        }
        .padding(10)
        .background(K.elev, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 8, style: .continuous).strokeBorder(view.destructive ? K.error.opacity(0.35) : K.line))
    }

    private func submit() async {
        guard !busy else { return }
        busy = true
        let cmdId = commandIds.id(worker: currentWorker.worker, enrollment: currentWorker.enrollment, action: action, reason: reason)
        let res = await store.runBook.sendWorkerCommand(worker: currentWorker, action: action, reason: reason, commandId: cmdId)
        busy = false
        switch res {
        case let .done(updated):
            store.reload()
            store.toast(action.doneWords(label: updated.label))
            onDone()
        case let .stale(_, fresh):
            if let fresh { currentWorker = fresh }
            outcome = res
        case .refused, .unknown:
            outcome = res
        }
    }
}
