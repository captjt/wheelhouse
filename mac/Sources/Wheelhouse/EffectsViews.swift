import SwiftUI

// Effects views for Mac: standalone Effects screen, per-docket Effects panel,
// Effect detail sheet/view, recent lookups, and owner commands.

/// Standalone Effects view in the sidebar.
struct EffectsScreen: View {
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    @State private var filter: EffectFilter = .all
    @State private var refreshing = false

    var body: some View {
        let all = store.runBook.orderedEffects
        let shown = all.filter { $0.matches(filter, in: all) }
        let attentionCount = all.filter { $0.needsAttention(in: all) }.count
        let sel = nav.selected(.effects)
        let current = shown.first { $0.effect == sel } ?? shown.first
        let selectedId = current?.effect

        VStack(spacing: 0) {
            HStack(spacing: 10) {
                Picker("Filter", selection: $filter) {
                    ForEach(EffectFilter.allCases) { f in
                        Text(f == .attention && attentionCount > 0 ? "\(f.label) (\(attentionCount))" : f.label)
                            .tag(f)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .controlSize(.small)
                .frame(maxWidth: 420)

                Spacer(minLength: 8)

                if store.runBook.resnapshotting {
                    Text("Syncing…")
                        .font(.system(size: 11.5))
                        .foregroundStyle(K.muted)
                }

                Button {
                    Task { await refresh() }
                } label: {
                    Label(refreshing ? "Refreshing…" : "Refresh", systemImage: "arrow.clockwise")
                }
                .controlSize(.small)
                .disabled(refreshing)
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 9)
            .background(.bar)
            Divider()

            if all.isEmpty {
                ContentUnavailableView(
                    "No effects yet",
                    systemImage: "paperplane",
                    description: Text("GitHub writes (branch pushes, pull requests, and reviews) appear here once proposed.")
                )
            } else if shown.isEmpty {
                ContentUnavailableView {
                    Label("No matching effects", systemImage: "line.3.horizontal.decrease.circle")
                } description: {
                    Text("No effects match the \(filter.label.lowercased()) filter.")
                } actions: {
                    Button("Show all effects") { filter = .all }
                        .controlSize(.small)
                }
            } else {
                SplitPane {
                    List(selection: Binding<String?>(
                        get: { selectedId },
                        set: { nav.select($0, in: .effects) }
                    )) {
                        ForEach(shown) { effect in
                            EffectListRow(effect: effect)
                                .tag(effect.effect)
                        }
                    }
                    .listStyle(.inset)
                    .scrollContentBackground(.hidden)
                } detail: {
                    if let current {
                        EffectDetailView(
                            effectId: current.effect,
                            onOpenDocket: { docketId in
                                if store.docket(docketId) != nil {
                                    nav.show(docketId, store: store)
                                }
                            },
                            onOpenRun: { runId in
                                nav.openRun(runId)
                            },
                            onSelectEffect: { nextId in
                                nav.select(nextId, in: .effects)
                            }
                        )
                        .id(current.effect)
                    } else {
                        ContentUnavailableView("No effect selected", systemImage: "paperplane")
                    }
                }
            }
        }
        .navigationSubtitle(subtitle(total: all.count, attention: attentionCount))
        .task(id: store.runBook.snapshotGeneration) {
            await store.runBook.loadEffects()
        }
    }

    private func subtitle(total: Int, attention: Int) -> String {
        if total == 0 { return "" }
        if attention > 0 { return "\(attention) need attention · \(total) total" }
        return "\(total) total"
    }

    private func refresh() async {
        guard !refreshing else { return }
        refreshing = true
        defer { refreshing = false }
        await store.runBook.loadEffects()
    }
}

private struct EffectListRow: View {
    let effect: EffectView

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(effect.kind.label)
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(K.text)
                    .lineLimit(1)
                Chip(text: effect.state.rawValue, color: K.execution(effect.state.tone))
                Spacer(minLength: 4)
                Text(ago(effect.updatedAt))
                    .font(.system(size: 11.5).monospacedDigit())
                    .foregroundStyle(.tertiary)
            }
            HStack(spacing: 6) {
                Text(effect.docket)
                    .font(.system(size: 11.5, design: .monospaced))
                    .foregroundStyle(K.muted)
                Text(effect.target)
                    .font(.system(size: 12))
                    .foregroundStyle(K.text2)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
            if let receipt = effect.receipt {
                Text(receipt.summaryText)
                    .font(.system(size: 11.5))
                    .foregroundStyle(K.working)
                    .lineLimit(1)
            } else if let guidance = effect.guidance {
                Text(guidance.body)
                    .font(.system(size: 11.5))
                    .foregroundStyle(effect.state == .failed ? K.error : effect.state == .unknown ? K.blocked : K.muted)
                    .lineLimit(2)
            }
        }
        .padding(.vertical, 4)
    }
}

