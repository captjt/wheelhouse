import SwiftUI
import UniformTypeIdentifiers

// ---- Phase 4: Docket view, tab, and composer helpers ----

/// Default top-level view for a docket: Chat for agent dockets, Docket otherwise.
func defaultDocketViewTab(for d: Docket) -> String {
    d.talks ? "chat" : "docket"
}

/// Secondary content tabs inside the Docket view, below live state and active asks.
enum DocketSectionTab: String, CaseIterable, Identifiable {
    case activity, intent, calls, decisions, verify, artifacts
    var id: String { rawValue }
    var label: String {
        switch self {
        case .activity: "Activity"
        case .intent: "Intent"
        case .calls: "Calls"
        case .decisions: "Decisions"
        case .verify: "Verify"
        case .artifacts: "Artifacts"
        }
    }
}

struct DocketTabInfo: Equatable, Identifiable {
    let tab: DocketSectionTab
    let label: String
    let count: Int
    let dot: Bool
    let badge: String?
    var id: DocketSectionTab { tab }
}

/// Builds the ordered tab strip metadata for a docket page (Activity first by default),
/// optionally ordered and filtered by `ui.desktop.docket_tabs` and `ui.desktop.docket_hidden_tabs`.
func docketTabs(for page: DocketPage, order: [String] = DesktopUiPrefs.defaultDocketTabs, hidden: [String] = []) -> [DocketTabInfo] {
    let d = page.docket
    let callsCount = page.calls?.count ?? 0
    let decisionsCount = page.decisions.count
    let artifactsCount = page.entries.filter { $0.kind == "artifact" }.count
    let ev = page.evidence
    let verifiedChecks = ev.checks.filter(\.isVerified)
    let verifyBadge: String? = {
        if verifiedChecks.contains(where: { !$0.ok && $0.required }) { return "Fail" }
        if !verifiedChecks.isEmpty { return "\(verifiedChecks.count)" }
        if ev.needs && ev.verifiedLines.isEmpty { return "Needs" }
        return nil
    }()

    var byTab: [DocketSectionTab: DocketTabInfo] = [
        .activity: DocketTabInfo(tab: .activity, label: DocketSectionTab.activity.label, count: page.entries.count, dot: false, badge: nil),
        .calls: DocketTabInfo(tab: .calls, label: DocketSectionTab.calls.label, count: callsCount, dot: false, badge: callsCount > 0 ? "\(callsCount)" : nil),
        .decisions: DocketTabInfo(tab: .decisions, label: DocketSectionTab.decisions.label, count: decisionsCount, dot: false, badge: decisionsCount > 0 ? "\(decisionsCount)" : nil),
        .verify: DocketTabInfo(tab: .verify, label: DocketSectionTab.verify.label, count: verifiedChecks.count, dot: !ev.isEmpty && verifyBadge == nil, badge: verifyBadge),
        .artifacts: DocketTabInfo(tab: .artifacts, label: DocketSectionTab.artifacts.label, count: artifactsCount, dot: false, badge: artifactsCount > 0 ? "\(artifactsCount)" : nil),
    ]
    if !d.isCall {
        byTab[.intent] = DocketTabInfo(tab: .intent, label: DocketSectionTab.intent.label, count: d.intentVersions, dot: d.hasIntent, badge: nil)
    }

    let hiddenSet = Set(hidden)
    var orderedTabs: [DocketSectionTab] = []
    for raw in order {
        if let t = DocketSectionTab(rawValue: raw), !orderedTabs.contains(t) {
            orderedTabs.append(t)
        }
    }
    for t in DocketSectionTab.allCases where !orderedTabs.contains(t) {
        orderedTabs.append(t)
    }
    let visible = orderedTabs.compactMap { t -> DocketTabInfo? in
        guard !hiddenSet.contains(t.rawValue) else { return nil }
        return byTab[t]
    }
    if !visible.isEmpty { return visible }
    return byTab[.activity].map { [$0] } ?? []
}

/// Who the Docket composer sends plain text to.
enum ComposerTarget: String, CaseIterable, Identifiable {
    case agent, note
    var id: String { rawValue }
}

/// Default composer target: message the agent when an agent is on the docket,
/// otherwise leave a note on the record.
func defaultComposerTarget(for d: Docket) -> ComposerTarget {
    let hasAgent = d.talks && (!d.onAgents.isEmpty || d.live != nil)
    return hasAgent ? .agent : .note
}

/// Resolved delivery path for a composer submission.
enum ComposerSubmission: Equatable {
    case sendToAgent(text: String, block: String?)
    case compose(text: String)
}

/// Resolves whether a composer submission goes directly to the agent (`store.send`)
/// or through `/compose` (explicit `/commands`, `@mentions`, notes, or image-bearing payloads).
func resolveComposerSubmission(
    text: String,
    target: ComposerTarget,
    docket: Docket,
    hasImages: Bool = false
) -> ComposerSubmission {
    let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
    let kind = Compose.kind(trimmed)
    // Explicit /commands or @mentions always pass straight to /compose.
    if kind != .note {
        return .compose(text: trimmed)
    }
    if target == .agent {
        if let agent = docket.onAgents.first(where: { $0.live != nil }) ?? docket.onAgents.first {
            if hasImages {
                let handle = Compose.atName(pane: agent.pane, role: agent.role, app: agent.app)
                let body = trimmed.isEmpty ? "@\(handle)" : "@\(handle) \(trimmed)"
                return .compose(text: body)
            }
            return .sendToAgent(text: trimmed, block: docket.blockFor(agent))
        }
        if docket.talks, docket.live != nil {
            if hasImages {
                let handle = Compose.atName(pane: docket.agent?.pane ?? "", role: nil, app: docket.agent?.app ?? "claude-code")
                let body = trimmed.isEmpty ? "@\(handle)" : "@\(handle) \(trimmed)"
                return .compose(text: body)
            }
            return .sendToAgent(text: trimmed, block: nil)
        }
    }
    return .compose(text: trimmed)
}

/// The docket a list has selected, or a quiet empty state.
struct DocketDetail: View {
    let id: String?
    var body: some View {
        if let id {
            DocketView(id: id).id(id)
        } else {
            ContentUnavailableView("No docket selected", systemImage: "doc.text", description: Text("Pick one from the list."))
        }
    }
}

/// A docket in its own window: the same view, with its own sheets.
struct DocketWindow: View {
    let id: String
    @State private var nav = Nav()
    @Environment(Store.self) private var store

    var body: some View {
        @Bindable var nav = nav
        DocketView(id: id, standalone: true)
            .modifier(AddCallSheets(nav: nav))
            .environment(nav)
            .frame(minWidth: 620, minHeight: 480)
            .background(K.main)
            .overlay(alignment: .bottom) { ToastStack() }
            .sheet(item: Binding(get: { nav.pane.map(IdBox.init) }, set: { nav.pane = $0?.id })) { b in PaneSheet(id: b.id, block: nav.paneBlock) }
            .sheet(item: Binding(get: { nav.record.map(IdBox.init) }, set: { nav.record = $0?.id })) { b in RecordSheet(id: b.id) }
            .sheet(item: Binding(get: { nav.linking.map(IdBox.init) }, set: { nav.linking = $0?.id })) { b in LinkIssueSheet(docket: b.id) }
            .sheet(item: Binding(get: { nav.holding.map(IdBox.init) }, set: { nav.holding = $0?.id })) { b in HoldSheet(id: b.id) }
            .sheet(item: Binding(get: { nav.starting.map(IdBox.init) }, set: { nav.starting = $0?.id; if $0 == nil { nav.startingPrompt = nil } })) { b in StartAgentSheet(id: b.id, prompt: nav.startingPrompt) }
            .sheet(item: $nav.closing) { c in CloseOnWordSheet(closing: c) }
            .sheet(item: $nav.inspectingRun) { target in RunDetailSheet(target: target) }
            .sheet(item: $nav.inspectingEffect) { target in EffectDetailSheet(target: target) }
            .background(WindowReader { Windows.register($0, nav) })
            .navigationTitle(store.docket(id).map { "\($0.id) · \($0.title)" } ?? id)
    }
}

struct DocketView: View {
    let id: String
    var standalone = false
    /// Inside the Inbox: compact top bar with Chat/Docket switcher, no inspector of its own.
    var embedded = false

    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    @Environment(\.openWindow) private var openWindow
    @State private var loader = PageLoader()
    @State private var tab: String?
    @State private var dropping = false

    private var page: DocketPage? { loader.page(of: id) }
    private var failure: String? { loader.failure }

    var body: some View {
        @Bindable var nav = nav
        Group {
            if let page {
                let d = page.docket
                let activeTab = tab ?? defaultDocketViewTab(for: d)
                let chatting = d.talks && activeTab == "chat"
                VStack(spacing: 0) {
                    if embedded {
                        embeddedBar(d, activeTab: activeTab)
                        Divider()
                    }
                    if chatting {
                        ChatView(d: d, page: page)
                    } else {
                        ScrollViewReader { proxy in
                            ScrollView {
                                DocketBody(page: page, embedded: embedded)
                                    .padding(.horizontal, embedded ? 24 : 36)
                                    .padding(.vertical, 24)
                                    .frame(maxWidth: 820)
                                    .frame(maxWidth: .infinity)
                            }
                            .onReceive(NotificationCenter.default.publisher(for: .snapshotScroll)) { n in
                                if let to = n.object as? String { proxy.scrollTo(to, anchor: .top) }
                            }
                        }
                    }
                }
                .toolbar { if !embedded { toolbar(d) } }
                .inspector(isPresented: embedded ? .constant(false) : Binding<Bool>(
                    get: { UiPrefs.shared.desktop.inspectorOpen },
                    set: { next in
                        nav.inspector = next
                        Task { await UiPrefs.shared.saveDesktop(["inspector_open": next]) }
                    }
                )) {
                    Properties(page: page)
                        .inspectorColumnWidth(min: 240, ideal: 270, max: 360)
                }
            } else if let failure {
                ContentUnavailableView("Can't open \(id)", systemImage: "exclamationmark.triangle", description: Text(failure))
            } else {
                ProgressView().controlSize(.small).frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        // Again when this docket changes (an event names it, or its line in
        // the hub's state changed), and only then: not for another's.
        .task(id: "\(id) \(store.changes(of: id))") { loader.load(id, hub: store.hub, epoch: store.epoch) }
        // Load full run history (up to 200) for this docket so runs older than the 7-day feed snapshot appear.
        .task(id: "\(id):\(store.runBook.snapshotGeneration)") { await store.runBook.loadDocketRuns(id) }
        // What its agents on other Macs are doing: read again when any agent's state, this docket or its runs change.
        .task(id: "\(id) \(store.liveChanges) \(store.changes(of: id)) \(store.runBook.version)") {
            // Events come in bursts: one read for them all.
            try? await Task.sleep(for: .milliseconds(200))
            if !Task.isCancelled { await store.runBook.loadLiveRuns(id) }
        }
        // While the Listener reads a call, look again now and then: it can take minutes.
        .task(id: page?.calls?.contains(where: \.reading) == true) {
            guard page?.calls?.contains(where: \.reading) == true else { return }
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(3))
                if Task.isCancelled { return }
                loader.load(id, hub: store.hub, epoch: store.epoch)
            }
        }
        .onAppear { nav.current = id }
        .onDisappear { loader.stop() }
        .focusedSceneValue(\.docket, embedded ? nil : DocketFocus(id: id, nav: nav))
        .onReceive(NotificationCenter.default.publisher(for: .snapshotTab)) { tab = $0.object as? String }
        .onReceive(NotificationCenter.default.publisher(for: .snapshotScroll)) { n in
            if let to = n.object as? String, ["calls", "verify", "activity", "intent", "decisions", "artifacts"].contains(to) {
                tab = "docket"
            }
        }
        .overlay {
            if dropping {
                RoundedRectangle(cornerRadius: 14).strokeBorder(K.accent, style: StrokeStyle(lineWidth: 2, dash: [6, 4]))
                    .background(K.accentSoft.opacity(0.5), in: RoundedRectangle(cornerRadius: 14))
                    .overlay(Label("Keep it with \(id): the record pins it by its hash", systemImage: "tray.and.arrow.down").font(.system(size: 14, weight: .medium)))
                    .padding(10)
                    .allowsHitTesting(false)
            }
        }
        .dropDestination(for: URL.self) { urls, _ in
            Task { for u in urls { u.isFileURL ? await store.attach(id, file: u) : await store.attach(id, link: u) } }
            return !urls.isEmpty
        } isTargeted: { dropping = $0 }
    }

