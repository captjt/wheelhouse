import SwiftUI

// ---- the Inbox ----

/// What needs you, newest worry first: prompts, reviews to post, messages,
/// failures, then agents that finished a turn and wait for your next word.
struct InboxScreen: View {
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    @Environment(\.openWindow) private var openWindow
    @State private var grouping: InboxGrouping = .priority
    @State private var filter = InboxFilter()
    @State private var showSnoozed = false
    @State private var revisingRow: (msgId: Int, option: String)?
    @State private var replyingRowId: String?
    @State private var inboxRunAction: (runId: String, action: RunAction?)?

    var body: some View {
        let snoozeStore = InboxSnoozeStore.shared
        let allItems = store.inbox
        let facets = InboxFilter.facets(from: allItems, tasks: store.tasks)
        let filtered = filter.apply(allItems, tasks: store.tasks)
        let visibleItems = filtered.filter { !snoozeStore.isSnoozed($0.id) }
        let snoozedItems = filtered.filter { snoozeStore.isSnoozed($0.id) }
        let groups = groupInboxItems(visibleItems, by: grouping)
        let orderedVisible = groups.flatMap(\.items)
        let displayedItems = orderedVisible + (showSnoozed ? snoozedItems : [])
        let concerns = store.concerns
        let sel = nav.selected(.inbox)
        let concern = concerns.first { $0.id == sel }
        let current = concern != nil ? nil : displayedItems.first { $0.id == sel } ?? displayedItems.first
        let selected = concern?.id ?? current?.id ?? concerns.first?.id
        let showToolbar = !allItems.isEmpty || filter.isActive || !snoozedItems.isEmpty

        Group {
            if store.state != nil && allItems.isEmpty && concerns.isEmpty {
                ContentUnavailableView {
                    Label("You're all caught up", systemImage: "tray")
                } description: {
                    Text("Nothing is waiting on you. Agents that block, fail, or finish a turn show up here.")
                }
            } else {
                SplitPane {
                    inboxLeftPane(
                        showToolbar: showToolbar,
                        facets: facets,
                        groups: groups,
                        orderedVisible: orderedVisible,
                        snoozedItems: snoozedItems,
                        displayedItems: displayedItems,
                        concerns: concerns,
                        selected: selected
                    )
                } detail: {
                    inboxDetail(concern: concern, current: current, concerns: concerns)
                }
            }
        }
        .navigationSubtitle(inboxSubtitle(visible: orderedVisible, snoozedCount: snoozedItems.count, concernsCount: concerns.count))
        .onAppear { snoozeStore.prune() }
    }

    private func inboxSubtitle(visible: [InboxItem], snoozedCount: Int, concernsCount: Int) -> String {
        if visible.isEmpty && concernsCount == 0 && snoozedCount == 0 { return "" }
        let waiting = visible.filter { Keymap.isAnswerable($0.kind) }.count
        let failed = visible.filter { $0.kind == .error }.count
        var parts: [String] = []
        if waiting > 0 { parts.append("\(waiting) waiting on you") }
        if failed > 0 { parts.append("\(failed) failed") }
        if snoozedCount > 0 { parts.append("\(snoozedCount) snoozed") }
        if concernsCount > 0 { parts.append("\(concernsCount) worth a look") }
        return parts.joined(separator: " · ")
    }

    @ViewBuilder
    private func inboxLeftPane(
        showToolbar: Bool,
        facets: (repos: [String], sessions: [String], runtimes: [String]),
        groups: [InboxGroup],
        orderedVisible: [InboxItem],
        snoozedItems: [InboxItem],
        displayedItems: [InboxItem],
        concerns: [Concern],
        selected: String?
    ) -> some View {
        VStack(spacing: 0) {
            if showToolbar {
                InboxTriageBar(
                    grouping: $grouping,
                    filter: $filter,
                    showSnoozed: $showSnoozed,
                    facets: facets,
                    snoozedCount: snoozedItems.count
                )
                Divider()
            }
            if orderedVisible.isEmpty && (!showSnoozed || snoozedItems.isEmpty) && concerns.isEmpty {
                inboxFilteredEmpty(snoozedCount: snoozedItems.count)
            } else {
                inboxList(
                    groups: groups,
                    orderedVisible: orderedVisible,
                    snoozedItems: snoozedItems,
                    displayedItems: displayedItems,
                    concerns: concerns,
                    selected: selected
                )
            }
        }
    }