// MARK: - Per-docket Effects panel

/// Effects belonging to one docket. Quiet when the docket has no effects.
struct EffectsSection: View {
    let d: Docket
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav

    var body: some View {
        let allEffects = store.runBook.orderedEffects
        let effects = store.runBook.effects(for: d.id)
        let attention = effects.filter { $0.needsAttention(in: allEffects) }.count

        Group {
            if !effects.isEmpty {
                VStack(alignment: .leading, spacing: 8) {
                    HStack(spacing: 8) {
                        Text("Effects").font(.system(size: 13, weight: .semibold)).foregroundStyle(K.text)
                        Text(attention > 0 ? "\(attention) need attention · \(effects.count) total" : "\(effects.count) total")
                            .font(.system(size: 12))
                            .foregroundStyle(attention > 0 ? K.blocked : K.muted)
                        Spacer(minLength: 0)
                    }

                    VStack(alignment: .leading, spacing: 0) {
                        ForEach(Array(effects.enumerated()), id: \.element.id) { idx, effect in
                            if idx > 0 {
                                Rectangle().fill(K.line).frame(height: 1)
                            }
                            DocketEffectRowButton(effect: effect) {
                                nav.openEffect(effect.effect)
                            }
                        }
                    }
                    .background(K.elev, in: RoundedRectangle(cornerRadius: 9, style: .continuous))
                    .clipShape(RoundedRectangle(cornerRadius: 9, style: .continuous))
                    .overlay(RoundedRectangle(cornerRadius: 9, style: .continuous).strokeBorder(K.line))
                }
                .id("effects")
            }
        }
        .task(id: "\(d.id):\(store.runBook.snapshotGeneration)") {
            await store.runBook.loadEffects(docket: d.id)
        }
    }
}

private struct DocketEffectRowButton: View {
    let effect: EffectView
    let onOpen: () -> Void
    @State private var hover = false

    var body: some View {
        Button(action: onOpen) {
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 8) {
                    Text(effect.kind.label)
                        .font(.system(size: 12.5, weight: .medium))
                        .foregroundStyle(K.text)
                    Chip(text: effect.state.rawValue, color: K.execution(effect.state.tone))
                    Text(effect.target)
                        .font(.system(size: 11.5, design: .monospaced))
                        .foregroundStyle(K.text2)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Spacer(minLength: 8)
                    Text(ago(effect.updatedAt))
                        .font(.system(size: 11.5).monospacedDigit())
                        .foregroundStyle(K.muted)
                        .fixedSize()
                }
                if let receipt = effect.receipt {
                    Text(receipt.summaryText)
                        .font(.system(size: 11.5))
                        .foregroundStyle(K.working)
                        .lineLimit(1)
                } else if let guidance = effect.guidance {
                    Text(guidance.body)
                        .font(.system(size: 11.5))
                        .foregroundStyle(effect.state == .failed ? K.error : effect.state == .unknown ? K.blocked : K.muted)
                        .lineLimit(2)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .padding(.horizontal, 11)
            .padding(.vertical, 8)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(hover ? K.hover : .clear)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .onHover { hover = $0 }
        .help("\(effect.kind.label) on \(effect.target) (\(effect.state.rawValue))")
    }
}

// MARK: - Effect detail sheet & view

struct EffectDetailSheet: View {
    let target: EffectInspectTarget
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        EffectDetailView(
            effectId: target.effectId,
            initialAction: target.initialAction,
            onOpenDocket: { docketId in
                dismiss()
                if store.docket(docketId) != nil {
                    nav.show(docketId, store: store)
                }
            },
            onOpenRun: { runId in
                dismiss()
                nav.openRun(runId)
            },
            onSelectEffect: { nextId in
                nav.openEffect(nextId)
            },
            onClose: { dismiss() }
        )
        .frame(width: 660)
        .frame(minHeight: 420, idealHeight: 580, maxHeight: 740)
        .background(K.main)
    }
}

/// Full effect view: guidance for Unknown/Failed/Proposed/Invalidated, facts,
/// receipt link, recent lookups, and permitted owner commands.
struct EffectDetailView: View {
    let effectId: String
    var initialAction: EffectAction? = nil
    var onOpenDocket: ((String) -> Void)? = nil
    var onOpenRun: ((String) -> Void)? = nil
    var onSelectEffect: ((String) -> Void)? = nil
    var onClose: (() -> Void)? = nil

