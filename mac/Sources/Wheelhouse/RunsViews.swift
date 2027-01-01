import AppKit
import SwiftUI

// Docket runs panel, run detail view with read-only M3 placement explanation,
// and permitted owner commands.

extension K {
    static func execution(_ tone: ExecutionTone) -> Color {
        switch tone {
        case .working: working
        case .progress: progress
        case .warn: blocked
        case .error: error
        case .done: accent
        case .idle: muted
        }
    }
}

/// A run's status chip, in `wh run ls`'s words and Kumo colors.
struct RunChip: View {
    let run: RunState
    var body: some View {
        if run.status == .waking {
            HStack(spacing: 5) {
                LiveIcon(state: .waking, size: 10)
                Text(run.statusWord)
                    .font(.system(size: 11, weight: .medium))
                    .foregroundStyle(K.progress)
            }
            .padding(.horizontal, 7)
            .padding(.vertical, 2)
            .background(K.warningTint, in: Capsule())
            .overlay(Capsule().strokeBorder(K.progress.opacity(0.35)))
        } else {
            Chip(text: run.statusWord, color: K.execution(run.tone))
        }
    }
}

// MARK: - Docket Runs panel

/// A docket's runs from the change feed: alias, state, where, seen, and queue
/// words for queued runs. Quiet when the docket has no runs.
struct RunsSection: View {
    let d: Docket
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    @State private var showAllEnded = false

    private static let endedShown = 5

    var body: some View {
        let runs = store.runBook.runs(for: d.id)
        let docketEffects = store.runBook.effects(for: d.id)
        let hasMore = store.runBook.docketHasMoreRuns(d.id)
        if !runs.isEmpty {
            let live = runs.filter { $0.status != .ended }
            let ended = runs.filter { $0.status == .ended }
            let shown = showAllEnded ? runs : (live + Array(ended.prefix(Self.endedShown)))
            let hidden = runs.count - shown.count
            let groups = RunState.groupedByRound(shown)

            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 8) {
                    Text("Runs").font(.system(size: 13, weight: .semibold)).foregroundStyle(K.text)
                    Text(summary(live: live.count, total: runs.count))
                        .font(.system(size: 12))
                        .foregroundStyle(K.muted)
                    if store.runBook.resnapshotting {
                        Text("· syncing…").font(.system(size: 11.5)).foregroundStyle(K.muted)
                    }
                    Spacer(minLength: 0)
                }

                VStack(alignment: .leading, spacing: 8) {
                    ForEach(groups) { group in
                        VStack(alignment: .leading, spacing: 4) {
                            if let label = group.label {
                                Text(label).sectionLabel()
                                    .padding(.leading, 2)
                            }
                            VStack(alignment: .leading, spacing: 0) {
                                ForEach(Array(group.runs.enumerated()), id: \.element.id) { idx, run in
                                    if idx > 0 {
                                        Rectangle().fill(K.line).frame(height: 1)
                                    }
                                    let runEffects = docketEffects.filter { $0.run == run.run }
                                    RunRowButton(
                                        run: run,
                                        effects: runEffects,
                                        onOpen: { nav.openRun(run.run) },
                                        onOpenEffect: { nav.openEffect($0) }
                                    )
                                }
                            }
                            .background(K.elev, in: RoundedRectangle(cornerRadius: 9, style: .continuous))
                            .clipShape(RoundedRectangle(cornerRadius: 9, style: .continuous))
                            .overlay(RoundedRectangle(cornerRadius: 9, style: .continuous).strokeBorder(K.line))
                        }
                    }
                }

                if (hidden > 0 || showAllEnded) && ended.count > Self.endedShown {
                    Button(showAllEnded ? "Show the latest only" : "Show \(hidden) more ended run\(hidden == 1 ? "" : "s")") {
                        showAllEnded.toggle()
                    }
                    .buttonStyle(.link)
                    .font(.system(size: 12))
                }

                if hasMore && (showAllEnded || hidden == 0) {
                    Text("The newest 200 runs. wh run ls --docket \(d.id) --all lists every one.")
                        .font(.system(size: 11.5))
                        .foregroundStyle(K.muted)
                }
            }
            .id("runs")
            .onChange(of: d.id) { _, _ in
                showAllEnded = false
            }
        }
    }

    private func summary(live: Int, total: Int) -> String {
        (live > 0 ? "\(live) live · " : "") + "\(total) in all"
    }
}

private struct RunRowButton: View {
    let run: RunState
    let effects: [EffectView]
    let onOpen: () -> Void
    let onOpenEffect: (String) -> Void
    @Environment(Store.self) private var store
    @State private var hover = false
    @State private var waking = false

