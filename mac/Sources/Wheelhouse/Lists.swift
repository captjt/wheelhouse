import SwiftUI

/// A list beside its detail, with a divider you drag. Its width is kept.
struct SplitPane<L: View, D: View>: View {
    @AppStorage("listWidth") private var width: Double = 380
    @State private var start: Double?
    @ViewBuilder var list: L
    @ViewBuilder var detail: D

    var body: some View {
        HStack(spacing: 0) {
            list.frame(width: width)
            Rectangle().fill(K.line).frame(width: 1)
                .overlay {
                    Color.clear.frame(width: 9).contentShape(Rectangle())
                        .onHover { inside in inside ? NSCursor.resizeLeftRight.push() : NSCursor.pop() }
                        .gesture(DragGesture(minimumDistance: 1, coordinateSpace: .global)
                            .onChanged { v in
                                if start == nil { start = width }
                                width = min(max((start ?? width) + v.translation.width, 280), 640)
                            }
                            .onEnded { _ in start = nil })
                }
                .zIndex(1)
            detail.frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }
}

// ---- grouping ----

struct DocketGroup: Identifiable {
    let id: String
    let label: String
    let live: LiveState?
    let status: Status?
    let session: String?
    var repo: String? = nil
    let items: [Docket]
}

func groupDockets(_ list: [Docket], by: GroupBy, state: HubState? = nil) -> [DocketGroup] {
    switch by {
    case .status:
        return [Status.in_progress, .todo, .done, .dropped].map { s in
            DocketGroup(id: s.rawValue, label: s.label, live: nil, status: s, session: nil, items: list.filter { $0.status == s })
        }.filter { !$0.items.isEmpty }
    case .session:
        let m = Dictionary(grouping: list) { $0.agent?.rexSession.isEmpty == false ? $0.agent!.rexSession : "By hand" }
        return m.keys.sorted().map { k in DocketGroup(id: k, label: k, live: nil, status: nil, session: k, items: m[k]!) }
    case .repo:
        let noRepo = "No repo"
        let m = Dictionary(grouping: list) { UiPrefs.docketRepo($0, state: state) ?? noRepo }
        let keys = m.keys.sorted { a, b in
            if a == noRepo { return false }
            if b == noRepo { return true }
            return a.localizedCaseInsensitiveCompare(b) == .orderedAscending
        }
        return keys.map { k in
            DocketGroup(id: "repo:\(k)", label: k, live: nil, status: nil, session: nil, repo: k == noRepo ? nil : k, items: m[k]!)
        }
    case .none:
        return list.isEmpty ? [] : [DocketGroup(id: "all", label: "All", live: nil, status: nil, session: nil, items: list)]
    case .attention:
        let tests: [(String, String, LiveState?, Status?, (Docket) -> Bool)] = [
            ("blocked", "Needs you", .blocked, nil, { UiPrefs.docketNeedsYou($0, state: state) }),
            ("error", "Failed", .error, nil, { $0.effectiveLive?.state == .error }),
            ("working", "Working", .working, nil, { $0.effectiveLive?.state == .working || $0.effectiveLive?.state == .starting }),
            ("done", "Finished, your move", .done, nil, { $0.effectiveLive?.state == .done }),
            ("idle", "Idle", .idle, nil, { $0.effectiveLive != nil }),
            ("todo", "To do", nil, .todo, { $0.isOpen }),
            ("closed", "Done", nil, .done, { $0.status == .done }),
            ("dropped", "Dropped", nil, .dropped, { _ in true }),
        ]
        var buckets = Array(repeating: [Docket](), count: tests.count)
        for d in list {
            let i = tests.firstIndex { $0.4(d) } ?? tests.count - 1
            buckets[i].append(d)
        }
        return tests.indices.compactMap { i in
            buckets[i].isEmpty ? nil : DocketGroup(id: tests[i].0, label: tests[i].1, live: tests[i].2, status: tests[i].3, session: nil, items: buckets[i])
        }
    }
}

/// A group's header that folds it: a chevron, then its label.
struct FoldHeader<L: View>: View {
    let folded: Bool
    let toggle: () -> Void
    @ViewBuilder var label: L
    var body: some View {
        let prefs = UiPrefs.shared
        Button(action: toggle) {
            HStack(spacing: 6) {
                Image(systemName: "chevron.right").font(.system(size: 9, weight: .bold)).foregroundStyle(K.faint).rotationEffect(.degrees(folded ? 0 : 90))
                label
                Spacer()
            }
            .frame(minHeight: prefs.metrics.groupHeight)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }
}

struct GroupHeader: View {
    let g: DocketGroup
    var body: some View {
        let fs = UiPrefs.shared.desktop.fontSize
        HStack(spacing: 7) {
            if let l = g.live {
                LiveIcon(state: l, size: 13)
            } else if let s = g.status {
                StatusIcon(status: s, size: 13)
            } else if let s = g.session {
                SessionIcon(name: s, size: 14)
            } else if g.repo != nil {
                Image(systemName: "folder").font(.system(size: 11.5)).foregroundStyle(K.muted)
            }
            Text(g.label).font(.system(size: fs.scaled(12), weight: .semibold)).foregroundStyle(K.text)
            Text("\(g.items.count)").font(.system(size: fs.scaled(11.5))).foregroundStyle(.tertiary)
        }
    }
}

// ---- Display popover ----

/// Linear-style Display popover syncing layout, grouping, ordering, density,
/// font size, and row fields through `UiPrefs.shared`.
struct DisplayPopover: View {
    var showLayout: Bool = true
    var layoutBinding: Binding<UiListLayout>? = nil
    var groupByBinding: Binding<GroupBy>? = nil
    var orderByBinding: Binding<UiOrderBy>? = nil
    var onReset: (() -> Void)? = nil

    @State private var open = false

    private var layout: Binding<UiListLayout> {
        layoutBinding ?? Binding(
            get: { UiPrefs.shared.desktop.listLayout },
            set: { v in Task { await UiPrefs.shared.saveDesktop(["list_layout": v.rawValue]) } }
        )
    }

    private var groupBy: Binding<GroupBy> {
        groupByBinding ?? Binding(
            get: { UiPrefs.shared.desktop.groupBy },
            set: { v in Task { await UiPrefs.shared.saveDesktop(["group_by": v.rawValue]) } }
        )
    }

    private var orderBy: Binding<UiOrderBy> {
        orderByBinding ?? Binding(
            get: { UiPrefs.shared.desktop.orderBy },
            set: { v in Task { await UiPrefs.shared.saveDesktop(["order_by": v.rawValue]) } }
        )
    }