    @ViewBuilder
    private func embeddedBar(_ d: Docket, activeTab: String) -> some View {
        HStack(spacing: 8) {
            IdText(id: d.id)
            Text(d.title).font(.system(size: 12.5, weight: .semibold)).lineLimit(1)
            StaleChip(live: d.live, reason: store.state?.staleReason(for: d.live))
            Spacer(minLength: 8)
            if d.talks {
                Picker("View", selection: Binding(get: { activeTab }, set: { tab = $0 })) {
                    Text("Chat").tag("chat")
                    Text("Docket").tag("docket")
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .controlSize(.small)
                .frame(width: 132)
                .help("Switch between Chat and Docket")
            }
            if let l = d.live {
                let reason = store.state?.staleReason(for: l)
                // Remote hub: its panes aren't on this Mac; Peek shows their screen here.
                if store.hub.isLocalHub {
                    Button("Open in \(d.runtime)", systemImage: "terminal") { store.openInRex(d.id) }
                        .controlSize(.small)
                        .disabled(reason != nil)
                        .help(reason ?? "Bring the pane to the front in \(d.runtime)")
                }
                Button { nav.peek(d.id) } label: { Image(systemName: "eye") }
                    .controlSize(.small)
                    .disabled(reason != nil)
                    .help(reason ?? "Peek at the pane")
            } else if let r = RemoteAgent.mostUrgent(in: store.runBook.remoteAgents(for: d.id, stateRemotes: d.remoteAgents)) {
                Button("Focus on \(r.worker)", systemImage: "terminal") {
                    store.focusRemote(binding: r.binding, worker: r.worker)
                }
                .controlSize(.small)
                .disabled(r.unreachable)
                .help(r.unreachable ? r.words : "Bring \(r.alias)'s pane to the front on \(r.worker)")
                Button { nav.peek(d.id, block: r.binding) } label: { Image(systemName: "eye") }
                    .controlSize(.small)
                    .disabled(r.unreachable)
                    .help(r.unreachable ? r.words : "Peek at \(r.alias)'s pane on \(r.worker)")
            }
            Button("Open Docket") { openWindow(id: "docket", value: d.id) }.controlSize(.small)
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 8)
        .background(.bar)
    }

    @ToolbarContentBuilder
    private func toolbar(_ d: Docket) -> some ToolbarContent {
        if d.talks {
            ToolbarItem(placement: .principal) {
                Picker("View", selection: Binding(get: { tab ?? defaultDocketViewTab(for: d) }, set: { tab = $0 })) {
                    Text("Chat").tag("chat")
                    Text("Docket").tag("docket")
                }
                .pickerStyle(.segmented)
                .frame(width: 150)
                .help("Talk to the agent, or read the docket")
            }
        }
        ToolbarItemGroup {
            if let l = d.live {
                let reason = store.state?.staleReason(for: l)
                if l.stale {
                    StaleChip(live: l, reason: reason)
                }
                if store.hub.isLocalHub {
                    Button { store.openInRex(d.id) } label: { Label("Open in \(d.runtime)", systemImage: "terminal") }
                        .disabled(reason != nil)
                        .help(reason ?? "Bring the agent's pane to the front in \(d.runtime) (O)")
                }
                Button { nav.peek(d.id) } label: { Label("Peek", systemImage: "eye") }
                    .disabled(reason != nil)
                    .help(reason ?? "Peek at the agent's pane here")
            } else if let r = RemoteAgent.mostUrgent(in: store.runBook.remoteAgents(for: d.id, stateRemotes: d.remoteAgents)) {
                if r.unreachable {
                    Chip(text: "\(r.worker) unreachable", color: K.blocked)
                        .help(r.words)
                }
                Button { store.focusRemote(binding: r.binding, worker: r.worker) } label: { Label("Focus on \(r.worker)", systemImage: "terminal") }
                    .disabled(r.unreachable)
                    .help(r.unreachable ? r.words : "Bring \(r.alias)'s pane to the front on \(r.worker)")
                Button { nav.peek(d.id, block: r.binding) } label: { Label("Peek", systemImage: "eye") }
                    .disabled(r.unreachable)
                    .help(r.unreachable ? r.words : "Peek at \(r.alias)'s pane on \(r.worker)")
            }
            let inspectorOpen = UiPrefs.shared.desktop.inspectorOpen
            Button {
                let next = !inspectorOpen
                nav.inspector = next
                Task { await UiPrefs.shared.saveDesktop(["inspector_open": next]) }
            } label: { Label("Inspector", systemImage: "sidebar.trailing") }
                .help(inspectorOpen ? "Hide inspector (I)" : "Show inspector (I)")
        }
    }
}

/// A docket's page, read as it changes: one read at a time, and one more
/// after it if it changed again meanwhile (a read never starts over, so a
/// busy docket's page still arrives). Once it has the page, it asks only for
/// the entries past its last (`?after=N`) and puts them on the end; it reads
/// the page whole again after a failed read, on a refresh or a reconnect
/// (`Store.epoch`), or when the answer doesn't fit what it holds. The read,
/// the parse and the comparison are off the main thread; an answer the
/// same as the last (304, or the same bytes) changes nothing, and entries
/// that didn't change keep their values, so their rows aren't drawn again.
@MainActor @Observable
final class PageLoader {
    private(set) var page: DocketPage?
    private(set) var failure: String?
    @ObservationIgnored private var id: String?
    @ObservationIgnored private var bytes: Data?
    @ObservationIgnored private var tag: String?
    /// What `bytes` and `tag` answered.
    @ObservationIgnored private var path: String?
    @ObservationIgnored private var memo: JSONMemo = [:]
    /// The next read is of the whole page; and the `Store.epoch` the last
    /// one was read in (a new one reads it whole).
    @ObservationIgnored private var whole = true
    @ObservationIgnored private var epoch = -1
    @ObservationIgnored private var running: Task<Void, Never>?
    @ObservationIgnored private var again = false

    /// The page, if it's `id`'s. (It reads `page` either way, so a view
    /// that asks before the first read still hears when it arrives.)
    func page(of id: String) -> DocketPage? {
        let p = page
        return self.id == id ? p : nil
    }

    func load(_ id: String, hub: HubClient, epoch: Int) {
        if epoch != self.epoch {
            self.epoch = epoch
            whole = true
        }
        if id != self.id {
            stop()
            self.id = id
            page = nil
            failure = nil
            bytes = nil
            tag = nil
            path = nil
            memo = [:]
            whole = true
        }
        if running != nil {
            again = true
            return
        }
        running = Task { [weak self] in
            var more = true
            while more, !Task.isCancelled, let self {
                self.again = false
                await self.read(id, hub: hub)
                more = self.again
            }
            if let self, self.id == id, !Task.isCancelled { self.running = nil }
        }
    }

    /// Stop reading: the page is gone, or shows another docket.
    func stop() {
        running?.cancel()
        running = nil
        again = false
    }

    private func read(_ id: String, hub: HubClient) async {
        let held = page
        // The epoch it starts in: if a new one comes while it runs (a
        // reconnect, a refresh, another hub), what it read is from before,
        // and the page must be read whole again.
        let started = epoch
        let asked = whole ? nil : held?.entries.last?.seq
        let at = "/api/dockets/\(id)" + (asked.map { "?after=\($0)" } ?? "")
        do {
            let got = try await hub.fetch(at, etag: at == path ? tag : nil)
            guard !Task.isCancelled, self.id == id else { return }
            guard case let .new(b, t) = got, at != path || b != bytes else {
                failure = nil
                return
            }
            let last = memo
            let read = try await Task.detached(priority: .userInitiated) { try DocketPage.read(b, asked: asked, over: held, memo: last) }.value
            guard !Task.isCancelled, self.id == id else { return }
            guard epoch == started else {
                whole = true
                again = true
                return
            }
            guard let (p, next) = read else {
                // It doesn't fit what's held: read it whole, now.
                whole = true
                again = true
                return
            }
            memo = next
            bytes = b
            tag = t
            path = at
            page = p
            failure = nil
            whole = false
        } catch {
            guard !Task.isCancelled, self.id == id else { return }
            whole = true
            // A page shown stays as it was; the next change reads it again.
            if page == nil { failure = Store.words(error) }
        }
    }
}

/// Everything on a docket's page, top to bottom: live state & active asks first,
/// followed by a tabbed workspace (Activity default, Intent, Calls, Decisions, Verify, Artifacts).
struct DocketBody: View {
    let page: DocketPage
    var embedded = false
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    @Environment(\.openWindow) private var openWindow
    @State private var earlier = false
    /// Only this agent's activity (its block), or everyone's.
    @State private var only: String?
    @State private var sectionTab: DocketSectionTab = .activity
    @State private var addingIntent = false
    @State private var draftIntent = ""
    @State private var savingIntent = false
    @State private var usageOverride: DocketUsage?