    var body: some View {
        let current = run.currentAttempt
        let detail = rowDetail(run: run, current: current)
        let showWake = run.canWake || run.status == .waking
        let wakeBusy = waking || run.status == .waking
        VStack(alignment: .leading, spacing: 4) {
            HStack(alignment: .center, spacing: 8) {
                Button(action: onOpen) {
                    VStack(alignment: .leading, spacing: 3) {
                        HStack(spacing: 8) {
                            Text(run.alias)
                                .font(.system(size: 12.5, weight: .medium, design: .monospaced))
                                .foregroundStyle(K.text)
                                .fixedSize()
                            RunChip(run: run)
                            Text(run.role.displayText)
                                .font(.system(size: 11))
                                .foregroundStyle(K.muted)
                                .lineLimit(1)
                            Spacer(minLength: 8)
                            if let whereLabel = current?.workerLabel, !whereLabel.isEmpty {
                                Text(whereLabel)
                                    .font(.system(size: 11.5))
                                    .foregroundStyle(K.text2)
                                    .lineLimit(1)
                                    .truncationMode(.tail)
                            }
                            Text(ago(run.createdAt))
                                .font(.system(size: 11.5).monospacedDigit())
                                .foregroundStyle(K.muted)
                                .fixedSize()
                        }
                        if let detail {
                            Text(detail)
                                .font(.system(size: 11.5))
                                .foregroundStyle(run.tone == .error ? K.error : run.tone == .warn ? K.blocked : K.muted)
                                .lineLimit(2)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)

                if showWake {
                    Button(wakeBusy ? "Waking…" : "Wake") {
                        Task { await wakeNow() }
                    }
                    .buttonStyle(.borderedProminent)
                    .tint(K.accent)
                    .controlSize(.small)
                    .disabled(wakeBusy)
                    .help(wakeBusy ? "Waking \(run.alias)…" : "Wake suspended sandbox \(run.alias)")
                }
            }

            if !run.results.isEmpty || !effects.isEmpty {
                HStack(spacing: 6) {
                    ForEach(run.results) { res in
                        Chip(text: "\(res.name) v\(res.version)", color: K.accent)
                    }
                    ForEach(effects) { eff in
                        Button {
                            onOpenEffect(eff.effect)
                        } label: {
                            HStack(spacing: 4) {
                                Image(systemName: "paperplane")
                                    .font(.system(size: 9.5))
                                Text("\(eff.kind.label): \(eff.state.rawValue)")
                                    .font(.system(size: 10.5, weight: .medium))
                            }
                            .foregroundStyle(K.execution(eff.state.tone))
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(K.execution(eff.state.tone).opacity(0.12), in: Capsule())
                        }
                        .buttonStyle(.plain)
                        .help("Inspect \(eff.kind.label) on \(eff.target)")
                    }
                    Spacer(minLength: 0)
                }
            }
        }
        .padding(.horizontal, 11)
        .padding(.vertical, 8)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(hover ? K.hover : .clear)
        .onHover { hover = $0 }
        .help("\(run.alias): run \(run.run.prefix(8)), revision \(run.revision)")
    }

    private func rowDetail(run: RunState, current: AttemptState?) -> String? {
        let cancelPrefix = (run.desired == .cancel && run.status != .ended) ? "canceling · " : ""
        if let q = run.queueWords {
            return cancelPrefix + q
        }
        if let line = current?.summaryLine, !line.isEmpty {
            return cancelPrefix + line
        }
        return cancelPrefix.isEmpty ? nil : "canceling"
    }

    private func wakeNow() async {
        guard !waking, run.status != .waking else { return }
        waking = true
        let res = await store.runBook.wakeRun(run)
        waking = false
        switch res {
        case let .done(updated):
            store.reload()
            store.toast("Waking \(updated.alias)…")
        case let .stale(msg, _, _, _):
            store.toast(msg, error: true)
        case let .refused(_, msg), let .unknown(msg):
            store.toast(msg, error: true)
        }
    }
}

// MARK: - Run detail sheet & view

struct RunDetailSheet: View {
    let target: RunInspectTarget
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        RunDetailView(runId: target.runId, initialAction: target.initialAction, onClose: { dismiss() })
            .frame(width: 660)
            .frame(minHeight: 420, idealHeight: 560, maxHeight: 720)
            .background(K.main)
    }
}

/// Full run view: `wh run show`'s facts, M3's read-only placement explanation,
/// and the run's permitted owner commands. Re-reads placement when a change
/// for the run arrives on the feed.
struct RunDetailView: View {
    let runId: String
    var initialAction: RunAction? = nil
    var externalAction: Binding<RunAction?>? = nil
    var onOpenDocket: ((String) -> Void)? = nil
    var onClose: (() -> Void)? = nil

    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    @State private var detail: RunDetailResponse?
    @State private var loadError: String?
    @State private var loading = false
    @State private var busyFileKey: String?
    @State private var asking: RunAction?
    @State private var waking = false