    @ViewBuilder
    private func inboxFilteredEmpty(snoozedCount: Int) -> some View {
        VStack(spacing: 10) {
            Text(filter.isActive ? "No inbox items match these filters." : "All waiting items are snoozed.")
                .font(.system(size: 13))
                .foregroundStyle(K.muted)
            HStack(spacing: 8) {
                if filter.isActive {
                    Button("Clear filters") { filter.clear() }.controlSize(.small)
                }
                if snoozedCount > 0 {
                    Button("Show \(snoozedCount) snoozed") { showSnoozed = true }.controlSize(.small)
                }
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    @ViewBuilder
    private func inboxList(
        groups: [InboxGroup],
        orderedVisible: [InboxItem],
        snoozedItems: [InboxItem],
        displayedItems: [InboxItem],
        concerns: [Concern],
        selected: String?
    ) -> some View {
        let snoozeStore = InboxSnoozeStore.shared
        List(selection: Binding<String?>(get: { selected }, set: { nav.select($0, in: .inbox) })) {
            if grouping == .docket {
                ForEach(groups) { g in
                    Section {
                        ForEach(g.items) { it in
                            rowView(it, snoozed: false)
                        }
                    } header: {
                        InboxHeader(label: g.docketId.map { "\($0) · \(g.label)" } ?? g.label, count: g.items.count) {
                            Image(systemName: "doc.text").font(.system(size: 11, weight: .semibold)).foregroundStyle(K.muted).frame(width: 13)
                        }
                    }
                }
            } else if !orderedVisible.isEmpty {
                Section {
                    ForEach(orderedVisible) { it in
                        rowView(it, snoozed: false)
                    }
                } header: {
                    if !concerns.isEmpty || (showSnoozed && !snoozedItems.isEmpty) {
                        InboxHeader(label: "Needs you", count: orderedVisible.count) { LiveIcon(state: .blocked, size: 13) }
                    }
                }
            }
            if showSnoozed && !snoozedItems.isEmpty {
                Section {
                    ForEach(snoozedItems) { it in
                        rowView(it, snoozed: true)
                    }
                } header: {
                    HStack {
                        InboxHeader(label: "Snoozed", count: snoozedItems.count) {
                            Image(systemName: "clock").font(.system(size: 11, weight: .semibold)).foregroundStyle(K.muted).frame(width: 13)
                        }
                        Spacer()
                        Button("Unsnooze all") {
                            snoozeStore.unsnoozeAll()
                            showSnoozed = false
                            Badge.update(Notifier.needsYouCount(items: store.inbox))
                        }
                        .buttonStyle(.link)
                        .font(.system(size: 11.5))
                    }
                }
            }
            if !concerns.isEmpty {
                Section {
                    ForEach(concerns) { c in
                        ConcernRow(c: c, onRunAction: { runId, action in
                            nav.select(c.id, in: .inbox)
                            inboxRunAction = (runId, action)
                        })
                            .tag(c.id)
                            .swipeActions(edge: .trailing) { concernSwipe(c) }
                    }
                } header: {
                    InboxHeader(label: "Attention", count: concerns.count) {
                        Image(systemName: "eye").font(.system(size: 11, weight: .semibold)).foregroundStyle(K.muted).frame(width: 13)
                    }
                    .help("Worth a look, though nothing is asking you: failing checks, holds, long or quiet work, and what you closed on your word this week")
                }
            }
        }
        .listStyle(.inset)
        .scrollContentBackground(.hidden)
        .contextMenu(forSelectionType: String.self) { sel in
            if let item = displayedItems.first(where: { $0.id == sel.first }) {
                snoozeMenuItems(for: item, isSnoozed: snoozeStore.isSnoozed(item.id))
                if let d = item.docket {
                    Divider()
                    DocketMenu(d: d)
                }
            } else if let id = docketId(sel.first, displayedItems, concerns), let d = store.docket(id) {
                DocketMenu(d: d)
            }
        } primaryAction: { sel in
            if let id = docketId(sel.first, displayedItems, concerns), store.docket(id) != nil { openWindow(id: "docket", value: id) }
        }
        // Unified Inbox keymap: j/k, o, a, x (5s undo deny; d NEVER denies),
        // r (reply), p (5s undo post review), s (snooze 30m), e (done/file), 1-6 (options).
        .onKeyPress(characters: .init(charactersIn: "jkoaxrpse123456"), phases: .down) { press in
            handleInboxKey(press, selected: selected, displayedItems: displayedItems, concerns: concerns)
        }
    }

    @ViewBuilder
    private func inboxDetail(concern: Concern?, current: InboxItem?, concerns: [Concern]) -> some View {
        if let c = concern ?? (current == nil ? concerns.first : nil) {
            if c.kind == "quarantined", c.remoteQuarantinedWords == nil, let runId = c.targetRunId {
                let selectedAction = Binding<RunAction?>(
                    get: { inboxRunAction?.runId == runId ? inboxRunAction?.action : nil },
                    set: { next in inboxRunAction = next.map { (runId, $0) } }
                )
                RunDetailView(
                    runId: runId,
                    externalAction: selectedAction,
                    onOpenDocket: c.docket.flatMap { id in store.docket(id) != nil ? { nav.show($0, store: store) } : nil }
                )
                .id("run:\(runId)")
            } else if c.kind == "effect", let effectId = c.effect {
                EffectDetailView(
                    effectId: effectId,
                    onOpenDocket: c.docket.flatMap { id in store.docket(id) != nil ? { nav.show($0, store: store) } : nil },
                    onOpenRun: { nav.openRun($0) },
                    onSelectEffect: { nav.openEffect($0) }
                )
                .id("effect:\(effectId)")
            } else if c.kind == "effect" {
                ContentUnavailableView {
                    Label(c.title, systemImage: c.symbol)
                } description: {
                    Text(inlineMarkdown(c.text))
                } actions: {
                    Button("Open Effects") { nav.go(.effects) }
                        .buttonStyle(.borderedProminent)
                        .tint(K.accent)
                }
                .id(c.id)
            } else if c.kind == "worker" || c.kind == "fleet" {
                FleetConcernDetail(concern: c).id(c.id)
            } else if let id = c.docket, store.docket(id) != nil {
                DocketView(id: id, embedded: true).id(id)
            } else if let m = c.memory {
                ConcernMemory(start: m).id(m)
            } else {
                ContentUnavailableView(c.title, systemImage: c.symbol, description: Text(inlineMarkdown(c.text)))
            }
        } else if let it = current {
            if let m = it.fleetMsg {
                ScrollView { FleetMessageCard(m: m).padding(24).frame(maxWidth: 760) }.id(m.id)
            } else if let d = it.docket, d.entries > 0 {
                DocketView(id: d.id, embedded: true).id(d.id)
            } else if let m = it.msg {
                ScrollView { MessageCard(m: m).padding(24).frame(maxWidth: 760) }
            } else if let p = it.pr {
                InboxReviewDetail(p: p, line: it.line)
            }
        }
    }

    private func handleInboxKey(_ press: KeyPress, selected: String?, displayedItems: [InboxItem], concerns: [Concern]) -> KeyPress.Result {
        let snoozeStore = InboxSnoozeStore.shared
        let ids = displayedItems.map(\.id) + concerns.map(\.id)
        // The key after G goes somewhere: the window's, not the list's.
        guard press.modifiers.isEmpty, !typing(), !ids.isEmpty, !Chord.afterG else { return .ignored }
        let i = selected.flatMap { ids.firstIndex(of: $0) } ?? 0
        let d = store.docket(docketId(selected, displayedItems, concerns))
        let item = displayedItems.first { $0.id == (selected ?? ids.first) }
        switch press.characters {
        case "j":
            nav.select(ids[min(ids.count - 1, i + 1)], in: .inbox)
        case "k":
            nav.select(ids[max(0, i - 1)], in: .inbox)
        case "o":
            if let rp = item?.remotePrompt {
                store.focusRemote(binding: rp.binding, worker: rp.worker)
            } else if let l = item?.live, l.remote, let b = l.binding, !l.stale {
                store.focusRemote(binding: b, worker: l.worker ?? "worker")
            } else if let d, let l = item?.live ?? d.live, !l.stale {
                if store.hub.isLocalHub && d.penAway == nil {
                    store.openInRex(d.id, block: d.blockFor(item?.agent))
                } else {
                    nav.peek(d.id, block: d.blockFor(item?.agent))
                }
            }
        case "a":
            if let rp = item?.remotePrompt {
                let nonce = Store.pressNonce()
                Task {
                    let ans = await store.runBook.answerBinding(rp, choice: .approve, nonce: nonce)
                    store.toast(ans.headline, error: !ans.isSettled)
                    store.reload()
                    await store.runBook.loadLiveRuns(rp.docket)
                }
                return .handled
            }
            guard let it = item, it.kind == .blocked, it.docket != nil, let l = it.live ?? it.docket?.live, l.answerable, !l.stale else { return .ignored }
            Task { await store.answer(it, approve: true) }
        case "x":
            if let rp = item?.remotePrompt {
                let key = "deny-remote-\(rp.binding)-\(rp.digest)"
                DelayedUndo.shared.schedule(key: key, toastMessage: "Denying prompt in 5s…", store: store) {
                    let ans = await store.runBook.answerBinding(rp, choice: .deny, nonce: Store.pressNonce())
                    store.toast(ans.headline, error: !ans.isSettled)
                    store.reload()
                    await store.runBook.loadLiveRuns(rp.docket)
                }
                return .handled
            }
            guard let it = item, it.kind == .blocked, it.docket != nil, let l = it.live ?? it.docket?.live, l.answerable, !l.stale else { return .ignored }
            scheduleDeny(it)
        case "r":
            guard let it = item, it.fleetReview == nil else { return .ignored }
            if it.fleetMsg != nil {
                // Answered in its card: select it, and its detail has the reply box.
                return .ignored
            } else if let m = it.msg {
                NotificationCenter.default.post(name: .focusMessageReply, object: m.id)
                if let d = it.docket {
                    NotificationCenter.default.post(name: .focusReplyComposer, object: d.id)
                }
            } else if it.kind == .done, let d = it.docket {
                replyingRowId = it.id
                NotificationCenter.default.post(name: .focusReplyComposer, object: d.id)
            } else if let d = it.docket {
                NotificationCenter.default.post(name: .focusReplyComposer, object: d.id)
            } else {
                return .ignored
            }
        case "p":
            guard let p = item?.pr, p.ready else { return .ignored }
            schedulePostReview(p)
        case "s":
            guard let it = item else { return .ignored }
            if snoozeStore.isSnoozed(it.id) {
                unsnooze(it)
            } else {
                snooze(it, for: 30 * 60, label: "30m")
            }
        case "e":
            if item?.fleetMsg != nil || item?.fleetReview != nil {
                // The other Mac's: nothing to close from here.
                return .ignored
            } else if let m = item?.msg {
                store.file(m)
            } else if let d, d.isOpen {
                store.setStatus(d.id, .done, undo: d.status)
            } else {
                return .ignored
            }
        // A message with options: 1 to 6 picks one, respecting Revise-with-words & Discard 5s undo.
        default:
            if let n = Int(press.characters), let fm = item?.fleetMsg, fm.answerableHere, n >= 1, n <= fm.options.count {
                Task { _ = await store.replyThere(fm, "", choice: fm.options[n - 1]) }
                return .handled
            }
            guard let n = Int(press.characters), let m = item?.msg, n >= 1, n <= m.options.count else { return .ignored }
            let choice = m.options[n - 1]
            if isReviseOption(choice) {
                revisingRow = (m.id, choice)
            } else if isDiscardOption(choice) {
                DelayedUndo.shared.schedule(
                    key: "msg-discard-\(m.id)-\(choice)",
                    toastMessage: "Discarding in 5s…",
                    store: store
                ) {
                    _ = await store.reply(m, "", choice: choice)
                }
            } else {
                Task { _ = await store.reply(m, "", choice: choice) }
            }
        }
        return .handled
    }

    @ViewBuilder
    private func rowView(_ it: InboxItem, snoozed: Bool) -> some View {
        InboxRow(
            it: it,
            isSnoozed: snoozed,
            revisingRow: $revisingRow,
            replyingRowId: $replyingRowId,
            onUnsnooze: { unsnooze(it) }
        )
        .tag(it.id)
        .swipeActions(edge: .trailing, allowsFullSwipe: it.kind != .blocked) { trailing(it, isSnoozed: snoozed) }
        .swipeActions(edge: .leading) { leading(it) }
    }

    @ViewBuilder
    private func snoozeMenuItems(for it: InboxItem, isSnoozed: Bool) -> some View {
        if isSnoozed {
            Button("Unsnooze") { unsnooze(it) }
        } else {
            Menu("Snooze") {
                Button("For 30 minutes") { snooze(it, for: 30 * 60, label: "30m") }
                Button("For 2 hours") { snooze(it, for: 2 * 3600, label: "2h") }
                Button("Until tomorrow morning") { snoozeUntil(it, until: InboxSnoozeStore.tomorrowMorning(), label: "tomorrow morning") }
            }
        }
    }

    private func snooze(_ it: InboxItem, for duration: TimeInterval, label: String) {
        InboxSnoozeStore.shared.snooze(it.id, for: duration)
        Badge.update(Notifier.needsYouCount(items: store.inbox))
        store.toast("Snoozed for \(label)", action: ("Undo", {
            InboxSnoozeStore.shared.unsnooze(it.id)
            Badge.update(Notifier.needsYouCount(items: store.inbox))
        }))
    }

    private func snoozeUntil(_ it: InboxItem, until: Date, label: String) {
        InboxSnoozeStore.shared.snoozeUntil(it.id, until: until)
        Badge.update(Notifier.needsYouCount(items: store.inbox))
        store.toast("Snoozed until \(label)", action: ("Undo", {
            InboxSnoozeStore.shared.unsnooze(it.id)
            Badge.update(Notifier.needsYouCount(items: store.inbox))
        }))
    }

    private func unsnooze(_ it: InboxItem) {
        InboxSnoozeStore.shared.unsnooze(it.id)
        Badge.update(Notifier.needsYouCount(items: store.inbox))
        store.toast("Unsnoozed \(it.title)")
    }

    private func scheduleDeny(_ it: InboxItem) {
        let l = it.live ?? it.docket?.live
        let key = "deny-\(it.docketId)-\(it.block ?? "")-\(l?.record ?? "")"
        DelayedUndo.shared.schedule(key: key, toastMessage: "Denying prompt in 5s…", store: store) {
            await store.answer(it, approve: false)
        }
    }

    private func schedulePostReview(_ p: ReviewPr) {
        let key = "post-review-\(p.fullKey)"
        DelayedUndo.shared.schedule(key: key, toastMessage: "Posting review of \(p.key) in 5s…", store: store) {
            _ = await store.post(p, digest: p.draft?.digest)
        }
    }

    /// The docket a row in the Inbox is about.
    private func docketId(_ id: String?, _ items: [InboxItem], _ concerns: [Concern]) -> String? {
        if let c = concerns.first(where: { $0.id == id }) { return c.docket }
        return items.first { $0.id == id }.map(\.docketId)
    }

    @ViewBuilder
    private func concernSwipe(_ c: Concern) -> some View {
        if let id = c.docket, let d = store.docket(id) {
            if c.kind == "held" {
                Button { store.resume(id) } label: { Label("Resume", systemImage: "play") }.tint(K.working)
            } else if c.kind == "failing" {
                Button { Task { await store.runChecks(id) } } label: { Label("Run Checks", systemImage: "arrow.clockwise") }.tint(K.accent)
            } else if c.kind == "quiet", d.isOpen {
                Button { store.setStatus(id, .dropped, undo: d.status) } label: { Label("Drop", systemImage: "xmark") }.tint(K.faint)
            }
        }
    }

    @ViewBuilder
    private func leading(_ it: InboxItem) -> some View {
        if let rp = it.remotePrompt {
            Button {
                let nonce = Store.pressNonce()
                Task {
                    let ans = await store.runBook.answerBinding(rp, choice: .approve, nonce: nonce)
                    store.toast(ans.headline, error: !ans.isSettled)
                    store.reload()
                    await store.runBook.loadLiveRuns(rp.docket)
                }
            } label: { Label("Approve", systemImage: "checkmark") }.tint(K.working)
            Button {
                let key = "deny-remote-\(rp.binding)-\(rp.digest)"
                DelayedUndo.shared.schedule(key: key, toastMessage: "Denying prompt in 5s…", store: store) {
                    let ans = await store.runBook.answerBinding(rp, choice: .deny, nonce: Store.pressNonce())
                    store.toast(ans.headline, error: !ans.isSettled)
                    store.reload()
                    await store.runBook.loadLiveRuns(rp.docket)
                }
            } label: { Label("Deny", systemImage: "xmark") }.tint(K.error)
        } else if it.kind == .blocked, it.docket != nil, let l = it.live ?? it.docket?.live, l.answerable, !l.stale {
            Button { Task { await store.answer(it, approve: true) } } label: { Label("Approve", systemImage: "checkmark") }.tint(K.working)
            Button { scheduleDeny(it) } label: { Label("Deny", systemImage: "xmark") }.tint(K.error)
        }
    }

    @ViewBuilder
    private func trailing(_ it: InboxItem, isSnoozed: Bool) -> some View {
        if let m = it.msg {
            Button { store.file(m) } label: { Label("File", systemImage: "checkmark") }.tint(K.accent)
        } else if it.kind != .review, it.fleetMsg == nil, let d = it.docket, d.entries > 0 {
            Button { store.setStatus(d.id, .done, undo: d.status) } label: { Label("Done", systemImage: "checkmark") }.tint(K.accent)
        }
        if isSnoozed {
            Button { unsnooze(it) } label: { Label("Unsnooze", systemImage: "bell") }.tint(K.working)
        } else {
            Button { snooze(it, for: 30 * 60, label: "30m") } label: { Label("Snooze", systemImage: "clock") }.tint(K.progress)
        }
    }
}

/// Detail view for a docketless review selected in the Inbox.
private struct InboxReviewDetail: View {
    let p: ReviewPr
    let line: String

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                HStack(spacing: 8) {
                    Image(systemName: "arrow.triangle.pull").foregroundStyle(K.muted)
                    Text("Review of \(p.key)").font(.system(size: 16, weight: .semibold))
                    Spacer()
                    if let u = p.url { Link("Open PR", destination: u).font(.system(size: 12.5)) }
                }
                if let title = p.title {
                    Text(title).font(.system(size: 13.5, weight: .medium)).foregroundStyle(K.text)
                }
                Text(line).font(.system(size: 12.5)).foregroundStyle(K.text2)
                if let verdict = p.draft?.verdict {
                    MarkdownView(text: verdict, size: 12.5)
                }
                ReviewActions(p: p)
            }
            .padding(20)
            .background(K.elev, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: 12, style: .continuous).strokeBorder(K.line))
            .padding(24)
            .frame(maxWidth: 760, alignment: .leading)
        }
    }
}