    var body: some View {
        let d = page.docket
        let prefs = UiPrefs.shared
        let tabs = docketTabs(for: page, order: prefs.desktop.docketTabs, hidden: prefs.desktop.docketHiddenTabs)
        let activeTab = tabs.contains(where: { $0.tab == sectionTab }) ? sectionTab : (tabs.first?.tab ?? .activity)
        let activeMessages = store.messages.filter { $0.docket == d.id }
        VStack(alignment: .leading, spacing: 20) {
            VStack(alignment: .leading, spacing: 8) {
                TitleView(d: d)
                Chips(d: d)
            }
            HoldBanner(d: d)
            // Live state & active asks above the fold: prompts, messages, review/build banners, subagents.
            ForEach(Array(d.lives.enumerated()), id: \.offset) { _, x in
                let name = x.agent.map { d.several ? $0.label : appName($0.app) } ?? appName(d.agent?.app)
                let block = d.blockFor(x.agent)
                let runtime = x.agent?.runtime ?? d.runtime
                let l = x.live
                let reason = store.state?.staleReason(for: l)
                let answerWhy = store.state?.staleAnswerReason(for: l)
                if l.state == .blocked {
                    let multiOpts = l.answerable && PromptOption.hasMultiOptions(l.options)
                    Callout(tone: .blocked) {
                        VStack(alignment: .leading, spacing: 6) {
                            HStack(spacing: 6) {
                                Text("\(name) is waiting on you\(l.kind.map { " · \($0)" } ?? "")").font(.system(size: 13, weight: .semibold))
                                if d.several { StaleChip(live: l, reason: reason) }
                                if multiOpts {
                                    Spacer(minLength: 8)
                                    if store.hub.isLocalHub {
                                        Button("Open in \(runtime)") { store.openInRex(d.id, block: block) }
                                            .controlSize(.small)
                                            .disabled(reason != nil)
                                    } else {
                                        Button("Peek pane") { nav.peek(d.id, block: block) }
                                            .controlSize(.small)
                                            .disabled(reason != nil)
                                    }
                                }
                            }
                            QuestionPicker(id: d.id, block: block, live: l) {
                                if let w = l.wordlessAsk(app: x.agent?.app) {
                                    Text(w).font(.system(size: 12.5)).foregroundStyle(K.text2)
                                } else if let m = l.msg { Text(m).font(.system(size: 12.5, design: .monospaced)).foregroundStyle(K.text2).textSelection(.enabled) }
                            }
                            if let answerWhy {
                                Text(answerWhy).font(.system(size: 12)).foregroundStyle(K.muted).fixedSize(horizontal: false, vertical: true)
                            }
                            if multiOpts {
                                AnswerButtons(d: d, block: block, live: l)
                            }
                        }
                        if !multiOpts {
                            Spacer(minLength: 8)
                            if l.answerable {
                                AnswerButtons(d: d, block: block, live: l)
                            } else if store.hub.isLocalHub {
                                Button("Answer in \(runtime)") { store.openInRex(d.id, block: block) }
                                    .disabled(reason != nil)
                                    .help(reason ?? "Answer in \(runtime)")
                            } else {
                                Button("Peek pane") { nav.peek(d.id, block: block) }
                                    .disabled(reason != nil)
                                    .help(reason ?? "Peek at the pane here")
                            }
                        }
                    }
                } else if l.state == .error {
                    Callout(tone: .error) {
                        VStack(alignment: .leading, spacing: 4) {
                            HStack(spacing: 6) {
                                Text("\(name) failed").font(.system(size: 13, weight: .semibold))
                                if d.several { StaleChip(live: l, reason: reason) }
                            }
                            if let m = l.msg { Text(m).font(.system(size: 12.5)).foregroundStyle(K.text2).textSelection(.enabled) }
                        }
                    }
                }
            }
            // Active remote Fleet v2 asks and errors above the fold.
            ForEach(store.runBook.remoteAgents(for: d.id, stateRemotes: d.remoteAgents)) { r in
                if let rp = r.promptAsk(docket: d.id) {
                    PromptCard(ask: rp, onPeek: { nav.peek(d.id, block: r.binding) })
                } else if let qLive = r.pickerLive(fallbackApp: d.agent?.app) {
                    Callout(tone: .blocked) {
                        VStack(alignment: .leading, spacing: 6) {
                            HStack(spacing: 6) {
                                Text("\(r.alias) on \(r.worker) is waiting on you · question")
                                    .font(.system(size: 13, weight: .semibold))
                                Spacer(minLength: 8)
                                Button("Peek", systemImage: "eye") { nav.peek(d.id, block: r.binding) }
                                    .controlSize(.small)
                            }
                            QuestionPicker(id: d.id, block: r.binding, live: qLive) {
                                if let m = r.prompt?.words {
                                    Text(m).font(.system(size: 12.5, design: .monospaced)).foregroundStyle(K.text2)
                                }
                            }
                        }
                    }
                } else if r.waiting && !r.unreachable {
                    Callout(tone: .blocked) {
                        Text("\(r.alias) on \(r.worker) is waiting on you")
                            .font(.system(size: 13, weight: .semibold))
                        Spacer(minLength: 8)
                        Button("Peek", systemImage: "eye") { nav.peek(d.id, block: r.binding) }
                            .controlSize(.small)
                        Button("Focus on \(r.worker)", systemImage: "terminal") {
                            store.focusRemote(binding: r.binding, worker: r.worker)
                        }
                        .controlSize(.small)
                    }
                } else if r.state == .error && !r.unreachable {
                    Callout(tone: .error) {
                        HStack(spacing: 8) {
                            Text("\(r.alias) on \(r.worker) failed").font(.system(size: 13, weight: .semibold))
                            Spacer(minLength: 8)
                            Button("Peek", systemImage: "eye") { nav.peek(d.id, block: r.binding) }
                                .controlSize(.small)
                        }
                    }
                }
            }
            ForEach(activeMessages) { m in MessageCard(m: m) }
            DocketUsageBar(docketId: d.id, usage: usageOverride ?? page.resolvedUsage) { next in
                usageOverride = next
                Task { _ = await store.refresh() }
            }
            ReviewPanel(d: d)
            BuildPanel(d: d)
            LineagesSection(d: d)
            RunsSection(d: d)
            EffectsSection(d: d)
            SubagentsSection(d: d)
            if !d.isCall { AgentsSection(d: d) }

            // Segmented tab strip for secondary sections, synced to ui.desktop.docket_tabs.
            DocketTabStrip(tabs: tabs, selected: Binding<DocketSectionTab>(
                get: { activeTab },
                set: { sectionTab = $0 }
            ))

            switch activeTab {
            case .activity:
                VStack(alignment: .leading, spacing: 14) {
                    Composer(d: d)
                    VStack(alignment: .leading, spacing: 12) {
                        HStack {
                            Text("Activity").font(.system(size: 13, weight: .semibold)).foregroundStyle(K.text)
                            Spacer()
                            VerifiedChip(page: page)
                        }
                        if d.crew.count > 1 { AgentChips(d: d, only: $only) }
                        let all = only.map { b in page.entries.filter { e in d.blockOf(e).map { $0 == b } ?? true } } ?? page.entries
                        let shown = earlier || all.count <= 200 ? all : Array(all.suffix(150))
                        if shown.count < all.count {
                            Button("Show \(all.count - shown.count) earlier entries") { earlier = true }.buttonStyle(.link)
                        }
                        // Run milestones are named by their run's alias, from the page's own entries.
                        let aliases = runAliases(page.entries)
                        LazyVStack(alignment: .leading, spacing: 10) {
                            ForEach(shown) { e in ActivityRow(e: e, d: d, owner: store.owner, aliases: aliases) }
                        }
                    }
                    .id("activity")
                }
            case .intent:
                if d.hasIntent {
                    IntentSection(d: d, entries: page.entries).id("intent")
                } else if addingIntent {
                    VStack(alignment: .leading, spacing: 8) {
                        Text("Intent").font(.system(size: 13, weight: .semibold)).foregroundStyle(K.text)
                        Editor(text: $draftIntent, placeholder: "What must be true when this is done?\n\n## Acceptance\n- [ ] …", minHeight: 120, maxHeight: 360, font: .monospacedSystemFont(ofSize: 12.5, weight: .regular), focus: true, onSubmit: { saveDraftIntent(d) }, onCancel: { addingIntent = false })
                            .padding(10)
                            .background(K.elev, in: RoundedRectangle(cornerRadius: 8))
                            .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(K.accent.opacity(0.5)))
                        HStack {
                            Spacer()
                            Button("Cancel") { addingIntent = false }.controlSize(.small)
                            Button("Save  ⌘↩") { saveDraftIntent(d) }
                                .buttonStyle(.borderedProminent).tint(K.accent).controlSize(.small)
                                .disabled(savingIntent || draftIntent.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                        }
                    }
                    .id("intent")
                } else {
                    CompactEmptyRow(message: "No intent yet", actionLabel: "Add intent") {
                        draftIntent = ""
                        addingIntent = true
                    }
                    .id("intent")
                }
            case .calls:
                if let calls = page.calls, !calls.isEmpty {
                    CallsSection(d: d, calls: calls, entries: page.entries, onAdd: d.callable ? { nav.addingCall = d.id } : nil).id("calls")
                } else {
                    CompactEmptyRow(
                        message: "No calls yet",
                        actionLabel: d.callable ? "Add a call…" : nil,
                        action: d.callable ? { nav.addingCall = d.id } : nil
                    )
                    .id("calls")
                }
            case .decisions:
                if !page.decisions.isEmpty {
                    DecisionsSection(decisions: page.decisions, docket: d.id, repo: page.evidence.repo).id("decisions")
                } else {
                    CompactEmptyRow(message: "No decisions yet — use /decide or /ask in Activity")
                        .id("decisions")
                }
            case .verify:
                if !page.evidence.isEmpty {
                    VerifySection(page: page).id("verify")
                } else {
                    CompactEmptyRow(message: "No checks configured yet")
                        .id("verify")
                }
            case .artifacts:
                if page.entries.contains(where: { $0.kind == "artifact" }) {
                    ArtifactsSection(d: d, entries: page.entries).id("artifacts")
                } else {
                    CompactEmptyRow(message: "No artifacts yet — drop files or links onto this docket")
                        .id("artifacts")
                }
            }
        }
        .environment(\.docketImages, page.images)
        .environment(\.carriedImages, page.carried)
        .onChange(of: d.id) { usageOverride = nil }
        .onChange(of: page.resolvedUsage) { usageOverride = nil }
        .onReceive(NotificationCenter.default.publisher(for: .snapshotScroll)) { n in
            if let to = n.object as? String, let target = DocketSectionTab(rawValue: to) {
                sectionTab = target
            }
        }
    }

    private func saveDraftIntent(_ d: Docket) {
        let trimmed = draftIntent.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !savingIntent else { return }
        savingIntent = true
        Task {
            if await store.setIntent(d.id, trimmed, versions: d.intentVersions) {
                addingIntent = false
                draftIntent = ""
            }
            savingIntent = false
        }
    }
}

private struct DocketUsageBar: View {
    let docketId: String
    let usage: DocketUsage?
    let onUpdated: (DocketUsage) -> Void

    @Environment(Store.self) private var store
    @State private var editing = false
    @State private var capInput = ""
    @State private var busy = false
    @State private var err: String?

    var body: some View {
        if let usage, usage.summary.visible {
            let s = usage.summary
            let allUnpriced = usage.tokens > 0 && (usage.unpricedTokens ?? 0) >= usage.tokens
            let costText = allUnpriced ? "unpriced" : Cost.money(usage.costUsd)
            let modelHelp = (usage.byModel ?? []).isEmpty
                ? ""
                : (usage.byModel ?? []).map {
                    "\($0.model) (\($0.provider)): \(DocketUsage.formatCompactTokens($0.tokens)) · \(Cost.money($0.costUsd))"
                }.joined(separator: "\n")
            let showQuickActions = s.capExceeded || s.warnExceeded || s.sandboxCapExceeded
            let showOverrideLink = !showQuickActions && (s.effectiveCapUsd != nil || s.maxSandboxes != nil || s.hasOverride)
            let bg: Color = s.tone == .error ? K.dangerTint : s.tone == .warn ? K.warningTint : K.group
            let border: Color = s.tone == .error ? K.error.opacity(0.35) : s.tone == .warn ? K.blocked.opacity(0.35) : K.line

            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 8) {
                    HStack(spacing: 6) {
                        Text("\(DocketUsage.formatCompactTokens(usage.tokens)) tokens")
                            .font(.system(size: 12, weight: .semibold).monospacedDigit())
                            .foregroundStyle(K.text)
                        Text("·").foregroundStyle(K.faint)
                        Text(costText)
                            .font(.system(size: 12, weight: .semibold).monospacedDigit())
                            .foregroundStyle(K.text)
                        if let cap = s.effectiveCapUsd {
                            Text("/ \(Cost.money(cap)) cap")
                                .font(.system(size: 12).monospacedDigit())
                                .foregroundStyle(K.muted)
                        }
                        if s.unlimited {
                            Chip(text: "unlimited", color: K.working)
                        }
                        if usage.sandboxRuns > 0 {
                            Text("·").foregroundStyle(K.faint)
                            Text(sandboxLine(usage: usage, maxSandboxes: s.maxSandboxes))
                                .font(.system(size: 12).monospacedDigit())
                                .foregroundStyle(s.sandboxCapExceeded ? K.error : K.muted)
                        }
                    }
                    .help(modelHelp)

                    if s.capExceeded {
                        Chip(text: "Cap reached", color: K.error)
                    } else if s.sandboxCapExceeded {
                        Chip(text: "Sandbox cap reached", color: K.error)
                    } else if s.warnExceeded {
                        Chip(text: "Near cap", color: K.blocked)
                    }

                    Spacer(minLength: 8)

                    if showQuickActions {
                        Button("Raise cap") { openEditor(usage: usage, summary: s) }
                            .controlSize(.small)
                            .disabled(busy)
                            .popover(isPresented: $editing, arrowEdge: .bottom) {
                                overridePopover(summary: s)
                            }
                        Button("Allow unlimited") {
                            Task { await applyOverride(capUsd: nil, unlimited: true, label: "Allowed unlimited spend for \(docketId)") }
                        }
                        .buttonStyle(.borderedProminent)
                        .tint(K.accent)
                        .controlSize(.small)
                        .disabled(busy)
                    } else if showOverrideLink {
                        Button(s.hasOverride ? "Edit override" : "Override cap") {
                            openEditor(usage: usage, summary: s)
                        }
                        .buttonStyle(.link)
                        .font(.system(size: 11.5))
                        .disabled(busy)
                        .popover(isPresented: $editing, arrowEdge: .bottom) {
                            overridePopover(summary: s)
                        }
                    }
                }

                if let pct = s.costPct {
                    GeometryReader { g in
                        ZStack(alignment: .leading) {
                            Capsule().fill(K.recessed)
                            Capsule()
                                .fill(s.tone == .error ? K.error : s.tone == .warn ? K.blocked : K.accent)
                                .frame(width: max(4, g.size.width * CGFloat(pct)))
                        }
                    }
                    .frame(height: 5)
                    .accessibilityLabel("Docket cost cap usage \(Int((pct * 100).rounded())) percent")
                }

                if let err, !editing {
                    Text(err).font(.system(size: 11.5)).foregroundStyle(K.error)
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 9)
            .background(bg, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(border))
        }
    }

