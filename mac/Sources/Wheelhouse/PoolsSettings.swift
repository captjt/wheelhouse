import SwiftUI

// Settings › Pools:
// Host pools (add, edit, remove, clickable members -> Settings › Workers) and
// read-only provider pools with their offers.

struct PoolsSettings: View {
    @Environment(Store.self) private var store
    @State private var adding = false
    @State private var editing: String?
    @State private var removing: String?

    var body: some View {
        let hostPools = store.runBook.hostPools
        let providerPools = store.runBook.providerPools

        Form {
            Section {
                Text("Named groups of workers a run can target. Host pools group your Macs by their grants; provider pools come from elastic sandbox providers.")
                    .font(.system(size: 12))
                    .foregroundStyle(K.muted)

                if adding {
                    PoolEditorForm(
                        initial: PoolDraft(),
                        editing: false,
                        expectedRevision: nil,
                        onCancel: { adding = false },
                        onDone: {
                            adding = false
                            Task { await store.runBook.refreshPools() }
                        }
                    )
                }

                if store.runBook.resnapshotting {
                    HStack(spacing: 8) {
                        ProgressView().controlSize(.small)
                        Text("Syncing pools from the hub…")
                            .font(.system(size: 12))
                            .foregroundStyle(K.muted)
                    }
                } else if hostPools.isEmpty && !adding {
                    Text("No host pools yet. Add a host pool to group workers by name.")
                        .font(.system(size: 12))
                        .foregroundStyle(K.muted)
                } else {
                    ForEach(hostPools) { pool in
                        HostPoolRow(
                            pool: pool,
                            isEditing: editing == pool.name,
                            isRemoving: removing == pool.name,
                            onEdit: {
                                adding = false
                                removing = nil
                                editing = pool.name
                            },
                            onRemove: {
                                adding = false
                                editing = nil
                                removing = pool.name
                            },
                            onCancel: {
                                editing = nil
                                removing = nil
                            },
                            onDone: {
                                editing = nil
                                removing = nil
                                Task { await store.runBook.refreshPools() }
                            }
                        )
                    }
                }
            } header: {
                HStack {
                    Text("Host pools")
                    Spacer()
                    if !adding {
                        Button("Add host pool") {
                            editing = nil
                            removing = nil
                            adding = true
                        }
                        .controlSize(.small)
                    }
                }
            }

            if !providerPools.isEmpty {
                Section {
                    ForEach(providerPools) { pool in
                        ProviderPoolRow(pool: pool)
                    }
                } header: {
                    HStack {
                        Text("Provider pools")
                        Spacer()
                        Text("\(providerPools.count)")
                            .font(.system(size: 11.5))
                            .foregroundStyle(K.muted)
                    }
                }
            }
        }
        .formStyle(.grouped)
        .frame(width: 680, height: 560)
        .task {
            while !Task.isCancelled {
                await store.runBook.refreshPools()
                try? await Task.sleep(for: .seconds(30))
            }
        }
    }
}

private struct HostPoolRow: View {
    let pool: PoolView
    let isEditing: Bool
    let isRemoving: Bool
    let onEdit: () -> Void
    let onRemove: () -> Void
    let onCancel: () -> Void
    let onDone: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                Text(pool.name)
                    .font(.system(size: 13, weight: .semibold, design: .monospaced))
                    .foregroundStyle(K.text)
                Chip(text: "host", color: K.progress)
                Text("\(pool.members.count == 1 ? "1 member" : "\(pool.members.count) members") · rev \(pool.revision)")
                    .font(.system(size: 11.5))
                    .foregroundStyle(K.muted)
                Spacer(minLength: 8)
                if !isEditing && !isRemoving {
                    Button("Edit", action: onEdit)
                        .controlSize(.small)
                    Button(role: .destructive, action: onRemove) {
                        Text("Remove").foregroundStyle(K.error)
                    }
                    .controlSize(.small)
                }
            }

            if let desc = pool.description, !desc.isEmpty {
                Text(desc)
                    .font(.system(size: 12))
                    .foregroundStyle(K.text2)
            }

            Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 12, verticalSpacing: 4) {
                GridRow {
                    Text("projects").font(.system(size: 11.5)).foregroundStyle(K.muted).gridColumnAlignment(.trailing)
                    Text(pool.projects.isEmpty ? "any project" : pool.projects.joined(separator: ", "))
                        .font(.system(size: 12))
                        .foregroundStyle(pool.projects.isEmpty ? K.muted : K.text2)
                }
                GridRow {
                    Text("roles").font(.system(size: 11.5)).foregroundStyle(K.muted).gridColumnAlignment(.trailing)
                    Text(pool.roles.isEmpty ? "any role" : pool.roles.joined(separator: ", "))
                        .font(.system(size: 12))
                        .foregroundStyle(pool.roles.isEmpty ? K.muted : K.text2)
                }
                GridRow {
                    Text("members").font(.system(size: 11.5)).foregroundStyle(K.muted).gridColumnAlignment(.trailing)
                    if pool.members.isEmpty {
                        Text("none yet: add this pool in a worker's grant")
                            .font(.system(size: 12))
                            .foregroundStyle(K.muted)
                    } else {
                        HStack(spacing: 6) {
                            ForEach(pool.members, id: \.worker) { m in
                                Button {
                                    WorkersNav.shared.selectedWorkerId = m.worker
                                    UserDefaults.standard.set("workers", forKey: "settingsTab")
                                } label: {
                                    Chip(
                                        text: m.state == .active ? m.label : "\(m.label) · \(m.state.rawValue)",
                                        color: memberColor(m.state)
                                    )
                                }
                                .buttonStyle(.plain)
                                .help("Open \(m.label) in Settings › Workers")
                            }
                        }
                    }
                }
            }

            if isEditing {
                PoolEditorForm(
                    initial: PoolDraft.from(pool),
                    editing: true,
                    expectedRevision: pool.revision,
                    onCancel: onCancel,
                    onDone: onDone
                )
            }

            if isRemoving {
                PoolRemoveForm(pool: pool, onCancel: onCancel, onDone: onDone)
            }
        }
        .padding(.vertical, 4)
    }

    private func memberColor(_ state: WorkerState) -> Color {
        switch state {
        case .active: K.working
        case .draining: K.progress
        case .quarantined, .revoked: K.error
        case .other: K.muted
        }
    }
}

