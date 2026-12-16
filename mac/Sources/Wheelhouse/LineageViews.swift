import SwiftUI

// Lineages & Checkpoints views for Mac: per-docket lineage card, previewed move
// modal with excluded paths and explicit lost-attempt acceptance, and restore
// from branch modal (docs/fleet-v2.md §26.5, §28.4).

/// Writable lineage cards for one docket. Quiet when the docket has no lineage.
struct LineagesSection: View {
    let d: Docket
    @Environment(Store.self) private var store
    @State private var moving: LineageView?
    @State private var restoring: LineageView?

    var body: some View {
        let lineages = store.runBook.lineages(for: d.id)
        let runs = store.runBook.runs(for: d.id)

        Group {
            if !lineages.isEmpty {
                VStack(alignment: .leading, spacing: 8) {
                    HStack(spacing: 8) {
                        Text("Workspace lineage").font(.system(size: 13, weight: .semibold)).foregroundStyle(K.text)
                        Text("\(lineages.count)")
                            .font(.system(size: 12))
                            .foregroundStyle(K.muted)
                        Spacer(minLength: 0)
                    }

                    VStack(alignment: .leading, spacing: 8) {
                        ForEach(lineages) { lineage in
                            LineageCard(
                                lineage: lineage,
                                runs: runs,
                                onMove: { moving = lineage },
                                onRestore: { restoring = lineage }
                            )
                        }
                    }
                }
                .id("lineages")
            }
        }
        .task(id: "\(d.id):\(store.runBook.snapshotGeneration)") {
            if store.runBook.lineages(for: d.id).isEmpty, d.proto == "build" {
                _ = await store.runBook.fetchLineage("build:\(d.id)")
            }
        }
        .sheet(item: $moving) { lineage in
            LineageMoveSheet(
                lineage: store.runBook.lineages[lineage.lineage] ?? lineage,
                runs: store.runBook.runs(for: d.id),
                onSwitchToRestore: { current in
                    moving = nil
                    DispatchQueue.main.asyncAfter(deadline: .now() + 0.15) {
                        restoring = current
                    }
                }
            )
        }
        .sheet(item: $restoring) { lineage in
            LineageRestoreSheet(
                lineage: store.runBook.lineages[lineage.lineage] ?? lineage,
                runs: store.runBook.runs(for: d.id)
            )
        }
        .onReceive(NotificationCenter.default.publisher(for: .snapshotLineageMove)) { n in
            if let name = n.object as? String,
               let target = store.runBook.lineages(for: d.id).first(where: { $0.lineage == name }) ?? store.runBook.lineages(for: d.id).first
            {
                moving = target
            }
        }
    }
}

private struct LineageCard: View {
    let lineage: LineageView
    let runs: [RunState]
    let onMove: () -> Void
    let onRestore: () -> Void

    private var guidance: (tone: LiveState, text: String)? {
        switch lineage.state {
        case .parked:
            let why = lineage.reason.map { $0.replacingOccurrences(of: "_", with: " ") } ?? "home worker unavailable"
            return (.blocked, "Parked (\(why)). Move the lineage to continue on an available worker, or restore from a pushed branch.")
        case .moving:
            return (.blocked, "Moving to generation \(lineage.generation + 1). The next builder run starts on the new worker once prepared.")
        default:
            return nil
        }
    }