    private func sandboxLine(usage: DocketUsage, maxSandboxes: Int?) -> String {
        var out = plural(usage.sandboxRuns, "sandbox", "sandboxes")
        if let max = maxSandboxes { out += " / \(max)" }
        if let active = usage.sandboxActiveRuns, active > 0 { out += " (\(active) active)" }
        if let secs = usage.sandboxActiveSecs, secs > 0 {
            out += " · \(DocketUsage.formatActiveDuration(secs))"
        }
        return out
    }

    private func openEditor(usage: DocketUsage, summary s: DocketUsage.Summary) {
        let base = s.effectiveCapUsd ?? max(usage.costUsd, 1)
        let suggested = max(1, Int(ceil(base * 2)))
        capInput = "\(suggested)"
        err = nil
        editing = true
    }

    private func overridePopover(summary s: DocketUsage.Summary) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("Budget override for \(docketId)")
                .font(.system(size: 12.5, weight: .semibold))
                .foregroundStyle(K.text)
            HStack(spacing: 6) {
                Text("Cap ($)").font(.system(size: 12)).foregroundStyle(K.muted)
                TextField("e.g. 10", text: $capInput)
                    .textFieldStyle(.roundedBorder)
                    .frame(width: 96)
                    .disabled(busy)
                    .onSubmit { saveCap() }
            }
            if let err {
                Text(err).font(.system(size: 11.5)).foregroundStyle(K.error).fixedSize(horizontal: false, vertical: true)
            }
            HStack(spacing: 8) {
                Button(busy ? "Saving…" : "Save cap") { saveCap() }
                    .buttonStyle(.borderedProminent)
                    .tint(K.accent)
                    .controlSize(.small)
                    .disabled(busy)
                Button("Allow unlimited") {
                    Task { await applyOverride(capUsd: nil, unlimited: true, label: "Allowed unlimited spend for \(docketId)") }
                }
                .controlSize(.small)
                .disabled(busy)
                if s.hasOverride {
                    Button("Reset") {
                        Task { await applyOverride(capUsd: nil, unlimited: false, label: "Reset budget override for \(docketId)") }
                    }
                    .controlSize(.small)
                    .disabled(busy)
                }
            }
        }
        .padding(14)
        .frame(width: 280)
    }

    private func saveCap() {
        let trimmed = capInput.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let n = Double(trimmed), n.isFinite, n > 0 else {
            err = "Enter a positive dollar cap."
            return
        }
        Task { await applyOverride(capUsd: n, unlimited: false, label: "Updated \(docketId) cap to \(Cost.money(n))") }
    }

    private func applyOverride(capUsd: Double?, unlimited: Bool, label: String) async {
        guard !busy else { return }
        busy = true
        err = nil
        let res = await store.runBook.setDocketBudgetOverride(docket: docketId, capUsd: capUsd, unlimited: unlimited)
        busy = false
        switch res {
        case let .success(updated):
            editing = false
            onUpdated(updated)
            store.toast(label)
        case let .failure(error):
            if case let .http(_, message, _) = error {
                err = message
            } else {
                err = "Could not update budget override."
            }
        }
    }
}

private struct DocketTabStrip: View {
    let tabs: [DocketTabInfo]
    @Binding var selected: DocketSectionTab
    @State private var customizing = false

    var body: some View {
        HStack(spacing: 8) {
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 4) {
                    ForEach(tabs) { info in
                        let active = selected == info.tab
                        Button {
                            selected = info.tab
                        } label: {
                            HStack(spacing: 5) {
                                Text(info.label)
                                    .font(.system(size: 12, weight: active ? .semibold : .medium))
                                if let badge = info.badge {
                                    Text(badge)
                                        .font(.system(size: 10.5, weight: .medium, design: .monospaced))
                                        .foregroundStyle(badge == "Fail" ? K.error : badge == "Needs" ? K.blocked : active ? K.accent : K.muted)
                                        .padding(.horizontal, 5)
                                        .padding(.vertical, 1)
                                        .background((active ? K.accentSoft : K.recessed), in: Capsule())
                                } else if info.dot {
                                    Circle()
                                        .fill(active ? K.accent : K.working)
                                        .frame(width: 5, height: 5)
                                }
                            }
                            .foregroundStyle(active ? K.text : K.muted)
                            .padding(.horizontal, 10)
                            .padding(.vertical, 5)
                            .background(active ? K.elev : .clear, in: RoundedRectangle(cornerRadius: 7, style: .continuous))
                            .overlay(RoundedRectangle(cornerRadius: 7, style: .continuous).strokeBorder(active ? K.line2 : .clear))
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                    }
                }
                .padding(3)
                .background(K.recessed, in: RoundedRectangle(cornerRadius: 9, style: .continuous))
                .overlay(RoundedRectangle(cornerRadius: 9, style: .continuous).strokeBorder(K.line))
            }
            Button {
                customizing.toggle()
            } label: {
                Image(systemName: "slider.horizontal.3")
                    .font(.system(size: 12))
                    .foregroundStyle(customizing ? K.text : K.muted)
                    .frame(width: 26, height: 26)
                    .background(customizing ? K.sel : .clear, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
            }
            .buttonStyle(.plain)
            .help("Customize docket tabs")
            .popover(isPresented: $customizing, arrowEdge: .bottom) {
                CustomizeDocketTabsPopover()
            }
        }
    }
}

private struct CustomizeDocketTabsPopover: View {
    var body: some View {
        let prefs = UiPrefs.shared
        let allRaw = DocketSectionTab.allCases.map(\.rawValue)
        let ordered: [DocketSectionTab] = {
            var out = prefs.desktop.docketTabs.compactMap(DocketSectionTab.init(rawValue:))
            for t in DocketSectionTab.allCases where !out.contains(t) { out.append(t) }
            return out
        }()
        let hidden = Set(prefs.desktop.docketHiddenTabs)
        let visibleCount = ordered.filter { !hidden.contains($0.rawValue) }.count

        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("Docket tabs").font(.system(size: 12.5, weight: .semibold)).foregroundStyle(K.text)
                Spacer()
                Button("Reset") {
                    Task {
                        await prefs.saveDesktop([
                            "docket_tabs": allRaw,
                            "docket_hidden_tabs": [String](),
                        ])
                    }
                }
                .buttonStyle(.link)
                .font(.system(size: 11.5))
            }
            Divider()
            ForEach(Array(ordered.enumerated()), id: \.element.id) { idx, tab in
                let isVisible = !hidden.contains(tab.rawValue)
                HStack(spacing: 8) {
                    Toggle(isOn: Binding<Bool>(
                        get: { isVisible },
                        set: { show in
                            var nextHidden = hidden
                            if show {
                                nextHidden.remove(tab.rawValue)
                            } else if visibleCount > 1 {
                                nextHidden.insert(tab.rawValue)
                            }
                            Task { await prefs.saveDesktop(["docket_hidden_tabs": Array(nextHidden).sorted()]) }
                        }
                    )) {
                        Text(tab.label).font(.system(size: 12.5))
                    }
                    .toggleStyle(.checkbox)
                    .disabled(isVisible && visibleCount <= 1)
                    Spacer()
                    Button {
                        guard idx > 0 else { return }
                        var next = ordered.map(\.rawValue)
                        next.swapAt(idx, idx - 1)
                        Task { await prefs.saveDesktop(["docket_tabs": next]) }
                    } label: {
                        Image(systemName: "chevron.up").font(.system(size: 10.5))
                    }
                    .buttonStyle(.borderless)
                    .disabled(idx == 0)
                    Button {
                        guard idx < ordered.count - 1 else { return }
                        var next = ordered.map(\.rawValue)
                        next.swapAt(idx, idx + 1)
                        Task { await prefs.saveDesktop(["docket_tabs": next]) }
                    } label: {
                        Image(systemName: "chevron.down").font(.system(size: 10.5))
                    }
                    .buttonStyle(.borderless)
                    .disabled(idx == ordered.count - 1)
                }
            }
        }
        .padding(12)
        .frame(width: 230)
    }
}

/// Compact single-line empty state replacing tall dashed boxes in Docket tabs.
private struct CompactEmptyRow: View {
    let message: String
    var actionLabel: String? = nil
    var action: (() -> Void)? = nil

    var body: some View {
        HStack(spacing: 8) {
            Text(message)
                .font(.system(size: 12.5))
                .foregroundStyle(K.muted)
            if let actionLabel, let action {
                Text("—").font(.system(size: 12.5)).foregroundStyle(K.faint)
                Button(actionLabel, action: action)
                    .buttonStyle(.link)
                    .font(.system(size: 12.5, weight: .medium))
            }
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .background(K.recessed.opacity(0.6), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 8, style: .continuous).strokeBorder(K.line))
    }
}

/// The record's check, as a chip: click to read the record.
struct VerifiedChip: View {
    let page: DocketPage
    @Environment(Nav.self) private var nav
    var body: some View {
        let v = page.verify
        Button { nav.record = page.docket.id } label: {
            Label(v.ok ? "Verified · \(v.entries) signed" : "Record doesn't check", systemImage: v.ok ? "checkmark.shield" : "exclamationmark.shield")
                .font(.system(size: 11.5, weight: .medium))
                .foregroundStyle(v.ok ? K.working : K.error)
        }
        .buttonStyle(.plain)
        .help(v.ok ? "Every entry's id, chain link and signature checks. Head \(v.head ?? ""). Click to read the record." : v.problems.joined(separator: "\n"))
    }
}

/// The title: click it (or R) to rename.
struct TitleView: View {
    let d: Docket
    @Environment(Store.self) private var store
    @State private var editing = false
    @State private var value = ""
    @FocusState private var focused: Bool

    var body: some View {
        if editing {
            TextField("Title", text: $value, axis: .vertical)
                .textFieldStyle(.plain)
                .font(.system(size: 24, weight: .semibold))
                .focused($focused)
                .onSubmit(save)
                .onExitCommand { editing = false }
                .onChange(of: focused) { _, f in if !f { save() } }
                .onAppear { focused = true }
        } else {
            Text(d.title)
                .font(.system(size: 24, weight: .semibold))
                .foregroundStyle(K.text)
                .fixedSize(horizontal: false, vertical: true)
                .textSelection(.enabled)
                .onTapGesture(count: 2) { start() }
                .contextMenu { Button("Rename") { start() } }
                .help("Double-click to rename")
        }
    }

    private func start() {
        value = d.title
        editing = true
    }

    private func save() {
        guard editing else { return }
        editing = false
        let t = value.trimmingCharacters(in: .whitespacesAndNewlines)
        if !t.isEmpty, t != d.title { store.rename(d.id, t) }
    }
}

/// The docket's status, what it's doing, and what it's linked to, as chips.
struct Chips: View {
    let d: Docket
    @Environment(Store.self) private var store
    @State private var wakingRunId: String?

    private var wakeableRun: RunState? {
        let runs = store.runBook.runs(for: d.id)
        let remotes = store.runBook.remoteAgents(for: d.id, stateRemotes: d.remoteAgents)
        if let primary = RemoteAgent.mostUrgent(in: remotes),
           let hit = runs.first(where: { $0.run == primary.run && ($0.canWake || $0.status == .waking) })
        {
            return hit
        }
        return runs.first(where: { $0.canWake || $0.status == .waking })
    }