    @Environment(Store.self) private var store
    @State private var detail: EffectDetailResponse?
    @State private var loadError: String?
    @State private var loading = false
    @State private var payload: EffectPayloadResponse?
    @State private var payloadError: String?
    @State private var loadingPayload = false
    @State private var showFullPayloadBody = false
    @State private var showAllComments = false
    @State private var asking: EffectAction?

    init(
        effectId: String,
        initialAction: EffectAction? = nil,
        onOpenDocket: ((String) -> Void)? = nil,
        onOpenRun: ((String) -> Void)? = nil,
        onSelectEffect: ((String) -> Void)? = nil,
        onClose: (() -> Void)? = nil
    ) {
        self.effectId = effectId
        self.initialAction = initialAction
        self.onOpenDocket = onOpenDocket
        self.onOpenRun = onOpenRun
        self.onSelectEffect = onSelectEffect
        self.onClose = onClose
        _asking = State(initialValue: initialAction)
    }

    var body: some View {
        let effect = store.runBook.effect(effectId) ?? detail?.effect
        let feedVersion = store.runBook.feedEffectVersion(effectId)

        VStack(alignment: .leading, spacing: 0) {
            header(effect: effect)
            Divider()
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    if let effect {
                        subtitle(effect: effect)

                        if let guidance = effect.guidance {
                            guidanceBanner(guidance)
                        }

                        factsSection(effect: effect)

                        payloadPreviewSection

                        if let lookups = detail?.lookups, !lookups.isEmpty {
                            lookupsSection(lookups)
                        }

                        actionsSection(effect: effect)
                    } else if let loadError {
                        Text(loadError)
                            .font(.system(size: 12.5))
                            .foregroundStyle(K.error)
                    } else {
                        HStack(spacing: 8) {
                            ProgressView().controlSize(.small)
                            Text("Reading the effect…")
                                .font(.system(size: 12.5))
                                .foregroundStyle(K.muted)
                        }
                    }
                }
                .padding(20)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .task(id: "\(effectId):\(feedVersion)") {
            await loadDetail()
        }
        .task(id: effectId) {
            payload = nil
            payloadError = nil
            showFullPayloadBody = false
            showAllComments = false
            await loadPayload()
        }
    }

