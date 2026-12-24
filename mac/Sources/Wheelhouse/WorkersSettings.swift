import AppKit
import SwiftUI

// Settings › Workers:
// WorkerView from the change feed (state, link, slots, pools, runtimes,
// capabilities, attempts) with invite (pools & labels), grant editing, key
// rotation, drain, undrain, and revoke.

private let inviteTtlOptions: [(seconds: Int, label: String)] = [
    (15 * 60, "15 minutes"),
    (60 * 60, "1 hour"),
    (24 * 60 * 60, "24 hours"),
]

struct WorkersSettings: View {
    @Environment(Store.self) private var store
    @State private var expanded: Set<String> = []
    @State private var inspectingRun: RunInspectTarget?
    @State private var inviting = false
    @State private var shownInvite: (label: String, response: WorkerInviteResponse)?
    @State private var elsewhere: [ElsewhereRun] = []

    var body: some View {
        let workers = store.runBook.orderedWorkers
        let hostPoolNames = store.runBook.hostPools.map(\.name)
        let selected = WorkersNav.shared.selectedWorkerId

        Form {
            Section {
                Text("Where runs go: each worker drives its own Rex. On one Mac, it's this Mac's own. Invite another Mac to run work here too.")
                    .font(.system(size: 12))
                    .foregroundStyle(K.muted)

                if let invite = shownInvite {
                    InviteCodeCard(label: invite.label, response: invite.response) {
                        shownInvite = nil
                        Task { await store.runBook.refreshWorkers() }
                    }
                } else if inviting {
                    InviteWorkerForm(
                        hostPools: hostPoolNames,
                        onCancel: { inviting = false },
                        onInvited: { label, response in
                            inviting = false
                            shownInvite = (label, response)
                        }
                    )
                }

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
                            hostPools: hostPoolNames,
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
                            },
                            onRotated: { label, response in
                                inviting = false
                                shownInvite = (label, response)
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
                    if !inviting && shownInvite == nil {
                        Button("Invite a Mac") {
                            inviting = true
                        }
                        .controlSize(.small)
                    }
                }
            }

            if !elsewhere.isEmpty {
                Section {
                    ForEach(elsewhere) { item in
                        HStack(spacing: 8) {
                            Text(item.shortId)
                                .font(.system(size: 12, weight: .medium, design: .monospaced))
                                .foregroundStyle(K.text)
                            Chip(text: item.state, color: item.state == "running" ? K.working : K.progress)
                            Text(item.onLabel)
                                .font(.system(size: 12))
                                .foregroundStyle(K.text2)
                            if let pane = item.paneLabel {
                                Text(pane)
                                    .font(.system(size: 11.5, design: .monospaced))
                                    .foregroundStyle(K.muted)
                            }
                            Spacer(minLength: 4)
                            if let since = item.since {
                                Text(ago(since))
                                    .font(.system(size: 11).monospacedDigit())
                                    .foregroundStyle(K.muted)
                                    .help(stamp(since))
                            }
                        }
                        .padding(.vertical, 2)
                    }
                } header: {
                    HStack {
                        Text("Elsewhere on this Mac")
                        Spacer()
                        Text("\(elsewhere.count)")
                            .font(.system(size: 11.5))
                            .foregroundStyle(K.muted)
                    }
                } footer: {
                    Text("Runs placed on this Mac by another control plane, read from its worker journal.")
                        .font(.system(size: 11.5))
                        .foregroundStyle(.secondary)
                }
            }
        }
        .formStyle(.grouped)
        .frame(width: 680, height: 580)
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
            await store.runBook.refreshPools()
            // The feed does not emit rows for heartbeat capacity, link age,
            // or observation age; refresh every 10 s while Workers is open.
            while !Task.isCancelled {
                await store.runBook.refreshWorkers()
                try? await Task.sleep(for: .seconds(10))
            }
        }
        .task {
            while !Task.isCancelled {
                elsewhere = await store.runBook.fetchElsewhereRuns()
                try? await Task.sleep(for: .seconds(30))
            }
        }
        .sheet(item: $inspectingRun) { target in
            RunDetailSheet(target: target)
                .environment(store)
                .environment(Nav.main)
        }
    }
}