    var body: some View {
        Panel(alert: lineage.state == .parked) {
            HStack(spacing: 8) {
                Text(lineage.lineage)
                    .font(.system(size: 12.5, weight: .semibold, design: .monospaced))
                    .foregroundStyle(K.text)
                Chip(text: lineage.state.rawValue, color: K.execution(lineage.state.tone))
                Text("gen \(lineage.generation)")
                    .font(.system(size: 11.5, design: .monospaced))
                    .foregroundStyle(K.muted)
                Spacer(minLength: 4)
                Text("rev \(lineage.revision)")
                    .font(.system(size: 11, design: .monospaced))
                    .foregroundStyle(.tertiary)
            }

            if let guidance {
                Callout(tone: guidance.tone) {
                    Text(guidance.text)
                        .font(.system(size: 12))
                        .foregroundStyle(K.text)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }

            Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 12, verticalSpacing: 4) {
                factRow("repo", lineage.repo, mono: true)
                if let home = lineage.label ?? lineage.worker {
                    factRow("home", home)
                }
                if let writer = lineage.lastWriter {
                    let info = LostAttemptInfo.describe(writer, lineage: lineage, runs: runs)
                    factRow("last writer", info.summary)
                }
                if let cp = lineage.checkpoint {
                    let nonIgnored = cp.excluded.filter(\.isNonIgnored).count
                    let exclSummary = cp.excluded.isEmpty
                        ? "none excluded"
                        : "\(cp.excluded.count) excluded" + (nonIgnored > 0 ? " (\(nonIgnored) non-ignored)" : "")
                    factRow("checkpoint", "\(cp.tip.prefix(12)) · \(exclSummary) · \(ago(cp.at))", mono: true)
                } else {
                    factRow("checkpoint", "None saved yet")
                }
            }

            if lineage.canMove || lineage.canRestoreFromBranch {
                HStack(spacing: 8) {
                    if lineage.canMove {
                        Button("Move lineage…", action: onMove)
                            .buttonStyle(.borderedProminent)
                            .tint(K.accent)
                            .controlSize(.small)
                    }
                    if lineage.canRestoreFromBranch {
                        Button("Restore from branch…", action: onRestore)
                            .controlSize(.small)
                    }
                    Spacer(minLength: 0)
                }
                .padding(.top, 2)
            }
        }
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

// MARK: - Move Lineage modal (`preview_move` -> `move`)

struct LineageMoveSheet: View {
    let lineage: LineageView
    let runs: [RunState]
    var onSwitchToRestore: ((LineageView) -> Void)? = nil

    @Environment(Store.self) private var store
    @Environment(\.dismiss) private var dismiss

    @State private var moveState = LineageMoveState()
    @State private var previewError: (code: String, message: String)?
    @State private var loadingPreview = false
    @State private var submitting = false
    @State private var submitError: String?
    @State private var commandIds = StableCommandId()

    private var activeLineage: LineageView {
        store.runBook.lineages[lineage.lineage] ?? lineage
    }

    var body: some View {
        let current = activeLineage
        let lostInfo = moveState.preview?.lostAttempt.map { LostAttemptInfo.describe($0, lineage: current, runs: runs) }
        let needsLossAck = moveState.needsLossAck
        let canSubmit = moveState.canSubmit(currentRevision: current.revision, loadingPreview: loadingPreview, submitting: submitting)

        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 8) {
                Text("Move lineage \(current.lineage)")
                    .font(.system(size: 15, weight: .semibold))
                Chip(text: current.state.rawValue, color: K.execution(current.state.tone))
                Spacer()
                Button("Close") { dismiss() }
                    .controlSize(.small)
                    .keyboardShortcut(.cancelAction)
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 12)
            .background(K.group)
            Divider()

            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    Text("Preview what moves to the next worker before committing. The next builder run is placed automatically by the scheduler.")
                        .font(.system(size: 12))
                        .foregroundStyle(K.muted)
                        .fixedSize(horizontal: false, vertical: true)

                    if let notice = moveState.notice {
                        Callout(tone: .blocked) {
                            Text(notice)
                                .font(.system(size: 12))
                                .foregroundStyle(K.text)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }

                    if loadingPreview {
                        HStack(spacing: 8) {
                            ProgressView().controlSize(.small)
                            Text("Computing move preview…")
                                .font(.system(size: 12.5))
                                .foregroundStyle(K.muted)
                        }
                    } else if let err = previewError {
                        Callout(tone: .error) {
                            VStack(alignment: .leading, spacing: 6) {
                                Text("Preview failed: \(err.message)")
                                    .font(.system(size: 12.5))
                                    .foregroundStyle(K.text)
                                    .fixedSize(horizontal: false, vertical: true)
                                HStack(spacing: 8) {
                                    Button("Try preview again") {
                                        Task { await loadPreview(keepNotice: false) }
                                    }
                                    .controlSize(.small)
                                    if LineageMoveState.offersRestoreFromBranch(for: current, previewErrorCode: err.code, previewErrorMessage: err.message), let onSwitchToRestore {
                                        Button("Restore from branch…") {
                                            onSwitchToRestore(current)
                                        }
                                        .buttonStyle(.borderedProminent)
                                        .tint(K.accent)
                                        .controlSize(.small)
                                    }
                                }
                            }
                        }
                    } else if let preview = moveState.preview {
                        Panel {
                            Text("Checkpoint preview").sectionLabel()
                            Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 12, verticalSpacing: 4) {
                                GridRow {
                                    Text("tip").font(.system(size: 11.5)).foregroundStyle(K.muted).gridColumnAlignment(.trailing)
                                    Text(preview.tip).font(.system(size: 11.5, design: .monospaced)).foregroundStyle(K.text).textSelection(.enabled)
                                }
                                GridRow {
                                    Text("digest").font(.system(size: 11.5)).foregroundStyle(K.muted).gridColumnAlignment(.trailing)
                                    Text(preview.checkpoint).font(.system(size: 11.5, design: .monospaced)).foregroundStyle(K.text2).textSelection(.enabled)
                                }
                            }

                            VStack(alignment: .leading, spacing: 6) {
                                let nonIgnoredCount = preview.excluded.filter(\.isNonIgnored).count
                                HStack(spacing: 6) {
                                    Text("Excluded files (\(preview.excluded.count))")
                                        .font(.system(size: 12, weight: .semibold))
                                        .foregroundStyle(K.text)
                                    if nonIgnoredCount > 0 {
                                        Chip(text: "\(nonIgnoredCount) non-ignored", color: K.blocked)
                                    }
                                }
                                if preview.excluded.isEmpty {
                                    Text("No files are excluded from this checkpoint.")
                                        .font(.system(size: 12))
                                        .foregroundStyle(K.muted)
                                } else {
                                    VStack(alignment: .leading, spacing: 4) {
                                        ForEach(preview.excluded) { item in
                                            HStack(spacing: 8) {
                                                Text(item.path)
                                                    .font(.system(size: 11.5, design: .monospaced))
                                                    .foregroundStyle(item.isNonIgnored ? K.blocked : K.text2)
                                                    .lineLimit(1)
                                                    .truncationMode(.middle)
                                                Spacer(minLength: 4)
                                                Chip(text: item.whyLabel, color: item.isNonIgnored ? K.blocked : K.muted)
                                            }
                                            .padding(.horizontal, 8)
                                            .padding(.vertical, 4)
                                            .background(K.recessed, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                                        }
                                    }
                                }
                            }
                        }

                        if let lostInfo {
                            Callout(tone: .error) {
                                VStack(alignment: .leading, spacing: 8) {
                                    Text("Work after this checkpoint will be lost")
                                        .font(.system(size: 13, weight: .semibold))
                                        .foregroundStyle(K.text)
                                    Text("\(lostInfo.summary) wrote changes that are not in the checkpoint. Moving discards those uncheckpointed changes.")
                                        .font(.system(size: 12))
                                        .foregroundStyle(K.text2)
                                        .fixedSize(horizontal: false, vertical: true)
                                    Toggle(isOn: $moveState.acceptLossChecked) {
                                        Text("Accept loss of \(lostInfo.alias) (\(lostInfo.owner))")
                                            .font(.system(size: 12, weight: .medium))
                                            .foregroundStyle(K.text)
                                    }
                                    .toggleStyle(.checkbox)
                                }
                            }
                        }

                        VStack(alignment: .leading, spacing: 4) {
                            Text("Reason (required)")
                                .font(.system(size: 11.5))
                                .foregroundStyle(K.muted)
                            TextField("Why this lineage is moving", text: $moveState.reason)
                                .textFieldStyle(.roundedBorder)
                        }
                    }

                    if let submitError {
                        Text(submitError)
                            .font(.system(size: 12))
                            .foregroundStyle(K.error)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
                .padding(20)
            }

            Divider()
            HStack(spacing: 8) {
                Button("Refresh preview") {
                    Task { await loadPreview(keepNotice: false) }
                }
                .controlSize(.small)
                .disabled(loadingPreview || submitting)
                Spacer()
                Button("Cancel") { dismiss() }
                    .controlSize(.small)
                    .disabled(submitting)
                Button(submitting ? "Moving…" : (needsLossAck ? "Accept loss and move" : "Move lineage")) {
                    Task { await commitMove() }
                }
                .buttonStyle(.borderedProminent)
                .tint(needsLossAck ? K.error : K.accent)
                .controlSize(.small)
                .disabled(!canSubmit)
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 12)
        }
        .frame(width: 580)
        .frame(minHeight: 380, idealHeight: 520, maxHeight: 680)
        .background(K.main)
        .task {
            await loadPreview(keepNotice: false)
        }
        .onChange(of: current.revision) { _, newRev in
            if moveState.handleRevisionChange(to: newRev) {
                Task { await loadPreview(keepNotice: true) }
            }
        }
    }

    private func loadPreview(keepNotice: Bool) async {
        guard !loadingPreview else { return }
        loadingPreview = true
        previewError = nil
        submitError = nil
        moveState.clearPreview(keepNotice: keepNotice)
        let current = activeLineage
        let requestedRevision = current.revision
        let cmdId = Store.pressNonce()
        let res = await store.runBook.previewLineageMove(lineage: current, commandId: cmdId)
        loadingPreview = false
        switch res {
        case let .ok(got):
            moveState.recordPreview(got, forRevision: requestedRevision, keepNotice: keepNotice)
            let latestRev = activeLineage.revision
            if moveState.handleRevisionChange(to: latestRev) {
                await loadPreview(keepNotice: true)
            }
        case let .refused(code, msg):
            moveState.clearPreview(keepNotice: keepNotice)
            previewError = (code, msg)
        }
    }

    private func commitMove() async {
        guard let preview = moveState.preview,
              let previewedRevision = moveState.previewedRevision,
              !submitting
        else { return }
        let current = activeLineage
        if previewedRevision != current.revision {
            moveState.handleRevisionChange(to: current.revision)
            await loadPreview(keepNotice: true)
            return
        }
        submitting = true
        submitError = nil
        let acceptLoss: AcceptLoss? = preview.lostAttempt.map {
            AcceptLoss(checkpoint: preview.checkpoint, lostAttempt: $0)
        }
        let trimmedReason = moveState.trimmedReason
        let key = "move|\(current.lineage)|\(previewedRevision)|\(preview.expectedCheckpoint)|\(preview.lostAttempt?.run ?? "-")|\(preview.lostAttempt?.n ?? 0)|\(trimmedReason)"
        let cmdId = commandIds.id(for: key)
        let res = await store.runBook.sendLineageMove(
            lineage: current,
            expectedCheckpoint: preview.expectedCheckpoint,
            expectedRevision: previewedRevision,
            acceptLoss: acceptLoss,
            reason: trimmedReason,
            commandId: cmdId
        )
        submitting = false
        switch res {
        case let .done(updated):
            store.reload()
            store.toast("\(updated.lineage) moving (gen \(updated.generation))")
            dismiss()
        case .stale:
            moveState.handleStaleMove()
            await loadPreview(keepNotice: true)
        case let .refused(_, msg):
            submitError = msg
        case let .unknown(msg):
            submitError = msg
        }
    }
}

// MARK: - Restore from Branch modal (`restore_from_branch`)

struct LineageRestoreSheet: View {
    let lineage: LineageView
    let runs: [RunState]