/// Compact triage toolbar at the top of the Inbox list: Group by, Filter, and Snoozed pill.
private struct InboxTriageBar: View {
    @Binding var grouping: InboxGrouping
    @Binding var filter: InboxFilter
    @Binding var showSnoozed: Bool
    let facets: (repos: [String], sessions: [String], runtimes: [String])
    let snoozedCount: Int

    var body: some View {
        HStack(spacing: 6) {
            Picker("Group", selection: $grouping) {
                ForEach(InboxGrouping.allCases) { g in
                    Text(g.label).tag(g)
                }
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            .controlSize(.small)
            .frame(width: 132)
            .help("Group Inbox by Priority or Docket")

            if !facets.repos.isEmpty || filter.repo != nil {
                Menu {
                    Button { filter.repo = nil } label: {
                        Label("All repos", systemImage: filter.repo == nil ? "checkmark" : "")
                    }
                    Divider()
                    ForEach(facets.repos, id: \.self) { r in
                        Button { filter.repo = r } label: {
                            Label(r, systemImage: filter.repo == r ? "checkmark" : "")
                        }
                    }
                } label: {
                    Text(filter.repo ?? "Repo")
                        .lineLimit(1)
                }
                .menuStyle(.borderlessButton)
                .controlSize(.small)
                .fixedSize()
                .foregroundStyle(filter.repo != nil ? K.accent : K.muted)
            }

            if !facets.sessions.isEmpty || filter.session != nil {
                Menu {
                    Button { filter.session = nil } label: {
                        Label("All sessions", systemImage: filter.session == nil ? "checkmark" : "")
                    }
                    Divider()
                    ForEach(facets.sessions, id: \.self) { s in
                        Button { filter.session = s } label: {
                            Label(s, systemImage: filter.session == s ? "checkmark" : "")
                        }
                    }
                } label: {
                    Text(filter.session ?? "Session")
                        .lineLimit(1)
                }
                .menuStyle(.borderlessButton)
                .controlSize(.small)
                .fixedSize()
                .foregroundStyle(filter.session != nil ? K.accent : K.muted)
            }

            if facets.runtimes.count > 1 || filter.runtime != nil {
                Menu {
                    Button { filter.runtime = nil } label: {
                        Label("All runtimes", systemImage: filter.runtime == nil ? "checkmark" : "")
                    }
                    Divider()
                    ForEach(facets.runtimes, id: \.self) { rt in
                        Button { filter.runtime = rt } label: {
                            Label(rt, systemImage: filter.runtime == rt ? "checkmark" : "")
                        }
                    }
                } label: {
                    Text(filter.runtime ?? "Runtime")
                        .lineLimit(1)
                }
                .menuStyle(.borderlessButton)
                .controlSize(.small)
                .fixedSize()
                .foregroundStyle(filter.runtime != nil ? K.accent : K.muted)
            }

            if filter.isActive {
                Button { filter.clear() } label: {
                    Image(systemName: "xmark.circle.fill")
                        .font(.system(size: 11))
                        .foregroundStyle(K.muted)
                }
                .buttonStyle(.plain)
                .help("Clear filters")
            }

            Spacer(minLength: 4)

            if snoozedCount > 0 {
                Button {
                    showSnoozed.toggle()
                } label: {
                    HStack(spacing: 4) {
                        Image(systemName: "clock")
                            .font(.system(size: 10))
                        Text("\(snoozedCount) snoozed")
                            .font(.system(size: 11, weight: .medium))
                    }
                    .foregroundStyle(showSnoozed ? K.accent : K.muted)
                    .padding(.horizontal, 7)
                    .padding(.vertical, 2.5)
                    .background(showSnoozed ? K.accentSoft : K.recessed, in: Capsule())
                    .overlay(Capsule().strokeBorder(showSnoozed ? K.accent.opacity(0.4) : K.line))
                }
                .buttonStyle(.plain)
                .help(showSnoozed ? "Hide snoozed items" : "Show snoozed items")
            }
        }
        .font(.system(size: 11.5))
        .padding(.horizontal, 12)
        .padding(.vertical, 7)
    }
}

struct InboxRow: View {
    let it: InboxItem
    var isSnoozed = false
    @Binding var revisingRow: (msgId: Int, option: String)?
    @Binding var replyingRowId: String?
    var onUnsnooze: (() -> Void)? = nil
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    @State private var expandedPrompt = false
    @State private var quickReplyText = ""
    @State private var quickReplySending = false
    @FocusState private var quickReplyFocused: Bool