private struct ProviderPoolRow: View {
    let pool: PoolView

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Text(pool.name)
                    .font(.system(size: 13, weight: .semibold, design: .monospaced))
                    .foregroundStyle(K.text)
                Chip(text: "provider", color: K.accent)
                if let provider = pool.provider {
                    Button {
                        ProvidersNav.shared.selectedProviderId = provider
                        UserDefaults.standard.set("providers", forKey: "settingsTab")
                    } label: {
                        Text(provider)
                            .font(.system(size: 11.5, weight: .medium))
                            .foregroundStyle(K.link)
                    }
                    .buttonStyle(.plain)
                    .help("Open \(provider) in Settings › Providers")
                }
                Spacer(minLength: 4)
                Text("rev \(pool.revision)")
                    .font(.system(size: 11, design: .monospaced))
                    .foregroundStyle(.tertiary)
            }
            if let desc = pool.description, !desc.isEmpty {
                Text(desc)
                    .font(.system(size: 12))
                    .foregroundStyle(K.text2)
            }
            Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 12, verticalSpacing: 4) {
                GridRow {
                    Text("projects").font(.system(size: 11.5)).foregroundStyle(K.muted).gridColumnAlignment(.trailing)
                    Text(pool.projects.isEmpty ? "any project" : pool.projects.joined(separator: ", "))
                        .font(.system(size: 12))
                        .foregroundStyle(pool.projects.isEmpty ? K.muted : K.text2)
                }
                GridRow {
                    Text("roles").font(.system(size: 11.5)).foregroundStyle(K.muted).gridColumnAlignment(.trailing)
                    Text(pool.roles.isEmpty ? "any role" : pool.roles.joined(separator: ", "))
                        .font(.system(size: 12))
                        .foregroundStyle(pool.roles.isEmpty ? K.muted : K.text2)
                }
                if let offer = pool.offer {
                    GridRow {
                        Text("offer").font(.system(size: 11.5)).foregroundStyle(K.muted).gridColumnAlignment(.trailing)
                        Text(offer.summaryText)
                            .font(.system(size: 12))
                            .foregroundStyle(K.text2)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
            }
        }
        .padding(.vertical, 4)
    }
}

private struct PoolEditorForm: View {
    let initial: PoolDraft
    let editing: Bool
    let expectedRevision: UInt64?
    let onCancel: () -> Void
    let onDone: () -> Void

    @Environment(Store.self) private var store
    @State private var draft: PoolDraft
    @State private var pinnedRevision: UInt64?
    @State private var busy = false
    @State private var error: String?
    @State private var stale = false
    @State private var commandIds = StableCommandId()

    init(initial: PoolDraft, editing: Bool, expectedRevision: UInt64?, onCancel: @escaping () -> Void, onDone: @escaping () -> Void) {
        self.initial = initial
        self.editing = editing
        self.expectedRevision = expectedRevision
        self.onCancel = onCancel
        self.onDone = onDone
        _draft = State(initialValue: initial)
        _pinnedRevision = State(initialValue: expectedRevision)
    }