    init(
        runId: String,
        initialAction: RunAction? = nil,
        externalAction: Binding<RunAction?>? = nil,
        onOpenDocket: ((String) -> Void)? = nil,
        onClose: (() -> Void)? = nil
    ) {
        self.runId = runId
        self.initialAction = initialAction
        self.externalAction = externalAction
        self.onOpenDocket = onOpenDocket
        self.onClose = onClose
        _asking = State(initialValue: externalAction?.wrappedValue ?? initialAction)
    }

    var body: some View {
        let run = store.runBook.run(runId) ?? detail?.run
        let feedVersion = store.runBook.feedRunVersion(runId)

        VStack(alignment: .leading, spacing: 0) {
            header(run: run)
            Divider()
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    if let run {
                        subtitle(run: run)

                        let promptState = RemotePromptAsk.forRunDetail(run, attention: store.state?.attention ?? [])
                        ForEach(promptState.asks) { ask in
                            PromptCard(ask: ask, onPeek: { nav.peek(run.docket, block: ask.binding) })
                        }
                        ForEach(promptState.notices, id: \.self) { notice in
                            Callout(tone: .blocked) {
                                Text(notice)
                                    .font(.system(size: 12.5))
                                    .foregroundStyle(K.text)
                            }
                        }

                        if run.desired == .cancel && run.status != .ended {
                            Callout(tone: .blocked) {
                                Text("Canceling: it stops once its pane is shown closed.")
                                    .font(.system(size: 12.5))
                                    .foregroundStyle(K.text)
                            }
                        }

                        if let finishAt = run.finishRequestedAt, run.status != .ended {
                            Callout(tone: .blocked) {
                                Text("Finish requested \(agoLong(finishAt)). Waiting for the run to wrap up.")
                                    .font(.system(size: 12.5))
                                    .foregroundStyle(K.text)
                            }
                        }

                        if let q = run.queueWords, detail?.placement == nil {
                            Callout(tone: .blocked) {
                                Text(q)
                                    .font(.system(size: 12.5))
                                    .foregroundStyle(K.text)
                            }
                        }

                        if let explanation = detail?.placement {
                            ExplanationPanel(explanation: explanation)
                        }

                        if !run.results.isEmpty {
                            resultsSection(run.results, runId: run.run)
                        }

                        let producedEffects = store.runBook.effects(for: run.docket).filter { $0.run == run.run }
                        if !producedEffects.isEmpty {
                            effectsProducedSection(producedEffects)
                        }

                        attemptsSection(run: run)

                        if let allocs = detail?.allocations, !allocs.isEmpty {
                            allocationsSection(allocs)
                        }

                        actionsSection(run: run)
                    } else if let loadError {
                        Text(loadError)
                            .font(.system(size: 12.5))
                            .foregroundStyle(K.error)
                    } else {
                        HStack(spacing: 8) {
                            ProgressView().controlSize(.small)
                            Text("Reading the run…").font(.system(size: 12.5)).foregroundStyle(K.muted)
                        }
                    }
                }
                .padding(20)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .task(id: "\(runId):\(feedVersion)") {
            await loadDetail()
        }
        .onChange(of: externalAction?.wrappedValue) { _, next in
            if externalAction != nil {
                asking = next
            }
        }
    }

    @ViewBuilder
    private func header(run: RunState?) -> some View {
        HStack(spacing: 8) {
            Text(run?.alias ?? "Run \(runId.prefix(8))")
                .font(.system(size: 15, weight: .semibold, design: .monospaced))
                .foregroundStyle(K.text)
            if let run {
                RunChip(run: run)
            }
            Spacer(minLength: 8)
            if let docket = run?.docket, let onOpenDocket {
                Button("Open \(docket)") { onOpenDocket(docket) }
                    .controlSize(.small)
            }
            if let onClose {
                Button("Close", action: onClose)
                    .controlSize(.small)
                    .keyboardShortcut(.cancelAction)
            }
        }
        .padding(.horizontal, 20)
        .padding(.vertical, 12)
        .background(K.group)
    }

    private func subtitle(run: RunState) -> some View {
        var parts = ["\(run.role.displayText) on \(run.docket)"]
        if let p = run.priority { parts.append(p.rawValue) }
        if let proj = run.shortProject { parts.append(proj) }
        parts.append("requested \(agoLong(run.createdAt))")
        parts.append("run \(run.run.prefix(8)), rev \(run.revision)")
        return Text(parts.joined(separator: " · "))
            .font(.system(size: 12))
            .foregroundStyle(K.muted)
            .textSelection(.enabled)
    }

