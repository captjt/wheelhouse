import AppKit
import SwiftUI

// Settings › Providers:
// Elastic sandbox providers backed by RunBook's `provider` feed (`GET /api/v1/providers`),
// displaying link status, offered pools, grant, and active sandboxes, with Grant, Drain,
// Undrain, Revoke (`POST /api/v1/providers/{id}/commands` using `expected_revision`),
// and "Invite a provider" (`POST /api/v1/workers/invites` with `kind: "provider"`).

private let providerInviteTtlOptions: [(seconds: Int, label: String)] = [
    (15 * 60, "15 minutes"),
    (60 * 60, "1 hour"),
    (24 * 60 * 60, "24 hours"),
]

struct ProvidersSettings: View {
    @Environment(Store.self) private var store
    @State private var expanded: Set<String> = []
    @State private var inspectingRun: RunInspectTarget?
    @State private var inviting = false
    @State private var shownInvite: (label: String, response: WorkerInviteResponse)?

    var body: some View {
        let providers = store.runBook.orderedProviders
        let workers = store.runBook.orderedWorkers
        let selected = ProvidersNav.shared.selectedProviderId

        Form {
            Section {
                Text("Elastic sandbox providers that offer named pools (<provider>:<template>) and spin up isolated sandboxes on demand.")
                    .font(.system(size: 12))
                    .foregroundStyle(K.muted)

                if let invite = shownInvite {
                    ProviderInviteCodeCard(label: invite.label, response: invite.response) {
                        shownInvite = nil
                        Task { await store.runBook.refreshProviders() }
                    }
                } else if inviting {
                    InviteProviderForm(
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
                        Text("Syncing providers from the hub…")
                            .font(.system(size: 12))
                            .foregroundStyle(K.muted)
                    }
                } else if !store.runBook.hasSnapshot && providers.isEmpty {
                    HStack(spacing: 8) {
                        ProgressView().controlSize(.small)
                        Text("Reading providers…")
                            .font(.system(size: 12))
                            .foregroundStyle(K.muted)
                    }
                } else if providers.isEmpty {
                    Text("No sandbox providers enrolled yet. Invite a provider to offer elastic pools.")
                        .font(.system(size: 12))
                        .foregroundStyle(K.muted)
                } else {
                    ForEach(providers) { provider in
                        let sandboxes = Self.activeSandboxes(for: provider, in: workers)
                        ProviderCard(
                            provider: provider,
                            sandboxes: sandboxes,
                            isExpanded: expanded.contains(provider.provider) || providers.count == 1,
                            onToggle: {
                                if expanded.contains(provider.provider) {
                                    expanded.remove(provider.provider)
                                } else {
                                    expanded.insert(provider.provider)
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
                    Text("Providers")
                    Spacer()
                    if !providers.isEmpty {
                        Text("\(providers.count) \(providers.count == 1 ? "provider" : "providers")")
                            .font(.system(size: 11.5))
                            .foregroundStyle(K.muted)
                    }
                    if !inviting && shownInvite == nil {
                        Button("Invite a provider") {
                            inviting = true
                        }
                        .controlSize(.small)
                    }
                }
            }
        }
        .formStyle(.grouped)
        .frame(width: 680, height: 580)
        .onAppear {
            selectProvider(selected, in: providers)
        }
        .onChange(of: selected) { _, next in
            selectProvider(next, in: store.runBook.orderedProviders)
        }
        .onChange(of: providers.map(\.provider)) { _, _ in
            selectProvider(ProvidersNav.shared.selectedProviderId, in: store.runBook.orderedProviders)
        }
        .task {
            await store.runBook.refreshPools()
            while !Task.isCancelled {
                await store.runBook.refreshProviders()
                try? await Task.sleep(for: .seconds(10))
            }
        }
        .sheet(item: $inspectingRun) { target in
            RunDetailSheet(target: target)
                .environment(store)
                .environment(Nav.main)
        }
    }

    private func selectProvider(_ idOrLabel: String?, in providers: [ProviderView]) {
        guard let idOrLabel, !idOrLabel.isEmpty else { return }
        if let hit = providers.first(where: { $0.provider == idOrLabel || $0.label == idOrLabel }) {
            expanded.insert(hit.provider)
        } else {
            expanded.insert(idOrLabel)
        }
    }

    /// Active sandbox workers spawned by this provider (label starts with `<provider.label>:`).
    static func activeSandboxes(for provider: ProviderView, in workers: [WorkerView]) -> [WorkerView] {
        let prefix = "\(provider.label):"
        return workers
            .filter { $0.kind == .sandbox && $0.state != .revoked && $0.label.hasPrefix(prefix) }
            .sorted { $0.label.localizedCaseInsensitiveCompare($1.label) == .orderedAscending }
    }
}

// MARK: - Invite a provider (`POST /api/v1/workers/invites` with `kind: "provider"`)

private struct InviteProviderForm: View {
    let onCancel: () -> Void
    let onInvited: (String, WorkerInviteResponse) -> Void

    @Environment(Store.self) private var store
    @State private var label = ""
    @State private var draft = ProviderGrantDraft()
    @State private var ttlSeconds = 15 * 60
    @State private var busy = false
    @State private var error: String?

    private var problem: String? {
        let trimmed = label.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty { return "Name the provider (for example, yard)." }
        let labelOk = trimmed.count <= 40 && trimmed.unicodeScalars.allSatisfy {
            CharacterSet.alphanumerics.contains($0) || $0 == "." || $0 == "_" || $0 == "-"
        }
        if !labelOk { return "A provider's name is 1 to 40 letters, digits, dashes, dots, or underscores." }
        return draft.problem(providerLabel: trimmed)
    }

    var body: some View {
        let ready = problem == nil && !busy

        VStack(alignment: .leading, spacing: 10) {
            Text("Invite a provider")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(K.text)

            VStack(alignment: .leading, spacing: 4) {
                Text("Provider name").font(.system(size: 11.5)).foregroundStyle(K.muted)
                TextField("yard", text: $label)
                    .textFieldStyle(.roundedBorder)
            }

            VStack(alignment: .leading, spacing: 4) {
                Text("Pools it may offer (optional, <provider>:<template> or <template>)")
                    .font(.system(size: 11.5)).foregroundStyle(K.muted)
                TextField("yard:small, yard:gpu", text: $draft.pools)
                    .textFieldStyle(.roundedBorder)
            }

            VStack(alignment: .leading, spacing: 4) {
                Text("Projects it may run (optional)")
                    .font(.system(size: 11.5)).foregroundStyle(K.muted)
                TextField("acme/*, acme/api", text: $draft.projects)
                    .textFieldStyle(.roundedBorder)
            }

            VStack(alignment: .leading, spacing: 4) {
                Text("Roles it may run").font(.system(size: 11.5)).foregroundStyle(K.muted)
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

            HStack(spacing: 10) {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Labels (optional)").font(.system(size: 11.5)).foregroundStyle(K.muted)
                    TextField("linux, fast", text: $draft.labels)
                        .textFieldStyle(.roundedBorder)
                }
                VStack(alignment: .leading, spacing: 4) {
                    Text("Slot limit (0 = no limit)").font(.system(size: 11.5)).foregroundStyle(K.muted)
                    TextField("0", text: $draft.maxSlots)
                        .textFieldStyle(.roundedBorder)
                        .frame(width: 110)
                }
                VStack(alignment: .leading, spacing: 4) {
                    Text("Expires in").font(.system(size: 11.5)).foregroundStyle(K.muted)
                    Picker("", selection: $ttlSeconds) {
                        ForEach(providerInviteTtlOptions, id: \.seconds) { opt in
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
        let trimmedLabel = label.trimmingCharacters(in: .whitespacesAndNewlines)
        busy = true
        error = nil
        let slots = UInt32(draft.maxSlots.trimmingCharacters(in: .whitespacesAndNewlines))
        let res = await store.runBook.createInvite(
            label: trimmedLabel,
            kind: "provider",
            projects: GrantDraft.splitList(draft.projects),
            roles: PoolDraft.allRoles.filter { draft.roles.contains($0) },
            pools: ProviderGrantDraft.normalizePools(providerLabel: trimmedLabel, raw: draft.pools),
            labels: GrantDraft.splitList(draft.labels),
            maxSlots: slots,
            ttlSeconds: ttlSeconds,
            rotate: false
        )
        busy = false
        switch res {
        case let .success(invited):
            onInvited(trimmedLabel, invited)
        case let .failure(err):
            if case let .http(_, msg, _) = err {
                error = msg
            } else {
                error = "Could not create provider invite."
            }
        }
    }
}

private struct ProviderInviteCodeCard: View {
    let label: String
    let response: WorkerInviteResponse
    let onDone: () -> Void

    @Environment(Store.self) private var store

    var body: some View {
        let fingerprint = response.resolvedFingerprint
        let endpoint = response.resolvedEndpoint

        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Text("Provider invite for \(label)")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(K.text)
                Spacer()
                Text("expires \(response.expiresAt)")
                    .font(.system(size: 11, design: .monospaced))
                    .foregroundStyle(K.muted)
            }

            Text("This one-time code won't be shown again because Wheelhouse stores only its hash. Give it to provider \(label) when enrolling against this hub.")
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
                    store.toast("Copied provider invite code")
                }
                .controlSize(.small)
            }

            Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 12, verticalSpacing: 4) {
                if !fingerprint.isEmpty {
                    GridRow {
                        Text("key").font(.system(size: 11.5)).foregroundStyle(K.muted).gridColumnAlignment(.trailing)
                        Text(fingerprint)
                            .font(.system(size: 11, design: .monospaced))
                            .foregroundStyle(K.text2)
                            .textSelection(.enabled)
                    }
                }
                GridRow {
                    Text("server").font(.system(size: 11.5)).foregroundStyle(K.muted).gridColumnAlignment(.trailing)
                    Text(endpoint.isEmpty ? "this hub's tailnet address" : endpoint)
                        .font(.system(size: 11.5, design: .monospaced))
                        .foregroundStyle(K.text2)
                        .textSelection(.enabled)
                }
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

// MARK: - Provider card

private enum ProviderPanelMode: Equatable {
    case action(WorkerAction)
    case editGrant
}

private struct ProviderCard: View {
    let provider: ProviderView
    let sandboxes: [WorkerView]
    let isExpanded: Bool
    let onToggle: () -> Void
    let onOpenRun: (String) -> Void

    @Environment(Store.self) private var store
    @State private var mode: ProviderPanelMode?

    var body: some View {
        let healthSummary = provider.health?.summary
        VStack(alignment: .leading, spacing: 10) {
            Button(action: onToggle) {
                VStack(alignment: .leading, spacing: 4) {
                    HStack(spacing: 8) {
                        Image(systemName: isExpanded ? "chevron.down" : "chevron.right")
                            .font(.system(size: 10, weight: .semibold))
                            .foregroundStyle(K.muted)
                            .frame(width: 12)
                        Text(provider.label)
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(K.text)
                            .lineLimit(1)
                        Chip(text: provider.state.rawValue, color: K.execution(provider.tone))
                        if let healthSummary {
                            ForEach(healthSummary.chips) { ch in
                                Chip(text: ch.label, color: K.execution(ch.tone))
                                    .help(ch.help)
                            }
                        }
                        ForEach(provider.pools) { pool in
                            Chip(text: pool.name, color: K.accent)
                        }
                        Spacer(minLength: 8)
                        Text("\(sandboxes.count) \(sandboxes.count == 1 ? "sandbox" : "sandboxes")")
                            .font(.system(size: 11.5).monospacedDigit())
                            .foregroundStyle(K.muted)
                    }
                    Text(summaryLine)
                        .font(.system(size: 11.5))
                        .foregroundStyle(K.muted)
                        .lineLimit(2)
                        .padding(.leading, 20)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if isExpanded {
                VStack(alignment: .leading, spacing: 10) {
                    if provider.state == .quarantined {
                        Callout(tone: .error) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Quarantined").font(.system(size: 12.5, weight: .semibold)).foregroundStyle(K.text)
                                Text(provider.quarantineReason ?? "Contradictory evidence. Revoke this provider and re-enroll it with a fresh invite.")
                                    .font(.system(size: 12))
                                    .foregroundStyle(K.text2)
                            }
                        }
                    }

                    if let healthSummary, !healthSummary.banners.isEmpty {
                        ForEach(healthSummary.banners) { banner in
                            Callout(tone: banner.tone == .error ? .error : .blocked) {
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(banner.headline)
                                        .font(.system(size: 12.5, weight: .semibold))
                                        .foregroundStyle(K.text)
                                    Text(banner.detail)
                                        .font(.system(size: 12))
                                        .foregroundStyle(K.text2)
                                        .fixedSize(horizontal: false, vertical: true)
                                }
                            }
                        }
                    }

                    factsGrid
                    offeredPoolsSection
                    sandboxesSection
                    if !provider.attempts.isEmpty {
                        attemptsSection
                    }
                    actionsArea
                }
                .padding(.leading, 20)
                .padding(.top, 2)
            }
        }
        .padding(.vertical, 4)
    }

    private var summaryLine: String {
        var seen = "seen: \(provider.seenWords)"
        if provider.observation.isUnreachable, let last = provider.lastSeenAt {
            seen += ", last heard \(agoLong(last))"
        }
        let poolsWord = "\(provider.pools.count) \(provider.pools.count == 1 ? "pool" : "pools")"
        let slotsWord = (provider.grant.maxSlots == 0 || provider.grant.maxSlots >= UInt32.max)
            ? "no slot limit"
            : "max \(provider.grant.maxSlots) slots"
        return [provider.kind, seen, poolsWord, slotsWord].joined(separator: " · ")
    }

    private var factsGrid: some View {
        Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 12, verticalSpacing: 4) {
            if let health = provider.health {
                let summary = health.summary
                GridRow {
                    Text("health")
                        .font(.system(size: 11.5))
                        .foregroundStyle(K.muted)
                        .gridColumnAlignment(.trailing)
                    HStack(spacing: 6) {
                        ForEach(summary.chips) { ch in
                            Chip(text: ch.label, color: K.execution(ch.tone))
                                .help(ch.help)
                        }
                        if health.codexAuth == "ok" {
                            Chip(text: "Codex auth OK", color: K.working)
                        }
                        if health.tailscaleSocks5Ok == true {
                            Chip(text: "Tailscale SOCKS5 OK", color: K.working)
                        }
                        if let checked = health.checkedAt {
                            Text("checked \(agoLong(checked))")
                                .font(.system(size: 11))
                                .foregroundStyle(K.muted)
                        }
                    }
                }
            }
            factRow("kind", "\(provider.kind) · trust \(provider.grant.trust) · rev \(provider.revision) · enrollment \(provider.enrollment)")
            if !provider.grant.pools.isEmpty {
                factRow("grant pools", provider.grant.pools.joined(separator: ", "))
            }
            if !provider.grant.labels.isEmpty {
                factRow("labels", provider.grant.labels.joined(separator: ", "))
            }
            if !provider.grant.projects.isEmpty {
                factRow("projects", provider.grant.projects.joined(separator: ", "))
            }
            if !provider.grant.roles.isEmpty {
                factRow("roles", provider.grant.roles.joined(separator: ", "))
            }
            factRow("link", linkDetail)
            factRow("heard", provider.lastSeenAt.map(agoLong) ?? (provider.observation.isCurrent ? "just now" : "never"))
            factRow("provider", provider.provider, mono: true)
        }
    }

    private var linkDetail: String {
        guard let link = provider.link else { return "not connected" }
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
    private var offeredPoolsSection: some View {
        VStack(alignment: .leading, spacing: 5) {
            Text("Offered pools").sectionLabel()
            if provider.pools.isEmpty {
                Text("No pools currently advertised.")
                    .font(.system(size: 12))
                    .foregroundStyle(K.muted)
            } else {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(provider.pools) { pool in
                        VStack(alignment: .leading, spacing: 2) {
                            HStack(spacing: 8) {
                                Text(pool.name)
                                    .font(.system(size: 12, weight: .medium, design: .monospaced))
                                    .foregroundStyle(K.text)
                                Spacer(minLength: 4)
                                Text("rev \(pool.revision)")
                                    .font(.system(size: 10.5, design: .monospaced))
                                    .foregroundStyle(.tertiary)
                            }
                            if let offer = pool.offer {
                                Text(offer.summaryText)
                                    .font(.system(size: 11.5))
                                    .foregroundStyle(K.muted)
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                        }
                        .padding(.horizontal, 8)
                        .padding(.vertical, 5)
                        .background(K.recessed, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                    }
                }
            }
        }
    }

    @ViewBuilder
    private var sandboxesSection: some View {
        VStack(alignment: .leading, spacing: 5) {
            Text("Active sandboxes").sectionLabel()
            if sandboxes.isEmpty {
                Text("No sandboxes running right now.")
                    .font(.system(size: 12))
                    .foregroundStyle(K.muted)
            } else {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(sandboxes) { sb in
                        Button {
                            WorkersNav.shared.selectedWorkerId = sb.worker
                            UserDefaults.standard.set("workers", forKey: "settingsTab")
                        } label: {
                            HStack(spacing: 8) {
                                Text(sb.label)
                                    .font(.system(size: 12, weight: .medium, design: .monospaced))
                                    .foregroundStyle(K.link)
                                Chip(text: sb.state.rawValue, color: K.execution(sb.tone))
                                Text(sb.slotsWords)
                                    .font(.system(size: 11.5))
                                    .foregroundStyle(K.muted)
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
                        .help("Open \(sb.label) in Settings › Workers")
                    }
                }
            }
        }
    }

    @ViewBuilder
    private var attemptsSection: some View {
        VStack(alignment: .leading, spacing: 5) {
            Text("Live attempts").sectionLabel()
            VStack(alignment: .leading, spacing: 4) {
                ForEach(provider.attempts) { a in
                    Button { onOpenRun(a.attempt.run) } label: {
                        HStack(spacing: 8) {
                            Text(a.alias)
                                .font(.system(size: 12, weight: .medium, design: .monospaced))
                                .foregroundStyle(K.link)
                            Chip(text: a.phase.rawValue.replacingOccurrences(of: "_", with: " "), color: K.working)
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

    @ViewBuilder
    private var actionsArea: some View {
        let actions = provider.allowedActions
        let canEditGrant = provider.state != .revoked

        if !actions.isEmpty || canEditGrant {
            if store.runBook.resnapshotting {
                Text("Syncing with the hub…").font(.system(size: 11.5)).foregroundStyle(K.muted)
            } else if case let .action(action) = mode {
                ProviderCommandForm(provider: provider, action: action, onBack: { mode = nil }, onDone: { mode = nil })
                    .id("\(provider.provider):\(action.rawValue)")
            } else if mode == .editGrant {
                ProviderGrantForm(provider: provider, onBack: { mode = nil }, onDone: { mode = nil })
                    .id("\(provider.provider):grant")
            } else {
                HStack(spacing: 8) {
                    if canEditGrant {
                        Button("Edit grant") { mode = .editGrant }
                            .controlSize(.small)
                    }
                    ForEach(actions) { action in
                        let view = provider.actionView(action)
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
}

// MARK: - Edit provider grant form (`expected_revision`)

private struct ProviderGrantForm: View {
    let provider: ProviderView
    let onBack: () -> Void
    let onDone: () -> Void

    @Environment(Store.self) private var store
    @State private var currentProvider: ProviderView
    @State private var draft: ProviderGrantDraft
    @State private var busy = false
    @State private var outcome: ProviderCommandOutcome?
    @State private var commandIds = StableCommandId()

    init(provider: ProviderView, onBack: @escaping () -> Void, onDone: @escaping () -> Void) {
        self.provider = provider
        self.onBack = onBack
        self.onDone = onDone
        _currentProvider = State(initialValue: provider)
        _draft = State(initialValue: ProviderGrantDraft.from(provider.grant))
    }

    var body: some View {
        let problem = draft.problem(providerLabel: currentProvider.label)
        let ready = problem == nil && !busy

        VStack(alignment: .leading, spacing: 9) {
            Text("Edit grant for \(currentProvider.label)")
                .font(.system(size: 12.5, weight: .semibold))
                .foregroundStyle(K.text)

            if case let .stale(msg, fresh) = outcome {
                Callout(tone: .blocked) {
                    Text(fresh != nil ? "\(msg) Loaded rev \(fresh!.revision); review and save again." : msg)
                        .font(.system(size: 12))
                        .foregroundStyle(K.text)
                }
            } else if case let .refused(_, msg) = outcome {
                Text(msg).font(.system(size: 12)).foregroundStyle(K.error)
            } else if case let .unknown(msg) = outcome {
                Text(msg).font(.system(size: 12)).foregroundStyle(K.blocked)
            }

            VStack(alignment: .leading, spacing: 4) {
                Text("Allowed pools (\(currentProvider.label):<template> or <template>)")
                    .font(.system(size: 11.5)).foregroundStyle(K.muted)
                TextField("\(currentProvider.label):small", text: $draft.pools)
                    .textFieldStyle(.roundedBorder)
            }

            VStack(alignment: .leading, spacing: 4) {
                Text("Projects")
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

            HStack(spacing: 10) {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Labels").font(.system(size: 11.5)).foregroundStyle(K.muted)
                    TextField("linux, gpu", text: $draft.labels)
                        .textFieldStyle(.roundedBorder)
                }
                VStack(alignment: .leading, spacing: 4) {
                    Text("Slot limit (0 = no limit)").font(.system(size: 11.5)).foregroundStyle(K.muted)
                    TextField("0", text: $draft.maxSlots)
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
        let pools = ProviderGrantDraft.normalizePools(providerLabel: currentProvider.label, raw: draft.pools)
        let projects = GrantDraft.splitList(draft.projects)
        let roles = PoolDraft.allRoles.filter { draft.roles.contains($0) }
        let labels = GrantDraft.splitList(draft.labels)
        let slots = UInt32(draft.maxSlots.trimmingCharacters(in: .whitespacesAndNewlines)) ?? 0
        let key = "pgrant|\(currentProvider.provider)|\(currentProvider.revision)|\(projects.joined(separator: ","))|\(roles.joined(separator: ","))|\(pools.joined(separator: ","))|\(labels.joined(separator: ","))|\(slots)|\(draft.reason)"
        let cmdId = commandIds.id(for: key)
        let res = await store.runBook.sendProviderGrantCommand(
            provider: currentProvider,
            projects: projects,
            roles: roles,
            pools: pools,
            labels: labels,
            maxSlots: slots,
            reason: draft.reason,
            commandId: cmdId
        )
        busy = false
        switch res {
        case let .done(updated):
            store.toast("Updated grant for \(updated.label)")
            Task { await store.runBook.refreshPools() }
            onDone()
        case let .stale(_, fresh):
            if let fresh {
                currentProvider = fresh
                draft = ProviderGrantDraft.from(fresh.grant)
            }
            outcome = res
        case .refused, .unknown:
            outcome = res
        }
    }
}

// MARK: - Provider Drain / Undrain / Revoke form (`expected_revision`)

private struct ProviderCommandForm: View {
    let provider: ProviderView
    let action: WorkerAction
    let onBack: () -> Void
    let onDone: () -> Void

    @Environment(Store.self) private var store
    @State private var currentProvider: ProviderView
    @State private var reason = ""
    @State private var busy = false
    @State private var outcome: ProviderCommandOutcome?
    @State private var commandIds = StableCommandId()

    init(provider: ProviderView, action: WorkerAction, onBack: @escaping () -> Void, onDone: @escaping () -> Void) {
        self.provider = provider
        self.action = action
        self.onBack = onBack
        self.onDone = onDone
        _currentProvider = State(initialValue: provider)
    }

    var body: some View {
        let view = currentProvider.actionView(action)
        let ready = action.isReady(reason: reason) && !busy

        VStack(alignment: .leading, spacing: 8) {
            if case let .stale(msg, fresh) = outcome {
                Callout(tone: .blocked) {
                    Text(fresh != nil ? "\(msg) Loaded rev \(fresh!.revision)." : "\(msg) Reading it again failed: close and reopen this provider.")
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
                TextField(action == .revoke ? "Decommissioned provider" : "Why", text: $reason)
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
                    Button(busy ? "Sending…" : "Revoke \(currentProvider.label)", role: .destructive) {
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
        let key = "pcmd|\(currentProvider.provider)|\(currentProvider.revision)|\(action.rawValue)|\(reason.trimmingCharacters(in: .whitespacesAndNewlines))"
        let cmdId = commandIds.id(for: key)
        let res = await store.runBook.sendProviderCommand(
            provider: currentProvider,
            action: action,
            reason: reason,
            commandId: cmdId
        )
        busy = false
        switch res {
        case let .done(updated):
            store.reload()
            let doneWord: String = switch action {
            case .drain: "\(updated.label) is draining: it gets no new sandbox placements."
            case .undrain: "\(updated.label) takes sandboxes again."
            case .revoke: "\(updated.label) is revoked."
            }
            store.toast(doneWord)
            onDone()
        case let .stale(_, fresh):
            if let fresh { currentProvider = fresh }
            outcome = res
        case .refused, .unknown:
            outcome = res
        }
    }
}
