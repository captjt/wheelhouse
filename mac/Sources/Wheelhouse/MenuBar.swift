import AppKit
import ServiceManagement
import SwiftUI
import UserNotifications

/// The menu bar's wheel: orange, with a count, while something needs you.
struct MenuBarLabel: View {
    @Environment(Store.self) private var store
    var body: some View {
        let n = Notifier.needsYouCount(items: store.inbox)
        HStack(spacing: 3) {
            Image(nsImage: Self.wheel(alert: n > 0))
            // Beside the daily one, Dev says which it is: a blue wheel and a DEV pill.
            if Flavor.isDev { Image(nsImage: Self.devPill) }
            if n > 0 { Text("\(n)").monospacedDigit() }
        }
    }

    /// The mark, drawn for the menu bar: a template (it follows the bar)
    /// unless it's calling for you, in orange.
    static func wheel(alert: Bool) -> NSImage {
        let size = NSSize(width: 16, height: 16)
        let img = NSImage(size: size, flipped: false) { r in
            let u = r.width / 32
            let c = NSPoint(x: r.midX, y: r.midY)
            (alert ? NSColor(srgbRed: 0.965, green: 0.51, blue: 0.122, alpha: 1) : Flavor.isDev ? Self.devBlue : NSColor.black).set()
            let ring = NSBezierPath(ovalIn: NSRect(x: c.x - 10.5 * u, y: c.y - 10.5 * u, width: 21 * u, height: 21 * u))
            ring.lineWidth = 3.4 * u
            ring.stroke()
            NSBezierPath(ovalIn: NSRect(x: c.x - 3.6 * u, y: c.y - 3.6 * u, width: 7.2 * u, height: 7.2 * u)).fill()
            for i in 0 ..< 6 {
                let a = CGFloat(i) * .pi / 3 + .pi / 2
                let p = NSBezierPath()
                p.move(to: NSPoint(x: c.x + cos(a) * 11 * u, y: c.y + sin(a) * 11 * u))
                p.line(to: NSPoint(x: c.x + cos(a) * 14.5 * u, y: c.y + sin(a) * 14.5 * u))
                p.lineWidth = 3 * u
                p.lineCapStyle = .round
                p.stroke()
            }
            return true
        }
        // Dev's stays blue in a light or dark bar; the daily one follows the bar.
        img.isTemplate = !alert && !Flavor.isDev
        return img
    }

    static let devBlue = NSColor(srgbRed: 0.184, green: 0.49, blue: 1, alpha: 1)

    /// Dev's pill: DEV in white on blue, drawn once.
    static let devPill: NSImage = {
        let text = NSAttributedString(string: "DEV", attributes: [.font: NSFont.systemFont(ofSize: 9, weight: .heavy), .foregroundColor: NSColor.white, .kern: 0.5])
        let t = text.size()
        let size = NSSize(width: ceil(t.width) + 9, height: 13)
        return NSImage(size: size, flipped: false) { r in
            devBlue.setFill()
            NSBezierPath(roundedRect: r, xRadius: r.height / 2, yRadius: r.height / 2).fill()
            text.draw(at: NSPoint(x: (r.width - t.width) / 2, y: (r.height - t.height) / 2 + 0.5))
            return true
        }
    }()
}

/// The menu bar's panel: what needs you, answerable in place.
struct MenuBarPanel: View {
    @Environment(Store.self) private var store
    @Environment(\.openWindow) private var openWindow
    @Environment(\.openSettings) private var openSettings