    @ViewBuilder
    private func resultsSection(_ results: [ResultView], runId: String) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("Admitted results").sectionLabel()
            VStack(alignment: .leading, spacing: 8) {
                ForEach(results) { res in
                    VStack(alignment: .leading, spacing: 6) {
                        HStack(spacing: 8) {
                            Text(res.name)
                                .font(.system(size: 12.5, weight: .semibold, design: .monospaced))
                                .foregroundStyle(K.text)
                            Chip(text: "v\(res.version)", color: K.accent)
                            Chip(text: res.marker, color: K.working)
                            Spacer(minLength: 4)
                            Text("attempt \(res.attempt.n) · \(ago(res.at))")
                                .font(.system(size: 11).monospacedDigit())
                                .foregroundStyle(K.muted)
                                .help(stamp(res.at))
                        }
                        if !res.files.isEmpty {
                            VStack(alignment: .leading, spacing: 4) {
                                ForEach(res.files) { file in
                                    let fileKey = "\(runId):\(file.id)"
                                    let isBusy = busyFileKey == fileKey
                                    HStack(spacing: 8) {
                                        Button {
                                            Task { await openResultFile(runId: runId, file: file, key: fileKey) }
                                        } label: {
                                            HStack(spacing: 5) {
                                                Image(systemName: "doc.text")
                                                    .font(.system(size: 11))
                                                    .foregroundStyle(K.accent)
                                                Text(file.path)
                                                    .font(.system(size: 11.5, design: .monospaced))
                                                    .foregroundStyle(K.link)
                                                    .lineLimit(1)
                                                    .truncationMode(.middle)
                                            }
                                        }
                                        .buttonStyle(.plain)
                                        .disabled(isBusy)
                                        .help("Open \(file.path)")
                                        Spacer(minLength: 6)
                                        Text(file.formattedBytes)
                                            .font(.system(size: 11).monospacedDigit())
                                            .foregroundStyle(K.muted)
                                        Text(String(file.digest.prefix(15)))
                                            .font(.system(size: 10.5, design: .monospaced))
                                            .foregroundStyle(.tertiary)
                                            .help(file.digest)
                                        if isBusy {
                                            ProgressView().controlSize(.mini)
                                        } else {
                                            Button("Open") {
                                                Task { await openResultFile(runId: runId, file: file, key: fileKey) }
                                            }
                                            .controlSize(.mini)
                                            Button("Save…") {
                                                Task { await saveResultFile(runId: runId, file: file, key: fileKey) }
                                            }
                                            .controlSize(.mini)
                                        }
                                    }
                                }
                            }
                            .padding(.top, 2)
                        }
                    }
                    .padding(10)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(K.elev, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                    .overlay(RoundedRectangle(cornerRadius: 8, style: .continuous).strokeBorder(K.line))
                }
            }
        }
    }

    private static func resultFilePath(runId: String, digest: String, download: Bool) -> String {
        let allowed = CharacterSet.alphanumerics.union(CharacterSet(charactersIn: "-_."))
        let encRun = runId.addingPercentEncoding(withAllowedCharacters: allowed) ?? runId
        let encDigest = digest.addingPercentEncoding(withAllowedCharacters: allowed) ?? digest
        return "/api/v1/runs/\(encRun)/results/\(encDigest)" + (download ? "?download=1" : "")
    }

    private static func safeFileName(for path: String) -> String {
        let base = (path as NSString).lastPathComponent.trimmingCharacters(in: .whitespacesAndNewlines)
        if base.isEmpty || base == "." || base == ".." { return "result.txt" }
        return base.replacingOccurrences(of: "/", with: "_")
    }

    private func openResultFile(runId: String, file: FileRef, key: String) async {
        guard busyFileKey == nil else { return }
        busyFileKey = key
        defer { busyFileKey = nil }
        do {
            let bytes = try await store.hub.data(Self.resultFilePath(runId: runId, digest: file.digest, download: false))
            let dir = FileManager.default.temporaryDirectory
                .appendingPathComponent("wheelhouse-results", isDirectory: true)
                .appendingPathComponent(String(file.digest.filter(\.isHexDigit).prefix(16)), isDirectory: true)
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            let dest = dir.appendingPathComponent(Self.safeFileName(for: file.path))
            try bytes.write(to: dest, options: .atomic)
            NSWorkspace.shared.open(dest)
        } catch {
            store.toast("Could not open \(file.path): \(Store.words(error))", error: true)
        }
    }