    var body: some View {
        let problem = draft.problem(editing: editing)
        let ready = problem == nil && !busy

        VStack(alignment: .leading, spacing: 10) {
            Text(editing ? "Edit pool \(draft.name)" : "New host pool")
                .font(.system(size: 12.5, weight: .semibold))
                .foregroundStyle(K.text)

            if !editing {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Name (lowercase letters, digits, dashes)")
                        .font(.system(size: 11.5)).foregroundStyle(K.muted)
                    TextField("mac", text: $draft.name)
                        .textFieldStyle(.roundedBorder)
                        .font(.system(size: 12.5, design: .monospaced))
                }
            }

            VStack(alignment: .leading, spacing: 4) {
                Text("Description (optional)")
                    .font(.system(size: 11.5)).foregroundStyle(K.muted)
                TextField("Fast build Macs", text: $draft.description)
                    .textFieldStyle(.roundedBorder)
            }

            VStack(alignment: .leading, spacing: 4) {
                Text("Projects (optional, empty means any project)")
                    .font(.system(size: 11.5)).foregroundStyle(K.muted)
                TextField("acme/*, acme/api", text: $draft.projects)
                    .textFieldStyle(.roundedBorder)
            }

            VStack(alignment: .leading, spacing: 4) {
                Text("Roles (optional, empty means any role)")
                    .font(.system(size: 11.5)).foregroundStyle(K.muted)
                HStack(spacing: 10) {
                    ForEach(PoolDraft.allRoles, id: \.self) { role in
                        Toggle(role, isOn: Binding(
                            get: { draft.roles.contains(role) },
                            set: { on in
                                if on { draft.roles.insert(role) } else { draft.roles.remove(role) }
                            }
                        ))
                        .toggleStyle(.checkbox)
                        .font(.system(size: 12))
                    }
                }
            }

            if let error {
                VStack(alignment: .leading, spacing: 4) {
                    Text(error).font(.system(size: 12)).foregroundStyle(stale ? K.blocked : K.error)
                    if stale, let fresh = store.runBook.pools[draft.name] {
                        Button("Load rev \(fresh.revision) and review") {
                            draft = PoolDraft.from(fresh)
                            pinnedRevision = fresh.revision
                            self.error = nil
                            stale = false
                        }
                        .controlSize(.small)
                    }
                }
            } else if let problem {
                Text(problem).font(.system(size: 11.5)).foregroundStyle(K.muted)
            }

            HStack(spacing: 8) {
                Button("Cancel", action: onCancel)
                    .controlSize(.small)
                    .disabled(busy)
                Spacer()
                Button(busy ? "Saving…" : (editing ? "Save changes" : "Add pool")) {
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
        stale = false
        let key = "pool|\(editing)|\(pinnedRevision.map(String.init) ?? "-")|\(draft.name)|\(draft.description)|\(draft.projects)|\(draft.roles.sorted().joined(separator: ","))"
        let cmdId = commandIds.id(for: key)
        let res = await store.runBook.putPool(draft: draft, expectedRevision: pinnedRevision, editing: editing, commandId: cmdId)
        busy = false
        switch res {
        case .done:
            store.toast(editing ? "Saved pool \(draft.name)" : "Added pool \(draft.name)")
            onDone()
        case let .stale(msg):
            stale = true
            error = msg
        case let .refused(_, msg), let .unknown(msg):
            error = msg
        }
    }
}

private struct PoolRemoveForm: View {
    let pool: PoolView
    let onCancel: () -> Void
    let onDone: () -> Void

    @Environment(Store.self) private var store
    @State private var busy = false
    @State private var error: String?
    @State private var commandIds = StableCommandId()

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("Remove host pool \(pool.name)?")
                .font(.system(size: 12.5, weight: .semibold))
                .foregroundStyle(K.text)
            Text("Runs targeting pool \(pool.name) will no longer match. Existing workers keep running.")
                .font(.system(size: 11.5))
                .foregroundStyle(K.muted)
            if let error {
                Text(error).font(.system(size: 12)).foregroundStyle(K.error)
            }
            HStack(spacing: 8) {
                Button("Back", action: onCancel)
                    .controlSize(.small)
                    .disabled(busy)
                Spacer()
                Button(busy ? "Removing…" : "Remove \(pool.name)", role: .destructive) {
                    Task { await remove() }
                }
                .buttonStyle(.borderedProminent)
                .tint(K.error)
                .controlSize(.small)
                .disabled(busy)
            }
        }
        .padding(10)
        .background(K.elev, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 8, style: .continuous).strokeBorder(K.error.opacity(0.35)))
    }

    private func remove() async {
        guard !busy else { return }
        busy = true
        error = nil
        let cmdId = commandIds.id(for: "rmpool|\(pool.name)|\(pool.revision)")
        let res = await store.runBook.deletePool(name: pool.name, expectedRevision: pool.revision, commandId: cmdId)
        busy = false
        switch res {
        case .done:
            store.toast("Removed pool \(pool.name)")
            onDone()
        case let .stale(msg), let .refused(_, msg), let .unknown(msg):
            error = msg
        }
    }
}