    var body: some View {
        HStack(spacing: 6) {
            Menu {
                ForEach(Status.allCases) { s in
                    Button { if s != d.status { store.setStatus(d.id, s, undo: d.status) } } label: { Label(s.label, systemImage: d.status == s ? "checkmark" : "") }
                }
            } label: {
                HStack(spacing: 5) { StatusIcon(status: d.status, size: 12); Text(d.status.label) }
            }
            .menuStyle(.button)
            .buttonStyle(ChipButton())
            .fixedSize()
            if let l = d.live {
                HStack(spacing: 5) { LiveIcon(state: l.state, size: 12); Text(l.state.word) }.modifier(ChipLook(tint: K.live(l.state)))
            } else if let r = RemoteAgent.mostUrgent(in: store.runBook.remoteAgents(for: d.id, stateRemotes: d.remoteAgents)) {
                HStack(spacing: 5) { LiveIcon(state: r.icon, size: 12); Text(r.words) }.modifier(ChipLook(tint: K.live(r.icon)))
            }
            if let run = wakeableRun {
                let busy = wakingRunId == run.run || run.status == .waking
                Button(busy ? "Waking…" : "Wake") {
                    Task { await wake(run) }
                }
                .buttonStyle(.borderedProminent)
                .tint(K.accent)
                .controlSize(.mini)
                .disabled(busy)
                .help(busy ? "Waking \(run.alias)…" : "Wake suspended sandbox \(run.alias)")
            }
            if let r = d.review {
                Link(destination: r.url ?? URL(string: "https://github.com")!) {
                    HStack(spacing: 5) { Image(systemName: "arrow.triangle.pull"); Text(r.key) }
                }
                .modifier(ChipLook())
            }
            ForEach([d.linear].compactMap { $0 } + d.linearAlso) { l in
                Link(destination: l.url ?? URL(string: "https://linear.app")!) {
                    HStack(spacing: 5) { Image(systemName: "circle.hexagongrid"); Text(l.key) }
                }
                .modifier(ChipLook())
                .help(l.title ?? l.key)
            }
            if store.task(for: d.id) != nil {
                HStack(spacing: 5) { Image(systemName: "hammer"); Text("Building") }.modifier(ChipLook())
            }
            ChangesChip(d: d)
            if d.hold != nil {
                HStack(spacing: 5) { Image(systemName: "pause.circle"); Text("On hold") }.modifier(ChipLook(tint: K.blocked))
                    .help(d.hold ?? "")
            }
            if d.status == .done, let why = d.closedOn {
                HStack(spacing: 5) { Image(systemName: "quote.bubble"); Text("On your word") }.modifier(ChipLook())
                    .help("Closed on your word: \(why)")
            }
        }
        .font(.system(size: 11.5, weight: .medium))
    }

    private func wake(_ run: RunState) async {
        guard wakingRunId != run.run, run.status != .waking else { return }
        wakingRunId = run.run
        let res = await store.runBook.wakeRun(run)
        wakingRunId = nil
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

struct ChipLook: ViewModifier {
    var tint: Color = K.text2
    func body(content: Content) -> some View {
        content.foregroundStyle(tint).padding(.horizontal, 8).padding(.vertical, 3)
            .background(K.recessed, in: Capsule())
            .overlay(Capsule().strokeBorder(K.line))
    }
}

struct ChipButton: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label.modifier(ChipLook()).opacity(configuration.isPressed ? 0.7 : 1)
    }
}