    private func saveResultFile(runId: String, file: FileRef, key: String) async {
        guard busyFileKey == nil else { return }
        let name = Self.safeFileName(for: file.path)
        let panel = NSSavePanel()
        panel.nameFieldStringValue = name
        panel.canCreateDirectories = true
        guard panel.runModal() == .OK, let dest = panel.url else { return }
        busyFileKey = key
        defer { busyFileKey = nil }
        do {
            let bytes = try await store.hub.data(Self.resultFilePath(runId: runId, digest: file.digest, download: true))
            try bytes.write(to: dest, options: .atomic)
            store.toast("Saved \(name)")
        } catch {
            store.toast("Could not save \(name): \(Store.words(error))", error: true)
        }
    }

    @ViewBuilder
    private func effectsProducedSection(_ effects: [EffectView]) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("Effects produced").sectionLabel()
            VStack(alignment: .leading, spacing: 6) {
                ForEach(effects) { eff in
                    Button {
                        nav.openEffect(eff.effect)
                    } label: {
                        HStack(spacing: 8) {
                            Image(systemName: "paperplane")
                                .font(.system(size: 11))
                                .foregroundStyle(K.execution(eff.state.tone))
                            Text(eff.kind.label)
                                .font(.system(size: 12, weight: .medium))
                                .foregroundStyle(K.text)
                            Chip(text: eff.state.rawValue, color: K.execution(eff.state.tone))
                            Text(eff.target)
                                .font(.system(size: 11.5, design: .monospaced))
                                .foregroundStyle(K.text2)
                                .lineLimit(1)
                                .truncationMode(.middle)
                            Spacer(minLength: 4)
                            Image(systemName: "chevron.right")
                                .font(.system(size: 10))
                                .foregroundStyle(.tertiary)
                        }
                        .padding(.horizontal, 10)
                        .padding(.vertical, 7)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(K.elev, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                        .overlay(RoundedRectangle(cornerRadius: 8, style: .continuous).strokeBorder(K.line))
                    }
                    .buttonStyle(.plain)
                }
            }
        }
    }

    @ViewBuilder
    private func attemptsSection(run: RunState) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("Attempts").sectionLabel()
            if run.attempts.isEmpty {
                Text("No attempt yet.")
                    .font(.system(size: 12))
                    .foregroundStyle(K.muted)
            } else {
                VStack(alignment: .leading, spacing: 8) {
                    ForEach(run.attempts) { attempt in
                        AttemptDetailCard(
                            attempt: attempt,
                            isCurrent: attempt.attempt.n == run.current && run.status != .ended,
                            onPeek: { binding in
                                onClose?()
                                nav.peek(run.docket, block: binding)
                            }
                        )
                    }
                }
            }
        }
    }

    @ViewBuilder
    private func allocationsSection(_ allocations: [RunAllocation]) -> some View {
        let active = allocations.filter { $0.state != "released" }
        if !active.isEmpty {
            VStack(alignment: .leading, spacing: 6) {
                Text("Allocations").sectionLabel()
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(Array(active.enumerated()), id: \.offset) { _, alloc in
                        HStack(spacing: 8) {
                            Text("attempt \(alloc.attempt.n)")
                                .font(.system(size: 11.5, design: .monospaced))
                                .foregroundStyle(K.muted)
                            Text(alloc.class)
                                .font(.system(size: 11.5, design: .monospaced))
                                .foregroundStyle(K.text2)
                                .lineLimit(1)
                                .truncationMode(.middle)
                            Spacer(minLength: 4)
                            Chip(text: alloc.state, color: alloc.state == "held" ? K.blocked : K.muted)
                        }
                    }
                }
                .padding(10)
                .background(K.elev, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                .overlay(RoundedRectangle(cornerRadius: 8, style: .continuous).strokeBorder(K.line))
            }
        }
    }

    @ViewBuilder
    private func actionsSection(run: RunState) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("Actions").sectionLabel()
            if store.runBook.resnapshotting {
                Text("Syncing with the hub before actions are available…")
                    .font(.system(size: 12))
                    .foregroundStyle(K.muted)
            } else if let action = asking {
                RunCommandForm(run: run, action: action, onDone: {
                    asking = nil
                    externalAction?.wrappedValue = nil
                })
                    .id("\(run.run):\(action.rawValue)")
            } else if run.permitted == nil {
                Text("Reading what it permits…")
                    .font(.system(size: 12))
                    .foregroundStyle(K.muted)
            } else {
                let actions = run.permittedActions
                let showWakingPill = run.status == .waking && !actions.contains(where: { $0.action == .wake })
                if actions.isEmpty && !showWakingPill {
                    Text("Nothing to do on it now.")
                        .font(.system(size: 12))
                        .foregroundStyle(K.muted)
                } else {
                    HStack(spacing: 8) {
                        if showWakingPill {
                            Button("Waking…") {}
                                .controlSize(.small)
                                .disabled(true)
                        }
                        ForEach(actions) { act in
                            if act.action == .wake {
                                Button(waking || run.status == .waking ? "Waking…" : act.label) {
                                    Task { await wakeDetailRun(run) }
                                }
                                .buttonStyle(.borderedProminent)
                                .tint(K.accent)
                                .controlSize(.small)
                                .disabled(waking || run.status == .waking)
                            } else if act.action == .retry {
                                Button(act.label) { asking = act.action }
                                    .buttonStyle(.borderedProminent)
                                    .tint(K.accent)
                                    .controlSize(.small)
                            } else if act.destructive {
                                Button(role: .destructive) { asking = act.action } label: {
                                    Text(act.label).foregroundStyle(K.error)
                                }
                                .controlSize(.small)
                            } else {
                                Button(act.label) { asking = act.action }
                                    .controlSize(.small)
                            }
                        }
                    }
                }
            }
        }
    }

    private func loadDetail() async {
        guard !loading else { return }
        loading = true
        defer { loading = false }
        do {
            detail = try await store.runBook.fetchRunDetail(runId)
            loadError = nil
        } catch {
            if store.runBook.run(runId) == nil {
                loadError = Store.words(error)
            }
        }
    }

    private func wakeDetailRun(_ run: RunState) async {
        guard !waking, run.status != .waking else { return }
        waking = true
        let res = await store.runBook.wakeRun(run)
        waking = false
        switch res {
        case let .done(updated):
            store.reload()
            store.toast("Waking \(updated.alias)…")
        case let .stale(msg, _, _, _):
            store.toast(msg, error: true)
        case let .refused(_, msg), let .unknown(msg):
            store.toast(msg, error: true)
        }
    }
}