    var body: some View {
        let items = store.inbox
        let waiting = Notifier.needsYouCount(items: items)
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 8) {
                HubAvatar(size: 20)
                Text(Flavor.name).font(.system(size: 13, weight: .semibold))
                DevBadge()
                Spacer()
                Text(waiting > 0 ? "\(waiting) waiting on you" : (items.isEmpty ? "All caught up" : "\(items.count) recent")).font(.system(size: 12)).foregroundStyle(.secondary)
            }
            .padding(.horizontal, 14).padding(.vertical, 11)
            Divider()
            if store.hubDown {
                VStack(spacing: 10) {
                    if store.hub.isLocalHub {
                        Text("The hub isn't running.").font(.system(size: 12.5))
                        Button(store.startingHub ? "Starting…" : "Start the hub") { store.startHub() }.buttonStyle(.borderedProminent).controlSize(.small)
                    } else {
                        Text("Can't reach \(store.hub.base.host ?? store.hub.base.absoluteString).").font(.system(size: 12.5))
                        Button("Retry") { store.switchHub() }.buttonStyle(.borderedProminent).controlSize(.small)
                    }
                }
                .frame(maxWidth: .infinity).padding(20)
            } else if items.isEmpty {
                VStack(spacing: 6) {
                    Image(systemName: "checkmark.circle").font(.system(size: 22)).foregroundStyle(K.working)
                    Text("Nothing is waiting on you.").font(.system(size: 12.5)).foregroundStyle(.secondary)
                }
                .frame(maxWidth: .infinity).padding(22)
            } else {
                // A panel sizes to what's in it: a few items as they are,
                // more in a scroller of a fixed height.
                let list = VStack(alignment: .leading, spacing: 0) {
                    ForEach(items.prefix(12)) { it in
                        PanelItem(it: it) {
                            Windows.showMain()
                            Nav.main.show(it.docketId, store: store)
                        }
                        Divider().opacity(0.5)
                    }
                }
                if items.count <= 5 {
                    list
                } else {
                    ScrollView { list }.frame(height: 460)
                }
            }
            Divider()
            HStack(spacing: 4) {
                let connOk = store.state?.connection.ok == true && store.live
                let connText: String = {
                    if !store.hub.isLocalHub {
                        let host = store.hub.base.host ?? store.hub.base.absoluteString
                        return store.state != nil && store.live ? "Remote · \(host)" : "Can't reach \(host)"
                    }
                    return store.state?.connection.text ?? "Hub unreachable"
                }()
                Button {
                    UserDefaults.standard.set(store.hub.isLocalHub ? "agents" : "hub", forKey: "settingsTab")
                    NSApp.activate()
                    openSettings()
                } label: {
                    HStack(spacing: 4) {
                        Circle().fill(connOk ? K.working : K.blocked).frame(width: 6, height: 6)
                        Text(connText).font(.system(size: 11)).foregroundStyle(connOk ? Color.secondary : K.blocked).lineLimit(1)
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help("\(connText) (open Settings › Runtime)")
                Spacer()
                Button { Windows.showMain() } label: { Text("Open \(Flavor.name)") }.buttonStyle(.borderless).font(.system(size: 12))
                Menu {
                    Button("New Docket…") { Windows.showMain(); Nav.main.creating = .blank }
                    Button("Start an Agent…") { Windows.showMain(); Nav.main.creating = .agent }
                    Divider()
                    Button("Settings…") { NSApp.activate(); openSettings() }
                    Button("Quit \(Flavor.name)") { NSApp.terminate(nil) }
                } label: { Image(systemName: "ellipsis.circle") }
                    .menuStyle(.borderlessButton).menuIndicator(.hidden).fixedSize()
            }
            .padding(.horizontal, 12).padding(.vertical, 8)
        }
        .frame(width: 380)
        .opener()
    }
}

private struct PanelItem: View {
    let it: InboxItem
    let open: () -> Void
    @Environment(Store.self) private var store
    @State private var hover = false

    var body: some View {
        let live = it.live ?? it.docket?.live
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .top, spacing: 9) {
                LiveIcon(state: it.kind == .error ? .error : it.kind == .done ? .done : .blocked, size: 13).padding(.top, 2)
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 6) {
                        Text(it.title).font(.system(size: 12.5, weight: .semibold)).lineLimit(1)
                        Spacer(minLength: 4)
                        if let w = it.remoteWorker {
                            Chip(text: "on \(w)", color: K.muted)
                        }
                        StaleChip(live: live, reason: store.state?.staleReason(for: live))
                        Text(ago(it.at)).font(.system(size: 11)).foregroundStyle(.tertiary)
                    }
                    Text("\(it.docketId)  \(it.who.map { "\($0) · " } ?? "")\(it.line)").font(.system(size: 11.5)).foregroundStyle(.secondary).lineLimit(2)
                }
            }
            Group {
                if let rp = it.remotePrompt {
                    PromptCard(ask: rp, row: true)
                } else if let p = it.pr, p.attention?.kind == "ready" {
                    ReviewActions(p: p, small: true)
                } else if let m = it.msg, !m.options.isEmpty {
                    OptionButtons(m: m)
                } else if it.kind == .blocked, let d = it.docket, (it.live ?? d.live)?.short == true {
                    AnswerButtons(d: d, block: d.blockFor(it.agent), live: it.live, small: true)
                }
            }
            .padding(.leading, 22)
        }
        .padding(.horizontal, 14).padding(.vertical, 9)
        .background(hover ? K.hover : .clear)
        .contentShape(Rectangle())
        .onHover { hover = $0 }
        .onTapGesture(perform: open)
    }
}