    @ViewBuilder
    private func header(effect: EffectView?) -> some View {
        HStack(spacing: 8) {
            Text(effect?.kind.label ?? "Effect \(effectId.prefix(8))")
                .font(.system(size: 15, weight: .semibold))
                .foregroundStyle(K.text)
            if let effect {
                Chip(text: effect.state.rawValue, color: K.execution(effect.state.tone))
            }
            Spacer(minLength: 8)
            if let docket = effect?.docket, let onOpenDocket {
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

    private func subtitle(effect: EffectView) -> some View {
        let parts = [
            "effect \(effect.effect.prefix(8))",
            "rev \(effect.revision)",
            "created \(agoLong(effect.createdAt))",
            "updated \(agoLong(effect.updatedAt))",
        ]
        return Text(parts.joined(separator: " · "))
            .font(.system(size: 12))
            .foregroundStyle(K.muted)
            .textSelection(.enabled)
    }

    @ViewBuilder
    private func guidanceBanner(_ guidance: EffectGuidance) -> some View {
        let calloutTone: LiveState = guidance.tone == .error ? .error : .blocked
        Callout(tone: calloutTone) {
            VStack(alignment: .leading, spacing: 4) {
                Text(guidance.headline)
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(K.text)
                Text(guidance.body)
                    .font(.system(size: 12.5))
                    .foregroundStyle(K.text2)
                    .fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
                Text(guidance.next)
                    .font(.system(size: 12))
                    .foregroundStyle(K.muted)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    @ViewBuilder
    private func factsSection(effect: EffectView) -> some View {
        Panel {
            Text("Details").sectionLabel()
            Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 14, verticalSpacing: 6) {
                factRow("docket") {
                    if let onOpenDocket {
                        Button(effect.docket) { onOpenDocket(effect.docket) }
                            .buttonStyle(.link)
                            .font(.system(size: 12, design: .monospaced))
                    } else {
                        Text(effect.docket).font(.system(size: 12, design: .monospaced)).foregroundStyle(K.text)
                    }
                }
                factRow("target") {
                    Text(effect.target)
                        .font(.system(size: 12, design: .monospaced))
                        .foregroundStyle(K.text)
                        .textSelection(.enabled)
                }
                factRow("repo") {
                    Text(effect.repo)
                        .font(.system(size: 12, design: .monospaced))
                        .foregroundStyle(K.text2)
                        .textSelection(.enabled)
                }
                factRow("controller") {
                    Text(effect.controller)
                        .font(.system(size: 12))
                        .foregroundStyle(K.text2)
                }
                factRow("op key") {
                    Text(effect.opKey)
                        .font(.system(size: 11.5, design: .monospaced))
                        .foregroundStyle(K.text2)
                        .textSelection(.enabled)
                }
                factRow("payload") {
                    Text(String(effect.payload.prefix(19)))
                        .font(.system(size: 11.5, design: .monospaced))
                        .foregroundStyle(K.text2)
                        .textSelection(.enabled)
                        .help(effect.payload)
                }
                factRow("sends") {
                    Text("\(effect.sends)")
                        .font(.system(size: 12).monospacedDigit())
                        .foregroundStyle(K.text2)
                }
                if let runId = effect.run {
                    factRow("run") {
                        let alias = store.runBook.run(runId)?.alias ?? String(runId.prefix(8))
                        if let onOpenRun {
                            Button(alias) { onOpenRun(runId) }
                                .buttonStyle(.link)
                                .font(.system(size: 12, design: .monospaced))
                        } else {
                            Text(alias).font(.system(size: 12, design: .monospaced)).foregroundStyle(K.text2)
                        }
                    }
                }
                if let parentId = effect.parent {
                    factRow("parent") {
                        if let onSelectEffect {
                            Button("effect \(parentId.prefix(8))") { onSelectEffect(parentId) }
                                .buttonStyle(.link)
                                .font(.system(size: 12, design: .monospaced))
                        } else {
                            Text(String(parentId.prefix(8))).font(.system(size: 12, design: .monospaced)).foregroundStyle(K.text2)
                        }
                    }
                }
                if let basis = effect.basis {
                    factRow("basis") {
                        Text("\(basis.kind): \(basis.detail)")
                            .font(.system(size: 12))
                            .foregroundStyle(K.text2)
                            .textSelection(.enabled)
                    }
                }
                if let receipt = effect.receipt {
                    factRow("receipt") {
                        HStack(spacing: 8) {
                            Text(receipt.summaryText)
                                .font(.system(size: 12, weight: .medium))
                                .foregroundStyle(K.working)
                                .textSelection(.enabled)
                            if let url = receipt.linkURL {
                                Link("Open on GitHub", destination: url)
                                    .font(.system(size: 12))
                            }
                        }
                    }
                }
                if let reason = effect.reason, !reason.isEmpty {
                    factRow("reason") {
                        Text(reason.replacingOccurrences(of: "_", with: " "))
                            .font(.system(size: 12))
                            .foregroundStyle(K.text2)
                            .textSelection(.enabled)
                    }
                }
                if let detailText = effect.detail, !detailText.isEmpty {
                    factRow("detail") {
                        Text(detailText)
                            .font(.system(size: 12))
                            .foregroundStyle(K.text2)
                            .fixedSize(horizontal: false, vertical: true)
                            .textSelection(.enabled)
                    }
                }
                if let by = effect.resolvedBy, !by.isEmpty {
                    factRow("resolved by") {
                        Text(by)
                            .font(.system(size: 12))
                            .foregroundStyle(K.text2)
                    }
                }
                if let handled = effect.handledAt, !handled.isEmpty {
                    factRow("handled") {
                        Text(stamp(handled))
                            .font(.system(size: 12))
                            .foregroundStyle(K.text2)
                    }
                }
            }
        }
    }

    @ViewBuilder
    private func factRow<V: View>(_ label: String, @ViewBuilder value: () -> V) -> some View {
        GridRow {
            Text(label)
                .font(.system(size: 11.5))
                .foregroundStyle(K.muted)
                .gridColumnAlignment(.trailing)
            value()
        }
    }

    @ViewBuilder
    private func lookupsSection(_ lookups: [LookupRecord]) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("Recent lookups").sectionLabel()
            VStack(alignment: .leading, spacing: 6) {
                ForEach(Array(lookups.reversed())) { rec in
                    HStack(alignment: .firstTextBaseline, spacing: 8) {
                        Chip(
                            text: rec.found.replacingOccurrences(of: "_", with: " "),
                            color: lookupTone(rec.found)
                        )
                        if let text = rec.detail, !text.isEmpty {
                            Text(text)
                                .font(.system(size: 12))
                                .foregroundStyle(K.text2)
                                .fixedSize(horizontal: false, vertical: true)
                                .textSelection(.enabled)
                        }
                        Spacer(minLength: 4)
                        Text(ago(rec.at))
                            .font(.system(size: 11).monospacedDigit())
                            .foregroundStyle(K.muted)
                            .help(stamp(rec.at))
                    }
                    .padding(.horizontal, 10)
                    .padding(.vertical, 6)
                    .background(K.elev, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                    .overlay(RoundedRectangle(cornerRadius: 8, style: .continuous).strokeBorder(K.line))
                }
            }
        }
    }

    private func lookupTone(_ found: String) -> Color {
        switch found {
        case "confirmed", "found": K.working
        case "absent", "not_found": K.accent
        case "error", "failed": K.error
        default: K.blocked
        }
    }

    @ViewBuilder
    private func actionsSection(effect: EffectView) -> some View {
        let allEffects = store.runBook.orderedEffects
        let permittedActions = effect.effectivePermitted(in: allEffects)
        let hasChildren = effect.hasChildren(in: allEffects)

        VStack(alignment: .leading, spacing: 8) {
            Text("Actions").sectionLabel()
            if store.runBook.resnapshotting {
                Text("Syncing with the hub before actions are available…")
                    .font(.system(size: 12))
                    .foregroundStyle(K.muted)
            } else if let action = asking {
                EffectCommandForm(
                    effect: effect,
                    action: action,
                    permitted: permittedActions.contains(action),
                    hasChildren: hasChildren,
                    onDone: { updated in
                        asking = nil
                        if let updated, updated.effect != effect.effect, let onSelectEffect {
                            onSelectEffect(updated.effect)
                        } else {
                            Task { await loadDetail() }
                        }
                    },
                    onCancel: { asking = nil }
                )
                .id("\(effect.effect):\(action.rawValue)")
            } else if permittedActions.isEmpty {
                Text("No actions available in state \(effect.state.rawValue).")
                    .font(.system(size: 12))
                    .foregroundStyle(K.muted)
            } else {
                HStack(spacing: 8) {
                    ForEach(permittedActions) { action in
                        if action == .authorize || action == .retry {
                            Button(effect.actionLabel(action)) { asking = action }
                                .buttonStyle(.borderedProminent)
                                .tint(K.accent)
                                .controlSize(.small)
                        } else if action == .deny {
                            Button(role: .destructive) { asking = action } label: {
                                Text(effect.actionLabel(action)).foregroundStyle(K.error)
                            }
                            .controlSize(.small)
                        } else {
                            Button(effect.actionLabel(action)) { asking = action }
                                .controlSize(.small)
                        }
                    }
                }
            }
        }
    }

    @ViewBuilder
    private var payloadPreviewSection: some View {
        Panel {
            HStack(spacing: 8) {
                Text("Outward write preview").sectionLabel()
                Spacer(minLength: 4)
                if loadingPayload {
                    ProgressView().controlSize(.mini)
                }
            }
            if let resp = payload {
                payloadBody(resp.payload)
            } else if let payloadError {
                Text("Preview unavailable: \(payloadError)")
                    .font(.system(size: 12))
                    .foregroundStyle(K.muted)
                    .fixedSize(horizontal: false, vertical: true)
            } else if loadingPayload {
                Text("Reading payload preview…")
                    .font(.system(size: 12))
                    .foregroundStyle(K.muted)
            }
        }
    }

    @ViewBuilder
    private func payloadBody(_ p: EffectPayload) -> some View {
        switch p {
        case let .push(repo, branch, newSha, bundle, lease, rewrite):
            Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 14, verticalSpacing: 5) {
                factRow("repo") {
                    Text(repo).font(.system(size: 12, design: .monospaced)).foregroundStyle(K.text).textSelection(.enabled)
                }
                factRow("branch") {
                    HStack(spacing: 6) {
                        Text(branch).font(.system(size: 12, weight: .medium, design: .monospaced)).foregroundStyle(K.text).textSelection(.enabled)
                        if rewrite {
                            Chip(text: "force-with-lease", color: K.blocked)
                        }
                    }
                }
                factRow("new commit") {
                    Text(String(newSha.prefix(12)))
                        .font(.system(size: 12, design: .monospaced))
                        .foregroundStyle(K.text)
                        .textSelection(.enabled)
                        .help(newSha)
                }
                if let lease, !lease.isEmpty {
                    factRow("lease") {
                        Text(String(lease.prefix(12)))
                            .font(.system(size: 11.5, design: .monospaced))
                            .foregroundStyle(K.text2)
                            .textSelection(.enabled)
                            .help(lease)
                    }
                }
                if !bundle.isEmpty {
                    factRow("bundle") {
                        Text(String(bundle.prefix(19)))
                            .font(.system(size: 11, design: .monospaced))
                            .foregroundStyle(K.muted)
                            .help(bundle)
                    }
                }
            }

        case let .prCreate(_, base, branch, head, title, _, draft, bodyText, bodyMissing, bodyTruncated):
            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 8) {
                    Text(title)
                        .font(.system(size: 13.5, weight: .semibold))
                        .foregroundStyle(K.text)
                        .textSelection(.enabled)
                    if draft {
                        Chip(text: "Draft", color: K.muted)
                    }
                }
                Text("\(branch) → \(base) · \(String(head.prefix(10)))")
                    .font(.system(size: 11.5, design: .monospaced))
                    .foregroundStyle(K.muted)
                    .textSelection(.enabled)
                if bodyMissing {
                    Text("PR description blob is not available on this hub.")
                        .font(.system(size: 12))
                        .foregroundStyle(K.blocked)
                } else if let text = bodyText, !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    collapsibleTextBlock(text, truncatedNote: bodyTruncated ? "Preview truncated to hub size limit." : nil)
                } else {
                    Text("Empty PR description.")
                        .font(.system(size: 12))
                        .foregroundStyle(K.muted)
                }
            }

        case let .reviewPost(_, pr, head, _, review):
            let ev = review.eventLabel
            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 8) {
                    Text("PR #\(pr)")
                        .font(.system(size: 12.5, weight: .semibold, design: .monospaced))
                        .foregroundStyle(K.text)
                    Chip(text: ev.label, color: K.execution(ev.tone))
                    if !head.isEmpty {
                        Text(String(head.prefix(10)))
                            .font(.system(size: 11.5, design: .monospaced))
                            .foregroundStyle(K.muted)
                    }
                }
                if let body = review.body, !body.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    collapsibleTextBlock(body, truncatedNote: nil)
                }
                if !review.comments.isEmpty {
                    let shown = showAllComments ? review.comments : Array(review.comments.prefix(5))
                    VStack(alignment: .leading, spacing: 6) {
                        Text("Inline comments (\(review.comments.count))")
                            .font(.system(size: 11.5, weight: .medium))
                            .foregroundStyle(K.muted)
                        ForEach(shown) { c in
                            VStack(alignment: .leading, spacing: 3) {
                                let loc: String = {
                                    let p = c.path ?? "(file)"
                                    if let line = c.line { return "\(p):\(line)" }
                                    return p
                                }()
                                Text(loc)
                                    .font(.system(size: 11, weight: .medium, design: .monospaced))
                                    .foregroundStyle(K.accent)
                                    .textSelection(.enabled)
                                if let cb = c.body, !cb.isEmpty {
                                    Text(cb)
                                        .font(.system(size: 12))
                                        .foregroundStyle(K.text2)
                                        .fixedSize(horizontal: false, vertical: true)
                                        .textSelection(.enabled)
                                }
                            }
                            .padding(8)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(K.recessed, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                        }
                        if review.comments.count > 5 {
                            Button(showAllComments ? "Show fewer comments" : "Show all \(review.comments.count) comments") {
                                showAllComments.toggle()
                            }
                            .buttonStyle(.link)
                            .font(.system(size: 11.5))
                        }
                    }
                }
            }