// MARK: - Placement explanation (read-only, M3)

struct ExplanationPanel: View {
    let explanation: Explanation
    @State private var showCandidates: Bool

    init(explanation: Explanation) {
        self.explanation = explanation
        let waiting = [.held, .eligibility, .capacity, .permits, .queue, .provider].contains(explanation.stage)
        _showCandidates = State(initialValue: waiting)
    }

    private var stageColor: Color {
        switch explanation.stage {
        case .placed: K.working
        case .ended: K.muted
        case .held, .eligibility, .capacity, .permits: K.blocked
        case .queue, .provider, .preparation, .startup: K.progress
        case .other: K.muted
        }
    }

    var body: some View {
        Panel(alert: [.held, .eligibility, .capacity, .permits].contains(explanation.stage)) {
            HStack(spacing: 8) {
                Text("Placement").sectionLabel()
                Chip(text: explanation.stage.label, color: stageColor)
                Spacer(minLength: 4)
                if let code = explanation.code {
                    Text(code.replacingOccurrences(of: "_", with: " "))
                        .font(.system(size: 11, design: .monospaced))
                        .foregroundStyle(K.muted)
                }
            }

            Text(explanation.text)
                .font(.system(size: 12.5))
                .foregroundStyle(K.text)
                .fixedSize(horizontal: false, vertical: true)
                .textSelection(.enabled)

            if let q = explanation.queue {
                HStack(spacing: 12) {
                    let prio = q.priority == q.effective
                        ? q.priority.rawValue
                        : "\(q.priority.rawValue) -> \(q.effective.rawValue)"
                    Label(prio, systemImage: "flag")
                    Label("waited \(q.waitedText)", systemImage: "clock")
                    if q.aheadInFlow > 0 {
                        Text("\(q.aheadInFlow) ahead in flow")
                    }
                    if q.flows > 1 {
                        Text("\(q.flows) flows")
                    }
                }
                .font(.system(size: 11.5))
                .foregroundStyle(K.muted)
            }

            if !explanation.permits.isEmpty {
                HStack(spacing: 6) {
                    Text("Permits").font(.system(size: 11.5, weight: .medium)).foregroundStyle(K.muted)
                    ForEach(explanation.permits) { p in
                        Chip(
                            text: "\(p.account) \(p.charged)/\(p.max)",
                            color: p.atLimit ? K.blocked : K.muted
                        )
                    }
                }
            }

            if !explanation.candidates.isEmpty {
                DisclosureGroup("Candidates (\(explanation.candidates.count))", isExpanded: $showCandidates) {
                    VStack(alignment: .leading, spacing: 6) {
                        ForEach(explanation.candidates) { c in
                            CandidateRow(candidate: c)
                        }
                    }
                    .padding(.top, 6)
                }
                .font(.system(size: 12, weight: .medium))
                .foregroundStyle(K.text2)
            }
        }
    }
}