    private var density: Binding<UiDensity> {
        Binding(
            get: { UiPrefs.shared.desktop.density },
            set: { v in Task { await UiPrefs.shared.saveDesktop(["density": v.rawValue]) } }
        )
    }

    private var fontSize: Binding<UiFontSize> {
        Binding(
            get: { UiPrefs.shared.desktop.fontSize },
            set: { v in Task { await UiPrefs.shared.saveDesktop(["font_size": v.rawValue]) } }
        )
    }

    var body: some View {
        Button { open.toggle() } label: {
            Label("Display", systemImage: "slider.horizontal.3")
        }
        .help("Display options: layout, grouping, ordering, density, font size, and row fields")
        .popover(isPresented: $open, arrowEdge: .bottom) {
            popoverBody
        }
        .onReceive(NotificationCenter.default.publisher(for: .snapshotDisplay)) { n in
            open = (n.object as? Bool) ?? false
        }
    }

    private var popoverBody: some View {
        let activeFields = Set(UiPrefs.shared.desktop.rowFields)
        return VStack(alignment: .leading, spacing: 12) {
            if showLayout {
                HStack {
                    Text("Layout").font(.system(size: 12, weight: .medium)).foregroundStyle(.secondary)
                    Spacer()
                    Picker("Layout", selection: layout) {
                        Label("List", systemImage: "list.bullet").tag(UiListLayout.list)
                        Label("Board", systemImage: "rectangle.split.3x1").tag(UiListLayout.board)
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()
                    .frame(width: 150)
                }
            }

            HStack {
                Text("Grouping").font(.system(size: 12, weight: .medium)).foregroundStyle(.secondary)
                Spacer()
                Picker("Grouping", selection: groupBy) {
                    ForEach(GroupBy.allCases, id: \.rawValue) { g in
                        Text(g.label).tag(g)
                    }
                }
                .labelsHidden()
                .frame(width: 150)
            }

            HStack {
                Text("Ordering").font(.system(size: 12, weight: .medium)).foregroundStyle(.secondary)
                Spacer()
                Picker("Ordering", selection: orderBy) {
                    ForEach(UiOrderBy.allCases, id: \.rawValue) { o in
                        Text(o.label).tag(o)
                    }
                }
                .labelsHidden()
                .frame(width: 150)
            }

            Divider()

            VStack(alignment: .leading, spacing: 6) {
                Text("Density").font(.system(size: 12, weight: .medium)).foregroundStyle(.secondary)
                Picker("Density", selection: density) {
                    ForEach(UiDensity.allCases, id: \.rawValue) { d in
                        Text(d.label).tag(d)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
            }

            VStack(alignment: .leading, spacing: 6) {
                Text("Font size").font(.system(size: 12, weight: .medium)).foregroundStyle(.secondary)
                Picker("Font size", selection: fontSize) {
                    ForEach(UiFontSize.allCases, id: \.rawValue) { f in
                        Text(f.label).tag(f)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
            }

            Divider()

            VStack(alignment: .leading, spacing: 6) {
                Text("Row fields").font(.system(size: 12, weight: .medium)).foregroundStyle(.secondary)
                LazyVGrid(columns: Array(repeating: GridItem(.flexible(), spacing: 6), count: 3), spacing: 6) {
                    ForEach(UiRowField.allCases) { field in
                        let on = activeFields.contains(field)
                        Button {
                            toggleField(field)
                        } label: {
                            Text(field.label)
                                .font(.system(size: 11.5, weight: on ? .medium : .regular))
                                .foregroundStyle(on ? K.text : K.muted)
                                .frame(maxWidth: .infinity)
                                .padding(.vertical, 4)
                                .background(on ? K.accentSoft : K.recessed, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                                .overlay(
                                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                                        .strokeBorder(on ? K.accent.opacity(0.45) : K.line)
                                )
                        }
                        .buttonStyle(.plain)
                    }
                }
            }

            Divider()

            HStack {
                Button("Reset to defaults") {
                    onReset?()
                    Task { await UiPrefs.shared.resetDesktop() }
                }
                .buttonStyle(.borderless)
                .font(.system(size: 12))
                .foregroundStyle(K.muted)
                Spacer()
                Button("Done") { open = false }
                    .buttonStyle(.borderless)
                    .font(.system(size: 12, weight: .medium))
            }
        }
        .padding(14)
        .frame(width: 300)
    }

    private func toggleField(_ field: UiRowField) {
        var set = Set(UiPrefs.shared.desktop.rowFields)
        if set.contains(field) {
            set.remove(field)
        } else {
            set.insert(field)
        }
        let ordered = UiRowField.allCases.filter { set.contains($0) }.map(\.rawValue)
        Task { await UiPrefs.shared.saveDesktop(["row_fields": ordered]) }
    }
}

// ---- a docket list ----

struct DocketsScreen: View {
    let section: Place
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        let prefs = UiPrefs.shared
        let filtered = store.dockets.filter(section.shows)
        let sorted = UiPrefs.sort(filtered, by: prefs.desktop.orderBy)
        let groups = groupDockets(sorted, by: prefs.desktop.groupBy, state: store.state)
        Group {
            if store.state != nil && filtered.isEmpty {
                ContentUnavailableView(emptyTitle, systemImage: section.symbol, description: Text(emptyText))
            } else if prefs.desktop.listLayout == .board {
                BoardView(groups: groups)
            } else {
                SplitPane {
                    DocketList(section: section, groups: groups, showGroupHeaders: prefs.desktop.groupBy != .none)
                } detail: {
                    DocketDetail(id: nav.selected(section))
                }
            }
        }
        .navigationSubtitle(filtered.isEmpty ? "" : "\(filtered.count)")
        .toolbar {
            ToolbarItem {
                DisplayPopover()
            }
        }
    }

    private var emptyTitle: String {
        switch section {
        case .active: "No open dockets"
        case .done: "Nothing done yet"
        case .session: "Nothing open here"
        default: "No dockets yet"
        }
    }

    private var emptyText: String {
        section == .active ? "Start an agent in Rex or Herdr, or press ⌘N." : section == .done ? "Dockets you finish or drop land here." : "Every agent in Rex or Herdr gets a docket."
    }
}

// ---- saved views ----

struct SavedViewScreen: View {
    let id: String
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav

    @State private var filters = SavedViewFilters()
    @State private var groupBy: GroupBy = .attention
    @State private var orderBy: UiOrderBy = .updated
    @State private var layout: UiListLayout = .list
    @State private var savePopover = false
    @State private var draftName = ""
    @State private var saveAsNew = false

    private var savedView: SavedView? {
        UiPrefs.shared.views.first(where: { $0.id == id })
    }

    private var activeView: SavedView {
        SavedView(
            id: id,
            name: savedView?.name ?? id,
            builtin: savedView?.builtin ?? false,
            filters: filters,
            groupBy: groupBy,
            orderBy: orderBy,
            layout: layout
        )
    }

    private var distinctRepos: [String] {
        Array(Set(store.dockets.compactMap { UiPrefs.docketRepo($0, state: store.state) })).sorted()
    }

    private var distinctSessions: [String] {
        Array(Set(store.dockets.compactMap { d -> String? in
            guard let s = d.agent?.rexSession, !s.isEmpty else { return nil }
            return s
        })).sorted()
    }

    private var distinctWorkers: [String] {
        var set = Set<String>()
        for w in store.runBook.orderedWorkers where w.kind != .embedded {
            if !w.label.isEmpty { set.insert(w.label) }
        }
        for d in store.dockets {
            if let w = d.remoteLive?.worker { set.insert(w) }
            for ra in d.remoteAgents {
                if let w = ra.worker { set.insert(w) }
            }
            for a in d.onAgents {
                if let w = workerFromHost(a.host) { set.insert(w) }
            }
        }
        return set.sorted()
    }

    private var isPinned: Bool {
        UiPrefs.shared.desktop.pinnedViews.contains(id)
    }

    private var hasFilters: Bool {
        filters.repo != nil ||
            filters.session != nil ||
            filters.runtime != nil ||
            filters.protocolName != nil ||
            filters.worker != nil ||
            !(filters.status?.isEmpty ?? true) ||
            filters.needsMe ||
            filters.stalled
    }

    var body: some View {
        let prefs = UiPrefs.shared
        let view = savedView
        let matched = view != nil
            ? store.dockets.filter { UiPrefs.matches($0, view: activeView, state: store.state) }
            : []
        let sorted = UiPrefs.sort(matched, by: orderBy)
        let groups = groupDockets(sorted, by: groupBy, state: store.state)

        Group {
            if let view {
                VStack(spacing: 0) {
                    filterBar(view: view)
                    Divider()
                    if store.state != nil && matched.isEmpty {
                        ContentUnavailableView(
                            "No matching dockets",
                            systemImage: "line.3.horizontal.decrease.circle",
                            description: Text("No dockets match this view's filters right now.")
                        )
                    } else if layout == .board {
                        BoardView(groups: groups)
                    } else {
                        SplitPane {
                            DocketList(section: .saved(id), groups: groups, showGroupHeaders: groupBy != .none)
                        } detail: {
                            DocketDetail(id: nav.selected(.saved(id)))
                        }
                    }
                }
            } else {
                ContentUnavailableView(
                    "View not found",
                    systemImage: "line.3.horizontal.decrease.circle",
                    description: Text("This saved view was deleted or does not exist.")
                )
            }
        }
        .navigationSubtitle(matched.isEmpty ? "" : "\(matched.count)")
        .task(id: view) {
            guard let view else { return }
            filters = view.filters
            groupBy = view.groupBy
            orderBy = view.orderBy
            layout = view.layout
            draftName = view.builtin ? "" : view.name
        }
        .toolbar {
            ToolbarItemGroup {
                if let view {
                    Button {
                        togglePin(view.id)
                    } label: {
                        Label(isPinned ? "Unpin" : "Pin", systemImage: isPinned ? "pin.slash" : "pin")
                    }
                    .help(isPinned ? "Remove view from sidebar" : "Pin view to sidebar")

                    Button {
                        draftName = view.builtin ? "" : view.name
                        saveAsNew = view.builtin
                        savePopover = true
                    } label: {
                        Label("Save view…", systemImage: "square.and.arrow.down")
                    }
                    .help("Save current filters as a view")
                    .popover(isPresented: $savePopover, arrowEdge: .bottom) {
                        saveViewPopover(base: view)
                    }

                    if !view.builtin {
                        Button(role: .destructive) {
                            Task {
                                await prefs.deleteCustomView(id: view.id)
                                nav.go(.active)
                            }
                        } label: {
                            Label("Delete", systemImage: "trash")
                        }
                        .help("Delete this saved view")
                    }
                }

                DisplayPopover(
                    layoutBinding: $layout,
                    groupByBinding: $groupBy,
                    orderByBinding: $orderBy,
                    onReset: {
                        if let view {
                            groupBy = view.groupBy
                            orderBy = view.orderBy
                            layout = view.layout
                        }
                    }
                )
            }
        }
    }

    private func filterBar(view: SavedView) -> some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                // Repo
                Menu {
                    Button("Any repo") { filters.repo = nil }
                    if !distinctRepos.isEmpty { Divider() }
                    ForEach(distinctRepos, id: \.self) { r in
                        Button {
                            filters.repo = r
                        } label: {
                            HStack {
                                Text(r)
                                if filters.repo == r { Image(systemName: "checkmark") }
                            }
                        }
                    }
                } label: {
                    filterChip(title: filters.repo ?? "Repo", active: filters.repo != nil, icon: "folder")
                }
                .menuStyle(.borderlessButton)
                .fixedSize()

                // Session
                Menu {
                    Button("Any session") { filters.session = nil }
                    if !distinctSessions.isEmpty { Divider() }
                    ForEach(distinctSessions, id: \.self) { s in
                        Button {
                            filters.session = s
                        } label: {
                            HStack {
                                Text(s)
                                if filters.session == s { Image(systemName: "checkmark") }
                            }
                        }
                    }
                } label: {
                    filterChip(title: filters.session ?? "Session", active: filters.session != nil, icon: "rectangle.split.3x1")
                }
                .menuStyle(.borderlessButton)
                .fixedSize()

                // Runtime
                Menu {
                    Button("Any runtime") { filters.runtime = nil }
                    Divider()
                    ForEach([("rex", "Rex"), ("herdr", "Herdr")], id: \.0) { raw, label in
                        Button {
                            filters.runtime = raw
                        } label: {
                            HStack {
                                Text(label)
                                if filters.runtime == raw { Image(systemName: "checkmark") }
                            }
                        }
                    }
                } label: {
                    let rtLabel = filters.runtime == "herdr" ? "Herdr" : filters.runtime == "rex" ? "Rex" : "Runtime"
                    filterChip(title: rtLabel, active: filters.runtime != nil, icon: "terminal")
                }
                .menuStyle(.borderlessButton)
                .fixedSize()

                // Protocol
                Menu {
                    Button("Any protocol") { filters.protocolName = nil }
                    Divider()
                    ForEach([("agent", "Agent"), ("build", "Build"), ("review", "Review"), ("call", "Call"), ("none", "Manual")], id: \.0) { raw, label in
                        Button {
                            filters.protocolName = raw
                        } label: {
                            HStack {
                                Text(label)
                                if filters.protocolName == raw { Image(systemName: "checkmark") }
                            }
                        }
                    }
                } label: {
                    let protoLabel = filters.protocolName.map { protocolTitle($0) } ?? "Protocol"
                    filterChip(title: protoLabel, active: filters.protocolName != nil, icon: "gearshape")
                }
                .menuStyle(.borderlessButton)
                .fixedSize()

                // Status
                Menu {
                    Button("Any status") { filters.status = nil }
                    Divider()
                    ForEach(Status.allCases) { st in
                        let on = filters.status?.contains(st.rawValue) == true
                        Button {
                            toggleStatus(st.rawValue)
                        } label: {
                            HStack {
                                Text(st.label)
                                if on { Image(systemName: "checkmark") }
                            }
                        }
                    }
                } label: {
                    let statusTitle: String = {
                        guard let st = filters.status, !st.isEmpty else { return "Status" }
                        if st.count == 1, let s = Status(rawValue: st[0]) { return s.label }
                        return "Status (\(st.count))"
                    }()
                    filterChip(title: statusTitle, active: !(filters.status?.isEmpty ?? true), icon: "circle.lefthalf.filled")
                }
                .menuStyle(.borderlessButton)
                .fixedSize()

                // Worker
                if !distinctWorkers.isEmpty || filters.worker != nil {
                    Menu {
                        Button("Any worker") { filters.worker = nil }
                        if !distinctWorkers.isEmpty { Divider() }
                        ForEach(distinctWorkers, id: \.self) { w in
                            Button {
                                filters.worker = w
                            } label: {
                                HStack {
                                    Text(w)
                                    if filters.worker == w { Image(systemName: "checkmark") }
                                }
                            }
                        }
                    } label: {
                        filterChip(title: filters.worker ?? "Worker", active: filters.worker != nil, icon: "server.rack")
                    }
                    .menuStyle(.borderlessButton)
                    .fixedSize()
                }

                // Needs me
                Button {
                    filters.needsMe.toggle()
                } label: {
                    filterChip(title: "Needs me", active: filters.needsMe, icon: "exclamationmark.circle")
                }
                .buttonStyle(.plain)

                // Stalled
                Button {
                    filters.stalled.toggle()
                } label: {
                    filterChip(title: "Stalled", active: filters.stalled, icon: "pause.circle")
                }
                .buttonStyle(.plain)

                if hasFilters {
                    Button("Clear") {
                        filters = SavedViewFilters()
                    }
                    .buttonStyle(.borderless)
                    .font(.system(size: 11.5))
                    .foregroundStyle(K.muted)
                }

                if filters != view.filters || groupBy != view.groupBy || orderBy != view.orderBy || layout != view.layout {
                    Button("Reset") {
                        filters = view.filters
                        groupBy = view.groupBy
                        orderBy = view.orderBy
                        layout = view.layout
                    }
                    .buttonStyle(.borderless)
                    .font(.system(size: 11.5))
                    .foregroundStyle(K.accent)
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
        }
        .background(K.recessed)
    }

    private func filterChip(title: String, active: Bool, icon: String) -> some View {
        HStack(spacing: 4) {
            Image(systemName: icon).font(.system(size: 10.5))
            Text(title).font(.system(size: 11.5, weight: active ? .medium : .regular)).lineLimit(1)
        }
        .foregroundStyle(active ? K.text : K.muted)
        .padding(.horizontal, 8)
        .padding(.vertical, 4)
        .background(active ? K.accentSoft : K.elev, in: Capsule())
        .overlay(Capsule().strokeBorder(active ? K.accent.opacity(0.45) : K.line))
    }

    private func saveViewPopover(base: SavedView) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(base.builtin || saveAsNew ? "Save as new view" : "Save view")
                .font(.system(size: 13, weight: .semibold))
            TextField("View name", text: $draftName)
                .textFieldStyle(.roundedBorder)
                .frame(width: 240)
            if !base.builtin {
                Toggle("Save as new copy", isOn: $saveAsNew)
                    .font(.system(size: 12))
            }
            HStack {
                Spacer()
                Button("Cancel") { savePopover = false }
                    .keyboardShortcut(.cancelAction)
                Button("Save") {
                    commitSave(base: base)
                }
                .buttonStyle(.borderedProminent)
                .disabled(draftName.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                .keyboardShortcut(.defaultAction)
            }
        }
        .padding(14)
    }

    private func commitSave(base: SavedView) {
        let trimmed = draftName.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        let existing = Set(UiPrefs.shared.views.map(\.id))
        let targetId = (!base.builtin && !saveAsNew) ? base.id : UiPrefs.slugifyViewId(trimmed, existing: existing)
        let saved = SavedView(
            id: targetId,
            name: String(trimmed.prefix(60)),
            builtin: false,
            filters: filters,
            groupBy: groupBy,
            orderBy: orderBy,
            layout: layout
        )
        savePopover = false
        Task {
            await UiPrefs.shared.saveCustomView(saved, pin: true)
            nav.go(.saved(saved.id))
        }
    }

    private func togglePin(_ viewId: String) {
        var pinned = UiPrefs.shared.desktop.pinnedViews
        if let idx = pinned.firstIndex(of: viewId) {
            pinned.remove(at: idx)
        } else {
            pinned.append(viewId)
        }
        Task { await UiPrefs.shared.saveDesktop(["pinned_views": pinned]) }
    }

    private func toggleStatus(_ raw: String) {
        var set = Set(filters.status ?? [])
        if set.contains(raw) {
            set.remove(raw)
        } else {
            set.insert(raw)
        }
        let ordered = Status.allCases.map(\.rawValue).filter { set.contains($0) }
        filters.status = ordered.isEmpty ? nil : ordered
    }

    private func protocolTitle(_ raw: String) -> String {
        switch raw {
        case "agent": "Agent"
        case "build": "Build"
        case "review": "Review"
        case "call": "Call"
        case "none": "Manual"
        default: raw.capitalized
        }
    }
}

/// The list of dockets: grouped, with sections you fold, and every action a
/// row has in the web app, in its context menu.
struct DocketList: View {
    let section: Place
    let groups: [DocketGroup]
    var showGroupHeaders: Bool = true
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    @Environment(\.openWindow) private var openWindow
    @State private var folded: Set<String> = []
    @State private var statusFor: IdBox?

    private var ids: [String] {
        showGroupHeaders
            ? groups.filter { !folded.contains($0.id) }.flatMap { $0.items.map(\.id) }
            : groups.flatMap { $0.items.map(\.id) }
    }

    var body: some View {
        List(selection: Binding<String?>(get: { nav.selected(section) }, set: { nav.select($0, in: section) })) {
            if showGroupHeaders {
                ForEach(groups) { g in
                    Section {
                        if !folded.contains(g.id) {
                            ForEach(g.items) { d in
                                rowItem(d)
                            }
                        }
                    } header: {
                        FoldHeader(folded: folded.contains(g.id)) { fold(g.id) } label: { GroupHeader(g: g) }
                    }
                }
            } else {
                ForEach(groups.flatMap(\.items)) { d in
                    rowItem(d)
                }
            }
        }
        .listStyle(.inset)
        .scrollContentBackground(.hidden)
        .background(K.main)
        .contextMenu(forSelectionType: String.self) { sel in
            if let id = sel.first, let d = store.docket(id) { DocketMenu(d: d) }
        } primaryAction: { sel in
            if let id = sel.first { openWindow(id: "docket", value: id) }
        }
        .onKeyPress(characters: .init(charactersIn: "jkoes"), phases: .down) { press in
            guard press.modifiers.isEmpty, !typing() else { return .ignored }
            switch press.characters {
            case "j": move(1)
            case "k": move(-1)
            case "o":
                // Another Mac's docket or remote Fleet v2 worker: focus or peek its pane.
                if let id = nav.selected(section), let d = store.docket(id), let l = d.effectiveLive, !l.stale {
                    if l.remote, let b = l.binding {
                        store.focusRemote(binding: b, worker: l.worker ?? "worker")
                    } else if d.penAway == nil, store.hub.isLocalHub {
                        store.openInRex(id)
                    } else {
                        nav.peek(id)
                    }
                }
            case "s": if let id = nav.selected(section) { statusFor = IdBox(id: id) }
            default: return .ignored
            }
            return .handled
        }
        .popover(item: $statusFor, arrowEdge: .trailing) { b in
            StatusPicker(id: b.id) { statusFor = nil }
        }
        .onAppear { if nav.selected(section) == nil { nav.select(ids.first, in: section) } }
    }

    @ViewBuilder
    private func rowItem(_ d: Docket) -> some View {
        DocketRow(d: d)
            .tag(d.id)
            .swipeActions(edge: .trailing, allowsFullSwipe: true) { swipeEnd(d) }
            .swipeActions(edge: .leading) {
                Button { statusFor = IdBox(id: d.id) } label: { Label("Status", systemImage: "circle.lefthalf.filled") }.tint(K.progress)
            }
    }

    private func fold(_ id: String) {
        withAnimation(.easeOut(duration: 0.15)) { if folded.contains(id) { folded.remove(id) } else { folded.insert(id) } }
    }

    private func move(_ delta: Int) {
        let all = ids
        guard !all.isEmpty else { return }
        let i = nav.selected(section).flatMap { all.firstIndex(of: $0) } ?? -1
        nav.select(all[max(0, min(all.count - 1, i < 0 ? 0 : i + delta))], in: section)
    }

    @ViewBuilder
    private func swipeEnd(_ d: Docket) -> some View {
        if d.isOpen {
            Button { store.setStatus(d.id, .done, undo: d.status) } label: { Label("Done", systemImage: "checkmark") }.tint(K.accent)
            Button { store.setStatus(d.id, .dropped, undo: d.status) } label: { Label("Drop", systemImage: "xmark") }.tint(K.faint)
        } else {
            Button { store.setStatus(d.id, .in_progress, undo: d.status) } label: { Label("Reopen", systemImage: "arrow.uturn.backward") }.tint(K.progress)
        }
    }
}

/// Pick a status: four choices, with 1–4 as keys.
struct StatusPicker: View {
    let id: String
    let done: () -> Void
    @Environment(Store.self) private var store
    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text("Change status").font(.system(size: 11, weight: .semibold)).foregroundStyle(.secondary).padding(.horizontal, 8).padding(.top, 4)
            ForEach(Array(Status.allCases.enumerated()), id: \.offset) { i, s in
                Button {
                    if let d = store.docket(id), d.status != s { store.setStatus(id, s, undo: d.status) }
                    done()
                } label: {
                    HStack {
                        StatusIcon(status: s)
                        Text(s.label)
                        Spacer()
                        if store.docket(id)?.status == s { Image(systemName: "checkmark").font(.system(size: 11)) }
                        Text("\(i + 1)").font(.system(size: 11, design: .monospaced)).foregroundStyle(.tertiary)
                    }
                    .padding(.horizontal, 8).padding(.vertical, 5)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .keyboardShortcut(KeyEquivalent(Character("\(i + 1)")), modifiers: [])
            }
        }
        .padding(6)
        .frame(width: 210)
    }
}

/// A docket's actions, for every context menu it has.
struct DocketMenu: View {
    let d: Docket
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        Button("Open in New Window") { openWindow(id: "docket", value: d.id) }
        if d.several {
            // Each agent on it, by name: its pane, and its prompt.
            Divider()
            ForEach(Array(d.lives.enumerated()), id: \.offset) { _, x in
                if let a = x.agent {
                    let b = d.blockFor(a)
                    let l = x.live
                    Menu("\(a.label) · \(l.state.word)") {
                        if d.penAway == nil, store.hub.isLocalHub { Button("Open in \(a.runtime)") { store.openInRex(d.id, block: b) }.disabled(l.stale) }
                        Button("Peek at Pane") { nav.peek(d.id, block: b) }.disabled(l.stale)
                        if l.state == .blocked, l.short {
                            Divider()
                            Button("Approve\(l.msg.map { ": \($0.prefix(40))" } ?? "")") { Task { await store.answer(d.id, record: l.record ?? "", since: l.since, msg: l.msg, approve: true, block: b) } }.disabled(l.stale)
                            Button("Deny") { Task { await store.answer(d.id, record: l.record ?? "", since: l.since, msg: l.msg, approve: false, block: b) } }.disabled(l.stale)
                        }
                    }
                }
            }
        } else if let l = d.live {
            Divider()
            if d.penAway == nil, store.hub.isLocalHub { Button("Open in \(d.runtime)") { store.openInRex(d.id) }.disabled(l.stale) }
            Button("Peek at Pane") { nav.peek(d.id) }.disabled(l.stale)
            if l.short {
                Button("Approve\(l.msg.map { ": \($0.prefix(40))" } ?? "")") { Task { await store.answer(d, approve: true) } }.disabled(l.stale)
                Button("Deny") { Task { await store.answer(d, approve: false) } }.disabled(l.stale)
            }
        } else if let r = RemoteAgent.mostUrgent(in: store.runBook.remoteAgents(for: d.id, stateRemotes: d.remoteAgents)) {
            Divider()
            Button("Focus on \(r.worker)") { store.focusRemote(binding: r.binding, worker: r.worker) }.disabled(r.unreachable)
            Button("Peek at Pane") { nav.peek(d.id, block: r.binding) }.disabled(r.unreachable)
            if let rp = r.promptAsk(docket: d.id) {
                Button("Approve: \(rp.wordsText.prefix(40))") {
                    let nonce = Store.pressNonce()
                    Task {
                        let ans = await store.runBook.answerBinding(rp, choice: .approve, nonce: nonce)
                        store.toast(ans.headline, error: !ans.isSettled)
                        store.reload()
                        await store.runBook.loadLiveRuns(d.id)
                    }
                }
                Button("Deny") {
                    let nonce = Store.pressNonce()
                    Task {
                        let ans = await store.runBook.answerBinding(rp, choice: .deny, nonce: nonce)
                        store.toast(ans.headline, error: !ans.isSettled)
                        store.reload()
                        await store.runBook.loadLiveRuns(d.id)
                    }
                }
            }
        }
        Divider()
        Picker("Status", selection: Binding(get: { d.status }, set: { s in if s != d.status { store.setStatus(d.id, s, undo: d.status) } })) {
            ForEach(Status.allCases) { s in Text(s.label).tag(s) }
        }
        if d.hold != nil {
            Button("Resume") { store.resume(d.id) }
        } else {
            Button("Hold…") { nav.holding = d.id }
        }
        Button("Run Checks") { Task { await store.runChecks(d.id) } }
        if d.canStartAgent { Button(d.onAgents.isEmpty ? "Start an Agent…" : "Add an Agent…") { nav.starting = d.id } }
        Divider()
        Button("Copy ID") { copy(d.id) }
        Button("Copy Link") { copy("\(Flavor.scheme)://docket/\(d.id)") }
        if !d.head.isEmpty { Button("Copy Record Head") { copy("Docket: \(d.id) @ \(d.shortHead)") } }
    }

    private func copy(_ s: String) {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(s, forType: .string)
    }
}

/// A docket in a list: what it is, where it runs, and what it's doing.
struct DocketRow: View {
    let d: Docket
    @Environment(Store.self) private var store
    var body: some View {
        let prefs = UiPrefs.shared
        let metrics = prefs.metrics
        let fs = prefs.desktop.fontSize
        let fields = Set(prefs.desktop.rowFields)
        let repo = fields.contains(.repo) ? UiPrefs.docketRepo(d, state: store.state) : nil
        let cwd = fields.contains(.path) ? (d.agent?.cwd ?? d.live?.cwd ?? d.j["dir"].text) : nil
        let effLive = d.effectiveLive
        let showMeta = fields.contains(.id)
            || (fields.contains(.status) && effLive != nil)
            || (fields.contains(.session) && d.agent?.rexSession.isEmpty == false)
            || (fields.contains(.turns) && d.turns > 0)
            || (fields.contains(.agent) && (d.agent != nil || effLive != nil))
            || effLive?.remote == true
            || repo != nil
            || (cwd?.isEmpty == false)
            || d.linear != nil
            || d.review != nil

        HStack(alignment: .top, spacing: 9) {
            Group {
                if let l = effLive {
                    LiveIcon(state: l.state, size: 14)
                } else if fields.contains(.status) {
                    StatusIcon(status: d.status, size: 14)
                } else {
                    Circle().fill(K.faint.opacity(0.45)).frame(width: 6, height: 6).frame(width: 14, height: 14)
                }
            }
            .padding(.top, 1.5)
            VStack(alignment: .leading, spacing: metrics.rowHeight <= 32 ? 1.5 : 3) {
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    Text(d.title).font(.system(size: fs.scaled(13), weight: .medium)).lineLimit(1)
                    Spacer(minLength: 4)
                    if let l = effLive, l.remote, let w = l.worker, !l.unreachable {
                        Chip(text: "on \(w)", color: K.muted)
                    }
                    StaleChip(live: effLive, reason: store.state?.staleReason(for: effLive))
                    if fields.contains(.age) {
                        Text(ago(d.updatedAt)).font(.system(size: fs.scaled(11.5))).foregroundStyle(.tertiary).monospacedDigit()
                    }
                }
                if showMeta {
                    HStack(spacing: 6) {
                        if fields.contains(.id) { IdText(id: d.id, size: fs.scaled(11.5)) }
                        if fields.contains(.status), effLive != nil { StatusIcon(status: d.status, size: 11) }
                        if fields.contains(.session), let s = d.agent?.rexSession, !s.isEmpty {
                            HStack(spacing: 4) { SessionIcon(name: s, size: 12); Text(s).lineLimit(1) }
                        }
                        if let repo {
                            HStack(spacing: 3) {
                                Image(systemName: "folder").font(.system(size: 10))
                                Text(repo).lineLimit(1)
                            }
                        }
                        if fields.contains(.turns), d.turns > 0 { Text(plural(d.turns, "turn")) }
                        if let l = d.linear { Text(l.key).font(.system(size: fs.scaled(11), design: .monospaced)) }
                        if let r = d.review { Text(r.key).lineLimit(1) }
                        if let cwd, !cwd.isEmpty {
                            Text(shortPath(cwd)).lineLimit(1).truncationMode(.head)
                        }
                        Spacer(minLength: 0)
                        if fields.contains(.agent), let app = d.agent?.app ?? effLive?.app, !app.isEmpty { AppAvatar(app: app, size: 14) }
                    }
                    .font(.system(size: fs.scaled(11.5)))
                    .foregroundStyle(.secondary)
                }
                if fields.contains(.note) {
                    if effLive?.state == .blocked, let m = effLive?.msg {
                        Text(m).font(.system(size: fs.scaled(11.5))).foregroundStyle(K.blocked).lineLimit(1)
                    } else if let why = d.hold {
                        Label("On hold: \(why)", systemImage: "pause.circle").font(.system(size: fs.scaled(11.5))).foregroundStyle(K.blocked).lineLimit(1)
                    } else if prefs.desktop.density == .comfortable, let summary = firstLine(d.lastTurn) {
                        Text(summary).font(.system(size: fs.scaled(11.5))).foregroundStyle(K.muted).lineLimit(1)
                    }
                }
            }
        }
        .padding(.vertical, metrics.rowVerticalPadding)
        .frame(minHeight: metrics.rowHeight, alignment: .center)
    }
}

// ---- the board ----

struct BoardView: View {
    let groups: [DocketGroup]
    @Environment(Store.self) private var store
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        ScrollView(.horizontal) {
            HStack(alignment: .top, spacing: 12) {
                ForEach(groups) { g in
                    VStack(alignment: .leading, spacing: 8) {
                        GroupHeader(g: g).padding(.horizontal, 4)
                        ScrollView {
                            LazyVStack(spacing: 8) {
                                ForEach(g.items) { d in
                                    Card(d: d)
                                        .onTapGesture(count: 2) { openWindow(id: "docket", value: d.id) }
                                        .onTapGesture { openWindow(id: "docket", value: d.id) }
                                        .contextMenu { DocketMenu(d: d) }
                                        .draggable(d.id)
                                }
                            }
                            .padding(.bottom, 12)
                        }
                    }
                    .padding(10)
                    .frame(width: 290)
                    .frame(maxHeight: .infinity, alignment: .top)
                    .background(K.recessed, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .dropDestination(for: String.self) { ids, _ in
                        // Drop a card on a status column to move it there.
                        guard let s = g.status, g.live == nil else { return false }
                        for id in ids { if let d = store.docket(id), d.status != s { store.setStatus(id, s, undo: d.status) } }
                        return true
                    }
                }
            }
            .padding(14)
        }
        .background(K.main)
    }