        case let .commentReply(_, pr, replyTo, body):
            VStack(alignment: .leading, spacing: 6) {
                Text("PR #\(pr) · reply to comment #\(replyTo)")
                    .font(.system(size: 12, design: .monospaced))
                    .foregroundStyle(K.muted)
                collapsibleTextBlock(body, truncatedNote: nil)
            }

        case let .issueComment(_, number, body):
            VStack(alignment: .leading, spacing: 6) {
                Text("Issue / PR #\(number)")
                    .font(.system(size: 12, design: .monospaced))
                    .foregroundStyle(K.muted)
                collapsibleTextBlock(body, truncatedNote: nil)
            }

        case let .reviewersRequest(_, pr, reviewers):
            VStack(alignment: .leading, spacing: 6) {
                Text(pr.displayLabel)
                    .font(.system(size: 12, weight: .medium))
                    .foregroundStyle(K.text)
                if reviewers.isEmpty {
                    Text("No reviewers listed.")
                        .font(.system(size: 12))
                        .foregroundStyle(K.muted)
                } else {
                    HStack(spacing: 6) {
                        ForEach(reviewers, id: \.self) { r in
                            Chip(text: "@\(r)", color: K.accent)
                        }
                    }
                }
            }

        case let .other(kind):
            Text("Payload kind: \(kind)")
                .font(.system(size: 12, design: .monospaced))
                .foregroundStyle(K.muted)
        }
    }

    @ViewBuilder
    private func collapsibleTextBlock(_ text: String, truncatedNote: String?) -> some View {
        let isLong = text.count > 700
        let shown = (!isLong || showFullPayloadBody) ? text : String(text.prefix(700)) + "…"
        VStack(alignment: .leading, spacing: 5) {
            Text(shown)
                .font(.system(size: 12))
                .foregroundStyle(K.text2)
                .fixedSize(horizontal: false, vertical: true)
                .textSelection(.enabled)
                .padding(9)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(K.recessed, in: RoundedRectangle(cornerRadius: 7, style: .continuous))
                .overlay(RoundedRectangle(cornerRadius: 7, style: .continuous).strokeBorder(K.line))
            HStack(spacing: 10) {
                if isLong {
                    Button(showFullPayloadBody ? "Show less" : "Show full text (\(text.count) chars)") {
                        showFullPayloadBody.toggle()
                    }
                    .buttonStyle(.link)
                    .font(.system(size: 11.5))
                }
                if let truncatedNote {
                    Text(truncatedNote)
                        .font(.system(size: 11))
                        .foregroundStyle(K.blocked)
                }
            }
        }
    }

    private func loadPayload() async {
        guard !loadingPayload else { return }
        loadingPayload = true
        defer { loadingPayload = false }
        let res = await store.runBook.fetchEffectPayload(effectId)
        switch res {
        case let .success(resp):
            payload = resp
            payloadError = nil
        case let .failure(err):
            if case let .http(_, msg, _) = err {
                payloadError = msg
            } else {
                payloadError = "Could not load payload preview."
            }
        }
    }

    private func loadDetail() async {
        guard !loading else { return }
        loading = true
        defer { loading = false }
        do {
            detail = try await store.runBook.fetchEffectDetail(effectId)
            loadError = nil
        } catch {
            if store.runBook.effect(effectId) == nil {
                loadError = Store.words(error)
            }
        }
    }
}