    var body: some View {
        let live = it.live ?? it.docket?.live
        let staleReason = store.state?.staleReason(for: live)
        HStack(alignment: .top, spacing: 10) {
            ZStack(alignment: .bottomTrailing) {
                if it.pr != nil || it.fleetReview != nil {
                    Image(systemName: "arrow.triangle.pull").font(.system(size: 12)).foregroundStyle(K.muted).frame(width: 24, height: 24).background(K.recessed, in: RoundedRectangle(cornerRadius: 6))
                } else if it.msg?.from == "wheelhouse" {
                    HubAvatar(size: 24)
                } else {
                    AppAvatar(app: it.agent?.app ?? it.docket?.agent?.app ?? appOfName(it.msg?.fromApp), size: 24)
                }
                LiveIcon(state: it.kind == .error ? .error : it.kind == .done ? .done : .blocked, size: 12)
                    .background(Circle().fill(K.main).padding(-1.5))
                    .offset(x: 4, y: 4)
            }
            .padding(.top, 1)
            VStack(alignment: .leading, spacing: 4) {
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    Text(it.title).font(.system(size: 13, weight: .semibold)).lineLimit(1)
                    Spacer(minLength: 4)
                    if isSnoozed {
                        Button("Unsnooze") { onUnsnooze?() }
                            .buttonStyle(.link)
                            .font(.system(size: 11))
                    }
                    NodeChip(node: it.node)
                    if it.fleetMsg?.away == true || it.fleetReview?.away == true {
                        AsleepChip(node: it.node)
                    }
                    // Another Mac's message or review is about itself, not its docket's pane.
                    if it.fleetMsg == nil, it.fleetReview == nil {
                        StaleChip(live: live, reason: staleReason)
                    }
                    Text(ago(it.at)).font(.system(size: 11.5)).foregroundStyle(.tertiary)
                }
                (Text(it.docketId).font(.system(size: 11.5, design: .monospaced)) + Text("  ") + Text(prefix) + Text(it.line))
                    .font(.system(size: 12))
                    .foregroundStyle(.secondary)
                    .lineLimit(2)

                // Messages & Build plan gates: 2-3 line stripped preview so you never click options blind.
                if let m = it.msg {
                    let preview = inboxBodyPreview(m.body, maxLines: 3)
                    if !preview.isEmpty && preview != m.title {
                        Text(preview)
                            .font(.system(size: 11.5))
                            .foregroundStyle(K.text2)
                            .lineLimit(3)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }

                // Inline actions per Inbox item kind.
                if let rp = it.remotePrompt {
                    PromptCard(ask: rp, row: true, onPeek: { nav.peek(rp.docket, block: rp.binding) })
                        .padding(.top, 2)
                } else if let fm = it.fleetMsg {
                    FleetMessageCard(m: fm, compact: true).padding(.top, 2)
                } else if let fr = it.fleetReview {
                    Text("Read only here: answer it on \(macName(fr.node))\(fr.away ? ", \(Fleet.waitingOn(fr.node))" : "").")
                        .font(.system(size: 11.5))
                        .foregroundStyle(K.muted)
                } else if let p = it.pr, p.attention?.kind == "ready" {
                    ReviewActions(p: p, small: true)
                } else if let m = it.msg, !m.options.isEmpty {
                    OptionButtons(m: m, externalRevise: $revisingRow)
                } else if it.kind == .blocked, let d = it.docket, let l = live {
                    if l.pickable {
                        QuestionPicker(id: d.id, block: l.binding ?? d.blockFor(it.agent), live: l) {
                            if let msg = l.msg {
                                Text(msg)
                                    .font(.system(size: 11.5, design: .monospaced))
                                    .foregroundStyle(K.text2)
                                    .lineLimit(3)
                            }
                        }
                        .padding(.top, 2)
                    } else if l.remote, !l.stale {
                        HStack(spacing: 6) {
                            Button("Peek pane") { nav.peek(d.id, block: l.binding ?? l.block) }
                                .controlSize(.small)
                            if let b = l.binding, let w = l.worker {
                                Button("Focus on \(w)") { store.focusRemote(binding: b, worker: w) }
                                    .controlSize(.small)
                            }
                        }
                        .padding(.top, 2)
                    } else if !l.answerable, let on = l.answerOn, !l.away {
                        Text("Answer it on \(macName(on)): there's nothing here to check its words against.")
                            .font(.system(size: 11.5))
                            .foregroundStyle(K.muted)
                    } else if l.short {
                        AnswerButtons(d: d, block: d.blockFor(it.agent), live: it.live, small: true)
                    } else if l.answerable {
                        VStack(alignment: .leading, spacing: 5) {
                            if let w = l.wordlessAsk(app: it.agent?.app) {
                                Text(w).font(.system(size: 11.5)).foregroundStyle(K.text2)
                            } else if let msg = l.msg, !msg.isEmpty {
                                Text(msg)
                                    .font(.system(size: 11.5, design: .monospaced))
                                    .foregroundStyle(K.text2)
                                    .lineLimit(expandedPrompt ? nil : 3)
                                    .fixedSize(horizontal: false, vertical: true)
                                    .padding(7)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                                    .background(K.recessed, in: RoundedRectangle(cornerRadius: 6))
                                if msg.count > 120 || msg.contains("\n") {
                                    Button(expandedPrompt ? "Hide full prompt" : "Show full prompt") {
                                        expandedPrompt.toggle()
                                    }
                                    .buttonStyle(.link)
                                    .font(.system(size: 11))
                                }
                            }
                            AnswerButtons(d: d, block: d.blockFor(it.agent), live: it.live, small: true)
                        }
                        .padding(.top, 2)
                    }
                } else if it.kind == .done, let d = it.docket {
                    let agentLabel = it.agent.map { d.several ? $0.label : appName($0.app) } ?? appName(d.agent?.app)
                    let showQuickReply = replyingRowId == it.id
                    if showQuickReply {
                        HStack(spacing: 6) {
                            TextField("Reply to \(agentLabel)…", text: $quickReplyText)
                                .textFieldStyle(.roundedBorder)
                                .controlSize(.small)
                                .focused($quickReplyFocused)
                                .disabled(quickReplySending || staleReason != nil)
                                .onSubmit { sendQuickReply(d) }
                                .onAppear { quickReplyFocused = true }
                            Button(quickReplySending ? "Sending…" : "Send") { sendQuickReply(d) }
                                .buttonStyle(.borderedProminent).tint(K.accent)
                                .controlSize(.small)
                                .disabled(quickReplyText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || quickReplySending || staleReason != nil)
                            Button { replyingRowId = nil; quickReplyText = "" } label: { Image(systemName: "xmark") }
                                .buttonStyle(.plain)
                                .foregroundStyle(K.muted)
                                .help("Close quick reply")
                        }
                        .padding(.top, 2)
                    } else {
                        Button("Reply") {
                            replyingRowId = it.id
                            quickReplyFocused = true
                        }
                        .controlSize(.small)
                        .disabled(staleReason != nil)
                        .help(staleReason ?? "Reply to \(agentLabel) (R)")
                        .padding(.top, 1)
                    }
                }
            }
        }
        .padding(.vertical, 5)
        .opacity(isSnoozed ? 0.72 : 1)
    }