// ---- Settings ----

/// Settings: the app's own (General, Notifications, Hub), and what
/// Wheelhouse does on its own (Standing Orders, Agents, Repos, Guides &
/// Briefs), kept by the hub. Each tab sizes the window for itself.
struct SettingsView: View {
    @Environment(Store.self) private var store
    @State private var model = SettingsModel()
    @AppStorage("settingsTab") private var tab = "general"

    var body: some View {
        TabView(selection: $tab) {
            GeneralSettings().tabItem { Label("General", systemImage: "gearshape") }.tag("general")
            OrdersSettings().tabItem { Label("Standing Orders", systemImage: "list.bullet.clipboard") }.tag("orders")
            AgentsSettings().tabItem { Label("Agents", systemImage: "person.2") }.tag("agents")
            WorkersSettings().tabItem { Label("Workers", systemImage: "server.rack") }.tag("workers")
            ProvidersSettings().tabItem { Label("Providers", systemImage: "shippingbox") }.tag("providers")
            PoolsSettings().tabItem { Label("Pools", systemImage: "square.grid.2x2") }.tag("pools")
            ReposSettings().tabItem { Label("Repos", systemImage: "folder") }.tag("repos")
            GuidesSettings().tabItem { Label("Guides & Briefs", systemImage: "text.book.closed") }.tag("guides")
            MemorySettings().tabItem { Label("Memory", systemImage: "brain") }.tag("memory")
            NotificationSettings().tabItem { Label("Notifications", systemImage: "bell.badge") }.tag("notifications")
            HubSettings().tabItem { Label("Setup & Hub", systemImage: "bolt.horizontal.circle") }.tag("hub")
        }
        .environment(model)
        .onChange(of: store.settingsChanges) { _, _ in
            Task { await model.consumeEvents(store.settingsEvents) }
        }
        .onReceive(NotificationCenter.default.publisher(for: .snapshotPatch)) { n in
            // Snapshots: a change the hub refuses, to show where its words go.
            guard let (key, patch) = n.object as? (String, [String: Any]) else {
                model.errors = [:]
                model.conflicts = [:]
                return
            }
            Task { await model.change(key, patch) }
        }
    }
}

private struct GeneralSettings: View {
    @Environment(SettingsModel.self) private var model
    @AppStorage("theme") private var theme = "system"
    @AppStorage("menuBar") private var menuBar = true
    @AppStorage("quickPanel") private var quickPanel = true
    @State private var login = SMAppService.mainApp.status == .enabled
    @State private var loginError: String?
    @State private var showDisplayDefaults = false

    var body: some View {
        let displayEntries = model.schemaEntries(section: "Display")
        Form {
            Section("App") {
                Picker("Appearance", selection: $theme) {
                    Text("System").tag("system")
                    Text("Light").tag("light")
                    Text("Dark").tag("dark")
                }
                .pickerStyle(.segmented)
                Toggle("Show Wheelhouse in the menu bar", isOn: $menuBar)
                Toggle("Open \(Flavor.name) from any app with \(Flavor.chord)", isOn: $quickPanel)
                    .onChange(of: quickPanel) { QuickPanel.apply() }
                Toggle("Open at login", isOn: Binding(get: { login }, set: { on in
                    do {
                        if on { try SMAppService.mainApp.register() } else { try SMAppService.mainApp.unregister() }
                        login = on
                        loginError = nil
                    } catch {
                        loginError = error.localizedDescription
                    }
                }))
                if let loginError { Text(loginError).font(.caption).foregroundStyle(K.error) }
            }

            if !displayEntries.isEmpty {
                Section {
                    DisclosureGroup("Synced display defaults (\(displayEntries.count))", isExpanded: $showDisplayDefaults) {
                        ForEach(displayEntries, id: \.["key"].str) { entry in
                            RegistryEntryRow(entry: entry)
                        }
                    }
                } header: {
                    Text("Display")
                } footer: {
                    Text("Desktop, Mac, and phone layout defaults synced through settings.json. Most are also adjustable directly from the Display popover.")
                        .font(.system(size: 11.5)).foregroundStyle(.secondary)
                }
            }
        }
        .formStyle(.grouped)
        .frame(width: 640, height: showDisplayDefaults ? 560 : 340)
        .task { await model.load() }
    }
}