    @Environment(Store.self) private var store
    @Environment(\.dismiss) private var dismiss

    @State private var restoreState: LineageRestoreState
    @State private var submitting = false
    @State private var error: String?
    @State private var commandIds = StableCommandId()

    init(lineage: LineageView, runs: [RunState]) {
        self.lineage = lineage
        self.runs = runs
        _restoreState = State(initialValue: LineageRestoreState(lineage: lineage))
    }

    private var activeLineage: LineageView {
        store.runBook.lineages[lineage.lineage] ?? lineage
    }

    var body: some View {
        let current = activeLineage
        let lostInfo = LineageRestoreState.lostAttempt(for: current).map { LostAttemptInfo.describe($0, lineage: current, runs: runs) }
        let canSubmit = restoreState.canSubmit(for: current, submitting: submitting)

        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 8) {
                Text("Restore \(current.lineage) from branch")
                    .font(.system(size: 15, weight: .semibold))
                Spacer()
                Button("Close") { dismiss() }
                    .controlSize(.small)
                    .keyboardShortcut(.cancelAction)
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 12)
            .background(K.group)
            Divider()

            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    Text("Rebuild this parked lineage from a pushed remote branch when no usable checkpoint exists.")
                        .font(.system(size: 12))
                        .foregroundStyle(K.muted)
                        .fixedSize(horizontal: false, vertical: true)