    private func sendQuickReply(_ d: Docket) {
        let trimmed = quickReplyText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !quickReplySending else { return }
        quickReplySending = true
        Task {
            let sentOk: Bool
            if let l = it.live, l.remote, let r = store.runBook.remoteAgents(for: d.id, stateRemotes: d.remoteAgents).first(where: { $0.binding == l.binding }) {
                sentOk = await store.send(d.id, trimmed, to: r)
            } else {
                sentOk = await store.send(d.id, trimmed, block: d.blockFor(it.agent))
            }
            if sentOk {
                quickReplyText = ""
                replyingRowId = nil
            }
            quickReplySending = false
        }
    }

    private var prefix: String {
        // Which agent, on a docket with several.
        let who = it.who.map { "\($0) · " } ?? ""
        switch it.kind {
        case .blocked: return who + ((it.live ?? it.docket?.live)?.kind.map { "\($0): " } ?? "Needs you: ")
        case .error: return who + "Failed: "
        case .done: return who
        default: return ""
        }
    }
}

/// A group's header in the Inbox: what it is, and how many.
struct InboxHeader<Icon: View>: View {
    let label: String
    let count: Int
    @ViewBuilder var icon: Icon
    var body: some View {
        HStack(spacing: 7) {
            icon
            Text(label).font(.system(size: 12, weight: .semibold)).foregroundStyle(K.text)
            Text("\(count)").font(.system(size: 11.5)).foregroundStyle(.tertiary)
        }
    }
}

/// Something worth a look: what it is, on which docket, and since when.
struct ConcernRow: View {
    let c: Concern
    var onRunAction: ((String, RunAction?) -> Void)? = nil
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav

    static func tint(_ kind: String) -> Color {
        switch kind {
        case "failing", "quarantined", "worker", "fleet": K.error
        case "held", "build", "review", "effect", "lineage": K.blocked
        case "long": K.progress
        case "word": K.accent
        default: K.faint
        }
    }

    var body: some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: c.symbol)
                .font(.system(size: 12, weight: .medium))
                .foregroundStyle(Self.tint(c.kind))
                .frame(width: 24, height: 24)
                .background(K.recessed, in: RoundedRectangle(cornerRadius: 6))
                .padding(.top, 1)
            VStack(alignment: .leading, spacing: 4) {
                HStack(alignment: .firstTextBaseline) {
                    Text(c.title).font(.system(size: 13, weight: .semibold)).lineLimit(1)
                    Spacer(minLength: 4)
                    NodeChip(node: c.node ?? c.docket.flatMap { Fleet.node(of: $0, presence: store.state?.j["presence"] ?? JSON(any: NSNull())) })
                    if c.away {
                        AsleepChip(node: c.node)
                    }
                    Text(ago(c.at)).font(.system(size: 11.5)).foregroundStyle(.tertiary)
                }
                (Text(c.docket ?? "").font(.system(size: 11.5, design: .monospaced)) + Text(c.docket == nil ? "" : "  ") + Text(inlineMarkdown(c.text)))
                    .font(.system(size: 12))
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
                if c.kind == "quarantined" {
                    if let remote = c.remoteQuarantinedWords {
                        Text(remote)
                            .font(.system(size: 11.5))
                            .foregroundStyle(K.muted)
                            .lineLimit(2)
                    } else if let runId = c.targetRunId {
                        let openRun: (RunAction?) -> Void = { action in
                            if let onRunAction {
                                onRunAction(runId, action)
                            } else {
                                nav.openRun(runId, action: action)
                            }
                        }
                        HStack(spacing: 6) {
                            Button("Inspect") { openRun(nil) }
                            if c.prefersResolve {
                                Button("Resolve") { openRun(.resolve) }
                            } else {
                                Button("Retry") { openRun(.retry) }
                            }
                            Button("Mark lost") { openRun(.markLost) }
                        }
                        .controlSize(.mini)
                        .buttonStyle(.bordered)
                        .padding(.top, 2)
                    }
                } else if c.kind == "effect" {
                    HStack(spacing: 6) {
                        if let effectId = c.effect {
                            Button("Inspect") { nav.openEffect(effectId) }
                            if c.permitted.contains(.authorize) {
                                Button("Authorize") { nav.openEffect(effectId, action: .authorize) }
                            } else if c.permitted.contains(.lookup) {
                                Button("Look again") { nav.openEffect(effectId, action: .lookup) }
                            } else if c.permitted.contains(.retry) {
                                Button("Retry") { nav.openEffect(effectId, action: .retry) }
                            }
                        } else {
                            Button("Open Effects") { nav.go(.effects) }
                        }
                    }
                    .controlSize(.mini)
                    .buttonStyle(.bordered)
                    .padding(.top, 2)
                } else if c.kind == "lineage", let docketId = c.docket, store.docket(docketId) != nil {
                    HStack(spacing: 6) {
                        Button("Open \(docketId)") { nav.show(docketId, store: store) }
                    }
                    .controlSize(.mini)
                    .buttonStyle(.bordered)
                    .padding(.top, 2)
                } else if c.kind == "worker" || c.kind == "fleet" {
                    HStack(spacing: 6) {
                        if let workerId = c.targetWorkerId {
                            Button("Open worker") { nav.openWorker(workerId) }
                        } else if let runId = c.targetRunId {
                            Button("Open run") { nav.openRun(runId) }
                        } else {
                            Button("Open Workers") { nav.openWorker(nil) }
                        }
                    }
                    .controlSize(.mini)
                    .buttonStyle(.bordered)
                    .padding(.top, 2)
                }
            }
        }
        .padding(.vertical, 5)
        .help(c.label)
    }
}