private struct CandidateRow: View {
    let candidate: CandidateView

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Image(systemName: candidate.chosen ? "checkmark.circle.fill" : candidate.eligible ? "circle" : "xmark.circle")
                .font(.system(size: 11))
                .foregroundStyle(candidate.chosen ? K.working : candidate.eligible ? K.text2 : K.muted)
            Text(candidate.label)
                .font(.system(size: 12, weight: .medium))
                .foregroundStyle(K.text)
            if candidate.chosen {
                Chip(text: "chosen", color: K.working)
            }
            if !candidate.eligible && !candidate.reasons.isEmpty {
                Text(candidate.reasonsText)
                    .font(.system(size: 11.5))
                    .foregroundStyle(K.muted)
                    .lineLimit(2)
            } else if candidate.eligible && candidate.score > 0 {
                Text("score \(candidate.score)")
                    .font(.system(size: 11, design: .monospaced))
                    .foregroundStyle(K.muted)
            }
            Spacer(minLength: 4)
            Text(candidate.slots?.displayText ?? "unlimited")
                .font(.system(size: 11, design: .monospaced))
                .foregroundStyle(K.muted)
        }
        .padding(.vertical, 3)
        .padding(.horizontal, 8)
        .background(K.recessed, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
    }
}

// MARK: - Attempt card (`wh run show`)

private struct AttemptDetailCard: View {
    let attempt: AttemptState
    let isCurrent: Bool
    var onPeek: ((String) -> Void)? = nil

    private var phaseColor: Color {
        switch attempt.phase {
        case .running, .waiting, .finishing: K.working
        case .quarantined: K.error
        case .unknown, .stopping: K.blocked
        case .ended, .suspended: K.muted
        default: K.progress
        }
    }

    private var liveBindingId: String? {
        guard let b = attempt.binding,
              b.state == .live,
              attempt.phase == .running || attempt.phase == .waiting
        else { return nil }
        return b.binding
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Text(attempt.alias)
                    .font(.system(size: 12.5, weight: .medium, design: .monospaced))
                    .foregroundStyle(K.text)
                Chip(text: attempt.phase.rawValue.replacingOccurrences(of: "_", with: " "), color: phaseColor)
                if !attempt.workerLabel.isEmpty {
                    Text("on \(attempt.workerLabel)")
                        .font(.system(size: 12))
                        .foregroundStyle(K.text2)
                }
                if isCurrent {
                    Chip(text: "current", color: K.accent)
                }
                Spacer(minLength: 0)
                if let binding = liveBindingId, let onPeek {
                    Button("View pane") { onPeek(binding) }
                        .controlSize(.small)
                }
            }

            Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 12, verticalSpacing: 4) {
                if let b = attempt.binding {
                    factRow("pane", b.block + (b.label.isEmpty ? "" : " (\(b.label))"), mono: true)
                }
                if let why = attempt.whyWords {
                    factRow("why", why)
                }
                if let seen = attempt.seenWords {
                    factRow("seen", seen)
                }
                if let placed = attempt.placement?.text, !placed.isEmpty {
                    factRow("placed", placed)
                }
                if let end = attempt.endWords {
                    let at = attempt.end.map { " · \(stamp($0.at))" } ?? ""
                    factRow("ended", end + at)
                }
            }
        }
        .padding(11)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(K.elev, in: RoundedRectangle(cornerRadius: 9, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 9, style: .continuous).strokeBorder(isCurrent ? K.accent.opacity(0.35) : K.line))
    }

    @ViewBuilder
    private func factRow(_ label: String, _ value: String, mono: Bool = false) -> some View {
        GridRow {
            Text(label)
                .font(.system(size: 11.5))
                .foregroundStyle(K.muted)
                .gridColumnAlignment(.trailing)
            Text(value)
                .font(mono ? .system(size: 11.5, design: .monospaced) : .system(size: 12))
                .foregroundStyle(K.text2)
                .textSelection(.enabled)
        }
    }
}

// MARK: - Run command confirmation form

private struct RunCommandForm: View {
    let run: RunState
    let action: RunAction
    let onDone: () -> Void

    @Environment(Store.self) private var store
    @State private var draft: RunCommandDraft
    @State private var expectedAttempt: Int?
    @State private var busy = false
    @State private var rereading = false
    @State private var outcome: RunCommandOutcome?
    @State private var commandIds = StableCommandId()

    init(run: RunState, action: RunAction, onDone: @escaping () -> Void) {
        self.run = run
        self.action = action
        self.onDone = onDone
        _draft = State(initialValue: RunCommandDraft.initial(for: run, action: action))
        _expectedAttempt = State(initialValue: run.current)
    }