                    VStack(alignment: .leading, spacing: 4) {
                        Text("Remote branch (optional, defaults to the docket's branch)")
                            .font(.system(size: 11.5))
                            .foregroundStyle(K.muted)
                        TextField("wh/\(current.docket)", text: $restoreState.branch)
                            .textFieldStyle(.roundedBorder)
                            .font(.system(size: 12.5, design: .monospaced))
                    }

                    if let lostInfo {
                        Callout(tone: .error) {
                            VStack(alignment: .leading, spacing: 8) {
                                Text("Unpushed work will be lost")
                                    .font(.system(size: 13, weight: .semibold))
                                    .foregroundStyle(K.text)
                                Text("Restoring from a branch discards any unpushed local work from \(lostInfo.summary).")
                                    .font(.system(size: 12))
                                    .foregroundStyle(K.text2)
                                    .fixedSize(horizontal: false, vertical: true)
                                Toggle(isOn: $restoreState.acceptLossChecked) {
                                    Text("Accept loss of \(lostInfo.alias) (\(lostInfo.owner))")
                                        .font(.system(size: 12, weight: .medium))
                                        .foregroundStyle(K.text)
                                }
                                .toggleStyle(.checkbox)
                            }
                        }
                    } else {
                        Callout(tone: .blocked) {
                            Text("No last writer attempt is recorded on this lineage, so restore cannot name the lost attempt.")
                                .font(.system(size: 12))
                                .foregroundStyle(K.text)
                        }
                    }