// MARK: - Effect command confirmation form

private struct EffectCommandForm: View {
    let effect: EffectView
    let action: EffectAction
    let permitted: Bool
    let hasChildren: Bool
    let onDone: (EffectView?) -> Void
    let onCancel: () -> Void

    @Environment(Store.self) private var store
    @State private var draft: EffectCommandDraft
    @State private var busy = false
    @State private var outcome: EffectCommandOutcome?
    @State private var commandIds = StableCommandId()

    init(
        effect: EffectView,
        action: EffectAction,
        permitted: Bool,
        hasChildren: Bool,
        onDone: @escaping (EffectView?) -> Void,
        onCancel: @escaping () -> Void
    ) {
        self.effect = effect
        self.action = action
        self.permitted = permitted
        self.hasChildren = hasChildren
        self.onDone = onDone
        self.onCancel = onCancel
        _draft = State(initialValue: EffectCommandDraft(action: action))
    }

    private var promptCopy: (ask: String, detail: String, destructive: Bool) {
        switch action {
        case .authorize:
            ("Authorize this \(effect.kind.label.lowercased())?", "Wheelhouse will send this write to \(effect.target).", false)
        case .deny:
            ("Deny this \(effect.kind.label.lowercased())?", "Nothing will be sent to \(effect.target). The effect closes as denied.", true)
        case .lookup:
            ("Check GitHub now?", "Looks up \(effect.target) on GitHub to confirm whether the write landed.", false)
        case .resolve:
            ("Resolve this unknown effect?", "Record what actually happened on GitHub. This closes the unknown state.", false)
        case .retry:
            ("Propose a fresh retry?", "Creates a new version of this effect against the current state.", false)
        }
    }