/// A message's options, as buttons, in a row. Respects Revise-with-words
/// (`isReviseOption`) and 5-second delayed undo for Discard (`isDiscardOption`).
struct OptionButtons: View {
    let m: Msg
    var externalRevise: Binding<(msgId: Int, option: String)?> = .constant(nil)
    @Environment(Store.self) private var store
    @State private var busy: String?
    @State private var revisingChoice: String?
    @State private var revisionText = ""
    @FocusState private var revisionFocused: Bool

    private func discardKey(_ o: String) -> String { "msg-discard-\(m.id)-\(o)" }

    private var activeReviseChoice: String? {
        if let ext = externalRevise.wrappedValue, ext.msgId == m.id { return ext.option }
        return revisingChoice
    }

    var body: some View {
        let undo = DelayedUndo.shared
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                ForEach(Array(m.options.enumerated()), id: \.offset) { i, o in
                    let pendingDiscard = isDiscardOption(o) && undo.isPending(discardKey(o))
                    if pendingDiscard {
                        Button("Discarding… Undo") { undo.cancel(discardKey(o), store: store) }
                            .buttonStyle(.borderedProminent).tint(K.blocked)
                    } else if i == 0 {
                        Button(busy == o ? "Sending…" : o) { pick(o) }.buttonStyle(.borderedProminent).tint(K.accent)
                    } else {
                        Button(busy == o ? "Sending…" : o) { pick(o) }
                    }
                }
            }
            .controlSize(.small)
            .disabled(busy != nil)

            if let choice = activeReviseChoice {
                HStack(spacing: 6) {
                    TextField("What should change?", text: $revisionText)
                        .textFieldStyle(.roundedBorder)
                        .controlSize(.small)
                        .focused($revisionFocused)
                        .onSubmit { sendRevision(choice) }
                        .onAppear { revisionFocused = true }
                    Button(busy == choice ? "Sending…" : "Send revision") { sendRevision(choice) }
                        .buttonStyle(.borderedProminent).tint(K.accent)
                        .controlSize(.small)
                        .disabled(revisionText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || busy != nil)
                    Button("Cancel") { closeRevision() }
                        .controlSize(.small)
                }
                .onExitCommand { closeRevision() }
            }
        }
    }

    private func pick(_ o: String) {
        if isReviseOption(o) {
            revisingChoice = o
            revisionFocused = true
            return
        }
        if isDiscardOption(o) {
            let key = discardKey(o)
            let msg = m
            DelayedUndo.shared.schedule(key: key, toastMessage: "Discarding in 5s…", store: store) {
                busy = o
                _ = await store.reply(msg, "", choice: o)
                busy = nil
            }
            return
        }
        busy = o
        Task {
            _ = await store.reply(m, "", choice: o)
            busy = nil
        }
    }

    private func sendRevision(_ choice: String) {
        let words = revisionText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !words.isEmpty, busy == nil else { return }
        busy = choice
        Task {
            if await store.reply(m, words, choice: choice) {
                revisionText = ""
                closeRevision()
            }
            busy = nil
        }
    }

    private func closeRevision() {
        revisingChoice = nil
        if externalRevise.wrappedValue?.msgId == m.id {
            externalRevise.wrappedValue = nil
        }
    }
}

// ---- Reviews ----

struct ReviewsScreen: View {
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    @State private var folded: Set<String> = ["done"]

    var body: some View {
        let rv = store.state?.review
        let prs = rv?.prs ?? []
        let sorted = { (f: (ReviewPr) -> Bool) in prs.filter(f).sorted { ($0.updatedAt ?? "") > ($1.updatedAt ?? "") } }
        let groups: [(String, String, LiveState, [ReviewPr])] = [
            ("needs", "Needs you", .blocked, sorted { $0.attention != nil }),
            ("reviewing", "Reviewing", .working, sorted { $0.attention == nil && $0.state == "reviewing" }),
            ("queued", "Queued", .idle, sorted { $0.attention == nil && $0.state == "queued" }),
            ("posted", "Waiting on the author", .done, sorted { $0.attention == nil && $0.state == "posted" }),
            ("done", "Done this week", .idle, sorted { $0.attention == nil && ["merged", "closed", "cleaned", "unrequested"].contains($0.state) }),
        ].filter { !$0.3.isEmpty }
        let live = prs.filter { ["queued", "reviewing", "posted"].contains($0.state) }.count

        Group {
            if let rv, !rv.enabled {
                ReviewsOff(rv: rv)
            } else if store.state != nil && groups.isEmpty {
                ContentUnavailableView("No reviews asked of you", systemImage: "arrow.triangle.pull", description: Text("Each PR that requests your review, in the repos review.lua lists, shows up here."))
            } else {
                VStack(spacing: 0) {
                    if let rv { ReviewsBar(rv: rv) }
                    Divider()
                    SplitPane {
                        List(selection: Binding<String?>(get: { nav.selected(.reviews) }, set: { nav.select($0, in: .reviews) })) {
                            ForEach(groups, id: \.0) { key, label, live, items in
                                Section {
                                    if !folded.contains(key) { ForEach(items) { p in ReviewRow(p: p, paused: rv?.paused ?? false).tag(p.docket ?? p.fullKey) } }
                                } header: {
                                    FoldHeader(folded: folded.contains(key)) { if folded.contains(key) { folded.remove(key) } else { folded.insert(key) } } label: { HStack(spacing: 7) {
                                        LiveIcon(state: live, size: 13)
                                        Text(label).font(.system(size: 12, weight: .semibold)).foregroundStyle(K.text)
                                        Text("\(items.count)").font(.system(size: 11.5)).foregroundStyle(.tertiary)
                                    } }
                                }
                            }
                        }
                        .listStyle(.inset)
                        .scrollContentBackground(.hidden)
                    } detail: {
                        let sel = nav.selected(.reviews)
                        if let sel, store.docket(sel) != nil {
                            DocketView(id: sel).id(sel)
                        } else if let p = prs.first(where: { $0.fullKey == sel }) {
                            ContentUnavailableView("\(p.key)", systemImage: "arrow.triangle.pull", description: Text(p.title ?? ""))
                        } else {
                            ContentUnavailableView("No review selected", systemImage: "arrow.triangle.pull")
                        }
                    }
                }
            }
        }
        .navigationSubtitle(live > 0 ? "\(live) live" : "")
        .toolbar {
            if let rv, rv.enabled {
                ToolbarItemGroup {
                    Picker("Post", selection: Binding(get: { rv.posting }, set: { v in
                        // Back to the config's own mode clears the override instead of pinning it.
                        let post = v == "rule" || (rv.postOverride != nil && !rv.ruled && rv.config["post"].str == v) ? "config" : v
                        store.reviewSettings(["post": post], done: v == "rule" ? "Each repo posts as your rules say" : v == "auto" ? "The checker posts each review" : "You post each review")
                    })) {
                        Text("Ask").tag("ask")
                        Text("Auto").tag("auto")
                        if rv.ruled { Text("Rules").tag("rule") }
                    }
                    .pickerStyle(.segmented)
                    .help(rv.ruled ? "Who posts a checked review: you (Ask), the checker (Auto), or your rules, repo by repo (Rules, in Settings)" : "Who posts a checked review: you (Ask), or the checker (Auto)")
                    Button { store.reviewSettings(["paused": !rv.paused], done: rv.paused ? "Reviews resumed" : "Reviews paused: no new rounds start") } label: {
                        Label(rv.paused ? "Resume" : "Pause", systemImage: rv.paused ? "play.fill" : "pause.fill")
                    }
                    .help(rv.paused ? "Resume: new rounds start" : "Pause: no new rounds start")
                    Button { store.checkGitHub() } label: { Label("Check now", systemImage: "arrow.clockwise") }
                        .help("Check GitHub for review requests now")
                }
            }
        }
    }
}