                    VStack(alignment: .leading, spacing: 4) {
                        Text("Reason (required)")
                            .font(.system(size: 11.5))
                            .foregroundStyle(K.muted)
                        TextField("Why restoring from the branch is safe", text: $restoreState.reason)
                            .textFieldStyle(.roundedBorder)
                    }

                    if let error {
                        Text(error)
                            .font(.system(size: 12))
                            .foregroundStyle(K.error)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
                .padding(20)
            }

            Divider()
            HStack(spacing: 8) {
                Spacer()
                Button("Cancel") { dismiss() }
                    .controlSize(.small)
                    .disabled(submitting)
                Button(submitting ? "Restoring…" : "Accept loss and restore") {
                    Task { await submitRestore() }
                }
                .buttonStyle(.borderedProminent)
                .tint(K.error)
                .controlSize(.small)
                .disabled(!canSubmit)
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 12)
        }
        .frame(width: 540)
        .frame(minHeight: 340, idealHeight: 430, maxHeight: 560)
        .background(K.main)
        .onChange(of: current.revision) { _, _ in
            restoreState.sync(with: activeLineage)
        }
        .onChange(of: current.lastWriter) { _, _ in
            restoreState.sync(with: activeLineage)
        }
    }

    private func submitRestore() async {
        let current = activeLineage
        guard let lost = LineageRestoreState.lostAttempt(for: current),
              restoreState.canSubmit(for: current, submitting: submitting)
        else { return }
        submitting = true
        error = nil
        let acceptLoss = AcceptLoss(checkpoint: current.checkpoint?.digest, lostAttempt: lost)
        let trimmedBranch = restoreState.branch.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedReason = restoreState.trimmedReason
        let key = "restore|\(current.lineage)|\(current.revision)|\(trimmedBranch)|\(lost.run)|\(lost.n)|\(trimmedReason)"
        let cmdId = commandIds.id(for: key)
        let res = await store.runBook.sendRestoreFromBranch(
            lineage: current,
            branch: trimmedBranch,
            acceptLoss: acceptLoss,
            reason: trimmedReason,
            commandId: cmdId
        )
        submitting = false
        switch res {
        case let .done(updated):
            store.reload()
            store.toast("\(updated.lineage) restored (gen \(updated.generation))")
            dismiss()
        case let .stale(msg, fresh):
            if let fresh { restoreState.sync(with: fresh) } else { restoreState.acceptLossChecked = false }
            error = "\(msg) Review the updated lineage and try again."
        case let .refused(_, msg):
            error = msg
        case let .unknown(msg):
            error = msg
        }
    }
}