    var body: some View {
        let view = run.actionView(action)
        let permitted = run.permitted?.contains(action) == true
        let ready = draft.isReady && permitted && !busy

        VStack(alignment: .leading, spacing: 10) {
            if case let .stale(msg, fresh, _, rereadErr) = outcome {
                Callout(tone: .blocked) {
                    VStack(alignment: .leading, spacing: 6) {
                        Text(fresh != nil ? msg : "\(msg) Reading it again failed: \(rereadErr ?? "unknown error").")
                            .font(.system(size: 12))
                            .foregroundStyle(K.text)
                        if fresh == nil {
                            Button(rereading ? "Reading…" : "Read it again") {
                                Task { await rereadRun() }
                            }
                            .controlSize(.small)
                            .disabled(rereading)
                        }
                    }
                }
            } else if case let .refused(_, msg) = outcome {
                Text(msg).font(.system(size: 12)).foregroundStyle(K.error)
            } else if case let .unknown(msg) = outcome {
                Text(msg).font(.system(size: 12)).foregroundStyle(K.blocked)
            }

            VStack(alignment: .leading, spacing: 3) {
                Text(view.ask).font(.system(size: 13, weight: .semibold)).foregroundStyle(K.text)
                Text(view.detail).font(.system(size: 12)).foregroundStyle(K.muted)
            }

            if action == .cancel {
                Toggle("Keep the pane open", isOn: $draft.keepPane)
                    .toggleStyle(.checkbox)
                    .font(.system(size: 12.5))
                VStack(alignment: .leading, spacing: 4) {
                    Text("Reason (optional)").font(.system(size: 11.5)).foregroundStyle(K.muted)
                    TextField("Why it stops", text: $draft.reason)
                        .textFieldStyle(.roundedBorder)
                        .onSubmit { if ready { Task { await submit() } } }
                }
            }

            if action == .resolve {
                VStack(alignment: .leading, spacing: 6) {
                    Text("Resolve as").font(.system(size: 11.5)).foregroundStyle(K.muted)
                    HStack(spacing: 8) {
                        ForEach(ResolveOutcome.allCases) { opt in
                            let selected = draft.resolveAs == opt
                            Button(opt.label) { draft.resolveAs = opt }
                                .buttonStyle(.bordered)
                                .tint(selected ? K.accent : nil)
                                .controlSize(.small)
                        }
                    }
                }
            }

            if action == .resolve || action == .markLost {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Reason (kept with it)").font(.system(size: 11.5)).foregroundStyle(K.muted)
                    TextField(
                        action == .markLost ? "Why it's gone" : "How you know its pane stopped",
                        text: $draft.reason
                    )
                    .textFieldStyle(.roundedBorder)
                    .onSubmit { if ready { Task { await submit() } } }
                }
            }

            if !permitted && !busy && run.permitted != nil {
                Text("The run changed: it doesn't take this now.")
                    .font(.system(size: 11.5))
                    .foregroundStyle(K.muted)
            }
            if action == .resolve && draft.resolveAs == nil && permitted {
                Text("Say whether it ended lost or canceled.")
                    .font(.system(size: 11.5))
                    .foregroundStyle(K.muted)
            }

            HStack(spacing: 8) {
                Button("Back", action: onDone)
                    .controlSize(.small)
                    .disabled(busy)
                Spacer()
                if view.destructive {
                    Button(busy ? "Sending…" : view.label, role: .destructive) {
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
        .padding(12)
        .background(K.elev, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(view.destructive ? K.error.opacity(0.35) : K.line))
        .onChange(of: run.revision) { _, _ in
            if action == .retry {
                draft.supersede = run.uncertainNow
            }
        }
    }

    private func submit() async {
        guard !busy else { return }
        busy = true
        let cmdId = commandIds.id(runRevision: run.revision, attempt: expectedAttempt, draft: draft)
        let res = await store.runBook.sendRunCommand(run: run, draft: draft, commandId: cmdId, expectedAttempt: expectedAttempt)
        busy = false
        switch res {
        case let .done(updated):
            store.reload()
            store.toast("\(updated.alias) \(updated.statusWord)")
            onDone()
        case let .stale(_, fresh, _, _):
            if let fresh {
                expectedAttempt = fresh.current
            }
            outcome = res
        case .refused, .unknown:
            outcome = res
        }
    }

    private func rereadRun() async {
        rereading = true
        defer { rereading = false }
        do {
            let fresh = try await store.runBook.fetchRunDetail(run.run)
            expectedAttempt = fresh.run.current
            outcome = nil
        } catch {
            if case let .stale(msg, _, _, _) = outcome {
                outcome = .stale(message: msg, run: nil, again: false, rereadError: Store.words(error))
            }
        }
    }
}