private struct NotificationSettings: View {
    @Environment(SettingsModel.self) private var model
    @AppStorage("notify") private var notify = true
    @State private var status: UNAuthorizationStatus = .notDetermined

    @AppStorage("soundPack") private var pack = ""

    var body: some View {
        Form {
            ConfigProblems()
            Section {
                Toggle("Notify me about what needs me", isOn: $notify)
                    .onChange(of: notify) { Store.shared.reconnect() }
                Text("Prompts to approve, messages and questions, a finished turn from an agent you messaged, and reviews ready to post. Each has its answer on the banner, and goes away once answered anywhere.")
                    .font(.caption).foregroundStyle(.secondary)
                LabeledContent("macOS") {
                    switch status {
                    case .authorized, .provisional: Text("Allowed").foregroundStyle(K.working)
                    case .denied: Text("Turned off in System Settings").foregroundStyle(K.error)
                    default: Text("Not asked yet").foregroundStyle(.secondary)
                    }
                }
                HStack {
                    Button("Send a Test") { Notifier.shared.test() }
                    Button("Open System Settings…") {
                        NSWorkspace.shared.open(URL(string: "x-apple.systempreferences:com.apple.Notifications-Settings.extension?id=dev.wheelhouse.app")!)
                    }
                }
            } header: {
                Text("This Mac")
            }
            SoundSection()
            PushSubscriptionsSection()
        }
        .formStyle(.grouped)
        .frame(width: 640, height: SoundPacks.shared.installed.contains { $0.name == pack } ? 680 : 580)
        .task {
            status = await Notifier.shared.status()
            await model.load()
        }
    }
}

/// Draft state for HubSettings address editing, decoupled from live
/// `UserDefaults("hubAddress")` so background polls never hit half-typed URLs.
struct HubAddressDraft: Equatable {
    var persisted: String
    var draft: String

    init(persisted: String = HubClient.defaultAddress) {
        self.persisted = persisted
        self.draft = persisted
    }

    static func normalized(_ raw: String) -> String {
        let trimmed = raw.trimmingCharacters(in: CharacterSet(charactersIn: "/ "))
        return trimmed.isEmpty ? HubClient.defaultAddress : trimmed
    }

    mutating func syncFromPersisted(_ value: String) {
        persisted = value
        draft = value
    }

    func canConnect(currentBase: String) -> Bool {
        Self.normalized(draft) != Self.normalized(currentBase)
    }

    mutating func commit() -> String {
        let next = Self.normalized(draft)
        persisted = next
        draft = next
        return next
    }
}

private struct HubSettings: View {
    @Environment(Store.self) private var store
    @Environment(SettingsModel.self) private var model
    @AppStorage("hubAddress") private var address = HubClient.defaultAddress
    @State private var draftAddress = ""

    private var controlPlaneURL: String? {
        let candidate = model.schemaEntry("execution.control")?["value"].text
            ?? model.setup?["execution"]["control"].text
        guard let candidate = candidate?.trimmingCharacters(in: CharacterSet(charactersIn: "/ ")),
              !candidate.isEmpty,
              let url = URL(string: candidate),
              !HubClient.isLocal(url: url)
        else { return nil }
        return candidate
    }