struct ReviewsBar: View {
    let rv: ReviewStatus
    var body: some View {
        HStack(spacing: 8) {
            Chip(text: rv.paused ? "Paused" : "On", color: rv.paused ? K.blocked : K.working, filled: false)
            if let doing = rv.doing { Text("\(doing)…").foregroundStyle(K.text2) } else if let e = rv.scanError { Text("GitHub: \(e)").foregroundStyle(K.error) } else {
                Text(rv.lastScanAt == nil ? "Not checked GitHub yet" : ago(rv.lastScanAt) == "now" ? "Checked GitHub just now" : "Checked GitHub \(ago(rv.lastScanAt)) ago").foregroundStyle(K.muted)
            }
            let c = rv.config
            if c.exists {
                Text("·").foregroundStyle(K.faint)
                Text("\(c["reviewers"].array.compactMap { $0["name"].str }.joined(separator: ", ")) → checker \(c["checker"].str ?? "")").foregroundStyle(K.muted).help(c["path"].str ?? "")
                Text("·").foregroundStyle(K.faint)
                Text("up to \(c["max_rounds"].int ?? 0) at once").foregroundStyle(K.muted)
                Text("·").foregroundStyle(K.faint)
                Text(plural(c["repos"].array.count, "repo")).foregroundStyle(K.muted).help(c["repos"].strings.joined(separator: "\n"))
            }
            if let e = rv.configError { Text("Config: \(e)").foregroundStyle(K.error) }
            Spacer()
        }
        .font(.system(size: 12))
        .padding(.horizontal, 16)
        .padding(.vertical, 8)
    }
}

struct ReviewsOff: View {
    let rv: ReviewStatus
    @Environment(Store.self) private var store
    var body: some View {
        ContentUnavailableView {
            Label("Reviews run in Wheelhouse", systemImage: "arrow.triangle.pull")
        } description: {
            Text("Each PR that asks you for a review becomes a Review docket: blind reviewers in panes of their own, a checker that merges their drafts and rates the merge risk, and a post you approve (or let the checker make).")
            Text(rv.config.exists ? "Its settings are in \(rv.config["path"].str ?? "review.lua"): repos, reviewers, the checker, and your effort policy." : "Set it up in ~/.config/wheelhouse/review.lua (docs/review.md). Moving from rex-reviewer? `wh import rex-reviewer` brings its config and history over.")
            if let e = rv.configError { Text(e).foregroundStyle(K.error) }
        } actions: {
            Button("Turn On Reviews") { store.reviewSettings(["enabled": true], done: "Reviews are on, paused until you resume") }
                .buttonStyle(.borderedProminent)
                .disabled(rv.rexReviewerRunning || rv.configError != nil || !rv.config.exists)
        }
    }
}

struct ReviewRow: View {
    let p: ReviewPr
    let paused: Bool
    @Environment(Store.self) private var store

    var body: some View {
        HStack(alignment: .top, spacing: 9) {
            LiveIcon(state: reviewLive(p), size: 14).padding(.top, 1.5).help(phaseText(p, paused: paused))
            VStack(alignment: .leading, spacing: 3) {
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    Text(p.title ?? p.key).font(.system(size: 13, weight: .medium)).lineLimit(1)
                    Spacer(minLength: 4)
                    Text(ago(p.updatedAt)).font(.system(size: 11.5)).foregroundStyle(.tertiary)
                }
                HStack(spacing: 6) {
                    if let d = p.docket { IdText(id: d) }
                    Text(p.key).lineLimit(1).truncationMode(.middle)
                    if let a = p.author { Text("· \(a)").lineLimit(1).fixedSize() }
                    Spacer(minLength: 0)
                    if p.round > 0 { Text("R\(p.round)").font(.system(size: 11, design: .monospaced)).fixedSize() }
                }
                .font(.system(size: 11.5))
                .foregroundStyle(.secondary)
                let v = p.state == "reviewing" ? nil : p.verdict ?? p.history.first?.verdict
                if v != nil || p.mergeRisk != nil {
                    HStack(spacing: 5) {
                        VerdictChip(v: v)
                        RiskChip(level: p.mergeRisk)
                    }
                }
                if let a = p.attention {
                    Text(a.kind == "ready" ? [draftLine(p) ?? a.text, p.waitsWhy.map { "waits for you: \($0)" }].compactMap { $0 }.joined(separator: " · ") : a.text).font(.system(size: 11.5)).foregroundStyle(K.blocked).lineLimit(2)
                    if a.kind == "ready" { ReviewActions(p: p, small: true) }
                } else if p.state == "reviewing" || p.state == "queued" {
                    Text(phaseText(p, paused: paused)).font(.system(size: 11.5)).foregroundStyle(K.text2)
                }
            }
        }
        .padding(.vertical, 4)
    }
}

// ---- Builds ----

struct BuildsScreen: View {
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    @State private var folded: Set<String> = ["done"]