    var body: some View {
        let copy = promptCopy
        let requirePrReceipt = effect.kind == .prCreate && hasChildren
        let ready = draft.isReady(for: effect, hasChildren: hasChildren) && permitted && !busy

        VStack(alignment: .leading, spacing: 10) {
            if case let .stale(msg, detail, again) = outcome {
                Callout(tone: .blocked) {
                    VStack(alignment: .leading, spacing: 4) {
                        Text(msg)
                            .font(.system(size: 12))
                            .foregroundStyle(K.text)
                        Text(detail != nil
                             ? (again ? "Read the latest state. Review and submit again if still wanted." : "The effect moved on and no longer permits this action.")
                             : "Refresh the effect to read its latest state.")
                            .font(.system(size: 11.5))
                            .foregroundStyle(K.muted)
                    }
                }
            } else if case let .refused(_, msg) = outcome {
                Text(msg).font(.system(size: 12)).foregroundStyle(K.error)
            } else if case let .unknown(msg) = outcome {
                Text(msg).font(.system(size: 12)).foregroundStyle(K.blocked)
            }

            VStack(alignment: .leading, spacing: 3) {
                Text(copy.ask).font(.system(size: 13, weight: .semibold)).foregroundStyle(K.text)
                Text(copy.detail).font(.system(size: 12)).foregroundStyle(K.muted)
            }

            if action == .authorize {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Note (optional)").font(.system(size: 11.5)).foregroundStyle(K.muted)
                    TextField("Approval note kept with the record", text: $draft.reason)
                        .textFieldStyle(.roundedBorder)
                        .onSubmit { if ready { Task { await submit() } } }
                }
            }

            if action == .resolve {
                VStack(alignment: .leading, spacing: 6) {
                    Text("Outcome on GitHub").font(.system(size: 11.5)).foregroundStyle(K.muted)
                    HStack(spacing: 8) {
                        ForEach(EffectResolveAs.allCases) { opt in
                            let selected = draft.resolveAs == opt
                            Button(opt.label) { draft.resolveAs = opt }
                                .buttonStyle(.bordered)
                                .tint(selected ? K.accent : nil)
                                .controlSize(.small)
                        }
                    }
                }

                VStack(alignment: .leading, spacing: 4) {
                    Text("Reason (required)").font(.system(size: 11.5)).foregroundStyle(K.muted)
                    TextField("What you verified on GitHub", text: $draft.reason)
                        .textFieldStyle(.roundedBorder)
                        .onSubmit { if ready { Task { await submit() } } }
                }

                if effect.kind == .prCreate && draft.resolveAs == .confirmed {
                    VStack(alignment: .leading, spacing: 4) {
                        HStack(spacing: 8) {
                            VStack(alignment: .leading, spacing: 4) {
                                Text("PR number (\(requirePrReceipt ? "required" : "optional"))").font(.system(size: 11.5)).foregroundStyle(K.muted)
                                TextField("e.g. 42", text: $draft.prNumber)
                                    .textFieldStyle(.roundedBorder)
                                    .frame(width: 120)
                            }
                            VStack(alignment: .leading, spacing: 4) {
                                Text("PR URL (optional)").font(.system(size: 11.5)).foregroundStyle(K.muted)
                                TextField("https://github.com/\(effect.repo)/pull/42", text: $draft.prUrl)
                                    .textFieldStyle(.roundedBorder)
                            }
                        }
                        if requirePrReceipt {
                            Text("Dependent effects need this PR number before they can proceed.")
                                .font(.system(size: 11.5))
                                .foregroundStyle(K.muted)
                        }
                    }
                }
            }

            if !permitted && !busy {
                Text("This effect changed and no longer permits \(effect.actionLabel(action).lowercased()).")
                    .font(.system(size: 11.5))
                    .foregroundStyle(K.muted)
            }

            HStack(spacing: 8) {
                Button("Back", action: onCancel)
                    .controlSize(.small)
                    .disabled(busy)
                Spacer()
                if copy.destructive {
                    Button(busy ? "Sending…" : effect.actionLabel(action), role: .destructive) {
                        Task { await submit() }
                    }
                    .buttonStyle(.borderedProminent)
                    .tint(K.error)
                    .controlSize(.small)
                    .disabled(!ready)
                } else {
                    Button(busy ? "Sending…" : effect.actionLabel(action)) {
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
        .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(copy.destructive ? K.error.opacity(0.35) : K.line))
    }

    private func submit() async {
        guard !busy else { return }
        busy = true
        let key = "\(effect.effect)|\(effect.revision)|\(draft.action.rawValue)|\(draft.resolveAs?.rawValue ?? "-")|\(draft.reason.trimmingCharacters(in: .whitespacesAndNewlines))|\(draft.prNumber.trimmingCharacters(in: .whitespacesAndNewlines))|\(draft.prUrl.trimmingCharacters(in: .whitespacesAndNewlines))"
        let cmdId = commandIds.id(for: key)
        let res = await store.runBook.sendEffectCommand(effect: effect, draft: draft, commandId: cmdId)
        busy = false
        switch res {
        case let .done(updated):
            store.reload()
            store.toast("\(updated.kind.label): \(updated.state.rawValue)")
            onDone(updated)
        case .stale, .refused, .unknown:
            outcome = res
        }
    }
}
