import SwiftUI

/// The main window: the sidebar, and the place it shows.
struct RootView: View {
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    @Environment(\.openWindow) private var openWindow
    @State private var pendingG = false
    @State private var appliedLanding = false

    var body: some View {
        @Bindable var nav = nav
        let prefs = UiPrefs.shared
        NavigationSplitView {
            Sidebar()
                .navigationSplitViewColumnWidth(min: 200, ideal: 228, max: 320)
        } detail: {
            Group {
                if store.hubDown {
                    HubDownView()
                } else {
                    switch nav.section {
                    case .inbox: InboxScreen()
                    case .reviews: ReviewsScreen()
                    case .builds: BuildsScreen()
                    case .agents: AgentsScreen()
                    case .traffic: TrafficScreen()
                    case .recap: RecapScreen()
                    case .memory: MemoryScreen()
                    case .team: TeamScreen()
                    case .effects: EffectsScreen()
                    case let .saved(id): SavedViewScreen(id: id)
                    default: DocketsScreen(section: nav.section)
                    }
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(K.main)
        }
        .onChange(of: prefs.loaded, initial: true) { _, isLoaded in
            guard isLoaded, !appliedLanding, Snapshot.requested == nil else { return }
            appliedLanding = true
            if !nav.userNavigated {
                let target = Place.place(forLanding: prefs.desktop.landing)
                if nav.section != target { nav.section = target }
            }
        }
        .overlay(alignment: .top) {
            if nav.palette {
                PaletteOverlay()
            }
        }
        .overlay(alignment: .bottom) { ToastStack() }
        .sheet(item: $nav.creating) { mode in NewDocketSheet(mode: mode) }
        .sheet(isPresented: $nav.shortcuts) { ShortcutsSheet() }
        .sheet(item: Binding(get: { nav.pane.map(IdBox.init) }, set: { nav.pane = $0?.id })) { b in PaneSheet(id: b.id, block: nav.paneBlock) }
        .sheet(item: Binding(get: { nav.record.map(IdBox.init) }, set: { nav.record = $0?.id })) { b in RecordSheet(id: b.id) }
        .sheet(item: Binding(get: { nav.linking.map(IdBox.init) }, set: { nav.linking = $0?.id })) { b in LinkIssueSheet(docket: b.id) }
        .sheet(item: Binding(get: { nav.holding.map(IdBox.init) }, set: { nav.holding = $0?.id })) { b in HoldSheet(id: b.id) }
        .modifier(PenAskAlert(nav: nav))
        .sheet(item: Binding(get: { nav.starting.map(IdBox.init) }, set: { nav.starting = $0?.id; if $0 == nil { nav.startingPrompt = nil } })) { b in StartAgentSheet(id: b.id, prompt: nav.startingPrompt) }
        .sheet(item: $nav.closing) { c in CloseOnWordSheet(closing: c) }
        .sheet(item: $nav.inspectingRun) { target in RunDetailSheet(target: target) }
        .sheet(item: $nav.inspectingEffect) { target in EffectDetailSheet(target: target) }
        .modifier(AddCallSheets(nav: nav))
        .background(WindowReader { Windows.register($0, nav) })
        // G, then a letter: go there, as in the web app.
        .onKeyPress(phases: .down) { press in
            guard press.modifiers.isEmpty, !nav.palette, nav.creating == nil, !typing() else { return .ignored }
            if pendingG {
                pendingG = false
                if press.characters == "s" {
                    Windows.openSettings?()
                    return .handled
                }
                if let s = Place.forGoKey(press.characters, hasTeam: store.state?.team?.inOne == true) {
                    nav.go(s)
                    return .handled
                }
                return .ignored
            }
            switch press.characters {
            case "g":
                pendingG = true
                Chord.gAt = .now
                Task { try? await Task.sleep(for: .milliseconds(900)); pendingG = false }
                return .handled
            case "/":
                nav.palette = true
                return .handled
            case "c":
                nav.creating = .blank
                return .handled
            default:
                return .ignored
            }
        }
        .navigationTitle(nav.section.title)
        .onOpenURL { url in open(url) }
        .environment(\.openURL, OpenURLAction { url in
            if url.scheme == "wheelhouse" {
                open(url)
                return .handled
            }
            return .systemAction
        })
    }

    /// `wheelhouse://docket/D-12` (Dev's `wheelhouse-dev://`): show it.
    private func open(_ url: URL) {
        guard url.scheme == Flavor.scheme else { return }
        let parts = ([url.host] + url.pathComponents).compactMap { $0 }.filter { $0 != "/" }
        if parts.first == "docket", let id = parts.dropFirst().first {
            nav.show(id, store: store)
        } else if parts.first == "memory", let id = parts.dropFirst().first {
            // `wheelhouse://memory/<id>`: a [[link]] in a memory's text.
            nav.select(id, in: .memory)
            nav.go(.memory)
        } else if parts.first == "team", store.state?.team?.inOne == true {
            nav.go(.team)
        } else if parts.first == "effects" {
            if let id = parts.dropFirst().first {
                nav.select(id, in: .effects)
            }
            nav.go(.effects)
        } else if parts.first == "saved", let id = parts.dropFirst().first {
            nav.go(.saved(id))
        } else if let s = (Place.order + Place.goOnly).first(where: { "\($0.0)" == parts.first })?.0 {
            nav.go(s)
        }
    }
}

struct IdBox: Identifiable {
    let id: String
}

// ---- the sidebar ----

struct Sidebar: View {
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    @State private var snoozeTick = 0
    @State private var customizing = false

    private var orderedNavPlaces: [Place] {
        let prefs = UiPrefs.shared.desktop
        let hidden = Set(prefs.sidebarHidden)
        var seen = Set<String>()
        var ids: [String] = []
        for id in prefs.sidebarOrder + DesktopUiPrefs.defaultSidebarOrder {
            if seen.insert(id).inserted, !hidden.contains(id) {
                ids.append(id)
            }
        }
        return ids.compactMap(Place.place(forSidebarId:))
    }

    private var pinnedViews: [SavedView] {
        let prefs = UiPrefs.shared
        return prefs.desktop.pinnedViews.compactMap { id in
            prefs.views.first(where: { $0.id == id })
        }
    }

    private var sessions: [(name: String, count: Int, pinned: Bool)] {
        let prefs = UiPrefs.shared.desktop
        let hidden = Set(prefs.hiddenSessions)
        let pinnedOrder = prefs.pinnedSessions
        let pinnedSet = Set(pinnedOrder)
        var counts: [String: Int] = [:]
        for d in store.dockets where d.isOpen {
            if let s = d.agent?.rexSession, !s.isEmpty, !hidden.contains(s) {
                counts[s, default: 0] += 1
            }
        }
        let pinnedFirst = pinnedOrder.compactMap { name -> (String, Int, Bool)? in
            guard !hidden.contains(name), let n = counts[name] else { return nil }
            return (name, n, true)
        }
        let rest = counts
            .filter { !pinnedSet.contains($0.key) }
            .sorted { $0.key < $1.key }
            .map { ($0.key, $0.value, false) }
        return pinnedFirst + rest
    }

    var body: some View {
        @Bindable var nav = nav
        let _ = snoozeTick
        let prefs = UiPrefs.shared
        let rowHeight = prefs.metrics.sidebarRowHeight
        let s = store.state
        let inboxCount = Notifier.needsYouCount(items: store.inbox)
        let inboxAlert = Notifier.hasUrgent(items: store.inbox)
        let reviewAlerts = s?.prs.filter { $0.attention != nil }.count ?? 0
        let reviewCount = s?.prs.filter { $0.state == "queued" || $0.state == "reviewing" }.count ?? 0
        let buildAlerts = s?.tasks.filter { $0.attention != nil }.count ?? 0
        let buildCount = s?.tasks.filter { $0.state == "queued" || $0.state == "active" }.count ?? 0
        let views = pinnedViews
        let sessionList = sessions

        List(selection: Binding<Place?>(get: { nav.section }, set: { if let v = $0 { nav.go(v) } })) {
            Section {
                ForEach(orderedNavPlaces, id: \.self) { place in
                    switch place {
                    case .inbox:
                        row(.inbox, count: inboxCount, alert: inboxAlert, height: rowHeight)
                    case .reviews:
                        row(.reviews, count: reviewAlerts > 0 ? reviewAlerts : reviewCount, alert: reviewAlerts > 0, height: rowHeight)
                    case .builds:
                        row(.builds, count: buildAlerts > 0 ? buildAlerts : buildCount, alert: buildAlerts > 0, height: rowHeight)
                    case .active:
                        row(.active, count: store.dockets.filter(\.isOpen).count, height: rowHeight)
                    case .agents:
                        row(.agents, count: s?.agents.count ?? 0, height: rowHeight)
                    case .effects:
                        let effectAlerts = store.runBook.effectAttentionCount
                        row(.effects, count: effectAlerts, alert: effectAlerts > 0, height: rowHeight)
                    case .team:
                        if let t = s?.team, t.inOne {
                            Label(t.name, systemImage: Place.team.symbol)
                                .badge(t.dockets.isEmpty ? nil : Text("\(t.dockets.count)").foregroundStyle(t.alert ? K.blocked : .secondary).fontWeight(t.alert ? .semibold : .regular))
                                .frame(minHeight: rowHeight)
                                .tag(Place.team)
                        }
                    default:
                        row(place, height: rowHeight)
                    }
                }
            }
            if !views.isEmpty {
                Section("Views") {
                    ForEach(views) { view in
                        let count = store.dockets.filter { UiPrefs.matches($0, view: view, state: s) }.count
                        Label(view.name, systemImage: Place.saved(view.id).symbol)
                            .badge(count > 0 ? Text("\(count)").foregroundStyle(.secondary) : nil)
                            .frame(minHeight: rowHeight)
                            .tag(Place.saved(view.id))
                    }
                }
            }
            if !sessionList.isEmpty {
                Section("Sessions") {
                    ForEach(sessionList, id: \.name) { item in
                        Label {
                            HStack(spacing: 4) {
                                Text(item.name).lineLimit(1)
                                if item.pinned {
                                    Image(systemName: "pin.fill")
                                        .font(.system(size: 9))
                                        .foregroundStyle(.tertiary)
                                }
                            }
                        } icon: {
                            SessionIcon(name: item.name, size: 16)
                        }
                        .badge(item.count)
                        .frame(minHeight: rowHeight)
                        .tag(Place.session(item.name))
                    }
                }
            }
        }
        .listStyle(.sidebar)
        .onReceive(NotificationCenter.default.publisher(for: UserDefaults.didChangeNotification)) { _ in
            snoozeTick += 1
        }
        .safeAreaInset(edge: .bottom, spacing: 0) {
            SidebarFoot(onCustomize: { customizing = true })
        }
        .sheet(isPresented: $customizing) {
            CustomizeSidebarSheet()
        }
        .toolbar {
            ToolbarItem {
                Button { nav.palette = true } label: { Label("Search", systemImage: "magnifyingglass") }
                    .help("Search dockets and commands (⌘K)")
            }
            ToolbarItem {
                Button { nav.creating = .blank } label: { Label("New docket", systemImage: "square.and.pencil") }
                    .help("New docket (⌘N)")
            }
        }
    }

    @ViewBuilder
    private func row(_ s: Place, count: Int = 0, alert: Bool = false, height: CGFloat) -> some View {
        Label(s.title, systemImage: s.symbol)
            .badge(count > 0 ? Text("\(count)").foregroundStyle(alert ? K.blocked : .secondary).fontWeight(alert ? .semibold : .regular) : nil)
            .frame(minHeight: height)
            .tag(s)
    }
}

/// Customize sidebar navigation order, visibility, pinned views, sessions, and launch view.
struct CustomizeSidebarSheet: View {
    @Environment(Store.self) private var store
    @Environment(\.dismiss) private var dismiss

    private var allSidebarIds: [String] {
        let prefs = UiPrefs.shared.desktop
        var seen = Set<String>()
        var out: [String] = []
        for id in prefs.sidebarOrder + DesktopUiPrefs.defaultSidebarOrder {
            if seen.insert(id).inserted, Place.place(forSidebarId: id) != nil {
                out.append(id)
            }
        }
        return out
    }

    private var allSessions: [String] {
        let prefs = UiPrefs.shared.desktop
        var set = Set(prefs.pinnedSessions)
        set.formUnion(prefs.hiddenSessions)
        for d in store.dockets where d.isOpen {
            if let s = d.agent?.rexSession, !s.isEmpty { set.insert(s) }
        }
        return set.sorted()
    }

    var body: some View {
        let prefs = UiPrefs.shared
        let desktop = prefs.desktop
        let hiddenNav = Set(desktop.sidebarHidden)
        let pinnedViews = Set(desktop.pinnedViews)
        let pinnedSessions = Set(desktop.pinnedSessions)
        let hiddenSessions = Set(desktop.hiddenSessions)
        let sidebarIds = allSidebarIds
        let sessionNames = allSessions

        VStack(alignment: .leading, spacing: 0) {
            HStack {
                Text("Customize Sidebar").font(.system(size: 15, weight: .semibold))
                Spacer()
                Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            .padding(16)
            Divider()

            ScrollView {
                VStack(alignment: .leading, spacing: 18) {
                    // Launch view
                    VStack(alignment: .leading, spacing: 8) {
                        Text("Launch view").sectionLabel()
                        HStack {
                            Text("Open on startup").font(.system(size: 12.5)).foregroundStyle(K.text2)
                            Spacer()
                            Picker("Launch view", selection: Binding(
                                get: { desktop.landing },
                                set: { v in Task { await prefs.saveDesktop(["landing": v.rawValue]) } }
                            )) {
                                ForEach(UiLanding.allCases) { landing in
                                    Text(landing.label).tag(landing)
                                }
                            }
                            .labelsHidden()
                            .frame(width: 150)
                        }
                    }

                    Divider()

                    // Primary navigation order and visibility
                    VStack(alignment: .leading, spacing: 8) {
                        Text("Navigation").sectionLabel()
                        VStack(spacing: 4) {
                            ForEach(Array(sidebarIds.enumerated()), id: \.element) { idx, id in
                                if let place = Place.place(forSidebarId: id) {
                                    let visible = !hiddenNav.contains(id)
                                    HStack(spacing: 8) {
                                        Image(systemName: place.symbol)
                                            .foregroundStyle(visible ? K.text : K.faint)
                                            .frame(width: 16)
                                        Text(place.title)
                                            .font(.system(size: 12.5))
                                            .foregroundStyle(visible ? K.text : K.muted)
                                        Spacer()
                                        Button {
                                            moveSidebarItem(ids: sidebarIds, from: idx, by: -1)
                                        } label: {
                                            Image(systemName: "chevron.up").font(.system(size: 11))
                                        }
                                        .buttonStyle(.borderless)
                                        .disabled(idx == 0)
                                        .help("Move up")

                                        Button {
                                            moveSidebarItem(ids: sidebarIds, from: idx, by: 1)
                                        } label: {
                                            Image(systemName: "chevron.down").font(.system(size: 11))
                                        }
                                        .buttonStyle(.borderless)
                                        .disabled(idx == sidebarIds.count - 1)
                                        .help("Move down")

                                        Toggle("", isOn: Binding(
                                            get: { visible },
                                            set: { show in toggleSidebarVisibility(id: id, show: show) }
                                        ))
                                        .labelsHidden()
                                        .toggleStyle(.switch)
                                        .controlSize(.mini)
                                    }
                                    .padding(.horizontal, 8)
                                    .padding(.vertical, 5)
                                    .background(K.recessed, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                                }
                            }
                        }
                    }

                    Divider()

                    // Pinned saved views
                    VStack(alignment: .leading, spacing: 8) {
                        Text("Pinned views").sectionLabel()
                        VStack(spacing: 4) {
                            ForEach(prefs.views) { view in
                                let pinned = pinnedViews.contains(view.id)
                                HStack(spacing: 8) {
                                    Image(systemName: Place.saved(view.id).symbol)
                                        .foregroundStyle(pinned ? K.text : K.faint)
                                        .frame(width: 16)
                                    Text(view.name)
                                        .font(.system(size: 12.5))
                                        .foregroundStyle(pinned ? K.text : K.muted)
                                    if view.builtin {
                                        Text("Built-in")
                                            .font(.system(size: 10.5))
                                            .foregroundStyle(.tertiary)
                                    }
                                    Spacer()
                                    Toggle("", isOn: Binding(
                                        get: { pinned },
                                        set: { on in togglePinnedView(id: view.id, pin: on) }
                                    ))
                                    .labelsHidden()
                                    .toggleStyle(.switch)
                                    .controlSize(.mini)
                                }
                                .padding(.horizontal, 8)
                                .padding(.vertical, 5)
                                .background(K.recessed, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                            }
                        }
                    }

                    Divider()

                    // Sessions
                    VStack(alignment: .leading, spacing: 8) {
                        Text("Sessions").sectionLabel()
                        if sessionNames.isEmpty {
                            Text("No active sessions yet.")
                                .font(.system(size: 12))
                                .foregroundStyle(.secondary)
                        } else {
                            VStack(spacing: 4) {
                                ForEach(sessionNames, id: \.self) { name in
                                    let pinned = pinnedSessions.contains(name)
                                    let hidden = hiddenSessions.contains(name)
                                    HStack(spacing: 8) {
                                        SessionIcon(name: name, size: 15)
                                        Text(name)
                                            .font(.system(size: 12.5))
                                            .foregroundStyle(hidden ? K.muted : K.text)
                                        Spacer()
                                        Button {
                                            togglePinnedSession(name)
                                        } label: {
                                            Label(pinned ? "Pinned" : "Pin", systemImage: pinned ? "pin.fill" : "pin")
                                                .font(.system(size: 11.5))
                                                .foregroundStyle(pinned ? K.accent : K.muted)
                                        }
                                        .buttonStyle(.borderless)

                                        Button {
                                            toggleHiddenSession(name)
                                        } label: {
                                            Label(hidden ? "Hidden" : "Hide", systemImage: hidden ? "eye.slash" : "eye")
                                                .font(.system(size: 11.5))
                                                .foregroundStyle(hidden ? K.blocked : K.muted)
                                        }
                                        .buttonStyle(.borderless)
                                    }
                                    .padding(.horizontal, 8)
                                    .padding(.vertical, 5)
                                    .background(K.recessed, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                                }
                            }
                        }
                    }
                }
                .padding(18)
            }

            Divider()
            HStack {
                Button("Reset to defaults") {
                    Task { await prefs.resetDesktop() }
                }
                .buttonStyle(.borderless)
                .foregroundStyle(K.muted)
                Spacer()
                Button("Done") { dismiss() }
                    .buttonStyle(.borderedProminent)
            }
            .padding(14)
        }
        .frame(width: 440, height: 560)
    }

    private func moveSidebarItem(ids: [String], from idx: Int, by delta: Int) {
        let nextIdx = idx + delta
        guard ids.indices.contains(idx), ids.indices.contains(nextIdx) else { return }
        var copy = ids
        let item = copy.remove(at: idx)
        copy.insert(item, at: nextIdx)
        Task { await UiPrefs.shared.saveDesktop(["sidebar_order": copy]) }
    }

    private func toggleSidebarVisibility(id: String, show: Bool) {
        var hidden = UiPrefs.shared.desktop.sidebarHidden
        if show {
            hidden.removeAll { $0 == id }
        } else if !hidden.contains(id) {
            hidden.append(id)
        }
        Task { await UiPrefs.shared.saveDesktop(["sidebar_hidden": hidden]) }
    }

    private func togglePinnedView(id: String, pin: Bool) {
        var pinned = UiPrefs.shared.desktop.pinnedViews
        if pin {
            if !pinned.contains(id) { pinned.append(id) }
        } else {
            pinned.removeAll { $0 == id }
        }
        Task { await UiPrefs.shared.saveDesktop(["pinned_views": pinned]) }
    }

    private func togglePinnedSession(_ name: String) {
        var pinned = UiPrefs.shared.desktop.pinnedSessions
        if let idx = pinned.firstIndex(of: name) {
            pinned.remove(at: idx)
        } else {
            pinned.append(name)
        }
        Task { await UiPrefs.shared.saveDesktop(["pinned_sessions": pinned]) }
    }

    private func toggleHiddenSession(_ name: String) {
        var hidden = UiPrefs.shared.desktop.hiddenSessions
        if let idx = hidden.firstIndex(of: name) {
            hidden.remove(at: idx)
        } else {
            hidden.append(name)
        }
        Task { await UiPrefs.shared.saveDesktop(["hidden_sessions": hidden]) }
    }
}

/// Under the sidebar: hints for what's off, and the hub's connection.
struct SidebarFoot: View {
    var onCustomize: (() -> Void)? = nil
    @Environment(Store.self) private var store
    @AppStorage("theme") private var theme = "system"

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if let onCustomize {
                Button(action: onCustomize) {
                    HStack(spacing: 6) {
                        Image(systemName: "slider.horizontal.3").font(.system(size: 11)).frame(width: 14)
                        Text("Customize Sidebar…").font(.system(size: 11.5))
                        Spacer()
                    }
                    .foregroundStyle(.secondary)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help("Reorder sidebar items, pin views or sessions, and set the launch view")
            }
            // Which Wheelhouse, and the build: Dev's is a nightly's foot.
            if Flavor.isDev {
                HStack(spacing: 6) {
                    DevBadge()
                    Text(Flavor.build ?? "Wheelhouse Dev").font(.system(size: 11, design: .monospaced)).foregroundStyle(.secondary).lineLimit(1).truncationMode(.middle)
                }
            }
            // Remote control-plane indicator when not connected to localhost.
            if !store.hub.isLocalHub {
                Button {
                    UserDefaults.standard.set("hub", forKey: "settingsTab")
                    NSApp.activate()
                    Windows.openSettings?()
                } label: {
                    HStack(spacing: 5) {
                        Image(systemName: "network").font(.system(size: 10.5)).foregroundStyle(K.accent).frame(width: 14)
                        Text(store.hub.base.host ?? store.hub.base.absoluteString)
                            .font(.system(size: 11, design: .monospaced))
                            .foregroundStyle(K.text2)
                            .lineLimit(1)
                            .truncationMode(.middle)
                        Spacer()
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help("Connected to remote control plane \(store.hub.base.absoluteString). Click to open Setup & Hub settings.")
            }
            // Dev has the runtimes, Linear and the hooks off on purpose: no hints to turn them on.
            if let s = store.state, !Flavor.isDev {
                if !s.hooks { hint("Hooks off", "wh hooks install", "Claude Code's hooks are off, so dockets are named after their panes and turns carry no message.", symbol: "link") }
                if !s.linear { hint("Linear off", "wh setup-linear", "Connect Linear to start dockets from issues and link issues to dockets.", symbol: "circle.hexagongrid") }
                ForEach(s.lostRuntimes, id: \.name) { r in
                    Button { openRuntimeSettings() } label: {
                        HStack(spacing: 6) {
                            Circle().fill(K.blocked).frame(width: 7, height: 7)
                            Text(r.text)
                                .font(.system(size: 11.5, weight: .medium))
                                .foregroundStyle(K.blocked)
                                .lineLimit(1)
                                .truncationMode(.tail)
                            Spacer(minLength: 0)
                        }
                        .padding(.horizontal, 8)
                        .frame(height: 26)
                        .background(K.warningTint, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                        .overlay(RoundedRectangle(cornerRadius: 6, style: .continuous).strokeBorder(K.blocked.opacity(0.25)))
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help("\(r.detail) (open Settings › Runtime)")
                }
            }
            HStack(spacing: 6) {
                if !hideBaseLine {
                    Button {
                        guard !Flavor.isDev else { return }
                        openRuntimeSettings()
                    } label: {
                        HStack(spacing: 6) {
                            Circle().fill(dotColor).frame(width: 7, height: 7)
                            Text(baseConnection)
                                .font(.system(size: 11.5))
                                .foregroundStyle(baseIsWarn ? K.blocked : Color.secondary)
                                .lineLimit(1)
                        }
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help(Flavor.isDev ? baseConnection : "\(baseConnection) (open Settings › Runtime)")
                }
                Spacer()
                Picker("Theme", selection: $theme) {
                    Image(systemName: "circle.lefthalf.filled").tag("system").help("System: follow macOS")
                    Image(systemName: "sun.max").tag("light").help("Light")
                    Image(systemName: "moon").tag("dark").help("Dark")
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .controlSize(.mini)
                .frame(width: 84)
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
    }

    private func openRuntimeSettings() {
        UserDefaults.standard.set("agents", forKey: "settingsTab")
        NSApp.activate()
        Windows.openSettings?()
    }

    private var hasLostBanner: Bool {
        !Flavor.isDev && store.state?.lostRuntimes.isEmpty == false
    }

    private var connectedTitles: [String] {
        guard let s = store.state else { return [] }
        return orderRuntimes(s.runtimes).filter(\.connected).map(\.title)
    }

    private var hideBaseLine: Bool {
        hasLostBanner && connectedTitles.isEmpty && store.live
    }

    private var baseIsWarn: Bool {
        if hasLostBanner && !connectedTitles.isEmpty && store.live { return false }
        guard !Flavor.isDev, let s = store.state else { return false }
        return !s.connection.ok || !store.live
    }

    private var dotColor: Color {
        if Flavor.isDev, store.state != nil { return K.brand }
        guard let s = store.state else { return store.error == nil ? K.faint : K.error }
        if hasLostBanner && !connectedTitles.isEmpty && store.live { return K.working }
        return s.connection.ok && store.live ? K.working : K.blocked
    }

    private var baseConnection: String {
        if Flavor.isDev, store.state != nil { return "Nothing live" }
        guard let s = store.state else { return store.error == nil ? "Connecting…" : "Hub unreachable" }
        if !store.live { return store.wasLive ? "Reconnecting to the hub…" : "Connecting…" }
        if hasLostBanner, !connectedTitles.isEmpty {
            return connectedTitles.count > 1 ? connectedTitles.joined(separator: " · ") : "Following \(connectedTitles[0])"
        }
        return s.connection.text
    }

    private func hint(_ title: String, _ command: String, _ why: String, symbol: String) -> some View {
        Button {
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(command, forType: .string)
            store.toast("Copied “\(command)”. Run it in a terminal.")
        } label: {
            HStack(spacing: 6) {
                Image(systemName: symbol).frame(width: 14)
                Text(title)
                Spacer()
                Text("Turn on").foregroundStyle(K.accent)
            }
            .font(.system(size: 11.5))
            .foregroundStyle(.secondary)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help("\(why) Click to copy the command: \(command)")
    }
}

/// The hub isn't answering: say so, and offer to start it (local) or retry (remote).
struct HubDownView: View {
    @Environment(Store.self) private var store
    var body: some View {
        if store.hub.isLocalHub {
            ContentUnavailableView {
                Label("The hub isn't running", systemImage: "bolt.horizontal.circle")
            } description: {
                Text(Flavor.isDev
                    ? "Wheelhouse Dev shows what its own hub keeps: a copy of your dockets. Start it here, or with `wh-dev up` in a terminal. It runs at login from then on."
                    : "Wheelhouse.app shows what the hub (wh serve) keeps. Start it here, or with `wh up` in a terminal. It runs at login from then on.")
            } actions: {
                Button(store.startingHub ? "Starting…" : "Start the hub") { store.startHub() }
                    .buttonStyle(.borderedProminent)
                    .disabled(store.startingHub)
                SettingsLink { Text("Use another hub…") }
            }
        } else {
            ContentUnavailableView {
                Label("Can't reach the control plane", systemImage: "network.slash")
            } description: {
                Text("Wheelhouse couldn't connect to \(store.hub.base.absoluteString). Check your network or Tailscale connection, then retry.")
            } actions: {
                Button("Retry") { store.switchHub() }
                    .buttonStyle(.borderedProminent)
                SettingsLink { Text("Hub settings…") }
            }
        }
    }
}

/// Toasts: what just happened, with Undo where it can be undone.
struct ToastStack: View {
    @Environment(Store.self) private var store
    var body: some View {
        VStack(spacing: 6) {
            ForEach(store.toasts) { t in
                HStack(spacing: 10) {
                    if t.error { Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(K.error) }
                    Text(t.text).font(.system(size: 12.5)).lineLimit(3)
                    if let a = t.action {
                        Button(a.label) {
                            a.run()
                            store.dismiss(t)
                        }
                        .buttonStyle(.borderless)
                        .foregroundStyle(K.accent)
                        .fontWeight(.semibold)
                    }
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 9)
                .background(.regularMaterial, in: Capsule())
                .overlay(Capsule().strokeBorder(K.line))
                .shadow(color: .black.opacity(0.15), radius: 12, y: 4)
                .transition(.move(edge: .bottom).combined(with: .opacity))
                .onTapGesture { store.dismiss(t) }
            }
        }
        .padding(.bottom, 18)
        .animation(.spring(duration: 0.3), value: store.toasts.map(\.id))
    }
}

/// Every key, in one place (⌘/).
struct ShortcutsSheet: View {
    @Environment(\.dismiss) private var dismiss

    private var groups: [(String, [(String, String)])] {
        [
            ("Anywhere", [(Flavor.chord, "\(Flavor.name) over any app: approve, answer, find a docket, start one")]),
            ("Go", [
                ("⌘K  or  /", "Search dockets and commands"),
                ("⌘1 … ⌘9", "Inbox, Reviews, Builds, Active, All, Done, Agents, Memory, Recap"),
                ("G, then I R B A D X N F E T M P S", "Go to any view (Traffic, Effects, Team when in workspace, Settings)"),
                ("⌘R", "Refresh"),
                ("⌘,", "Settings: standing orders, agents, repos, guides"),
            ]),
            ("Create", [("⌘N  or  C", "New docket"), ("⇧⌘N", "Start an agent on a new docket")]),
            ("Inbox", Keymap.entries(in: .inbox).map { ($0.key, $0.description) }),
            ("A docket", Keymap.entries(in: .docket).map { ($0.key, $0.description) } + [
                ("⇧⌘O", "Open the pane in Rex or Herdr"),
                ("⇧⌘P", "Peek at the pane"),
                ("⇧⌘R", "Read the record"),
                ("⌥⌘1 … ⌥⌘4", "To do, In progress, Done, Dropped"),
                ("⇧⌘U", "Run its checks"),
                ("⇧⌘H", "Hold, or resume"),
                ("⇧⌘A", "Start an agent on it"),
                ("Drop a file", "Keep it with the docket, pinned by its hash"),
            ]),
            ("Writing", [("⌘↩", "Send, save, or note"), ("↩  /  ⇧↩", "In Chat: send / a new line"), ("Esc", "Cancel"), ("⌘B  ⌘I", "Bold, italic (Markdown)")]),
        ]
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack {
                Text("Keyboard Shortcuts").font(.system(size: 15, weight: .semibold))
                Spacer()
                Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            .padding(16)
            Divider()
            ScrollView {
                LazyVGrid(columns: [GridItem(.flexible(), spacing: 24, alignment: .topLeading), GridItem(.flexible(), alignment: .topLeading)], alignment: .leading, spacing: 22) {
                    ForEach(groups, id: \.0) { title, keys in
                        VStack(alignment: .leading, spacing: 7) {
                            Text(title).sectionLabel()
                            ForEach(keys, id: \.0) { k, what in
                                HStack(alignment: .firstTextBaseline, spacing: 10) {
                                    Text(k).font(.system(size: 12, weight: .medium, design: .rounded)).foregroundStyle(K.text)
                                        .padding(.horizontal, 6).padding(.vertical, 2)
                                        .background(K.recessed, in: RoundedRectangle(cornerRadius: 5))
                                        .overlay(RoundedRectangle(cornerRadius: 5).strokeBorder(K.line))
                                    Text(what).font(.system(size: 12.5)).foregroundStyle(K.text2).fixedSize(horizontal: false, vertical: true)
                                }
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                    }
                }
                .padding(20)
            }
        }
        .frame(width: 720, height: 520)
    }
}