/// Vertical list of numbered permission options (e.g. Antigravity's 4 numbered choices)
/// with full readable wrapping labels, matching `QuestionPicker` and Linear's action lists.
struct PermissionOptionList: View {
    let options: [PromptOption]
    var busyOpt: Int? = nil
    var disabled = false
    var reason: String? = nil
    var small = false
    var denyPending = false
    var onCancelDeny: (() -> Void)? = nil
    let onSelect: (PromptOption) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: small ? 4 : 5) {
            ForEach(options) { opt in
                let isPendingDeny = denyPending && opt.kind == "deny"
                let isDisabled = isPendingDeny ? false : (disabled || busyOpt != nil || reason != nil || denyPending)
                let isApprove = opt.kind == "approve"
                let isDeny = opt.kind == "deny" || opt.kind == "always_deny"
                Button {
                    if isPendingDeny, let onCancelDeny {
                        onCancelDeny()
                    } else if !isDisabled {
                        onSelect(opt)
                    }
                } label: {
                    HStack(alignment: .top, spacing: 8) {
                        Text("\(opt.n)")
                            .font(.system(size: 11, weight: .medium, design: .monospaced))
                            .foregroundStyle(isApprove ? Color.white : K.muted)
                            .frame(width: 19, height: 19)
                            .background(
                                isApprove ? K.accent : Color.clear,
                                in: RoundedRectangle(cornerRadius: 5)
                            )
                            .overlay(
                                RoundedRectangle(cornerRadius: 5)
                                    .strokeBorder(isApprove ? K.accent : K.line)
                            )
                        Text(isPendingDeny ? "Denying… Undo" : (busyOpt == opt.n ? "\(opt.label)…" : opt.label))
                            .font(.system(size: small ? 11.5 : 12.5, weight: .medium))
                            .foregroundStyle(isDeny && !isPendingDeny ? K.text2 : K.text)
                            .multilineTextAlignment(.leading)
                            .fixedSize(horizontal: false, vertical: true)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .padding(.horizontal, small ? 8 : 10)
                    .padding(.vertical, small ? 5 : 7)
                    .background(
                        isPendingDeny
                            ? K.blocked.opacity(0.14)
                            : isApprove
                                ? K.accent.opacity(0.1)
                                : K.recessed,
                        in: RoundedRectangle(cornerRadius: 7)
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: 7)
                            .strokeBorder(
                                isPendingDeny
                                    ? K.blocked.opacity(0.55)
                                    : isApprove
                                        ? K.accent.opacity(0.45)
                                        : K.line
                            )
                    )
                }
                .buttonStyle(.plain)
                .opacity(isDisabled ? 0.55 : 1)
                .disabled(isDisabled)
                .help(isPendingDeny ? "Cancel denying this prompt" : (reason ?? opt.label))
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// Approve and Deny (or all numbered permission options, when present) for a prompt the hub can answer:
/// the agent's at `block`, or the docket's lead's. Deny uses a 5-second delayed undo window.
struct AnswerButtons: View {
    let d: Docket
    var block: String? = nil
    /// The prompt shown, when it's not the lead's.
    var live: Live? = nil
    var small = false
    @Environment(Store.self) private var store
    @State private var busy: Bool?
    @State private var busyOpt: Int?

    private var denyKey: String {
        let l = live ?? d.live
        return "deny-\(d.id)-\(block ?? "")-\(l?.record ?? "")"
    }

    /// Disabled state for each button in `AnswerButtons`: Approve and Deny disable
    /// while busy or stale, whereas `Denying… Undo` stays active so the user can
    /// always cancel a pending deny during the 5-second window.
    nonisolated static func buttonDisabled(busy: Bool?, reason: String?, denyPending: Bool) -> (approve: Bool, deny: Bool, undo: Bool) {
        let locked = busy != nil || reason != nil
        return (approve: locked || denyPending, deny: locked, undo: false)
    }

    var body: some View {
        let l = live ?? d.live
        let reason = store.state?.staleReason(for: l)
        let undo = DelayedUndo.shared
        let denyPending = undo.isPending(denyKey)
        if let l, PromptOption.hasMultiOptions(l.options) {
            PermissionOptionList(
                options: l.options,
                busyOpt: busyOpt,
                disabled: busy != nil,
                reason: reason,
                small: small,
                denyPending: denyPending,
                onCancelDeny: { undo.cancel(denyKey, store: store) }
            ) { opt in
                if opt.kind == "deny" {
                    scheduleDeny(option: opt)
                } else {
                    undo.cancel(denyKey)
                    Task { await perform(opt.isApprove, option: opt) }
                }
            }
        } else {
            let disabled = Self.buttonDisabled(busy: busy, reason: reason, denyPending: denyPending)
            HStack(spacing: 6) {
                Button(busy == true ? "Approving…" : "Approve") {
                    undo.cancel(denyKey)
                    go(true)
                }
                .buttonStyle(.borderedProminent)
                .tint(K.accent)
                .help(reason ?? "Approve: \(l?.msg ?? "")")
                .disabled(disabled.approve)
                if denyPending {
                    Button("Denying… Undo") { undo.cancel(denyKey, store: store) }
                        .tint(K.blocked)
                        .help("Cancel denying this prompt")
                        .disabled(disabled.undo)
                } else {
                    Button(busy == false ? "Denying…" : "Deny") { scheduleDeny(option: nil) }
                        .help(reason ?? "Deny (5s undo)")
                        .disabled(disabled.deny)
                }
            }
            .controlSize(small ? .small : .regular)
        }
    }

    private func scheduleDeny(option: PromptOption?) {
        let key = denyKey
        DelayedUndo.shared.schedule(key: key, toastMessage: "Denying prompt in 5s…", store: store) {
            await perform(false, option: option)
        }
    }

    private func go(_ approve: Bool) {
        Task { await perform(approve, option: nil) }
    }

    private func perform(_ approve: Bool, option: PromptOption?) async {
        busy = approve
        busyOpt = option?.n
        if let l = live {
            // Exactly the prompt shown: the hub refuses if it changed.
            await store.answer(d.id, record: l.record ?? "", since: l.since, msg: l.msg, approve: approve, block: block, option: option)
        } else {
            await store.answer(d, block: block, approve: approve, option: option)
        }
        busy = nil
        busyOpt = nil
    }
}

// ---- properties ----

struct Properties: View {
    let page: DocketPage
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    @State private var wakingRunId: String?

    var body: some View {
        let d = page.docket
        let task = store.task(for: d.id)
        ScrollView {
            VStack(alignment: .leading, spacing: 0) {
                prop("Status") {
                    Menu {
                        ForEach(Status.allCases) { s in Button(s.label) { if s != d.status { store.setStatus(d.id, s, undo: d.status) } } }
                    } label: { HStack(spacing: 6) { StatusIcon(status: d.status); Text(d.status.label) } }
                        .menuStyle(.borderlessButton).fixedSize()
                }
                if let r = d.review {
                    prop("Review") {
                        Link(destination: r.url ?? URL(string: "https://github.com")!) {
                            Text("\(r.key)\(r.round.map { " · round \($0)" } ?? "")\(r.verdict.map { " · \($0.replacingOccurrences(of: "_", with: " ").lowercased())" } ?? "")")
                        }
                    }
                }
                let hasBuild = task != nil
                let hasLinear = d.linear != nil
                let hasCalls = !(page.calls?.isEmpty ?? true)
                let compactLinks = d.talks && !hasBuild && !hasLinear && !hasCalls
                if compactLinks {
                    prop("Link") {
                        Menu("Link…") {
                            Button("Link Linear issue…") { nav.linking = d.id }
                            if d.callable {
                                Button("Add a call…") { nav.addingCall = d.id }
                            }
                            if d.hasIntent, !store.buildRepos.isEmpty {
                                Menu("Build into") {
                                    ForEach(store.buildRepos, id: \.self) { r in
                                        Button(r) { store.build(d, into: r) }
                                    }
                                }
                            }
                        }
                        .menuStyle(.borderlessButton)
                        .fixedSize()
                        .help("Link a Linear issue, add a call transcript, or start a Build")
                    }
                } else {
                    if d.proto != "review", !d.isCall {
                        prop("Build") {
                            if let t = task {
                                Text("\(t.repo) · \(t.state == "active" ? (t.phase ?? "").replacingOccurrences(of: "_", with: " ") : t.state)")
                            } else if d.hasIntent {
                                BuildItButton(d: d)
                            } else {
                                Text("Needs an intent").foregroundStyle(.tertiary).help("Write the intent first: what this is for, and how you'll know it's done")
                            }
                        }
                    }
                    prop("Linear") {
                        if let l = d.linear {
                            VStack(alignment: .leading, spacing: 3) {
                                ForEach([l] + d.linearAlso) { x in
                                    Link(destination: x.url ?? URL(string: "https://linear.app")!) { Text(x.key) }.help(x.title ?? "")
                                }
                            }
                        } else {
                            Button("Link issue…") { nav.linking = d.id }.buttonStyle(.link)
                        }
                    }
                    // A docket that has had no call yet: add one here (one that has, in its Calls section).
                    if d.callable, !hasCalls {
                        prop("Calls") {
                            Button("Add a call…") { nav.addingCall = d.id }.buttonStyle(.link)
                                .help("Paste or drop a call's transcript: the Listener reads it against this docket and proposes what it settled")
                        }
                    }
                }
                if d.crew.isEmpty, task == nil, d.canStartAgent {
                    prop("Agent") {
                        Button("Start an agent…") { nav.starting = d.id }.buttonStyle(.link)
                            .help("Start Claude Code, Codex, Antigravity or Pi on this docket, in a new \(store.spawnRuntime) pane")
                    }
                }
                // The lead (or the one agent); the Agents section lists them all.
                if let a = d.onAgents.first ?? d.leftAgents.first, d.proto != "review", !d.isCall, task == nil {
                    let on = d.onAgents.count
                    let remote = RemoteAgent.of(a, in: store.runBook.remoteAgents(for: d.id, stateRemotes: d.remoteAgents))
                    prop(d.several ? "Lead" : "Agent") {
                        HStack(spacing: 6) {
                            AppAvatar(app: a.app, size: 15)
                            Text(d.several ? a.label : appName(a.app))
                            if on > 1 { Text("+\(on - 1)").foregroundStyle(K.muted).help("\(plural(on, "agent")) are on \(d.id)") }
                        }
                    }
                    prop("Now") {
                        let runs = store.runBook.runs(for: d.id)
                        let wakeRun = remote.flatMap { rm in runs.first(where: { $0.run == rm.run && ($0.canWake || $0.status == .waking) }) }
                            ?? runs.first(where: { $0.canWake || $0.status == .waking })
                        HStack(spacing: 6) {
                            LiveIcon(state: a.live?.state ?? remote?.icon ?? .idle, size: 12)
                            Text(a.live.map { "\($0.state.word)\($0.since.map { " · \(ago($0))" } ?? "")" } ?? remote?.words ?? (a.on ? "Not running" : "Ended\(a.left.map { " · \($0)" } ?? "")"))
                                .lineLimit(1)
                                .help(remote?.words ?? "")
                            if let wakeRun {
                                let busy = wakingRunId == wakeRun.run || wakeRun.status == .waking
                                Button(busy ? "Waking…" : "Wake") {
                                    Task {
                                        guard wakingRunId != wakeRun.run, wakeRun.status != .waking else { return }
                                        wakingRunId = wakeRun.run
                                        let res = await store.runBook.wakeRun(wakeRun)
                                        wakingRunId = nil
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
                                .controlSize(.mini)
                                .buttonStyle(.borderedProminent)
                                .tint(K.accent)
                                .disabled(busy)
                            } else if d.canStartAgent {
                                Button(on > 0 ? "Add one…" : "Start one…") { nav.starting = d.id }.buttonStyle(.link)
                                    .help(on > 0 ? "Add an agent beside the \(plural(on, "one")) on this docket, in a new \(store.spawnRuntime) pane" : "Start an agent on this docket again, in a new \(store.spawnRuntime) pane")
                            }
                        }
                    }
                    prop(a.runtime) {
                        let reason = store.state?.staleReason(for: a.live)
                        if let remote {
                            HStack(spacing: 6) {
                                Button {
                                    store.focusRemote(binding: remote.binding, worker: remote.worker)
                                } label: {
                                    HStack(spacing: 6) {
                                        SessionIcon(name: a.rexSession, size: 14)
                                        Text("\(a.place) · \(remote.worker)")
                                            .foregroundStyle(remote.unreachable ? K.muted : K.text)
                                    }
                                }
                                .buttonStyle(.plain)
                                .disabled(remote.unreachable)
                                .help(remote.unreachable ? remote.words : "Focus \(remote.alias)'s pane on \(remote.worker)")
                                Button { nav.peek(d.id, block: remote.binding) } label: { Image(systemName: "eye") }
                                    .buttonStyle(.borderless)
                                    .disabled(remote.unreachable)
                                    .help(remote.unreachable ? remote.words : "Peek at \(remote.alias)'s pane on \(remote.worker)")
                            }
                        } else {
                            Button {
                                if let l = a.live, !l.stale {
                                    // Remote hub: its screen, here; its pane is on that Mac.
                                    if store.hub.isLocalHub { store.openInRex(d.id, block: d.blockFor(a)) } else { nav.peek(d.id, block: d.blockFor(a)) }
                                }
                            } label: {
                                HStack(spacing: 6) {
                                    SessionIcon(name: a.rexSession, size: 14)
                                    if a.live?.stale == true {
                                        Text("\(a.place) · lost").foregroundStyle(K.muted)
                                    } else {
                                        Text(a.place)
                                    }
                                }
                            }
                            .buttonStyle(.plain)
                            .disabled(a.live == nil || reason != nil)
                            .help(reason ?? (a.live == nil ? "" : (store.hub.isLocalHub ? "Open the pane in \(a.runtime)" : "Peek at the pane")))
                        }
                    }
                    if let cwd = a.cwd {
                        prop("Folder") {
                            if store.hub.isLocalHub && remote == nil {
                                Button(shortPath(cwd)) { NSWorkspace.shared.open(URL(fileURLWithPath: cwd)) }
                                    .buttonStyle(.plain).help("\(cwd)\nClick to open it in Finder")
                                    .contextMenu { Button("Copy Path") { copy(cwd) } }
                            } else {
                                Button(shortPath(cwd)) { copy(cwd) }
                                    .buttonStyle(.plain).help("\(cwd)\nRemote path — click to copy")
                                    .contextMenu { Button("Copy Path") { copy(cwd) } }
                            }
                        }
                    }
                    if let s = a.session ?? d.session {
                        prop("Session") { Button(String(s.prefix(8))) { copy(s) }.buttonStyle(.plain).font(.system(size: 12, design: .monospaced)).help("Copy the agent's session id") }
                    }
                }
                prop("Protocol") { Text(task != nil ? "Build" : d.proto == "agent" ? "Agent" : d.proto == "review" ? "Review" : d.isCall ? "Call" : "By hand") }
                prop("Hold") {
                    if let why = d.hold {
                        HStack(spacing: 8) {
                            Text("On hold").foregroundStyle(K.blocked).help(why)
                            Button("Resume") { store.resume(d.id) }.buttonStyle(.link)
                        }
                    } else {
                        Button("Hold…") { nav.holding = d.id }.buttonStyle(.link)
                            .help("Build and Review take no steps on it until you resume it")
                    }
                }
                if d.proto != "review", !d.isCall, task == nil {
                    prop("Work") { Text("\(plural(d.prompts, "prompt")) · \(plural(d.turns, "turn"))") }
                }
                prop("Created") { Text(stamp(d.createdAt)) }
                prop("Updated") { Text(agoLong(d.updatedAt)) }
                if let to = d.sharedAs {
                    prop("Shared as") {
                        Button(to) { nav.show(to, store: store) }.buttonStyle(.link)
                            .help("This docket went on the workspace; it continues there")
                    }
                }
                if !d.owners.isEmpty {
                    let me = store.me ?? ""
                    Text("Team").sectionLabel().padding(.top, 18).padding(.bottom, 6)
                    prop("Owners") { HStack(spacing: 8) { ForEach(d.owners, id: \.self) { PersonChip(handle: $0, you: $0 == me) } } }
                    prop("Members") {
                        if d.members.isEmpty {
                            Text("None yet").foregroundStyle(.secondary)
                        } else {
                            HStack(spacing: 8) { ForEach(d.members, id: \.self) { PersonChip(handle: $0, you: $0 == me) } }
                        }
                    }
                    if !me.isEmpty, !d.owners.contains(me), !d.members.contains(me) {
                        prop("") {
                            Button("Join as a member") { Task { await store.act("/api/team/dockets/\(d.id)/people", ["handle": me, "role": "member"], done: "You're on \(d.id)") } }.buttonStyle(.link)
                        }
                    }
                    let theirs = d.agents.filter { $0.on && $0.member != nil && $0.member != me }
                    if !theirs.isEmpty {
                        prop("Agents") {
                            VStack(alignment: .leading, spacing: 3) {
                                ForEach(theirs) { a in
                                    Text("\(a.member ?? "")'s \(appName(a.app))\(a.role.map { " · \($0)" } ?? "")")
                                        .help("On \(a.member ?? "")'s Mac. Reach them with wh send --to @\(d.id)")
                                }
                            }
                        }
                    }
                    if let from = d.sharedFrom { prop("From") { Text(from).font(.system(size: 12, design: .monospaced)).foregroundStyle(.secondary) } }
                }

                MemoryGivenSection(docket: d.id)

                Text("Record").sectionLabel().padding(.top, 18).padding(.bottom, 6)
                prop("Check") {
                    Button { nav.record = d.id } label: {
                        Label(page.verify.ok ? "Intact · \(page.verify.entries) signed" : page.verify.problems.first ?? "Doesn't check", systemImage: "checkmark.shield")
                            .foregroundStyle(page.verify.ok ? K.working : K.error)
                    }
                    .buttonStyle(.plain)
                    .help("Open the record: every signed entry, and what the check means")
                }
                prop("Head") {
                    Button(d.shortHead) { copy("Docket: \(d.id) @ \(d.shortHead)") }.buttonStyle(.plain).font(.system(size: 12, design: .monospaced))
                        .help("Copy “Docket: \(d.id) @ \(d.shortHead)”, for a PR or a note")
                }
                prop("Record") {
                    HStack(spacing: 10) {
                        Button("Open") { nav.record = d.id }.buttonStyle(.link)
                        Button("Export…") { Exporter.export(d.id, store: store) }.buttonStyle(.link)
                            .help("Save \(d.id).jsonl: it checks without the hub (wh verify --file)")
                    }
                }
            }
            .padding(16)
            .font(.system(size: 12.5))
        }
        .background(K.main)
    }

    private func prop(_ label: String, @ViewBuilder _ value: () -> some View) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 10) {
            Text(label).foregroundStyle(K.muted).frame(width: 64, alignment: .leading)
            value().foregroundStyle(K.text).frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(.vertical, 5)
    }

    private func copy(_ s: String) {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(s, forType: .string)
        store.toast("Copied \(s)")
    }
}

/// Build it: give the docket's intent to a builder and a checker.
struct BuildItButton: View {
    let d: Docket
    @Environment(Store.self) private var store
    var body: some View {
        let repos = store.buildRepos
        if repos.count == 1 {
            Button("Build it", systemImage: "hammer") { store.build(d, into: repos[0]) }.buttonStyle(.link)
                .help("Give this docket's intent to a builder and a checker, into \(repos[0])")
        } else if repos.isEmpty {
            Text("No repos in build.lua").foregroundStyle(.tertiary)
        } else {
            Menu("Build it…") {
                Section("Build into") { ForEach(repos, id: \.self) { r in Button(r) { store.build(d, into: r) } } }
            }
            .menuStyle(.borderlessButton).fixedSize()
        }
    }
}

/// Save a docket's record as JSON lines.
enum Exporter {
    @MainActor static func export(_ id: String, store: Store) {
        let panel = NSSavePanel()
        panel.nameFieldStringValue = "\(id).jsonl"
        panel.allowedContentTypes = [UTType(filenameExtension: "jsonl") ?? .json]
        panel.message = "The record checks without the hub: wh verify --file \(id).jsonl"
        guard panel.runModal() == .OK, let url = panel.url else { return }
        Task {
            do {
                try await store.hub.data("/api/dockets/\(id)/export").write(to: url)
                store.toast("Saved \(url.lastPathComponent)")
            } catch {
                store.toast(Store.words(error), error: true)
            }
        }
    }
}

// ---- its agents ----

/// Every agent on the docket, side by side: what each is, where it runs,
/// what it's doing, and its pane and prompt to act on. Those that left fold
/// into Earlier.
struct AgentsSection: View {
    let d: Docket
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    @State private var earlier = false

    var body: some View {
        let on = d.onAgents
        let left = d.leftAgents
        // One agent, ever: the inspector says all there is, as it always has.
        if d.crew.count > 1 {
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 8) {
                    Text("Agents").font(.system(size: 13, weight: .semibold)).foregroundStyle(K.text)
                    Text(on.isEmpty ? "none on it now" : "\(on.count) on it").font(.system(size: 12)).foregroundStyle(K.muted)
                    Spacer()
                    if d.canStartAgent, store.task(for: d.id) == nil {
                        Button(on.isEmpty ? "Start an agent…" : "Add an agent…", systemImage: "plus") { nav.starting = d.id }
                            .buttonStyle(.link).font(.system(size: 12))
                            .help(on.isEmpty ? "Start an agent on this docket, in a new \(store.spawnRuntime) pane" : "Add an agent beside the \(plural(on.count, "one")) on it, in a new \(store.spawnRuntime) pane")
                    }
                }
                if !on.isEmpty {
                    VStack(spacing: 0) {
                        ForEach(Array(on.enumerated()), id: \.element.id) { i, a in
                            if i > 0 { Divider() }
                            AgentLine(d: d, a: a, lead: i == 0 && on.count > 1)
                        }
                    }
                    .background(K.elev, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(K.line))
                }
                if !left.isEmpty {
                    Button {
                        withAnimation(.easeOut(duration: 0.15)) { earlier.toggle() }
                    } label: {
                        HStack(spacing: 5) {
                            Image(systemName: "chevron.right").font(.system(size: 9, weight: .semibold)).rotationEffect(.degrees(earlier ? 90 : 0))
                            Text("Earlier").fontWeight(.medium)
                            Text("\(left.count)").foregroundStyle(.tertiary)
                        }
                        .font(.system(size: 12))
                        .foregroundStyle(K.muted)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help("The agents that left this docket")
                    if earlier {
                        VStack(spacing: 0) {
                            ForEach(Array(left.enumerated()), id: \.element.id) { i, a in
                                if i > 0 { Divider() }
                                AgentLine(d: d, a: a, lead: false)
                            }
                        }
                        .background(K.recessed, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                        .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(K.line))
                    }
                }
            }
        }
    }
}

/// One agent on a docket, as a row: who, where, what now, and its actions.
struct AgentLine: View {
    let d: Docket
    let a: DocketAgent
    /// It's first, and there are others: the one that needs you most.
    var lead = false
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav

    var body: some View {
        let l = a.live
        let remote = RemoteAgent.of(a, in: store.runBook.remoteAgents(for: d.id, stateRemotes: d.remoteAgents))
        let state = l?.state ?? remote?.icon
        let reason = store.state?.staleReason(for: l)
        let block = d.blockFor(a)
        HStack(alignment: .top, spacing: 10) {
            AppAvatar(app: a.app, size: 20).padding(.top, 1)
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 6) {
                    Text(a.label).font(.system(size: 13, weight: .medium)).foregroundStyle(K.text).lineLimit(1)
                    if a.label != appName(a.app) { Text(appName(a.app)).foregroundStyle(K.muted) }
                    if a.role != nil, let r = a.round { Text("round \(r)").foregroundStyle(K.muted) }
                    if lead { Text("Lead").font(.system(size: 10.5, weight: .medium)).foregroundStyle(K.accent).help("The one that needs you most: the apps put it first, and pane actions without a choice go to it") }
                    Text(a.runtime).font(.system(size: 10.5, weight: .medium)).foregroundStyle(.secondary)
                        .padding(.horizontal, 6).padding(.vertical, 1)
                        .overlay(Capsule().strokeBorder(K.line))
                    if let remote {
                        Chip(text: "on \(remote.worker)", color: remote.unreachable ? K.blocked : K.muted)
                    }
                    StaleChip(live: l, reason: reason)
                }
                .font(.system(size: 12))
                HStack(spacing: 6) {
                    if a.on {
                        LiveIcon(state: state ?? .idle, size: 11)
                        Text(l.map { "\($0.state.word)\($0.since.map { " · \(ago($0))" } ?? "")" } ?? remote?.words ?? "Not running")
                            .foregroundStyle(state == .blocked ? K.blocked : state == .error ? K.error : K.text2)
                            .lineLimit(1)
                            .fixedSize()
                    } else {
                        Text("Left\(a.leftAt.map { " \(agoLong($0))" } ?? "")\(a.left.map { " · \($0)" } ?? "")")
                    }
                    Text("·").foregroundStyle(K.faint)
                    Text(a.place).lineLimit(1)
                    if let cwd = a.cwd {
                        Text("·").foregroundStyle(K.faint)
                        Text(shortPath(cwd)).lineLimit(1).truncationMode(.head).help(cwd)
                    }
                }
                .font(.system(size: 11.5))
                .foregroundStyle(K.muted)
                if let l, l.state == .blocked, let m = l.msg {
                    Text(m).font(.system(size: 11.5, design: .monospaced)).foregroundStyle(K.text2).lineLimit(2).textSelection(.enabled)
                }
                // Under what it asks, so a narrow column keeps the line above whole.
                if let l, a.on, l.state == .blocked, l.answerable {
                    AnswerButtons(d: d, block: block, live: l, small: true).padding(.top, 3)
                } else if let remote, a.on, let rp = remote.promptAsk(docket: d.id) {
                    PromptCard(ask: rp, row: true, onPeek: { nav.peek(d.id, block: remote.binding) }).padding(.top, 3)
                }
            }
            Spacer(minLength: 8)
            if l != nil, a.on {
                HStack(spacing: 6) {
                    if store.hub.isLocalHub {
                        Button("Open in \(a.runtime)", systemImage: "terminal") { store.openInRex(d.id, block: block) }
                            .labelStyle(.iconOnly)
                            .disabled(reason != nil)
                            .help(reason ?? "Bring \(a.label)'s pane to the front in \(a.runtime)")
                    }
                    Button { nav.peek(d.id, block: block) } label: { Image(systemName: "eye") }
                        .disabled(reason != nil)
                        .help(reason ?? "Peek at \(a.label)'s pane here")
                }
                .controlSize(.small)
            } else if let remote, a.on {
                HStack(spacing: 6) {
                    Button("Focus on \(remote.worker)", systemImage: "terminal") {
                        store.focusRemote(binding: remote.binding, worker: remote.worker)
                    }
                    .labelStyle(.iconOnly)
                    .disabled(remote.unreachable)
                    .help(remote.unreachable ? remote.words : "Bring \(a.label)'s pane to the front on \(remote.worker)")
                    Button { nav.peek(d.id, block: remote.binding) } label: { Image(systemName: "eye") }
                        .disabled(remote.unreachable)
                        .help(remote.unreachable ? remote.words : "Peek at \(a.label)'s pane on \(remote.worker)")
                }
                .controlSize(.small)
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 9)
        .contextMenu {
            if let addr = a.addr {
                Button("Copy Address") {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(addr, forType: .string)
                    store.toast("Copied \(addr)")
                }
            }
            if let s = a.session {
                Button("Copy Session ID") {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(s, forType: .string)
                }
            }
        }
    }
}

// ---- the note box ----

struct Composer: View {
    let d: Docket
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    @State private var text = ""
    @State private var busy = false
    /// Images to send with it: staged as they're added.
    @State private var tray: [TrayImage] = []
    @State private var marking: UUID?
    /// The images a `/task` sent: taken out of the tray once its agent starts.
    @State private var taskSent: Set<UUID> = []
    @State private var dropping = false
    @State private var targetOverride: ComposerTarget?
    @State private var focusSeq = 0
    @State private var t11Block: RemoteDeliveryBlock?

    var body: some View {
        let kind = Compose.kind(text)
        let onLive = d.onAgents.filter { $0.live != nil }
        let agents = onLive.map { (pane: $0.pane, role: $0.role, app: $0.app) }
        let staleReasons = onLive.map { store.state?.staleReason(for: $0.live) }
        let sugg = Compose.suggestions(text, agents: agents, docket: d.id)
        let warn = Compose.warning(text, agents: agents, stale: staleReasons)
        let allRemotes = store.runBook.remoteAgents(for: d.id, stateRemotes: d.remoteAgents)
        let hasAgent = d.talks && (!d.onAgents.isEmpty || d.live != nil || !allRemotes.isEmpty)
        let leadAgent = d.onAgents.first(where: { $0.live != nil }) ?? d.onAgents.first
        let agentName = leadAgent.map { d.several ? $0.label : appName($0.app) } ?? appName(d.agent?.app)
        let target = hasAgent ? (targetOverride ?? defaultComposerTarget(for: d)) : .note
        let targetLive = leadAgent?.live ?? d.live
        let remote = targetLive == nil ? (RemoteAgent.of(leadAgent, in: allRemotes) ?? allRemotes.first(where: \.ready) ?? allRemotes.first) : nil
        let activeBlock: RemoteDeliveryBlock? = remote?.deliveryBlock ?? (t11Block?.binding == remote?.binding ? t11Block : nil)
        let remoteCanSteer = target == .agent && kind == .note && remote?.canSteer(fallbackApp: leadAgent?.app ?? d.agent?.app) == true && activeBlock == nil
        let staleWhy = remote.map { $0.refuses(agentName) } ?? store.state?.staleReason(for: targetLive)
        let sendBlocked = target == .agent && kind == .note && ((targetLive == nil && remote == nil) || targetLive?.state == .error || staleWhy != nil || activeBlock != nil)
        let canSteerInstead = sendBlocked && remoteCanSteer
        let blank = text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        let trayWarn = tray.contains { $0.failure != nil } ? "Remove the image that couldn't be added" : !Images.ready(tray) ? "Adding the images…" : nil
        let placeholder: String = {
            if !tray.isEmpty {
                return target == .agent ? "Say what to do with these images (sends to \(agentName))…" : "Say what they show, or @agent what to do with them"
            }
            if target == .agent {
                return "Message \(agentName)… · /ask, /decide, /task · paste or drop images"
            }
            return "Leave a note on the record… (Markdown) · @agent, /ask, /decide, /task"
        }()
        let buttonTitle = kind == .note ? (target == .agent ? (canSteerInstead ? "Send now" : "Send") : "Note") : Compose.button(kind)
        let hintText: String = {
            if let trayWarn { return trayWarn }
            if let warn { return warn.text }
            if canSteerInstead { return "Send now: \(agentName) on \(remote?.worker ?? "worker") reads it at its next step" }
            if sendBlocked, let staleWhy { return staleWhy }
            if blank && !tray.isEmpty {
                return target == .agent
                    ? "Sends \(tray.count == 1 ? "this image" : "these images") to \(agentName)"
                    : "A note of \(tray.count == 1 ? "this image" : "these images"); the agents find them in their brief"
            }
            if kind == .note && target == .agent {
                return remote.map { "Messages \(agentName) on \($0.worker), between its turns · switch to Note on record for a passive note" }
                    ?? "Messages \(agentName) directly (queued while it works) · switch to Note on record for a passive note"
            }
            return Compose.hint(kind, d.id)
        }()
        VStack(alignment: .leading, spacing: 8) {
            if let activeBlock, target == .agent {
                DeliveryBlock(block: activeBlock, onPeek: { nav.peek(d.id, block: activeBlock.binding) }) { words in
                    t11Block = nil
                    store.toast(words)
                    store.reload()
                    Task { await store.runBook.loadLiveRuns(d.id) }
                }
            }
            if hasAgent {
                HStack(spacing: 8) {
                    Picker("Target", selection: Binding(get: { target }, set: { targetOverride = $0 })) {
                        Text("Message \(agentName)").tag(ComposerTarget.agent)
                        Text("Note on record").tag(ComposerTarget.note)
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()
                    .controlSize(.small)
                    .fixedSize()
                    Spacer()
                }
            }
            if !sugg.isEmpty {
                VStack(alignment: .leading, spacing: 1) {
                    ForEach(sugg, id: \.label) { s in
                        Button { text = s.insert } label: {
                            HStack(spacing: 10) {
                                Text(s.label).font(.system(size: 12, design: .monospaced)).foregroundStyle(K.text)
                                Text(s.sub).font(.system(size: 11.5)).foregroundStyle(K.muted)
                                Spacer(minLength: 0)
                            }
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .padding(.vertical, 3)
                    }
                }
                Divider()
            }
            if !tray.isEmpty {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(alignment: .top, spacing: 10) {
                        ForEach($tray) { $t in TrayTile(t: $t, onMarkUp: { marking = t.id }, onRemove: { tray.removeAll { $0.id == t.id } }) }
                    }
                    .padding(.vertical, 2)
                }
            }
            Editor(text: $text, placeholder: placeholder, minHeight: 40, maxHeight: 240, focus: focusSeq > 0, onSubmit: { send(target: target, steer: canSteerInstead) }, onImages: { images, _ in add(images) })
                .id("composer-\(d.id)-\(focusSeq)")
            if let staleWhy, warn == nil, !sendBlocked {
                Text(staleWhy)
                    .font(.system(size: 11.5))
                    .foregroundStyle(K.muted)
                    .fixedSize(horizontal: false, vertical: true)
            }
            HStack {
                Button { add(Images.pick()) } label: { Image(systemName: "paperclip") }
                    .buttonStyle(.borderless)
                    .help("Add images: what it should look like, an inspiration, a screenshot to mark up. Or paste (⌘V) or drop them here.")
                    .disabled(tray.count >= Images.maxPer)
                Text(hintText)
                    .font(.system(size: 11.5))
                    .foregroundStyle(warn == nil && trayWarn == nil && (!sendBlocked || canSteerInstead) ? K.faint : K.blocked)
                    .lineLimit(1)
                Spacer()
                Button(action: { send(target: target, steer: canSteerInstead) }) { Text("\(buttonTitle)  ⌘↩") }
                    .buttonStyle(.borderedProminent)
                    .tint(K.accent)
                    .controlSize(.small)
                    .disabled((blank && tray.isEmpty) || busy || warn?.blocked == true || trayWarn != nil || (sendBlocked && !canSteerInstead))
                    .help(warn?.blocked == true ? warn!.text : (sendBlocked && !canSteerInstead ? (staleWhy ?? "\(agentName) isn't running") : ""))
            }
        }
        .padding(12)
        .background(K.elev, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(dropping ? K.accent : K.line, lineWidth: dropping ? 2 : 1))
        .onDrop(of: [.fileURL, .image], isTargeted: $dropping) { providers in
            Task { add(await Self.load(providers)) }
            return true
        }
        .onReceive(NotificationCenter.default.publisher(for: .taskStarted)) { n in
            if n.object as? String == d.id, Compose.kind(text) == .task {
                text = ""
                tray = Images.afterSend(tray, sent: taskSent)
                taskSent = []
            }
        }
        .onReceive(NotificationCenter.default.publisher(for: .focusReplyComposer)) { n in
            if n.object == nil || (n.object as? String) == d.id {
                focusSeq += 1
            }
        }
        .sheet(item: Binding(get: { marking.flatMap { id in tray.first { $0.id == id } } }, set: { if $0 == nil { marking = nil } })) { t in
            MarkupSheet(data: t.base ?? t.data, name: t.name, initial: t.marks) { marks in
                marking = nil
                if let marks { markedUp(t.id, marks) }
            }
        }
    }

    /// Images dropped from elsewhere (Finder, a browser): their bytes.
    private static func load(_ providers: [NSItemProvider]) async -> [(name: String, data: Data)] {
        var out: [(String, Data)] = []
        for p in providers {
            if p.hasItemConformingToTypeIdentifier(UTType.fileURL.identifier),
               let url = await withCheckedContinuation({ (c: CheckedContinuation<URL?, Never>) in _ = p.loadObject(ofClass: URL.self) { u, _ in c.resume(returning: u) } }),
               let t = UTType(filenameExtension: url.pathExtension), t.conforms(to: .image), !t.conforms(to: .svg),
               let data = try? Data(contentsOf: url) {
                out.append((url.lastPathComponent, data))
            } else if p.hasItemConformingToTypeIdentifier(UTType.image.identifier),
                      let data = await withCheckedContinuation({ (c: CheckedContinuation<Data?, Never>) in _ = p.loadDataRepresentation(forTypeIdentifier: UTType.image.identifier) { d, _ in c.resume(returning: d) } }) {
                out.append(((p.suggestedName ?? "image") + ".png", data))
            }
        }
        return out
    }

    /// Add images to the tray: each fitted (off the main actor) to what an
    /// agent can open, then staged. Not while a send is on its way.
    private func add(_ images: [(name: String, data: Data)]) {
        guard !images.isEmpty else { return }
        if busy {
            store.toast("Sending: add the images once it's gone", error: true)
            return
        }
        for (name, raw) in images {
            guard tray.count < Images.maxPer else {
                store.toast("At most \(Images.maxPer) images go at once", error: true)
                return
            }
            let t = TrayImage(name: name, data: raw)
            tray.append(t)
            Task {
                let fitted = await Task.detached(priority: .userInitiated) { Images.fit(name: name, data: raw) }.value
                guard let i = tray.firstIndex(where: { $0.id == t.id }) else { return }
                guard let (n, data) = fitted else {
                    tray[i].stage = .failed("It isn't an image this can read")
                    return
                }
                tray[i].name = n
                tray[i].data = data
                if data.count > Images.maxBytes {
                    tray[i].stage = .failed("It's \(data.count >> 20) MB; an image is at most \(Images.maxBytes >> 20) MB")
                    return
                }
                stage(t.id, data: data, name: n)
            }
        }
    }

    private func stage(_ id: UUID, data: Data, name: String) {
        Task {
            let stage: TrayImage.Stage
            do { stage = .staged(try await store.stage(name: name, data: data)) } catch { stage = .failed(Store.words(error)) }
            // Only if it's still that image: marked up again meanwhile, a later staging stands.
            if let i = tray.firstIndex(where: { $0.id == id }), tray[i].data == data { tray[i].stage = stage }
        }
    }

    /// Marked up: what's sent is drawn from the original, which is kept beside it.
    private func markedUp(_ id: UUID, _ marks: [MarkupMark]) {
        guard let i = tray.firstIndex(where: { $0.id == id }) else { return }
        var t = tray[i]
        let base = t.base ?? t.data
        if marks.isEmpty {
            // No marks: back to the image as it was.
            guard t.base != nil else { return }
            t.data = base
            t.base = nil
            t.marks = []
            t.pins = []
            t.name = t.baseName ?? t.name
            if let o = t.baseDigest, let size = Images.pixelSize(base) {
                t.stage = .staged(StagedImage(digest: o, name: t.name, width: Int(size.width), height: Int(size.height)))
            } else {
                t.stage = .staging
                stage(id, data: base, name: t.name)
            }
            t.baseDigest = nil
            t.baseName = nil
            tray[i] = t
            return
        }
        if t.base == nil {
            t.base = base
            t.baseDigest = t.staged?.digest
            t.baseName = t.name
        }
        t.marks = marks
        t.pins = ImageMarks.pins(marks)
        t.stage = .staging
        tray[i] = t
        let stem = ((t.baseName ?? t.name) as NSString).deletingPathExtension
        Task {
            guard let (name, data) = await ImageMarks.flatten(base, name: "\(stem)-marked.png", marks: marks), let j = tray.firstIndex(where: { $0.id == id }) else {
                store.toast("Couldn't draw the marks into \(t.name)", error: true)
                if let j = tray.firstIndex(where: { $0.id == id }) { tray[j].stage = .failed("Couldn't draw the marks") }
                return
            }
            // Marked again while this one was drawn: the newer marks stand.
            guard tray[j].marks == marks else { return }
            tray[j].name = name
            tray[j].data = data
            if data.count > Images.maxBytes {
                tray[j].stage = .failed("Marked up, it's over \(Images.maxBytes >> 20) MB")
            } else {
                stage(id, data: data, name: name)
            }
            // The original was still on its way: stage it again, for its digest.
            if tray[j].baseDigest == nil {
                if let s = try? await store.stage(name: t.baseName ?? t.name, data: base), let k = tray.firstIndex(where: { $0.id == id }) { tray[k].baseDigest = s.digest }
            }
        }
    }

    private func send(target: ComposerTarget, steer: Bool = false) {
        let t = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !t.isEmpty || !tray.isEmpty, !busy, Images.ready(tray) else { return }
        let submission = resolveComposerSubmission(text: t, target: target, docket: d, hasImages: !tray.isEmpty)
        busy = true
        let images = tray
        let sent = Set(images.map(\.id))
        Task {
            switch submission {
            case let .sendToAgent(body, block):
                let allRemotes = store.runBook.remoteAgents(for: d.id, stateRemotes: d.remoteAgents)
                let remote = RemoteAgent.of(d.member(block: block), in: allRemotes)
                    ?? (d.live == nil ? (allRemotes.first(where: \.ready) ?? allRemotes.first) : nil)
                if let remote {
                    let res = await store.sendRemote(d.id, body, to: remote, steer: steer)
                    switch res {
                    case .delivered:
                        t11Block = nil
                        if text.trimmingCharacters(in: .whitespacesAndNewlines) == t { text = "" }
                    case let .unclear(_, b, del):
                        t11Block = RemoteDeliveryBlock(
                            binding: b,
                            delivery: del,
                            alias: remote.alias,
                            worker: remote.worker,
                            words: res.blockDetailWords ?? "It may have gone in."
                        )
                    case let .blocked(_, b, del):
                        t11Block = RemoteDeliveryBlock(
                            binding: b,
                            delivery: del,
                            alias: remote.alias,
                            worker: remote.worker,
                            words: res.blockDetailWords ?? "Nothing was sent just now: that one comes first."
                        )
                    case .refused:
                        break
                    }
                } else if await store.send(d.id, body, block: block) {
                    if text.trimmingCharacters(in: .whitespacesAndNewlines) == t { text = "" }
                }
            case let .compose(body):
                if let r = await store.compose(d.id, body, images: images) {
                    // A task's text stays until its sheet starts the agent: cancelling it loses nothing.
                    if r["did"].str == "task" {
                        taskSent = sent
                        nav.startingPrompt = r["prompt"].str
                        nav.starting = d.id
                    } else {
                        // Only what went: words or images added meanwhile stay.
                        if text.trimmingCharacters(in: .whitespacesAndNewlines) == t { text = "" }
                        tray = Images.afterSend(tray, sent: sent)
                    }
                }
            }
            busy = false
        }
    }
}

/// An image in the composer's tray: its thumbnail, how its staging went,
/// its caption, and Mark Up.
struct TrayTile: View {
    @Binding var t: TrayImage
    let onMarkUp: () -> Void
    let onRemove: () -> Void
    @State private var thumb: NSImage?

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            ZStack(alignment: .topTrailing) {
                ZStack {
                    K.recessed
                    if let thumb { Image(nsImage: thumb).resizable().scaledToFill() }
                    if t.stage == .staging { ProgressView().controlSize(.small) }
                    if t.failure != nil {
                        K.dangerTint.opacity(0.85)
                        Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(K.error)
                    }
                }
                .frame(width: 132, height: 88)
                .clipShape(RoundedRectangle(cornerRadius: 7, style: .continuous))
                .overlay(RoundedRectangle(cornerRadius: 7, style: .continuous).strokeBorder(t.failure != nil ? K.error : K.line))
                .onTapGesture(count: 2) { if t.staged != nil { onMarkUp() } }
                Button(action: onRemove) {
                    Image(systemName: "xmark.circle.fill").font(.system(size: 15)).symbolRenderingMode(.palette).foregroundStyle(.white, .black.opacity(0.55))
                }
                .buttonStyle(.plain)
                .padding(4)
                .help("Don't send it")
            }
            if let why = t.failure {
                Text(why).font(.system(size: 11)).foregroundStyle(K.error).lineLimit(3).frame(width: 132, alignment: .leading).help(why)
            } else {
                TextField("Caption", text: $t.caption).textFieldStyle(.roundedBorder).font(.system(size: 11.5)).frame(width: 132)
                HStack(spacing: 6) {
                    Button(t.marks.isEmpty ? "Mark Up" : "Edit Marks", action: onMarkUp).buttonStyle(.link).font(.system(size: 11.5)).disabled(t.staged == nil)
                    if !t.pins.isEmpty { Text("\(t.pins.count) pin\(t.pins.count == 1 ? "" : "s")").font(.system(size: 11)).foregroundStyle(K.muted) }
                }
            }
        }
        .task(id: t.data) {
            let d = t.data
            thumb = await Task.detached(priority: .userInitiated) { Images.thumbnail(d, max: 300).flatMap { Images.pngData($0) } }.value.flatMap(NSImage.init(data:))
        }
    }
}