    var body: some View {
        let isLocal = store.hub.isLocalHub
        let envOverride = store.hub.envOverrideAddress
        let currentBase = store.hub.base.absoluteString.trimmingCharacters(in: CharacterSet(charactersIn: "/ "))

        Form {
            ConfigProblems()
            Section("Hub") {
                HStack(spacing: 8) {
                    Chip(
                        text: isLocal ? "This Mac (local)" : "Remote control plane",
                        color: isLocal ? K.working : K.accent
                    )
                    if let envOverride {
                        HStack(spacing: 4) {
                            Image(systemName: "lock.fill").font(.system(size: 9.5))
                            Text("Set by WH_APP_HUB").font(.system(size: 10.5, weight: .medium))
                        }
                        .foregroundStyle(K.blocked)
                        .padding(.horizontal, 7).padding(.vertical, 2)
                        .background(K.recessed, in: Capsule())
                        .overlay(Capsule().strokeBorder(K.line2))
                        .help("WH_APP_HUB=\(envOverride) overrides the saved hub address.")
                    }
                    Spacer()
                }

                if let envOverride {
                    Text("Connected to \(envOverride) via the WH_APP_HUB environment variable. Unset WH_APP_HUB to edit the address here.")
                        .font(.caption)
                        .foregroundStyle(K.blocked)
                        .textSelection(.enabled)
                }

                HStack(spacing: 8) {
                    TextField("Address", text: $draftAddress, prompt: Text(HubClient.defaultAddress))
                        .disabled(envOverride != nil)
                        .onSubmit { applyAddress(draftAddress) }
                    if envOverride == nil {
                        Button("Connect") { applyAddress(draftAddress) }
                            .controlSize(.small)
                            .disabled(HubAddressDraft.normalized(draftAddress) == HubAddressDraft.normalized(currentBase))
                    }
                }

                Text(isLocal
                    ? "Connected to the hub on this Mac (\(HubClient.defaultAddress)). Enter a Tailscale HTTPS URL (e.g. https://studio.tailnet.ts.net) to drive a remote control plane."
                    : "Connected to a remote control plane at \(currentBase). Local-Mac actions (Start the Hub, Finder paths, local Rex focus) are disabled automatically.")
                    .font(.caption).foregroundStyle(.secondary)

                if envOverride == nil {
                    HStack(spacing: 8) {
                        if !isLocal {
                            Button("Use This Mac (\(HubClient.defaultAddress))") {
                                applyAddress(HubClient.defaultAddress)
                            }
                            .controlSize(.small)
                        }
                        if let controlURL = controlPlaneURL, controlURL != currentBase {
                            Button("Connect to Control Plane (\(controlURL))") {
                                applyAddress(controlURL)
                            }
                            .buttonStyle(.borderedProminent)
                            .tint(K.accent)
                            .controlSize(.small)
                        }
                    }
                }

                LabeledContent("Status") {
                    if let s = store.state {
                        let summary = s.connection.text.hasPrefix("Following") ? "f" + s.connection.text.dropFirst() : s.connection.text
                        Text(isLocal ? "Running · \(summary)" : "Connected · \(summary)")
                            .foregroundStyle(s.connection.ok ? K.working : K.blocked)
                    } else {
                        Text(isLocal ? (store.error ?? "Connecting…") : "Can't reach \(store.hub.base.host ?? currentBase)")
                            .foregroundStyle(K.error)
                    }
                }
                HStack {
                    if isLocal {
                        Button(store.startingHub ? "Starting…" : "Start the Hub") { store.startHub() }.disabled(store.startingHub || store.state != nil)
                        Button("Show the Log") { NSWorkspace.shared.open(URL(fileURLWithPath: NSHomeDirectory() + "/Library/Logs/wheelhouse.log")) }
                    } else {
                        Button("Retry Connection") {
                            store.switchHub()
                            Task { await model.load() }
                        }
                    }
                    Button("Verify Every Record") { store.verifyAll() }
                }
            }
            if isLocal {
                WorkerEnrollmentSection(
                    onConnectControlPlane: envOverride == nil ? { url in applyAddress(url) } : nil
                )
            }
            SetupHubSections()
        }
        .formStyle(.grouped)
        .frame(width: 680, height: 680)
        .onAppear { draftAddress = address }
        .onChange(of: address) { _, newValue in draftAddress = newValue }
        .task { await model.load() }
    }

    private func applyAddress(_ raw: String) {
        let next = HubAddressDraft.normalized(raw)
        draftAddress = next
        address = next
        UserDefaults.standard.set(next, forKey: "hubAddress")
        store.switchHub()
        Task { await model.load() }
    }
}