// MARK: - Invite form & one-time code card

private struct InviteWorkerForm: View {
    let hostPools: [String]
    let onCancel: () -> Void
    let onInvited: (String, WorkerInviteResponse) -> Void

    @Environment(Store.self) private var store
    @State private var label = ""
    @State private var projects = ""
    @State private var roles: Set<String> = ["agent"]
    @State private var pools: Set<String> = []
    @State private var labelsText = ""
    @State private var maxSlots = ""
    @State private var ttlSeconds = 15 * 60
    @State private var busy = false
    @State private var error: String?

    private var problem: String? {
        let trimmed = label.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty { return "Name the worker (for example, mbp)." }
        let labelOk = trimmed.count <= 40 && trimmed.unicodeScalars.allSatisfy {
            CharacterSet.alphanumerics.contains($0) || $0 == "." || $0 == "_" || $0 == "-"
        }
        if !labelOk { return "A worker's name is 1 to 40 letters, digits, dashes, dots, or underscores." }
        if roles.isEmpty { return "Pick at least one role it may run." }
        if let bad = GrantDraft.splitList(projects).first(where: { !PoolDraft.projectPatternOk($0) }) {
            return "\"\(bad)\" is not a project pattern: use *, owner/*, or owner/name."
        }
        if let bad = GrantDraft.splitList(labelsText).first(where: { !PoolDraft.poolNameOk($0) }) {
            return "\"\(bad)\" is not a label: 1 to 32 lowercase letters, digits, and dashes."
        }
        let s = maxSlots.trimmingCharacters(in: .whitespacesAndNewlines)
        if !s.isEmpty {
            guard let n = Int(s), n >= 0, n <= 256 else {
                return "Slots must be 0 (unlimited) or a positive whole number."
            }
        }
        return nil
    }

    var body: some View {
        let ready = problem == nil && !busy

        VStack(alignment: .leading, spacing: 10) {
            Text("Invite a Mac")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(K.text)

            VStack(alignment: .leading, spacing: 4) {
                Text("Worker name").font(.system(size: 11.5)).foregroundStyle(K.muted)
                TextField("mbp", text: $label)
                    .textFieldStyle(.roundedBorder)
            }

            VStack(alignment: .leading, spacing: 4) {
                Text("Projects it may run (optional, empty means folders only)")
                    .font(.system(size: 11.5)).foregroundStyle(K.muted)
                TextField("acme/*, acme/api", text: $projects)
                    .textFieldStyle(.roundedBorder)
            }

            VStack(alignment: .leading, spacing: 4) {
                Text("Roles it may run").font(.system(size: 11.5)).foregroundStyle(K.muted)
                HStack(spacing: 10) {
                    ForEach(PoolDraft.allRoles, id: \.self) { role in
                        Toggle(role, isOn: Binding(
                            get: { roles.contains(role) },
                            set: { on in if on { roles.insert(role) } else { roles.remove(role) } }
                        ))
                        .toggleStyle(.checkbox)
                        .font(.system(size: 12))
                    }
                }
            }

            if !hostPools.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Host pools (optional)").font(.system(size: 11.5)).foregroundStyle(K.muted)
                    HStack(spacing: 10) {
                        ForEach(hostPools, id: \.self) { pool in
                            Toggle(pool, isOn: Binding(
                                get: { pools.contains(pool) },
                                set: { on in if on { pools.insert(pool) } else { pools.remove(pool) } }
                            ))
                            .toggleStyle(.checkbox)
                            .font(.system(size: 12))
                        }
                    }
                }
            }