    struct Card: View {
        let d: Docket
        @Environment(Store.self) private var store
        @State private var hover = false
        var body: some View {
            let prefs = UiPrefs.shared
            let fs = prefs.desktop.fontSize
            let fields = Set(prefs.desktop.rowFields)
            VStack(alignment: .leading, spacing: 8) {
                HStack {
                    if fields.contains(.id) { IdText(id: d.id, size: fs.scaled(11.5)) }
                    if fields.contains(.age) {
                        Text(ago(d.updatedAt)).font(.system(size: fs.scaled(11))).foregroundStyle(.tertiary).monospacedDigit()
                    }
                    Spacer()
                    if fields.contains(.agent), let a = d.agent { AppAvatar(app: a.app, size: 16) }
                }
                Text(d.title).font(.system(size: fs.scaled(13), weight: .medium)).foregroundStyle(K.text).lineLimit(3).frame(maxWidth: .infinity, alignment: .leading)
                if fields.contains(.repo), let repo = UiPrefs.docketRepo(d, state: store.state) {
                    HStack(spacing: 4) {
                        Image(systemName: "folder").font(.system(size: 10))
                        Text(repo).lineLimit(1)
                    }
                    .font(.system(size: fs.scaled(11)))
                    .foregroundStyle(.secondary)
                }
                HStack(spacing: 6) {
                    if fields.contains(.status) { StatusIcon(status: d.status, size: 13) }
                    if let l = d.effectiveLive {
                        LiveIcon(state: l.state, size: 12)
                        Text(l.remote ? "\(l.state.word) on \(l.worker ?? "worker")" : l.state.word).font(.system(size: fs.scaled(11.5))).foregroundStyle(.secondary)
                        StaleChip(live: l)
                    }
                    if fields.contains(.note), let why = d.hold {
                        Label("On hold", systemImage: "pause.circle").font(.system(size: fs.scaled(11.5))).foregroundStyle(K.blocked).help(why)
                    }
                    Spacer()
                    if fields.contains(.session), let s = d.agent?.rexSession, !s.isEmpty { SessionIcon(name: s, size: 14) }
                }
            }
            .padding(11)
            .background(K.elev, in: RoundedRectangle(cornerRadius: 9, style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: 9, style: .continuous).strokeBorder(hover ? K.line2 : K.line))
            .shadow(color: .black.opacity(hover ? 0.08 : 0.03), radius: hover ? 6 : 2, y: 1)
            .onHover { hover = $0 }
            .contentShape(Rectangle())
        }
    }
}

// ---- agents ----

struct AgentsScreen: View {
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav

