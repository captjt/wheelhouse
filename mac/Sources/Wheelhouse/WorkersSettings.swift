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
        let controlCommit = workers.controlPlaneCommit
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
                            controlCommit: controlCommit,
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
    case configure
    case editGrant
    case rotate
}

private struct WorkerCard: View {
    let worker: WorkerView
    let controlCommit: String?
    let hostPools: [String]
    let isExpanded: Bool
    let onToggle: () -> Void
    let onOpenRun: (String) -> Void
    let onRotated: (String, WorkerInviteResponse) -> Void

    @Environment(Store.self) private var store
    @State private var mode: WorkerPanelMode?

    var body: some View {
        let skew = worker.buildSkew(against: controlCommit)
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
                        if !worker.configSyncStatus.synced {
                            Chip(text: "pending sync", color: K.blocked)
                        }
                        if skew.isOutdated {
                            Chip(text: "outdated", color: K.blocked)
                        }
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

                    if skew.isOutdated {
                        Callout(tone: .blocked) {
                            VStack(alignment: .leading, spacing: 6) {
                                Text("Outdated build on \(worker.label)")
                                    .font(.system(size: 12, weight: .semibold))
                                    .foregroundStyle(K.text)
                                Text(outdatedMessage(for: skew))
                                    .font(.system(size: 11.5))
                                    .foregroundStyle(K.text2)
                                HStack(spacing: 8) {
                                    Text(WorkerBuildSkew.updateCommand)
                                        .font(.system(size: 11, design: .monospaced))
                                        .foregroundStyle(K.text)
                                        .textSelection(.enabled)
                                        .padding(.horizontal, 6)
                                        .padding(.vertical, 3)
                                        .background(K.recessed, in: RoundedRectangle(cornerRadius: 4, style: .continuous))
                                    Button("Copy update command") {
                                        NSPasteboard.general.clearContents()
                                        NSPasteboard.general.setString(WorkerBuildSkew.updateCommand, forType: .string)
                                        store.toast("Copied update command")
                                    }
                                    .controlSize(.small)
                                }
                            }
                        }
                    }

                    if let missing = missingHooksAgents, !missing.isEmpty {
                        Callout(tone: .blocked) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Hooks missing on \(worker.label)")
                                    .font(.system(size: 12, weight: .semibold))
                                    .foregroundStyle(K.text)
                                Text("Missing Wheelhouse hooks for \(missing.map(\.displayText).joined(separator: ", ")). Run `wh hooks install` on \(worker.label) so turn state and permission prompts report cleanly.")
                                    .font(.system(size: 11.5))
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

    private var missingHooksAgents: [AgentCap]? {
        guard let agents = worker.capabilities?.agents else { return nil }
        return agents.filter { !$0.hooks }
    }

    private func outdatedMessage(for skew: WorkerBuildSkew) -> String {
        switch skew {
        case let .skewed(workerCommit, controlCommit):
            let wShort = WorkerConfigReport.shortCommit(workerCommit) ?? workerCommit
            let cShort = WorkerConfigReport.shortCommit(controlCommit) ?? controlCommit
            return "\(worker.label) is on commit \(wShort) while the control plane is \(cShort). Run `\(WorkerBuildSkew.updateCommand)` on \(worker.label)."
        case let .legacy(controlCommit):
            let cShort = WorkerConfigReport.shortCommit(controlCommit) ?? controlCommit
            return "\(worker.label) runs an older build that doesn't report its commit (control plane is \(cShort)). Run `\(WorkerBuildSkew.updateCommand)` on \(worker.label)."
        case .current, .unknown:
            return ""
        }
    }

    private var factsGrid: some View {
        let sync = worker.configSyncStatus
        let report = worker.configReport
        return Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 12, verticalSpacing: 4) {
            factRow("kind", kindDetail)
            if let keyAlg = worker.keyAlgorithm, !keyAlg.isEmpty {
                GridRow {
                    Text("key")
                        .font(.system(size: 11.5))
                        .foregroundStyle(K.muted)
                        .gridColumnAlignment(.trailing)
                    Chip(
                        text: RecordSheet.keyAlgorithmLabel(keyAlg),
                        color: RecordSheet.isLegacyKeyAlgorithm(keyAlg) ? K.blocked : K.working
                    )
                }
            }
            if let version = report?.versionDisplay {
                factRow("version", version, mono: true)
            }
            GridRow {
                Text("config")
                    .font(.system(size: 11.5))
                    .foregroundStyle(K.muted)
                    .gridColumnAlignment(.trailing)
                HStack(spacing: 6) {
                    Chip(text: sync.label, color: K.execution(sync.tone))
                    if let detail = sync.detail {
                        Text(detail)
                            .font(.system(size: 11))
                            .foregroundStyle(K.muted)
                    }
                    if let ceiling = report?.slotsCeiling {
                        Chip(text: "ceiling \(ceiling)", color: K.blocked)
                    }
                    if let locked = report?.lockedKeys, !locked.isEmpty {
                        Chip(text: "locked: \(locked.joined(separator: ", "))", color: K.blocked)
                    }
                }
            }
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
            if let rexBackend = report?.rexBackend, !rexBackend.isEmpty {
                let reason = report?.rexReason.flatMap { $0.isEmpty ? nil : " (\($0))" } ?? ""
                let rt = worker.runtimes.map { "\($0.backend) · \($0.coverage.label)" }.joined(separator: "; ")
                let line = rt.isEmpty ? "\(rexBackend)\(reason)" : "\(rexBackend)\(reason) · \(rt)"
                factRow("rex", line)
            } else if !worker.runtimes.isEmpty {
                let rt = worker.runtimes.map { "\($0.backend) · \($0.coverage.label)" }.joined(separator: "; ")
                factRow("rex", rt)
            }
            if let caps = worker.capabilities {
                factRow("host", "\(caps.os)/\(caps.arch)")
                if !caps.agents.isEmpty {
                    GridRow {
                        Text("agents")
                            .font(.system(size: 11.5))
                            .foregroundStyle(K.muted)
                            .gridColumnAlignment(.trailing)
                        HStack(spacing: 6) {
                            ForEach(caps.agents, id: \.app) { agent in
                                HStack(spacing: 4) {
                                    Text(agent.displayText)
                                        .font(.system(size: 11.5))
                                        .foregroundStyle(K.text)
                                    Chip(
                                        text: agent.hooks ? "hooks ok" : "hooks missing",
                                        color: agent.hooks ? K.working : K.blocked
                                    )
                                }
                                .padding(.horizontal, 6)
                                .padding(.vertical, 2)
                                .background(K.recessed, in: RoundedRectangle(cornerRadius: 5, style: .continuous))
                            }
                        }
                    }
                }
                if !caps.tools.isEmpty {
                    GridRow {
                        Text("tools")
                            .font(.system(size: 11.5))
                            .foregroundStyle(K.muted)
                            .gridColumnAlignment(.trailing)
                        Text(caps.tools.joined(separator: " · "))
                            .font(.system(size: 11.5, design: .monospaced))
                            .foregroundStyle(K.text2)
                            .textSelection(.enabled)
                    }
                }
                if !caps.workspace.repos.isEmpty {
                    factRow("repos", caps.workspace.repos.joined(separator: ", "), mono: true)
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
        let canConfig = worker.state != .revoked
        let canEditGrant = worker.state != .revoked
        let canRotate = worker.kind != .embedded && worker.state != .revoked

        if !actions.isEmpty || canConfig || canEditGrant || canRotate {
            if store.runBook.resnapshotting {
                Text("Syncing with the hub…").font(.system(size: 11.5)).foregroundStyle(K.muted)
            } else if case let .action(action) = mode {
                WorkerCommandForm(worker: worker, action: action, onBack: { mode = nil }, onDone: { mode = nil })
                    .id("\(worker.worker):\(action.rawValue)")
            } else if mode == .configure {
                WorkerConfigForm(
                    worker: worker,
                    onBack: { mode = nil }
                )
                .id("\(worker.worker):config")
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
                    if canConfig {
                        Button("Configure") { mode = .configure }
                            .controlSize(.small)
                    }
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

// MARK: - Centralized worker configuration editor (`GET`/`PATCH /api/v1/workers/{id}/config`)

private struct WorkerConfigForm: View {
    let worker: WorkerView
    let onBack: () -> Void

    @Environment(Store.self) private var store
    @State private var view: WorkerConfigView?
    @State private var draft: WorkerConfigDraft?
    @State private var loading = true
    @State private var loadError: String?
    @State private var busy = false
    @State private var outcome: WorkerConfigOutcome?
    @State private var commandIds = StableCommandId()

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            if loading && view == nil {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text("Reading configuration for \(worker.label)…")
                        .font(.system(size: 12))
                        .foregroundStyle(K.muted)
                }
            } else if let loadError, view == nil {
                Text(loadError).font(.system(size: 12)).foregroundStyle(K.error)
                HStack(spacing: 8) {
                    Button("Back", action: onBack).controlSize(.small)
                    Button("Retry") { Task { await reload(resetDraft: true) } }.controlSize(.small)
                }
            } else if let view, let draftBinding = draftBinding {
                editorBody(view: view, draft: draftBinding)
            }
        }
        .padding(11)
        .background(K.elev, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 8, style: .continuous).strokeBorder(K.line2))
        .task { await reload(resetDraft: true) }
        .onChange(of: worker.configReport?.appliedRevision) { _, _ in
            guard !busy else { return }
            Task { await reload(resetDraft: false) }
        }
        .onChange(of: worker.config?.revision) { _, _ in
            guard !busy else { return }
            Task { await reload(resetDraft: false) }
        }
    }

    private var draftBinding: Binding<WorkerConfigDraft>? {
        guard draft != nil else { return nil }
        return Binding(
            get: { draft! },
            set: { draft = $0 }
        )
    }

    @ViewBuilder
    private func editorBody(view: WorkerConfigView, draft: Binding<WorkerConfigDraft>) -> some View {
        let sync = view.syncStatus
        let built = draft.wrappedValue.buildPatch(against: view)
        let dirty = !built.patch.isEmpty
        let localCheckouts = (view.report?.local.checkouts ?? [:]).sorted { $0.key < $1.key }

        HStack(spacing: 8) {
            Text("Configuration for \(view.label)")
                .font(.system(size: 12.5, weight: .semibold))
                .foregroundStyle(K.text)
            Chip(text: sync.label, color: K.execution(sync.tone))
            if let detail = sync.detail {
                Text(detail).font(.system(size: 11)).foregroundStyle(K.muted)
            }
            Spacer()
            Text("rev \(view.revision)")
                .font(.system(size: 11, design: .monospaced))
                .foregroundStyle(K.muted)
        }

        Text("Control-plane changes push live without restarting \(view.label). Keys locked in worker.json stay pinned locally.")
            .font(.system(size: 11.5))
            .foregroundStyle(K.muted)

        if let ceiling = view.report?.slotsCeiling {
            Callout(tone: .blocked) {
                Text("This worker enforces a local slots_ceiling = \(ceiling). Effective slots will never exceed \(ceiling).")
                    .font(.system(size: 11.5))
                    .foregroundStyle(K.text)
            }
        }

        if case let .stale(msg, fresh) = outcome {
            Callout(tone: .blocked) {
                Text(fresh != nil ? "\(msg) Loaded rev \(fresh!.revision); review and save again." : msg)
                    .font(.system(size: 11.5))
                    .foregroundStyle(K.text)
            }
        } else if case let .refused(_, msg) = outcome {
            Text(msg).font(.system(size: 12)).foregroundStyle(K.error)
        } else if case let .unknown(msg) = outcome {
            Text(msg).font(.system(size: 12)).foregroundStyle(K.blocked)
        }

        // Scalar settings
        configField(view: view, key: .slots, title: "Slots", hint: "0 = unlimited") {
            HStack(spacing: 8) {
                TextField("0", text: draft.slots)
                    .textFieldStyle(.roundedBorder)
                    .frame(width: 96)
                    .disabled(busy || view.isLocked(.slots))
                if let ceiling = view.report?.slotsCeiling,
                   let desiredSlots = view.desired.slots,
                   desiredSlots == 0 || desiredSlots > ceiling
                {
                    Text("desired \(desiredSlots == 0 ? "unlimited" : String(desiredSlots)), clamped to \(view.effective.slots ?? ceiling)")
                        .font(.system(size: 11))
                        .foregroundStyle(K.muted)
                }
            }
        }

        configField(view: view, key: .minDiskMb, title: "Min free disk (MB)", hint: "default 2048 MB") {
            TextField("2048", text: draft.minDiskMb)
                .textFieldStyle(.roundedBorder)
                .frame(width: 110)
                .disabled(busy || view.isLocked(.minDiskMb))
        }

        configField(view: view, key: .registerDeadlineS, title: "Register deadline (s)", hint: "10–600 s") {
            TextField("60", text: draft.registerDeadlineS)
                .textFieldStyle(.roundedBorder)
                .frame(width: 96)
                .disabled(busy || view.isLocked(.registerDeadlineS))
        }

        let rexHint = view.report?.rexBackend.map { b in
            let r = view.report?.rexReason.flatMap { $0.isEmpty ? nil : " (\($0))" } ?? ""
            return "active: \(b)\(r)"
        }
        configField(view: view, key: .rex, title: "Rex backend", hint: rexHint) {
            Picker("", selection: draft.rex) {
                Text("auto").tag("auto")
                Text("api").tag("api")
                Text("cli").tag("cli")
            }
            .labelsHidden()
            .pickerStyle(.segmented)
            .frame(width: 180)
            .disabled(busy || view.isLocked(.rex))
        }

        configField(view: view, key: .powerKeepAwake, title: "Keep Mac awake while running", hint: "default on") {
            Toggle(draft.wrappedValue.powerKeepAwake ? "Enabled" : "Disabled", isOn: draft.powerKeepAwake)
                .toggleStyle(.checkbox)
                .font(.system(size: 12))
                .disabled(busy || view.isLocked(.powerKeepAwake))
        }

        configField(view: view, key: .powerOnBattery, title: "Keep awake on battery", hint: "default off") {
            Toggle(draft.wrappedValue.powerOnBattery ? "Enabled" : "Disabled", isOn: draft.powerOnBattery)
                .toggleStyle(.checkbox)
                .font(.system(size: 12))
                .disabled(busy || view.isLocked(.powerOnBattery))
        }

        configField(view: view, key: .reportUnmanaged, title: "Report local Rex agent panes", hint: "default on · remote prompts & adoption") {
            Toggle(draft.wrappedValue.reportUnmanaged ? "Enabled" : "Disabled", isOn: draft.reportUnmanaged)
                .toggleStyle(.checkbox)
                .font(.system(size: 12))
                .disabled(busy || view.isLocked(.reportUnmanaged))
        }

        // Local repo checkouts
        configField(view: view, key: .checkouts, title: "Local repo checkouts", hint: "owner/name -> local path") {
            VStack(alignment: .leading, spacing: 6) {
                if !localCheckouts.isEmpty {
                    Text("Worker local: " + localCheckouts.map { "\($0.key)=\($0.value)" }.joined(separator: ", "))
                        .font(.system(size: 11, design: .monospaced))
                        .foregroundStyle(K.muted)
                        .textSelection(.enabled)
                }
                ForEach(draft.checkouts) { $row in
                    HStack(spacing: 6) {
                        TextField("owner/name", text: $row.repo)
                            .textFieldStyle(.roundedBorder)
                            .font(.system(size: 11.5, design: .monospaced))
                            .frame(width: 145)
                            .disabled(busy || view.isLocked(.checkouts))
                        TextField("/Users/jordan/git/owner/name", text: $row.path)
                            .textFieldStyle(.roundedBorder)
                            .font(.system(size: 11.5, design: .monospaced))
                            .disabled(busy || view.isLocked(.checkouts))
                        Button("Remove") {
                            draft.wrappedValue.checkouts.removeAll { $0.id == row.id }
                        }
                        .controlSize(.small)
                        .disabled(busy || view.isLocked(.checkouts))
                    }
                }
                if !view.isLocked(.checkouts) {
                    Button("+ Add checkout override") {
                        draft.wrappedValue.checkouts.append(WorkerCheckoutEntry(repo: "", path: ""))
                    }
                    .controlSize(.small)
                    .disabled(busy)
                }
            }
        }

        // Allowed folders
        configField(view: view, key: .allowedFolders, title: "Allowed folders", hint: "empty = any owner folder") {
            VStack(alignment: .leading, spacing: 6) {
                ForEach(draft.allowedFolders) { $row in
                    HStack(spacing: 6) {
                        TextField("/Users/jordan/git", text: $row.value)
                            .textFieldStyle(.roundedBorder)
                            .font(.system(size: 11.5, design: .monospaced))
                            .disabled(busy || view.isLocked(.allowedFolders))
                        Button("Remove") {
                            draft.wrappedValue.allowedFolders.removeAll { $0.id == row.id }
                        }
                        .controlSize(.small)
                        .disabled(busy || view.isLocked(.allowedFolders))
                    }
                }
                if !view.isLocked(.allowedFolders) {
                    Button("+ Add allowed folder") {
                        draft.wrappedValue.allowedFolders.append(WorkerStringRow(value: ""))
                    }
                    .controlSize(.small)
                    .disabled(busy)
                }
            }
        }

        // Extra PATH dirs
        configField(view: view, key: .pathDirs, title: "Extra PATH dirs", hint: "prepended to worker PATH") {
            VStack(alignment: .leading, spacing: 6) {
                ForEach(draft.pathDirs) { $row in
                    HStack(spacing: 6) {
                        TextField("/opt/homebrew/bin", text: $row.value)
                            .textFieldStyle(.roundedBorder)
                            .font(.system(size: 11.5, design: .monospaced))
                            .disabled(busy || view.isLocked(.pathDirs))
                        Button("Remove") {
                            draft.wrappedValue.pathDirs.removeAll { $0.id == row.id }
                        }
                        .controlSize(.small)
                        .disabled(busy || view.isLocked(.pathDirs))
                    }
                }
                if !view.isLocked(.pathDirs) {
                    Button("+ Add PATH dir") {
                        draft.wrappedValue.pathDirs.append(WorkerStringRow(value: ""))
                    }
                    .controlSize(.small)
                    .disabled(busy)
                } else {
                    Text("Locked locally in worker.json — control-plane edits are ignored.")
                        .font(.system(size: 11))
                        .foregroundStyle(K.muted)
                }
            }
        }

        if let problem = built.problem {
            Text(problem).font(.system(size: 11.5)).foregroundStyle(K.error)
        }

        HStack(spacing: 8) {
            Button("Close", action: onBack)
                .controlSize(.small)
                .disabled(busy)
            if dirty {
                Button("Discard") {
                    self.draft = WorkerConfigDraft.from(view)
                }
                .controlSize(.small)
                .disabled(busy)
            }
            Spacer()
            Button(busy ? "Saving…" : "Save changes") {
                Task { await applyPatch(view: view, patch: built.patch, toastMessage: "Updated configuration for \(view.label).") }
            }
            .buttonStyle(.borderedProminent)
            .tint(K.accent)
            .controlSize(.small)
            .disabled(!dirty || built.problem != nil || busy)
        }
    }

    @ViewBuilder
    private func configField<Content: View>(
        view: WorkerConfigView,
        key: WorkerConfigKey,
        title: String,
        hint: String? = nil,
        @ViewBuilder content: () -> Content
    ) -> some View {
        let src = view.source(for: key)
        VStack(alignment: .leading, spacing: 5) {
            HStack(spacing: 6) {
                Text(title)
                    .font(.system(size: 12, weight: .medium))
                    .foregroundStyle(K.text)
                Chip(text: src.label, color: K.execution(src.tone))
                if let hint, !hint.isEmpty {
                    Text(hint)
                        .font(.system(size: 11))
                        .foregroundStyle(K.muted)
                }
                Spacer(minLength: 4)
                if src == .controlPlane {
                    Button("Reset to local") {
                        Task {
                            await applyPatch(
                                view: view,
                                patch: [key.rawValue: NSNull()],
                                toastMessage: "Reset \(title.lowercased()) on \(view.label) to worker local."
                            )
                        }
                    }
                    .controlSize(.mini)
                    .disabled(busy)
                }
            }
            content()
        }
        .padding(8)
        .background(K.recessed, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 6, style: .continuous).strokeBorder(K.line))
    }

    private func reload(resetDraft: Bool) async {
        if view == nil { loading = true }
        let res = await store.runBook.fetchWorkerConfig(worker.worker)
        loading = false
        switch res {
        case let .success(loaded):
            view = loaded
            loadError = nil
            if resetDraft || draft == nil {
                draft = WorkerConfigDraft.from(loaded)
            }
        case let .failure(err):
            if case let .http(_, msg, _) = err {
                loadError = msg
            } else {
                loadError = "Could not load worker configuration."
            }
        }
    }

    private func applyPatch(view current: WorkerConfigView, patch: [String: Any], toastMessage: String) async {
        guard !busy else { return }
        let encodedKey = (try? HubClient.encodeJSONBody(patch)).flatMap { String(data: $0, encoding: .utf8) } ?? UUID().uuidString
        let cmdId = commandIds.id(for: "\(current.worker)|\(current.revision)|\(encodedKey)")
        busy = true
        outcome = nil
        let res = await store.runBook.patchWorkerConfig(
            worker: current.worker,
            expectedRevision: current.revision,
            patch: patch,
            commandId: cmdId
        )
        busy = false
        switch res {
        case let .done(updated):
            view = updated
            draft = WorkerConfigDraft.from(updated)
            store.toast(toastMessage)
            await store.runBook.refreshWorkers()
        case let .stale(_, fresh):
            if let fresh {
                view = fresh
                draft = WorkerConfigDraft.from(fresh)
            }
            outcome = res
        case .refused, .unknown:
            outcome = res
        }
    }
}

// MARK: - Local Mac Worker Enrollment / Leave card (`Settings › Setup & Hub`)

struct WorkerEnrollmentSection: View {
    var onConnectControlPlane: ((String) -> Void)?

    @Environment(Store.self) private var store
    @State private var status: LocalWorkerStatus?
    @State private var loading = false
    @State private var loadError: String?

    @State private var serverURL = ""
    @State private var inviteCode = ""
    @State private var workerName = ""
    @State private var enrolling = false
    @State private var enrollError: String?
    @State private var enrolledPin: LocalWorkerPin?

    @State private var leavingControl: LocalWorkerLinkStatus?
    @State private var leaveNewKey = false
    @State private var leaving = false
    @State private var leaveError: String?

    var body: some View {
        Section {
            if loading && status == nil {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text("Checking this Mac's worker links…")
                        .font(.system(size: 12))
                        .foregroundStyle(K.muted)
                }
            } else if let loadError, status == nil {
                Text(loadError)
                    .font(.system(size: 12))
                    .foregroundStyle(K.muted)
            }

            if let status {
                HStack(spacing: 8) {
                    Text("Signing key")
                        .font(.system(size: 11.5))
                        .foregroundStyle(K.muted)
                    let alg = status.keyAlgorithm ?? status.key
                    Chip(
                        text: RecordSheet.keyAlgorithmLabel(alg),
                        color: RecordSheet.isLegacyKeyAlgorithm(alg) ? K.blocked : K.working
                    )
                    Text(RecordSheet.shortKeyId(status.key))
                        .font(.system(size: 11, design: .monospaced))
                        .foregroundStyle(K.muted)
                        .textSelection(.enabled)
                }
                if status.links.isEmpty {
                    Text("This Mac is running standalone and is not enrolled with a remote control plane.")
                        .font(.system(size: 12))
                        .foregroundStyle(K.muted)
                } else {
                    ForEach(status.links) { link in
                        VStack(alignment: .leading, spacing: 6) {
                            HStack(spacing: 8) {
                                Text(link.label)
                                    .font(.system(size: 12.5, weight: .semibold))
                                    .foregroundStyle(K.text)
                                Chip(text: link.state.replacingOccurrences(of: "_", with: " "), color: K.execution(link.tone))
                                if let linkAlg = link.keyAlgorithm, !linkAlg.isEmpty {
                                    Chip(
                                        text: "control \(RecordSheet.keyAlgorithmLabel(linkAlg))",
                                        color: RecordSheet.isLegacyKeyAlgorithm(linkAlg) ? K.blocked : K.working
                                    )
                                }
                                if link.draining {
                                    Chip(text: "draining", color: K.progress)
                                }
                                Spacer()
                                if let connect = onConnectControlPlane, !link.endpoint.isEmpty {
                                    Button("Open Studio") { connect(link.endpoint) }
                                        .controlSize(.small)
                                }
                                Button("Leave", role: .destructive) {
                                    leaveError = nil
                                    leaveNewKey = false
                                    leavingControl = link
                                }
                                .controlSize(.small)
                                .disabled(leaving)
                            }
                            Text("\(link.endpoint) · enrollment \(link.enrollment)")
                                .font(.system(size: 11, design: .monospaced))
                                .foregroundStyle(K.muted)
                                .textSelection(.enabled)
                            if let why = link.why, !why.isEmpty {
                                Text(why)
                                    .font(.system(size: 11.5))
                                    .foregroundStyle(K.blocked)
                            }
                        }
                        .padding(8)
                        .background(K.recessed, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                        .overlay(RoundedRectangle(cornerRadius: 6, style: .continuous).strokeBorder(K.line))
                    }
                }
            }

            if let target = leavingControl {
                VStack(alignment: .leading, spacing: 8) {
                    Text("Leave \(target.endpoint)?")
                        .font(.system(size: 12.5, weight: .semibold))
                        .foregroundStyle(K.text)
                    Text("This Mac disconnects from that control plane and clears execution.control if it pointed there.")
                        .font(.system(size: 11.5))
                        .foregroundStyle(K.muted)
                    Toggle("Also rotate this worker's signing key (new key)", isOn: $leaveNewKey)
                        .toggleStyle(.checkbox)
                        .font(.system(size: 12))
                        .disabled(leaving)
                    if let leaveError {
                        Text(leaveError).font(.system(size: 11.5)).foregroundStyle(K.error)
                    }
                    HStack(spacing: 8) {
                        Button("Cancel") { leavingControl = nil }
                            .controlSize(.small)
                            .disabled(leaving)
                        Spacer()
                        Button(leaving ? "Leaving…" : "Leave control plane", role: .destructive) {
                            Task { await performLeave(target) }
                        }
                        .buttonStyle(.borderedProminent)
                        .tint(K.error)
                        .controlSize(.small)
                        .disabled(leaving)
                    }
                }
                .padding(10)
                .background(K.elev, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                .overlay(RoundedRectangle(cornerRadius: 8, style: .continuous).strokeBorder(K.error.opacity(0.35)))
            }

            if let pin = enrolledPin {
                Callout(tone: .working) {
                    VStack(alignment: .leading, spacing: 6) {
                        Text("Enrolled as \(pin.label) with \(pin.endpoint)")
                            .font(.system(size: 12, weight: .semibold))
                            .foregroundStyle(K.text)
                        HStack(spacing: 8) {
                            if let connect = onConnectControlPlane {
                                Button("Connect to Control Plane") { connect(pin.endpoint) }
                                    .buttonStyle(.borderedProminent)
                                    .tint(K.accent)
                                    .controlSize(.small)
                            }
                            Button("Dismiss") { enrolledPin = nil }
                                .controlSize(.small)
                        }
                    }
                }
            }

            VStack(alignment: .leading, spacing: 8) {
                Text("Enroll this Mac with a Control Plane")
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(K.text)
                TextField("Control plane URL (e.g. https://studio.tailnet.ts.net)", text: $serverURL)
                    .textFieldStyle(.roundedBorder)
                    .disabled(enrolling)
                SecureField("One-time invite code (wh_inv_…)", text: $inviteCode)
                    .textFieldStyle(.roundedBorder)
                    .disabled(enrolling)
                HStack(spacing: 8) {
                    TextField("Worker name (optional, defaults to invite label)", text: $workerName)
                        .textFieldStyle(.roundedBorder)
                        .disabled(enrolling)
                    Button(enrolling ? "Enrolling…" : "Enroll") {
                        Task { await performEnroll() }
                    }
                    .buttonStyle(.borderedProminent)
                    .tint(K.accent)
                    .controlSize(.small)
                    .disabled(enrolling || serverURL.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || inviteCode.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
                if let enrollError {
                    Text(enrollError)
                        .font(.system(size: 11.5))
                        .foregroundStyle(K.error)
                }
            }
            .padding(.top, 2)
        } header: {
            HStack {
                Text("Worker Enrollment")
                Spacer()
                Button("Refresh") { Task { await loadStatus() } }
                    .controlSize(.mini)
                    .disabled(loading)
            }
        } footer: {
            Text("Enroll this Mac's local worker with a central Studio control plane using an invite code, or leave cleanly.")
                .font(.system(size: 11.5))
                .foregroundStyle(.secondary)
        }
        .task { await loadStatus() }
    }

    private func loadStatus() async {
        loading = true
        let res = await store.runBook.fetchLocalWorkerStatus()
        loading = false
        switch res {
        case let .success(s):
            status = s
            loadError = nil
        case let .failure(err):
            if case let .http(_, msg, _) = err {
                loadError = msg
            } else {
                loadError = "Local worker status unavailable."
            }
        }
    }

    private func performEnroll() async {
        guard !enrolling else { return }
        enrolling = true
        enrollError = nil
        let res = await store.runBook.enrollThisWorker(
            server: serverURL,
            code: inviteCode,
            name: workerName.isEmpty ? nil : workerName
        )
        enrolling = false
        switch res {
        case let .success(resp):
            enrolledPin = resp.pin
            inviteCode = ""
            store.toast("Enrolled with \(resp.pin.endpoint) as \(resp.pin.label).")
            await loadStatus()
        case let .failure(err):
            if case let .http(_, msg, _) = err {
                enrollError = msg
            } else {
                enrollError = "Enrollment failed."
            }
        }
    }

    private func performLeave(_ target: LocalWorkerLinkStatus) async {
        guard !leaving else { return }
        leaving = true
        leaveError = nil
        let res = await store.runBook.leaveControlPlane(control: target.control, newKey: leaveNewKey)
        leaving = false
        switch res {
        case .success:
            leavingControl = nil
            store.toast("Left \(target.endpoint).")
            await loadStatus()
        case let .failure(err):
            if case let .http(_, msg, _) = err {
                leaveError = msg
            } else {
                leaveError = "Could not leave control plane."
            }
        }
    }
}