            HStack(spacing: 10) {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Labels (optional)").font(.system(size: 11.5)).foregroundStyle(K.muted)
                    TextField("gpu, fast", text: $labelsText)
                        .textFieldStyle(.roundedBorder)
                }
                VStack(alignment: .leading, spacing: 4) {
                    Text("Slot limit (0 = no limit)").font(.system(size: 11.5)).foregroundStyle(K.muted)
                    TextField("4", text: $maxSlots)
                        .textFieldStyle(.roundedBorder)
                        .frame(width: 110)
                }
                VStack(alignment: .leading, spacing: 4) {
                    Text("Expires in").font(.system(size: 11.5)).foregroundStyle(K.muted)
                    Picker("", selection: $ttlSeconds) {
                        ForEach(inviteTtlOptions, id: \.seconds) { opt in
                            Text(opt.label).tag(opt.seconds)
                        }
                    }
                    .labelsHidden()
                    .frame(width: 115)
                }
            }

            if let error {
                Text(error).font(.system(size: 12)).foregroundStyle(K.error)
            } else if let problem {
                Text(problem).font(.system(size: 11.5)).foregroundStyle(K.muted)
            }

            HStack(spacing: 8) {
                Button("Cancel", action: onCancel)
                    .controlSize(.small)
                    .disabled(busy)
                Spacer()
                Button(busy ? "Making invite…" : "Make invite") {
                    Task { await submit() }
                }
                .buttonStyle(.borderedProminent)
                .tint(K.accent)
                .controlSize(.small)
                .disabled(!ready)
            }
        }
        .padding(10)
        .background(K.elev, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 8, style: .continuous).strokeBorder(K.line))
    }

    private func submit() async {
        guard !busy else { return }
        busy = true
        error = nil
        let slots = UInt32(maxSlots.trimmingCharacters(in: .whitespacesAndNewlines))
        let res = await store.runBook.createInvite(
            label: label.trimmingCharacters(in: .whitespacesAndNewlines),
            projects: GrantDraft.splitList(projects),
            roles: PoolDraft.allRoles.filter { roles.contains($0) },
            pools: pools.sorted(),
            labels: GrantDraft.splitList(labelsText),
            maxSlots: slots,
            ttlSeconds: ttlSeconds,
            rotate: false
        )
        busy = false
        switch res {
        case let .success(invited):
            onInvited(label.trimmingCharacters(in: .whitespacesAndNewlines), invited)
        case let .failure(err):
            if case let .http(_, msg, _) = err {
                error = msg
            } else {
                error = "Could not create invite."
            }
        }
    }
}

private struct InviteCodeCard: View {
    let label: String
    let response: WorkerInviteResponse
    let onDone: () -> Void

    @Environment(Store.self) private var store

    var body: some View {
        let isRotate = response.rotates != nil
        let command = response.cliCommand
        let fingerprint = response.resolvedFingerprint

        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Text(isRotate ? "Rotation code for \(label)" : "Invite for \(label)")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(K.text)
                Spacer()
                Text("expires \(response.expiresAt)")
                    .font(.system(size: 11, design: .monospaced))
                    .foregroundStyle(K.muted)
            }

            Text("This code is shown once because Wheelhouse stores only its hash. Copy it now, then run the command below on \(label).")
                .font(.system(size: 12))
                .foregroundStyle(K.text2)
                .fixedSize(horizontal: false, vertical: true)

            HStack(spacing: 8) {
                Text(response.code)
                    .font(.system(size: 14, weight: .semibold, design: .monospaced))
                    .foregroundStyle(K.text)
                    .textSelection(.enabled)
                    .padding(.horizontal, 10)
                    .padding(.vertical, 6)
                    .background(K.recessed, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                Button("Copy code") {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(response.code, forType: .string)
                    store.toast("Copied invite code")
                }
                .controlSize(.small)
            }

            HStack(spacing: 8) {
                Text(command)
                    .font(.system(size: 11.5, design: .monospaced))
                    .foregroundStyle(K.text2)
                    .textSelection(.enabled)
                    .lineLimit(2)
                Spacer(minLength: 4)
                Button("Copy command") {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(command, forType: .string)
                    store.toast("Copied command")
                }
                .controlSize(.small)
            }

            if !fingerprint.isEmpty {
                Text("Control fingerprint: \(fingerprint)")
                    .font(.system(size: 11, design: .monospaced))
                    .foregroundStyle(K.muted)
                    .textSelection(.enabled)
            }

            HStack {
                Spacer()
                Button("Done", action: onDone)
                    .buttonStyle(.borderedProminent)
                    .tint(K.accent)
                    .controlSize(.small)
            }
        }
        .padding(12)
        .background(K.elev, in: RoundedRectangle(cornerRadius: 9, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 9, style: .continuous).strokeBorder(K.accent.opacity(0.4)))
    }
}