    /// Group the agents by their session, or by the docket they're on.
    @AppStorage("agents:group") private var group = "session"

    var body: some View {
        let agents = store.state?.agents ?? []
        let byDocket = group == "docket"
        // A docket's agents together, newest docket first; those on none last.
        let groups: [(key: String, agents: [Live])] = byDocket
            ? Dictionary(grouping: agents) { $0.docket ?? "" }.map { ($0.key, $0.value) }.sorted { a, b in
                a.key.isEmpty != b.key.isEmpty ? !a.key.isEmpty : (store.docket(a.key)?.updatedAt ?? "") > (store.docket(b.key)?.updatedAt ?? "")
            }
            : Dictionary(grouping: agents) { a -> String in
                if a.remote, let w = a.worker, !w.isEmpty { return "worker: \(w)" }
                return a.rexSession.isEmpty ? "—" : a.rexSession
            }.map { ($0.key, $0.value) }.sorted { $0.key < $1.key }
        Group {
            if store.state != nil && agents.isEmpty {
                ContentUnavailableView("No agents running", systemImage: "terminal", description: Text("Every Claude Code, Codex, Antigravity and Pi pane in \(store.state?.followed ?? "Rex") or on your enrolled workers shows up here, live."))
            } else {
                SplitPane {
                    List(selection: Binding<String?>(get: { nav.selected(.agents) }, set: { nav.select($0, in: .agents) })) {
                        ForEach(groups, id: \.key) { g in
                            Section {
                                ForEach(g.agents, id: \.effectiveBlock) { a in
                                    AgentRow(a: a, d: store.docket(a.docket), inDocket: byDocket)
                                        .tag(a.docket ?? a.effectiveBlock)
                                        .contextMenu {
                                            if a.remote, let b = a.binding {
                                                if let dId = a.docket {
                                                    Button("Peek at Pane") { nav.peek(dId, block: b) }.disabled(a.unreachable)
                                                }
                                                Button("Focus on \(a.worker ?? "worker")") { store.focusRemote(binding: b, worker: a.worker ?? "worker") }.disabled(a.unreachable)
                                                if let d = store.docket(a.docket) {
                                                    Divider()
                                                    DocketMenu(d: d)
                                                }
                                            } else if let d = store.docket(a.docket) {
                                                DocketMenu(d: d)
                                            }
                                        }
                                }
                            } header: {
                                if byDocket {
                                    docketHeader(g.key, g.agents)
                                } else {
                                    sessionHeader(g.key, g.agents)
                                }
                            }
                        }
                    }
                    .listStyle(.inset)
                    .scrollContentBackground(.hidden)
                } detail: {
                    DocketDetail(id: nav.selected(.agents).flatMap { sel in store.docket(sel) != nil ? sel : agents.first { $0.effectiveBlock == sel || $0.block == sel }?.docket })
                }
            }
        }
        .navigationSubtitle(agentsSubtitle(agents))
        .toolbar {
            ToolbarItem {
                Picker("Group by", selection: $group) {
                    Text("Session").tag("session")
                    Text("Docket").tag("docket")
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .help("Group the agents by their session, or by the docket they're on")
            }
        }
    }

    private func agentsSubtitle(_ agents: [Live]) -> String {
        if agents.isEmpty { return "" }
        let remoteCount = agents.filter(\.remote).count
        let localCount = agents.count - remoteCount
        if remoteCount == 0 { return "\(localCount) in \(store.state?.followed ?? "Rex")" }
        if localCount == 0 { return "\(remoteCount) on enrolled workers" }
        return "\(localCount) local · \(remoteCount) remote"
    }

    private func sessionHeader(_ s: String, _ agents: [Live]) -> some View {
        let isWorkerGroup = s.hasPrefix("worker: ")
        return HStack(spacing: 7) {
            if isWorkerGroup {
                Image(systemName: "server.rack").font(.system(size: 12)).foregroundStyle(K.muted)
                Text(String(s.dropFirst("worker: ".count))).font(.system(size: 12, weight: .semibold)).foregroundStyle(K.text)
            } else {
                SessionIcon(name: s, size: 14)
                Text(s).font(.system(size: 12, weight: .semibold)).foregroundStyle(K.text)
            }
            Text("\(agents.count)").font(.system(size: 11.5)).foregroundStyle(.tertiary)
            // Which runtime the session's agents are in: Rex, Herdr, or Worker.
            if isWorkerGroup {
                Text("Worker").font(.system(size: 10.5, weight: .medium)).foregroundStyle(.secondary)
                    .padding(.horizontal, 6).padding(.vertical, 1)
                    .overlay(Capsule().strokeBorder(.separator))
            } else {
                ForEach(Array(Set(agents.map(\.runtime))).sorted(), id: \.self) { r in
                    Text(r).font(.system(size: 10.5, weight: .medium)).foregroundStyle(.secondary)
                        .padding(.horizontal, 6).padding(.vertical, 1)
                        .overlay(Capsule().strokeBorder(.separator))
                        .help("In \(r)")
                }
            }
        }
    }

    private func docketHeader(_ id: String, _ agents: [Live]) -> some View {
        let d = store.docket(id)
        return HStack(spacing: 7) {
            if let d { StatusIcon(status: d.status, size: 12) } else { Image(systemName: "questionmark.circle").font(.system(size: 11)).foregroundStyle(K.muted) }
            if !id.isEmpty { IdText(id: id) }
            Text(id.isEmpty ? "On no docket" : d?.title ?? id).font(.system(size: 12, weight: .semibold)).foregroundStyle(K.text).lineLimit(1)
            Text("\(agents.count)").font(.system(size: 11.5)).foregroundStyle(.tertiary)
        }
    }
}

struct AgentRow: View {
    let a: Live
    let d: Docket?
    /// Under its docket's header: name the agent, not the docket again.
    var inDocket = false
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    var body: some View {
        // Its role or pane among its docket's others, as the docket names it.
        let member = d?.member(block: a.effectiveBlock) ?? d?.member(block: a.block)
        let name = inDocket ? (member?.label ?? a.role ?? (a.pane.isEmpty ? appName(a.app) : a.pane)) : d?.title ?? appName(a.app)
        HStack(alignment: .top, spacing: 9) {
            LiveIcon(state: a.unreachable ? .idle : a.state, size: 14).padding(.top, 1.5)
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 6) {
                    Text(name).font(.system(size: 13, weight: .medium)).lineLimit(1)
                    if !inDocket, d?.several == true, let label = member?.label ?? a.role {
                        Text(label).font(.system(size: 11.5)).foregroundStyle(.secondary).lineLimit(1)
                    }
                    if a.remote, let w = a.worker, !a.unreachable {
                        Chip(text: "on \(w)", color: K.muted)
                    }
                    Spacer(minLength: 4)
                    StaleChip(live: a, reason: store.state?.staleReason(for: a))
                    if a.remote, let b = a.binding, let dId = a.docket, !a.unreachable {
                        Button { nav.peek(dId, block: b) } label: { Image(systemName: "eye") }
                            .buttonStyle(.borderless)
                            .help("Peek at \(a.alias ?? name)'s pane on \(a.worker ?? "worker")")
                    }
                    AppAvatar(app: a.app, size: 14)
                }
                HStack(spacing: 6) {
                    if !inDocket, let id = a.docket { IdText(id: id) }
                    Text(a.unreachable ? "Unreachable" : a.state == .blocked ? a.msg ?? a.state.word : a.state.word)
                        .foregroundStyle(a.unreachable ? K.blocked : a.state == .blocked ? K.blocked : a.state == .error ? K.error : .secondary)
                        .lineLimit(1)
                    if a.remote, let alias = a.alias, !alias.isEmpty {
                        Text("· \(alias)")
                    } else {
                        Text("· \(a.pane.isEmpty ? "pane" : a.pane)")
                    }
                    Spacer(minLength: 0)
                    if let cwd = a.cwd { Text(shortPath(cwd)).lineLimit(1).truncationMode(.head) }
                }
                .font(.system(size: 11.5))
                .foregroundStyle(.secondary)
            }
        }
        .padding(.vertical, 4)
    }
}