    var body: some View {
        let bs = store.state?.build
        let tasks = bs?.tasks ?? []
        let sorted = { (f: (BuildTask) -> Bool) in tasks.filter(f).sorted { ($0.updatedAt ?? "") > ($1.updatedAt ?? "") } }
        let groups: [(String, String, LiveState, [BuildTask])] = [
            ("needs", "Needs you", .blocked, sorted { $0.needsYou }),
            ("working", "Working", .working, sorted { !$0.needsYou && $0.state == "active" }),
            ("queued", "Queued", .idle, sorted { !$0.needsYou && $0.state == "queued" }),
            ("open", "PRs open", .done, sorted { $0.state == "open" }),
            ("done", "Done this week", .idle, sorted { $0.finished }),
        ].filter { !$0.3.isEmpty }
        let live = tasks.filter { ["queued", "active", "open"].contains($0.state) }.count

        Group {
            if store.state != nil && groups.isEmpty {
                ContentUnavailableView {
                    Label("Nothing's building", systemImage: "hammer")
                } description: {
                    Text("Open a docket, write what it's for in its intent, and press Build it: a builder plans it, you approve the plan, a checker checks the work, and you approve the PR before it opens.")
                    Text("Or from a terminal: `wh build start \(Fleet.prefix)-12`, or a GitHub issue (`owner/name#45`).")
                }
            } else {
                VStack(spacing: 0) {
                    if let bs {
                        HStack(spacing: 8) {
                            Chip(text: bs.paused ? "Paused" : "On", color: bs.paused ? K.blocked : K.working)
                            if let doing = bs.doing { Text("\(doing)…").foregroundStyle(K.text2) }
                            let c = bs.config
                            if c.exists {
                                Text("builder \(c["builder"].str ?? "") → checker \(c["checker"].str ?? "")").foregroundStyle(K.muted)
                                Text("·").foregroundStyle(K.faint)
                                Text("plan \(c["gates"]["plan"].str ?? "ask"), open \(c["gates"]["open"].str ?? "ask")").foregroundStyle(K.muted)
                                Text("·").foregroundStyle(K.faint)
                                Text(plural(bs.repos.count, "repo")).foregroundStyle(K.muted).help(bs.repos.joined(separator: "\n"))
                            }
                            if let e = bs.configError { Text("Config: \(e)").foregroundStyle(K.error) }
                            Spacer()
                        }
                        .font(.system(size: 12))
                        .padding(.horizontal, 16).padding(.vertical, 8)
                        Divider()
                    }
                    SplitPane {
                        List(selection: Binding<String?>(get: { nav.selected(.builds) }, set: { nav.select($0, in: .builds) })) {
                            ForEach(groups, id: \.0) { key, label, live, items in
                                Section {
                                    if !folded.contains(key) { ForEach(items) { t in BuildRow(t: t).tag(t.docket) } }
                                } header: {
                                    FoldHeader(folded: folded.contains(key)) { if folded.contains(key) { folded.remove(key) } else { folded.insert(key) } } label: { HStack(spacing: 7) {
                                        LiveIcon(state: live, size: 13)
                                        Text(label).font(.system(size: 12, weight: .semibold)).foregroundStyle(K.text)
                                        Text("\(items.count)").font(.system(size: 11.5)).foregroundStyle(.tertiary)
                                    } }
                                }
                            }
                        }
                        .listStyle(.inset)
                        .scrollContentBackground(.hidden)
                    } detail: {
                        DocketDetail(id: nav.selected(.builds))
                    }
                }
            }
        }
        .navigationSubtitle(live > 0 ? "\(live) live" : "")
        .toolbar {
            if let bs {
                ToolbarItem {
                    Button { store.pauseBuilds(!bs.paused) } label: { Label(bs.paused ? "Resume" : "Pause", systemImage: bs.paused ? "play.fill" : "pause.fill") }
                        .help(bs.paused ? "Resume: queued Builds start" : "Pause: nothing new starts")
                }
            }
        }
    }
}

struct BuildRow: View {
    let t: BuildTask
    var body: some View {
        HStack(alignment: .top, spacing: 9) {
            LiveIcon(state: buildLive(t), size: 14).padding(.top, 1.5)
            VStack(alignment: .leading, spacing: 3) {
                HStack(alignment: .firstTextBaseline) {
                    Text(t.title).font(.system(size: 13, weight: .medium)).lineLimit(1)
                    Spacer(minLength: 4)
                    Text(ago(t.updatedAt)).font(.system(size: 11.5)).foregroundStyle(.tertiary)
                }
                HStack(spacing: 6) {
                    IdText(id: t.docket)
                    if t.key != t.docket { Text(t.key) }
                    Text("· \(buildPhase(t))")
                    Spacer(minLength: 0)
                    if let b = t.branch { Text(b).font(.system(size: 11, design: .monospaced)).lineLimit(1) }
                }
                .font(.system(size: 11.5))
                .foregroundStyle(.secondary)
                if let a = t.attention { Text(a.text).font(.system(size: 11.5)).foregroundStyle(K.blocked).lineLimit(2) }
            }
        }
        .padding(.vertical, 4)
    }
}

/// A memory conflict in the Inbox: the memory, with its rivals one click away.
private struct ConcernMemory: View {
    let start: String
    @State private var shown: String?

    var body: some View {
        let id = shown ?? start
        MemoryDetail(id: id, open: { shown = $0 }, changed: {}).id(id)
    }
}

/// Detail pane for a quarantined worker or fleet health attention item.
private struct FleetConcernDetail: View {
    let concern: Concern
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav

    var body: some View {
        let worker = concern.targetWorkerId.flatMap { store.runBook.worker($0) }
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                HStack(spacing: 10) {
                    Image(systemName: concern.symbol)
                        .font(.system(size: 16, weight: .semibold))
                        .foregroundStyle(K.error)
                        .frame(width: 32, height: 32)
                        .background(K.dangerTint, in: RoundedRectangle(cornerRadius: 8))
                    VStack(alignment: .leading, spacing: 2) {
                        HStack(spacing: 8) {
                            Text(concern.title.isEmpty ? concern.label : concern.title)
                                .font(.system(size: 15, weight: .semibold))
                                .foregroundStyle(K.text)
                            Chip(text: concern.check?.replacingOccurrences(of: "_", with: " ") ?? concern.label, color: K.error)
                        }
                        if let at = concern.at {
                            Text("Since \(stamp(at)) (\(agoLong(at)))")
                                .font(.system(size: 11.5))
                                .foregroundStyle(K.muted)
                        }
                    }
                    Spacer(minLength: 8)
                }

                Text(concern.text)
                    .font(.system(size: 13))
                    .foregroundStyle(K.text2)
                    .textSelection(.enabled)

                if let worker {
                    Panel {
                        HStack(spacing: 8) {
                            Text(worker.label).font(.system(size: 13, weight: .semibold)).foregroundStyle(K.text)
                            Chip(text: worker.state.rawValue, color: K.execution(worker.tone))
                            Spacer()
                            Text("\(worker.attempts.count) live").font(.system(size: 11.5)).foregroundStyle(K.muted)
                        }
                        Text("\(worker.kind.wordsText) · seen: \(worker.seenWords) · \(worker.slotsWords)")
                            .font(.system(size: 12))
                            .foregroundStyle(K.muted)
                        if !worker.attempts.isEmpty {
                            VStack(alignment: .leading, spacing: 4) {
                                ForEach(worker.attempts) { a in
                                    Button { nav.openRun(a.attempt.run) } label: {
                                        HStack(spacing: 6) {
                                            Text(a.alias).font(.system(size: 12, design: .monospaced)).foregroundStyle(K.link)
                                            Chip(text: a.phase.rawValue.replacingOccurrences(of: "_", with: " "), color: K.muted)
                                            Spacer()
                                        }
                                    }
                                    .buttonStyle(.plain)
                                }
                            }
                        }
                    }
                }

                if !concern.actions.isEmpty {
                    VStack(alignment: .leading, spacing: 6) {
                        Text("Suggested commands").sectionLabel()
                        ForEach(concern.actions, id: \.self) { cmd in
                            Text(cmd)
                                .font(.system(size: 12, design: .monospaced))
                                .foregroundStyle(K.text2)
                                .padding(.horizontal, 10)
                                .padding(.vertical, 6)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .background(K.recessed, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                                .textSelection(.enabled)
                        }
                    }
                }

                HStack(spacing: 8) {
                    if let workerId = concern.targetWorkerId {
                        Button("Open in Settings › Workers") { nav.openWorker(workerId) }
                            .buttonStyle(.borderedProminent)
                            .tint(K.accent)
                            .controlSize(.small)
                    } else if let runId = concern.targetRunId {
                        Button("Open run") { nav.openRun(runId) }
                            .buttonStyle(.borderedProminent)
                            .tint(K.accent)
                            .controlSize(.small)
                    } else {
                        Button("Open Settings › Workers") { nav.openWorker(nil) }
                            .buttonStyle(.borderedProminent)
                            .tint(K.accent)
                            .controlSize(.small)
                    }
                }
            }
            .padding(24)
            .frame(maxWidth: 720, alignment: .leading)
        }
    }
}