// MARK: - Worker card

private enum WorkerPanelMode: Equatable {
    case action(WorkerAction)
    case editGrant
    case rotate
}

private struct WorkerCard: View {
    let worker: WorkerView
    let hostPools: [String]
    let isExpanded: Bool
    let onToggle: () -> Void
    let onOpenRun: (String) -> Void
    let onRotated: (String, WorkerInviteResponse) -> Void

    @Environment(Store.self) private var store
    @State private var mode: WorkerPanelMode?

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
                .task(id: "\(worker.worker):\(isExpanded)") {
                    guard isExpanded else { return }
                    _ = await store.runBook.fetchWorkerDetail(worker.worker)
                }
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
            if !worker.grant.labels.isEmpty {
                factRow("labels", worker.grant.labels.joined(separator: ", "))
            }
            if !worker.grant.projects.isEmpty {
                factRow("projects", worker.grant.projects.joined(separator: ", "))
            }
            if !worker.grant.roles.isEmpty {
                factRow("roles", worker.grant.roles.joined(separator: ", "))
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
                    let liveByAlias = Dictionary((worker.live ?? []).map { ($0.alias, $0) }, uniquingKeysWith: { a, _ in a })
                    ForEach(worker.attempts) { a in
                        let liveBlock = liveByAlias[a.alias]?.binding?.block
                        Button { onOpenRun(a.attempt.run) } label: {
                            HStack(spacing: 8) {
                                Text(a.alias)
                                    .font(.system(size: 12, weight: .medium, design: .monospaced))
                                    .foregroundStyle(K.link)
                                Chip(text: a.phase.rawValue.replacingOccurrences(of: "_", with: " "), color: phaseColor(a.phase))
                                if let liveBlock, !liveBlock.isEmpty {
                                    Text(liveBlock)
                                        .font(.system(size: 11, design: .monospaced))
                                        .foregroundStyle(K.muted)
                                }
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
        let canEditGrant = worker.state != .revoked
        let canRotate = worker.kind != .embedded && worker.state != .revoked

        if !actions.isEmpty || canEditGrant || canRotate {
            if store.runBook.resnapshotting {
                Text("Syncing with the hub…").font(.system(size: 11.5)).foregroundStyle(K.muted)
            } else if case let .action(action) = mode {
                WorkerCommandForm(worker: worker, action: action, onBack: { mode = nil }, onDone: { mode = nil })
                    .id("\(worker.worker):\(action.rawValue)")
            } else if mode == .editGrant {
                WorkerGrantForm(
                    worker: worker,
                    hostPools: hostPools,
                    onBack: { mode = nil },
                    onDone: { mode = nil }
                )
                .id("\(worker.worker):grant")
            } else if mode == .rotate {
                WorkerRotateForm(
                    worker: worker,
                    onBack: { mode = nil },
                    onRotated: { resp in
                        mode = nil
                        onRotated(worker.label, resp)
                    }
                )
                .id("\(worker.worker):rotate")
            } else {
                HStack(spacing: 8) {
                    if canEditGrant {
                        Button("Edit grant") { mode = .editGrant }
                            .controlSize(.small)
                    }
                    if canRotate {
                        Button("Rotate key") { mode = .rotate }
                            .controlSize(.small)
                    }
                    ForEach(actions) { action in
                        let view = worker.actionView(action)
                        if view.destructive {
                            Button(role: .destructive) { mode = .action(action) } label: {
                                Text(view.label).foregroundStyle(K.error)
                            }
                            .controlSize(.small)
                        } else {
                            Button(view.label) { mode = .action(action) }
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

// MARK: - Edit Grant form

private struct WorkerGrantForm: View {
    let worker: WorkerView
    let hostPools: [String]
    let onBack: () -> Void
    let onDone: () -> Void

    @Environment(Store.self) private var store
    @State private var currentWorker: WorkerView
    @State private var draft: GrantDraft
    @State private var busy = false
    @State private var outcome: WorkerCommandOutcome?
    @State private var commandIds = StableCommandId()

    init(worker: WorkerView, hostPools: [String], onBack: @escaping () -> Void, onDone: @escaping () -> Void) {
        self.worker = worker
        self.hostPools = hostPools
        self.onBack = onBack
        self.onDone = onDone
        _currentWorker = State(initialValue: worker)
        var initial = GrantDraft.from(worker.grant)
        if initial.pools.isEmpty && !worker.pools.isEmpty {
            initial.pools = Set(worker.pools)
        }
        _draft = State(initialValue: initial)
    }

    var body: some View {
        let problem = draft.problem
        let ready = problem == nil && !busy
        let allPools = Array(Set(hostPools).union(draft.pools)).sorted()

        VStack(alignment: .leading, spacing: 9) {
            Text("Edit grant for \(currentWorker.label)")
                .font(.system(size: 12.5, weight: .semibold))
                .foregroundStyle(K.text)

            if case let .stale(msg, fresh) = outcome {
                Callout(tone: .blocked) {
                    Text(fresh != nil ? "\(msg) Loaded enrollment \(fresh!.enrollment); review and save again." : msg)
                        .font(.system(size: 12))
                        .foregroundStyle(K.text)
                }
            } else if case let .refused(_, msg) = outcome {
                Text(msg).font(.system(size: 12)).foregroundStyle(K.error)
            } else if case let .unknown(msg) = outcome {
                Text(msg).font(.system(size: 12)).foregroundStyle(K.blocked)
            }

            VStack(alignment: .leading, spacing: 4) {
                Text("Projects (empty means folders only)")
                    .font(.system(size: 11.5)).foregroundStyle(K.muted)
                TextField("acme/*, acme/api", text: $draft.projects)
                    .textFieldStyle(.roundedBorder)
            }

            VStack(alignment: .leading, spacing: 4) {
                Text("Roles").font(.system(size: 11.5)).foregroundStyle(K.muted)
                HStack(spacing: 10) {
                    ForEach(PoolDraft.allRoles, id: \.self) { role in
                        Toggle(role, isOn: Binding(
                            get: { draft.roles.contains(role) },
                            set: { on in if on { draft.roles.insert(role) } else { draft.roles.remove(role) } }
                        ))
                        .toggleStyle(.checkbox)
                        .font(.system(size: 12))
                    }
                }
            }

            if !allPools.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Host pools").font(.system(size: 11.5)).foregroundStyle(K.muted)
                    HStack(spacing: 10) {
                        ForEach(allPools, id: \.self) { pool in
                            Toggle(pool, isOn: Binding(
                                get: { draft.pools.contains(pool) },
                                set: { on in if on { draft.pools.insert(pool) } else { draft.pools.remove(pool) } }
                            ))
                            .toggleStyle(.checkbox)
                            .font(.system(size: 12))
                        }
                    }
                }
            }

            HStack(spacing: 10) {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Labels").font(.system(size: 11.5)).foregroundStyle(K.muted)
                    TextField("gpu, fast", text: $draft.labels)
                        .textFieldStyle(.roundedBorder)
                }
                VStack(alignment: .leading, spacing: 4) {
                    Text("Slot limit (0 = no limit)").font(.system(size: 11.5)).foregroundStyle(K.muted)
                    TextField("4", text: $draft.maxSlots)
                        .textFieldStyle(.roundedBorder)
                        .frame(width: 110)
                }
            }

            VStack(alignment: .leading, spacing: 4) {
                Text("Reason (optional)").font(.system(size: 11.5)).foregroundStyle(K.muted)
                TextField("Why the grant changed", text: $draft.reason)
                    .textFieldStyle(.roundedBorder)
            }

            if let problem {
                Text(problem).font(.system(size: 11.5)).foregroundStyle(K.muted)
            }

            HStack(spacing: 8) {
                Button("Back", action: onBack)
                    .controlSize(.small)
                    .disabled(busy)
                Spacer()
                Button(busy ? "Saving…" : "Save grant") {
                    Task { await submit() }
                }
                .buttonStyle(.borderedProminent)
                .tint(K.accent)
                .controlSize(.small)
                .disabled(!ready)
            }
        }
        .padding(10)
        .background(K.elev, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 8, style: .continuous).strokeBorder(K.line))
    }

    private func submit() async {
        guard !busy else { return }
        busy = true
        let key = "grant|\(currentWorker.worker)|\(currentWorker.enrollment)|\(draft.projects)|\(draft.roles.sorted().joined(separator: ","))|\(draft.pools.sorted().joined(separator: ","))|\(draft.labels)|\(draft.maxSlots)|\(draft.reason)"
        let cmdId = commandIds.id(for: key)
        let res = await store.runBook.sendGrantCommand(worker: currentWorker, draft: draft, commandId: cmdId)
        busy = false
        switch res {
        case let .done(updated):
            store.toast("Updated grant for \(updated.label)")
            Task { await store.runBook.refreshPools() }
            onDone()
        case let .stale(_, fresh):
            if let fresh {
                currentWorker = fresh
                draft = GrantDraft.from(fresh.grant)
            }
            outcome = res
        case .refused, .unknown:
            outcome = res
        }
    }
}

// MARK: - Rotate key form

private struct WorkerRotateForm: View {
    let worker: WorkerView
    let onBack: () -> Void
    let onRotated: (WorkerInviteResponse) -> Void

    @Environment(Store.self) private var store
    @State private var ttlSeconds = 15 * 60
    @State private var busy = false
    @State private var error: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("Rotate key for \(worker.label)?")
                .font(.system(size: 12.5, weight: .semibold))
                .foregroundStyle(K.text)
            Text("Makes a one-time rotation code while keeping its current grant. Run wh worker rotate on \(worker.label).")
                .font(.system(size: 11.5))
                .foregroundStyle(K.muted)

            HStack(spacing: 8) {
                Text("Expires in").font(.system(size: 11.5)).foregroundStyle(K.muted)
                Picker("", selection: $ttlSeconds) {
                    ForEach(inviteTtlOptions, id: \.seconds) { opt in
                        Text(opt.label).tag(opt.seconds)
                    }
                }
                .labelsHidden()
                .frame(width: 120)
            }

            if let error {
                Text(error).font(.system(size: 12)).foregroundStyle(K.error)
            }

            HStack(spacing: 8) {
                Button("Back", action: onBack)
                    .controlSize(.small)
                    .disabled(busy)
                Spacer()
                Button(busy ? "Making code…" : "Make rotation code") {
                    Task { await submit() }
                }
                .buttonStyle(.borderedProminent)
                .tint(K.accent)
                .controlSize(.small)
                .disabled(busy)
            }
        }
        .padding(10)
        .background(K.elev, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 8, style: .continuous).strokeBorder(K.line))
    }

    private func submit() async {
        guard !busy else { return }
        busy = true
        error = nil
        let res = await store.runBook.createInvite(
            label: worker.label,
            projects: [],
            roles: [],
            pools: [],
            labels: [],
            maxSlots: nil,
            ttlSeconds: ttlSeconds,
            rotate: true
        )
        busy = false
        switch res {
        case let .success(resp):
            onRotated(resp)
        case let .failure(err):
            if case let .http(_, msg, _) = err {
                error = msg
            } else {
                error = "Could not create rotation code."
            }
        }
    }
}

// MARK: - Drain / Undrain / Revoke form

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
