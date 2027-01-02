import AppKit
import SwiftUI

// Settings' tabs for what Wheelhouse does on its own: standing orders and
// gates, agents, repos, and the guides and briefs agents are given.

// ---- small pieces ----

/// "Set here", with the way back to the Lua's value. Nothing when the value
/// comes from the Lua or the default.
struct SetHere: View {
    let part: String
    let path: [String]
    let key: String
    @Environment(SettingsModel.self) private var model

    var body: some View {
        if model.isSet(part, path) {
            let lock = model.lockReason(for: "\(part).\(path.joined(separator: "."))")
            HStack(spacing: 6) {
                Text("Set here").foregroundStyle(K.muted)
                Text("·").foregroundStyle(K.faint)
                Button(model.revertLabel(part)) {
                    Task { await model.change(key, SettingsPatch.make(part, path, nil)) }
                }
                .buttonStyle(.link)
                .disabled(model.isBusy(key) || lock != nil)
                .help(lock ?? "Take this out of settings.json: \(model.luaExists(part) ? "\(model.lua(part))'s value" : "the default") applies again")
            }
            .font(.system(size: 11.5))
        }
    }
}

/// Quiet neutral notice when a setting changed elsewhere while editing or on a 409 save.
struct ConflictBanner: View {
    let label: String
    let fullValue: String
    let busy: Bool
    let keepMine: () -> Void
    let useTheirs: () -> Void

    var body: some View {
        HStack(alignment: .center, spacing: 8) {
            Image(systemName: "arrow.triangle.2.circlepath")
                .font(.system(size: 11.5))
                .foregroundStyle(K.muted)
            Text(label)
                .font(.system(size: 11.5))
                .foregroundStyle(K.text)
                .lineLimit(1)
                .truncationMode(.tail)
                .help(fullValue)
            Spacer(minLength: 4)
            Button("Keep mine", action: keepMine)
                .controlSize(.small)
                .disabled(busy)
            Button("Use theirs", action: useTheirs)
                .controlSize(.small)
                .disabled(busy)
        }
        .padding(.horizontal, 10).padding(.vertical, 6)
        .background(K.recessed, in: RoundedRectangle(cornerRadius: 7))
        .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(K.line2))
    }
}

/// The hub's refusal or conflict notice, beside what caused it.
struct ErrorLine: View {
    let key: String
    @Environment(SettingsModel.self) private var model
    var body: some View {
        if let c = model.conflicts[key] {
            ConflictBanner(
                label: c.conflict.label,
                fullValue: c.conflict.fullValue,
                busy: model.isBusy(key),
                keepMine: { Task { await model.keepMine(key) } },
                useTheirs: { model.useTheirs(key) },
            )
        }
        if let e = model.errors[key] {
            Label(e, systemImage: "exclamationmark.triangle.fill")
                .font(.system(size: 11.5))
                .foregroundStyle(K.error)
                .fixedSize(horizontal: false, vertical: true)
                .textSelection(.enabled)
        }
    }
}

/// A control's label with the sentence in force under it.
struct Described: View {
    let title: String
    let text: String
    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title)
            Text(inlineMarkdown(text)).font(.system(size: 11.5)).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
        }
    }
}

/// Where these settings live, and what stays in the Lua.
struct WhereItLives: View {
    @Environment(SettingsModel.self) private var model
    var body: some View {
        Section {
            VStack(alignment: .leading, spacing: 6) {
                Text("Saved in \(model.view?["file"].str ?? "settings.json"), laid over \(model.lua("build")) and \(model.lua("review")). A value set here wins over theirs, and \(model.revertLabel("build")) takes it back out. Whatever a save replaces is kept in \(model.view?["history"].str ?? "the history").")
                Text("Custom Lua functions stay in review.lua or build.lua: edit them in Hub › Lua & Migration.")
                VStack(alignment: .leading, spacing: 2) {
                    ForEach(["build", "review"], id: \.self) { p in
                        if let path = model.view?[p]["lua"].text {
                            Text("\(model.lua(p)): \(shortPath(path))\(model.luaExists(p) ? "" : " (not there)")").font(.system(size: 11, design: .monospaced))
                        }
                    }
                }
                .padding(.top, 2)
            }
            .font(.system(size: 11.5))
            .foregroundStyle(.secondary)
            .textSelection(.enabled)
            .fixedSize(horizontal: false, vertical: true)
        }
    }
}

/// The configs' own errors, at the top of a tab: they stop what's below.
struct ConfigProblems: View {
    @Environment(SettingsModel.self) private var model
    @State private var historyFile: String?

    var body: some View {
        let brokenItems = model.brokenList
        let brokenFiles = Set(brokenItems.map(\.file))
        let extra: [(String, String)] = [
            model.view?["set_error"].text.map { ("settings.json", $0) },
            model.view?["build"]["error"].text.map { (model.lua("build"), $0) },
            model.view?["review"]["error"].text.map { (model.lua("review"), $0) },
        ].compactMap { $0 }.filter { !brokenFiles.contains($0.0) }

        if let e = model.loadError {
            Section { Label("Can't read the settings: \(e)", systemImage: "exclamationmark.triangle.fill").foregroundStyle(K.error) }
        }
        if !brokenItems.isEmpty {
            ForEach(brokenItems, id: \.file) { broken in
                Section {
                    HStack(alignment: .top, spacing: 10) {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .foregroundStyle(K.error)
                            .padding(.top, 2)
                        VStack(alignment: .leading, spacing: 3) {
                            Text(broken.heading)
                                .font(.system(size: 12.5, weight: .semibold))
                                .foregroundStyle(K.error)
                            if let detail = broken.detail {
                                Text(detail)
                                    .font(.system(size: 11.5, design: .monospaced))
                                    .foregroundStyle(K.muted)
                                    .fixedSize(horizontal: false, vertical: true)
                                    .textSelection(.enabled)
                            }
                        }
                        Spacer(minLength: 8)
                        Button("Open history") {
                            historyFile = broken.canHistory ? broken.file : "settings.json"
                        }
                        .controlSize(.small)
                    }
                    .padding(.vertical, 2)
                }
            }
            .sheet(isPresented: Binding(get: { historyFile != nil }, set: { if !$0 { historyFile = nil } })) {
                SettingsHistorySheet(file: historyFile ?? "settings.json")
            }
        }
        if !extra.isEmpty {
            Section {
                ForEach(extra, id: \.0) { file, e in
                    Label { Text("\(file) doesn't load: \(e)") } icon: { Image(systemName: "exclamationmark.triangle.fill") }
                        .foregroundStyle(K.error).font(.system(size: 12)).textSelection(.enabled)
                }
            }
        }
    }
}

/// Previous copies of settings.json (or a doc) from `.history/`, with preview and restore.
struct SettingsHistorySheet: View {
    let file: String
    @Environment(SettingsModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var entries: [JSON] = []
    @State private var selected: String?
    @State private var preview: String?
    @State private var loading = true
    @State private var restoring = false
    @State private var error: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text("\(file) history").font(.system(size: 14, weight: .semibold))
                    Text("Previous copies kept before each save. Pick one to inspect or restore.")
                        .font(.system(size: 11.5)).foregroundStyle(.secondary)
                }
                Spacer()
                Button("Close") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            .padding(18)
            Divider()
            if loading {
                ProgressView().controlSize(.small).frame(maxWidth: .infinity, maxHeight: .infinity)
            } else if entries.isEmpty {
                ContentUnavailableView("No history yet", systemImage: "clock.arrow.circlepath", description: Text("Backups appear here after the first save."))
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                HStack(spacing: 0) {
                    List(entries, id: \.["id"].str, selection: $selected) { e in
                        let id = e["id"].str ?? ""
                        VStack(alignment: .leading, spacing: 2) {
                            Text(e["at"].str ?? id).font(.system(size: 12, weight: .medium))
                            Text("\(e["bytes"].int ?? 0) B").font(.system(size: 11, design: .monospaced)).foregroundStyle(.secondary)
                        }
                        .tag(id)
                        .padding(.vertical, 2)
                    }
                    .listStyle(.sidebar)
                    .frame(width: 220)
                    Divider()
                    ScrollView {
                        Text(preview ?? "Loading…")
                            .font(.system(size: 11.5, design: .monospaced))
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .textSelection(.enabled)
                            .padding(14)
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
            if let error {
                Divider()
                Label(error, systemImage: "exclamationmark.triangle.fill")
                    .font(.system(size: 11.5)).foregroundStyle(K.error)
                    .padding(.horizontal, 18).padding(.vertical, 8)
            }
            Divider()
            let luaBackup = file == "review.lua" || file == "build.lua"
            HStack {
                if luaBackup {
                    Text("Reaches outside the wall: copy backups from ~/.config/wheelhouse/.history/ yourself.")
                        .font(.system(size: 11)).foregroundStyle(.secondary)
                }
                Spacer()
                Button(luaBackup ? "Close" : "Cancel") { dismiss() }
                if !luaBackup {
                    Button(restoring ? "Restoring…" : "Restore This Version") { restore() }
                        .buttonStyle(.borderedProminent).tint(K.accent)
                        .disabled(selected == nil || restoring)
                }
            }
            .padding(16)
        }
        .frame(width: 680, height: 460)
        .task { await loadList() }
        .onChange(of: selected) { _, next in
            guard let next else { preview = nil; return }
            Task { await loadPreview(next) }
        }
    }

    private func loadList() async {
        loading = true
        do {
            entries = try await model.history(file: file)
            selected = entries.first?["id"].str
            error = nil
        } catch {
            self.error = Store.words(error)
        }
        loading = false
    }

    private func loadPreview(_ id: String) async {
        preview = nil
        do {
            preview = try await model.historyText(id: id)
            error = nil
        } catch {
            self.error = Store.words(error)
        }
    }

    private func restore() {
        guard let id = selected, !restoring else { return }
        restoring = true
        let base = entries.first(where: { $0["id"].str == id })?["target_hash"].str
        Task {
            do {
                _ = try await model.restoreHistory(id: id, base: base)
                Store.shared.toast("Restored \(file)")
                dismiss()
            } catch {
                self.error = Store.words(error)
            }
            restoring = false
        }
    }
}

// ---- standing orders ----

struct OrdersSettings: View {
    @Environment(SettingsModel.self) private var model
    @Environment(Store.self) private var store

    var body: some View {
        let rv = store.state?.review
        let bs = store.state?.build
        Form {
            ConfigProblems()
            Section {
                // One cell, divided by hand: a grouped Form sets a row it
                // can't place (the last of a ForEach) out under the footer.
                VStack(alignment: .leading, spacing: 10) {
                    if model.orders.isEmpty {
                        Text(model.view == nil ? "Loading…" : "None: Review and Build aren't set up yet (review.lua, build.lua).").foregroundStyle(.secondary)
                    }
                    ForEach(Array(model.orders.enumerated()), id: \.offset) { i, o in
                        if i > 0 { Divider() }
                        OrderRow(o: o)
                    }
                }
            } header: {
                Text("Standing orders")
            } footer: {
                Text("What Wheelhouse does on its own. Each is worked out from the settings in these tabs, so it says what will happen.")
                    .font(.system(size: 11.5)).foregroundStyle(.secondary)
            }
            if model.review.exists {
                Section("Review") {
                    if rv?.enabled == false {
                        LabeledContent {
                            Button("Turn On Reviews") { Task { await model.toggle("review.enabled", "/api/review/settings", ["enabled": true]) } }
                                .disabled(rv?.rexReviewerRunning == true)
                        } label: {
                            Described(title: "Reviews are off", text: rv?.rexReviewerRunning == true ? "rex-reviewer's watcher is still running: stop it first." : "They start paused, until you resume them.")
                        }
                    } else {
                        Toggle(isOn: Binding(get: { !(rv?.paused ?? false) }, set: { on in
                            Task { await model.toggle("review.paused", "/api/review/settings", ["paused": !on]) }
                        })) {
                            Described(title: "Take on review requests", text: rv?.paused == true ? "Paused: no new rounds start." : "A round starts when a PR requests you.")
                        }
                        .disabled(model.isBusy("review.paused"))
                        ErrorLine(key: "review.paused")
                    }
                    // A rule is config: worth setting before Reviews are on, too.
                    PostingPicker(slug: nil)
                }
            }
            if model.build.exists {
                Section("Build") {
                    Toggle(isOn: Binding(get: { !(bs?.paused ?? false) }, set: { on in
                        Task { await model.toggle("build.paused", "/api/build/settings", ["paused": !on]) }
                    })) {
                        Described(title: "Start Builds", text: bs?.paused == true ? "Paused: queued Builds wait, and nothing new starts." : "Queued Builds start as there's room.")
                    }
                    .disabled(model.isBusy("build.paused"))
                    ErrorLine(key: "build.paused")
                }
                Section {
                    ForEach(Array(model.build["gates"].array.enumerated()), id: \.offset) { _, g in GateRow(g: g) }
                } header: {
                    Text("Gates")
                } footer: {
                    Text("At a gate set to Ask, a Build stops and asks you in the Inbox. Auto goes ahead, and the record says so.")
                        .font(.system(size: 11.5)).foregroundStyle(.secondary)
                }
            }
            let reviewExtra = model.unhandledEntries(
                section: "Review",
                handledKeys: SettingsLive.handledReviewKeys(reviewExists: model.review.exists)
            )
            .filter { !($0["key"].str ?? "").hasPrefix("review.repos.") }
            if !reviewExtra.isEmpty {
                Section("Review settings") {
                    ForEach(reviewExtra, id: \.["key"].str) { entry in
                        RegistryEntryRow(entry: entry)
                    }
                }
            }
            let buildExtra = model.unhandledEntries(
                section: "Build",
                handledKeys: SettingsLive.handledBuildKeys(buildExists: model.build.exists)
            )
            .filter { !($0["key"].str ?? "").hasPrefix("build.repos.") }
            if !buildExtra.isEmpty {
                Section("Build settings") {
                    ForEach(buildExtra, id: \.["key"].str) { entry in
                        RegistryEntryRow(entry: entry)
                    }
                }
            }
            WhereItLives()
        }
        .formStyle(.grouped)
        .frame(width: 660, height: 680)
        .task { await model.load() }
    }
}

struct OrderRow: View {
    let o: JSON
    var body: some View {
        let proto = o["protocol"].str ?? ""
        let state = !o["on"].bool ? "Off" : o["paused"].bool ? "Paused" : "On"
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: proto == "review" ? "arrow.triangle.pull" : proto == "build" ? "hammer" : "checkmark.shield")
                .foregroundStyle(K.muted).frame(width: 18).padding(.top, 1)
            Text(inlineMarkdown(o["text"].str ?? ""))
                .fixedSize(horizontal: false, vertical: true)
                .textSelection(.enabled)
            Spacer(minLength: 8)
            Chip(text: state, color: state == "On" ? K.working : state == "Paused" ? K.blocked : K.faint)
                .help(state == "Paused" ? "Paused: resume it below" : state == "Off" ? "Turned off" : "In force")
        }
        .padding(.vertical, 2)
    }
}

struct GateRow: View {
    let g: JSON
    @Environment(SettingsModel.self) private var model

    var body: some View {
        let key = g["key"].str ?? ""
        let value = g["value"].str ?? "ask"
        let lock = model.lockReason(for: "build.gates.\(key)")
        VStack(alignment: .leading, spacing: 4) {
            Picker(selection: Binding(get: { value }, set: { v in
                guard v != value else { return }
                Task { await model.change("gates.\(key)", SettingsPatch.make("build", ["gates", key], v)) }
            })) {
                Text("Ask").tag("ask")
                Text("Auto").tag("auto")
            } label: {
                Described(title: g["label"].str ?? key, text: value == "auto" ? g["auto"].str ?? "" : g["ask"].str ?? "")
            }
            .pickerStyle(.segmented)
            .fixedSize()
            .disabled(model.isBusy("gates.\(key)") || lock != nil)
            .help(lock ?? "")
            SetHere(part: "build", path: ["gates", key], key: "gates.\(key)")
            ErrorLine(key: "gates.\(key)")
        }
    }
}

// ---- runtime ----

/// Whether Rex is followed on this Mac and how many agents are running in it.
struct RuntimeSection: View {
    @Environment(SettingsModel.self) private var model

    var body: some View {
        let rt = model.view?["runtime"] ?? .null
        let all = orderRuntimes(rt["runtimes"].array.map(RuntimeLink.init))
        if !all.isEmpty {
            Section {
                ForEach(all, id: \.name) { r in
                    LabeledContent(r.title) {
                        Text(statusText(for: r))
                            .foregroundStyle(r.connected || !r.installed ? Color.secondary : K.blocked)
                    }
                }
            } header: {
                Text("Runtime")
            }
        }
    }

    private func statusText(for r: RuntimeLink) -> String {
        if r.connected { return "Following, \(r.agents) agent\(r.agents == 1 ? "" : "s")" }
        if !r.installed { return "Not installed" }
        let msg = r.error?.trimmingCharacters(in: .whitespacesAndNewlines)
        let base = (msg?.isEmpty == false ? msg! : "Connecting")
        return r.agents > 0 ? "\(base) · \(r.agents) agent\(r.agents == 1 ? "" : "s")" : base
    }
}

// ---- agents ----

struct AgentsSettings: View {
    @Environment(SettingsModel.self) private var model

    var body: some View {
        let b = model.build
        let r = model.review
        Form {
            ConfigProblems()
            RuntimeSection()
            if b.exists {
                Section {
                    agent("Builder", "builder", "Writes the plan, then builds it.")
                    agent("Checker", "checker", "Judges the branch against the intent and the plan.")
                    prereview(b)
                    if !b["prereview"].strings.isEmpty {
                        stepper("Pre-review rounds", "prereview_loops", value: b["prereview_loops"].int ?? 1, range: 1 ... 5, path: ["prereview", "loops"],
                                text: "How many times the blind reviewers look again after fixes.")
                    }
                    stepper("Fix rounds", "fix_loops", value: b["fix_loops"].int ?? 2, range: 0 ... 6, path: ["fix_loops"],
                            text: "How often the checker, or a failing check, can send the work back before it asks you.")
                    stepper("Builds at once", "max_tasks", value: b["max_tasks"].int ?? 2, range: 1 ... 8, path: ["max_tasks"],
                            text: "More wait in the queue.")
                } header: {
                    Text("Build")
                }
                Section("Pull requests") {
                    let draftLock = model.lockReason(for: "build.pr.draft")
                    VStack(alignment: .leading, spacing: 4) {
                        Toggle(isOn: Binding(get: { b["pr"]["draft"].bool }, set: { v in
                            Task { await model.change("pr.draft", SettingsPatch.make("build", ["pr", "draft"], v)) }
                        })) {
                            Described(title: "Open PRs as drafts", text: b["pr"]["draft"].bool ? "You mark each ready for review on GitHub." : "Each opens ready for review.")
                        }
                        .disabled(model.isBusy("pr.draft") || draftLock != nil)
                        .help(draftLock ?? "")
                        SetHere(part: "build", path: ["pr", "draft"], key: "pr.draft")
                        ErrorLine(key: "pr.draft")
                    }
                    let updateLock = model.lockReason(for: "build.update")
                    VStack(alignment: .leading, spacing: 4) {
                        Picker(selection: Binding(get: { b["update"].str ?? "merge" }, set: { v in
                            Task { await model.change("update", SettingsPatch.make("build", ["update"], v)) }
                        })) {
                            Text("Merge").tag("merge")
                            Text("Rebase").tag("rebase")
                        } label: {
                            Described(title: "Bring in the base", text: b["update"].str == "rebase" ? "Rebase the branch onto it, and force-push with lease." : "Merge it into the branch: no force-push.")
                        }
                        .pickerStyle(.segmented).fixedSize()
                        .disabled(model.isBusy("update") || updateLock != nil)
                        .help(updateLock ?? "")
                        SetHere(part: "build", path: ["update"], key: "update")
                        ErrorLine(key: "update")
                    }
                }
            }
            if r.exists {
                Section {
                    if let reviewersEntry = model.schemaEntry("review.reviewers") {
                        RegistryEntryRow(entry: reviewersEntry)
                    } else {
                        LabeledContent {
                            Text(r["reviewers"].array.map { "\($0["name"].str ?? "") (\(appName($0["agent"].str)))" }.joined(separator: ", "))
                                .multilineTextAlignment(.trailing)
                        } label: {
                            Described(title: "Reviewers", text: "Each reviews blind, in its own pane.")
                        }
                    }
                    agent("Checker", "checker", "Merges the reviewers' drafts into one review, and rates the merge risk.", part: "review")
                    stepper("Reviews at once", "max_rounds", value: r["max_rounds"].int ?? 3, range: 1 ... 8, path: ["max_rounds"], text: "More wait in the queue.", part: "review")
                } header: {
                    Text("Review")
                }
            }
            let handledAgents = SettingsLive.handledAgentKeys(buildExists: b.exists, reviewExists: r.exists)
            let agentEntries = model.unhandledEntries(section: "Agents", handledKeys: handledAgents)
            let executionEntries = agentEntries.filter { ($0["key"].str ?? "").hasPrefix("execution.") }
            let nonExecEntries = agentEntries.filter { !($0["key"].str ?? "").hasPrefix("execution.") }
            let effortEntries = nonExecEntries.filter { $0["type"]["kind"].str == "effort_rule" }
            let cmdEntries = nonExecEntries.filter { $0["type"]["kind"].str == "agent_cfg" }
            let otherAgentEntries = nonExecEntries.filter {
                let k = $0["type"]["kind"].str ?? ""
                return k != "effort_rule" && k != "agent_cfg"
            }
            if !executionEntries.isEmpty {
                Section {
                    ForEach(executionEntries, id: \.["key"].str) { entry in
                        RegistryEntryRow(entry: entry)
                    }
                } header: {
                    Text("Execution & placement")
                } footer: {
                    Text("Fleet v2 worker slots, account limits, queue aging, admission controls, and publisher behavior.")
                        .font(.system(size: 11.5)).foregroundStyle(.secondary)
                }
            }
            if !effortEntries.isEmpty {
                Section("Effort") {
                    ForEach(effortEntries, id: \.["key"].str) { entry in
                        RegistryEntryRow(entry: entry)
                    }
                }
            }
            if !cmdEntries.isEmpty {
                Section("Agent commands") {
                    ForEach(cmdEntries, id: \.["key"].str) { entry in
                        RegistryEntryRow(entry: entry)
                    }
                }
            }
            if !otherAgentEntries.isEmpty {
                Section("More agent settings") {
                    ForEach(otherAgentEntries, id: \.["key"].str) { entry in
                        RegistryEntryRow(entry: entry)
                    }
                }
            }
            let costEntries = model.unhandledEntries(section: "Costs", handledKeys: [])
            if !costEntries.isEmpty {
                Section("Costs") {
                    ForEach(costEntries, id: \.["key"].str) { entry in
                        RegistryEntryRow(entry: entry)
                    }
                }
            }
            WhereItLives()
        }
        .formStyle(.grouped)
        .frame(width: 660, height: 680)
        .task { await model.load() }
    }

    private func agent(_ title: String, _ field: String, _ text: String, part: String = "build") -> some View {
        let cfg = part == "build" ? model.build : model.review
        let key = "\(part).\(field)"
        let lock = model.lockReason(for: key)
        return VStack(alignment: .leading, spacing: 4) {
            Picker(selection: Binding(get: { cfg[field].str ?? cfg[field]["agent"].str ?? "claude" }, set: { v in
                // As {agent}: whatever else the Lua gives it (effort, args) stays.
                Task { await model.change(key, SettingsPatch.make(part, [field], ["agent": v])) }
            })) {
                ForEach(reviewAgents, id: \.self) { Text(appName($0)).tag($0) }
            } label: {
                Described(title: title, text: text)
            }
            .fixedSize()
            .disabled(model.isBusy(key) || lock != nil)
            .help(lock ?? "")
            SetHere(part: part, path: [field], key: key)
            ErrorLine(key: key)
        }
    }

    private func prereview(_ b: JSON) -> some View {
        let now = b["prereview"].strings
        let all = reviewAgents
        let lock = model.lockReason(for: "build.prereview.reviewers")
        return VStack(alignment: .leading, spacing: 4) {
            LabeledContent {
                HStack(spacing: 6) {
                    ForEach(all, id: \.self) { a in
                        let on = now.contains(a)
                        Toggle(appName(a), isOn: Binding(get: { on }, set: { active in
                            let next = all.filter { $0 == a ? active : now.contains($0) }
                            Task { await model.change("prereview", SettingsPatch.make("build", ["prereview", "reviewers"], next)) }
                        }))
                        .toggleStyle(.button)
                        .disabled(model.isBusy("prereview") || lock != nil)
                        .help(lock ?? "")
                    }
                }
            } label: {
                Described(title: "Pre-review", text: "Blind reviewers read the branch before the PR opens, and the builder fixes what they find.")
            }
            SetHere(part: "build", path: ["prereview"], key: "prereview")
            ErrorLine(key: "prereview")
        }
    }

    private func stepper(_ title: String, _ key: String, value: Int, range: ClosedRange<Int>, path: [String], text: String, part: String = "build") -> some View {
        let k = "\(part).\(key)"
        let lock = model.lockReason(for: "\(part).\(path.joined(separator: "."))")
        return VStack(alignment: .leading, spacing: 4) {
            LabeledContent {
                Stepper(value: Binding(get: { value }, set: { v in
                    Task { await model.change(k, SettingsPatch.make(part, path, v)) }
                }), in: range) {
                    Text("\(value)").monospacedDigit()
                }
                .fixedSize()
                .disabled(model.isBusy(k) || lock != nil)
                .help(lock ?? "")
            } label: {
                Described(title: title, text: text)
            }
            SetHere(part: part, path: path, key: k)
            ErrorLine(key: k)
        }
    }
}

// ---- repos ----

struct ReposSettings: View {
    @Environment(SettingsModel.self) private var model
    @AppStorage("settingsRepo") private var selected = ""
    @State private var addingRepo = false

    var body: some View {
        let slugs = Array(Set(Array((model.build["repos"].object ?? [:]).keys) + Array((model.review["repos"].object ?? [:]).keys))).sorted()
        let current = slugs.contains(selected) ? selected : slugs.first
        HStack(spacing: 0) {
            VStack(spacing: 0) {
                List(selection: Binding<String?>(get: { current }, set: { if let v = $0 { selected = v } })) {
                    Section("Repos") {
                        ForEach(slugs, id: \.self) { s in
                            Label(s, systemImage: "folder").tag(s)
                        }
                    }
                }
                .listStyle(.sidebar)
                Divider()
                HStack(spacing: 6) {
                    Button { addingRepo = true } label: { Label("Add Repo…", systemImage: "plus") }
                        .buttonStyle(.borderless)
                        .help("Add a GitHub repo and its local checkout")
                    Spacer()
                }
                .font(.system(size: 12))
                .padding(.horizontal, 12).padding(.vertical, 8)
            }
            .frame(width: 220)
            Divider()
            Group {
                if let current {
                    RepoForm(slug: current, onRemoved: {
                        selected = slugs.first { $0 != current } ?? ""
                    }).id(current)
                } else if model.view != nil {
                    ContentUnavailableView {
                        Label("No repos yet", systemImage: "folder")
                    } description: {
                        Text("Add a repo with its local git checkout to set its notes, checks, effort, and review guide.")
                    } actions: {
                        Button("Add Repo…") { addingRepo = true }
                            .buttonStyle(.borderedProminent).tint(K.accent)
                    }
                } else {
                    ProgressView().controlSize(.small).frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
        .frame(width: 880, height: 680)
        .task { await model.load() }
        .sheet(isPresented: $addingRepo) { AddRepoSheet { slug in selected = slug } }
    }
}

struct CheckSpec: Hashable, Identifiable {
    var id: String { name }
    var name: String
    var run: String
    var required: Bool
    var timeout: Int
}

struct RepoForm: View {
    let slug: String
    var onRemoved: (() -> Void)? = nil
    @Environment(SettingsModel.self) private var model
    @Environment(Store.self) private var store
    @State private var notes = ""
    @State private var base = ""
    @State private var notesBase: [String: Any]?
    @State private var baseBase: [String: Any]?
    @State private var notesConflict: SettingsLive.FieldConflict?
    @State private var baseConflict: SettingsLive.FieldConflict?
    @State private var loaded = false
    @State private var editing: CheckSpec?
    @State private var adding = false
    @State private var selectedCheck: String?
    @State private var confirmRemove = false
    @State private var placementTargets: [PlacementTarget] = []
    @FocusState private var baseFocused: Bool

    private var b: JSON { model.build["repos"][slug] }
    private var r: JSON { model.review["repos"][slug] }
    private var inBuild: Bool { b.exists }
    private var inReview: Bool { r.exists }
    private var savedNotes: String { b["notes"].str ?? r["notes"].str ?? "" }
    private var notesKeys: [String] {
        [
            (inBuild || model.luaExists("build")) ? "build.repos.\(slug).notes" : nil,
            (inReview && model.luaExists("review")) ? "review.repos.\(slug).notes" : nil,
        ].compactMap { $0 }
    }
    private var baseKey: String { "build.repos.\(slug).base" }
    private var checks: [CheckSpec] {
        b["checks"].array.map { CheckSpec(name: $0["name"].str ?? "", run: $0["run"].str ?? "", required: $0["required"].exists ? $0["required"].bool : true, timeout: $0["timeout"].int ?? 1200) }
    }

    var body: some View {
        ScrollViewReader { proxy in
            form.onReceive(NotificationCenter.default.publisher(for: .snapshotScroll)) { n in
                if let to = n.object as? String { proxy.scrollTo(to, anchor: .top) }
            }
        }
    }

    private var form: some View {
        Form {
            ConfigProblems()
            Section {
                if let entry = model.schemaEntry("build.repos.\(slug).checkout") ?? model.schemaEntry("review.repos.\(slug).checkout") {
                    RegistryEntryRow(entry: entry, titleOverride: "Checkout")
                } else {
                    LabeledContent("Checkout") {
                        Text(b["checkout"].str ?? r["checkout"].str ?? "").font(.system(size: 12, design: .monospaced)).textSelection(.enabled)
                    }
                }
                let removeLock = (inBuild ? model.lockReason(for: "build.repos.\(slug).checkout") : nil)
                    ?? (inReview ? model.lockReason(for: "review.repos.\(slug).checkout") : nil)
                HStack {
                    Text(protocolsSummary).font(.system(size: 11.5)).foregroundStyle(.secondary)
                    Spacer()
                    Button("Remove Repo…", role: .destructive) { confirmRemove = true }
                        .controlSize(.small)
                        .disabled(model.isBusy("repo.remove.\(slug)") || removeLock != nil)
                        .help(removeLock ?? "Remove \(slug) from Settings (or hide it if defined in Lua)")
                }
                ErrorLine(key: "repo.remove.\(slug)")
            } header: {
                Text(slug)
            } footer: {
                Text("Where Builds make their worktrees and reviewers read the code.").font(.system(size: 11.5)).foregroundStyle(.secondary)
            }
            .confirmationDialog("Remove \(slug)?", isPresented: $confirmRemove) {
                Button("Remove Repo", role: .destructive) { removeRepo() }
            } message: {
                Text("Removes \(slug) from settings.json (or hides it with false if it's still listed in review.lua or build.lua).")
            }
            Section {
                let notesLock = (inBuild ? model.lockReason(for: "build.repos.\(slug).notes") : nil)
                    ?? (inReview ? model.lockReason(for: "review.repos.\(slug).notes") : nil)
                let notesRevert = (inBuild && model.luaExists("build")) ? "Use \(model.lua("build"))'s"
                    : model.luaExists("review") ? "Use \(model.lua("review"))'s"
                    : "Use the default"
                VStack(alignment: .leading, spacing: 8) {
                    Editor(text: $notes, placeholder: "Rules agents follow in this repo. For example: Run `just check` before you commit. Don't touch the generated client.", minHeight: 76, maxHeight: 200, onSubmit: { saveNotes() })
                        .padding(7)
                        .background(notesLock != nil ? K.recessed : K.main, in: RoundedRectangle(cornerRadius: 7))
                        .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(K.line2))
                        .disabled(notesLock != nil)
                        .opacity(notesLock != nil ? 0.65 : 1)
                        .help(notesLock ?? "")
                    HStack(spacing: 8) {
                        if model.isSet("build", ["repos", slug, "notes"]) || model.isSet("review", ["repos", slug, "notes"]) {
                            HStack(spacing: 6) {
                                Text("Set here").foregroundStyle(K.muted)
                                Text("·").foregroundStyle(K.faint)
                                Button(notesRevert) { revertNotes() }
                                    .buttonStyle(.link)
                                    .disabled(model.isBusy("notes") || notesLock != nil)
                                    .help(notesLock ?? "")
                            }
                            .font(.system(size: 11.5))
                        }
                        Spacer()
                        let notesDirty = notes.trimmingCharacters(in: .whitespacesAndNewlines) != savedNotes.trimmingCharacters(in: .whitespacesAndNewlines)
                        let activeNotesConflict = notesConflict ?? model.conflicts["notes"]?.conflict
                        if notes != savedNotes {
                            Button("Revert") {
                                notes = savedNotes
                                notesBase = nil
                                notesConflict = nil
                                model.useTheirs("notes")
                            }.controlSize(.small)
                        }
                        Button("Save Notes") { saveNotes() }
                            .controlSize(.small)
                            .keyboardShortcut("s", modifiers: .command)
                            .disabled(!notesDirty || model.isBusy("notes") || notesLock != nil || activeNotesConflict != nil)
                            .help(notesLock ?? "")
                    }
                    if let nc = notesConflict {
                        ConflictBanner(
                            label: nc.label,
                            fullValue: nc.fullValue,
                            busy: model.isBusy("notes"),
                            keepMine: {
                                var exp: [String: Any] = [:]
                                for k in notesKeys { exp[k] = k == nc.key ? nc.now.any : savedNotes }
                                saveNotes(keepOverride: exp)
                            },
                            useTheirs: {
                                notes = savedNotes
                                notesBase = nil
                                notesConflict = nil
                                model.useTheirs("notes")
                            },
                        )
                    } else {
                        ErrorLine(key: "notes")
                    }
                }
            } header: {
                Text("Notes for agents")
            } footer: {
                Text("This repo's rules. Builders, checkers and reviewers here read them before they start.").font(.system(size: 11.5)).foregroundStyle(.secondary)
            }
            if inBuild {
                Section("Pull requests") {
                    let baseLock = model.lockReason(for: "build.repos.\(slug).base")
                    VStack(alignment: .leading, spacing: 4) {
                        LabeledContent {
                            TextField("Base branch", text: $base, prompt: Text("the default branch"))
                                .labelsHidden()
                                .textFieldStyle(.roundedBorder)
                                .font(.system(size: 12.5, design: .monospaced))
                                .frame(width: 200)
                                .disabled(baseLock != nil)
                                .help(baseLock ?? "")
                                .focused($baseFocused)
                                .onSubmit { saveBase() }
                                .onChange(of: baseFocused) { _, f in if !f, baseConflict == nil, model.conflicts["base"] == nil { saveBase() } }
                        } label: {
                            Described(title: "Base branch", text: "Builds branch from it, and their PRs go into it.")
                        }
                        SetHere(part: "build", path: ["repos", slug, "base"], key: "base")
                        if let bc = baseConflict {
                            ConflictBanner(
                                label: bc.label,
                                fullValue: bc.fullValue,
                                busy: model.isBusy("base"),
                                keepMine: {
                                    let fallback: Any = b["base"].str ?? NSNull()
                                    let val: Any = bc.key == baseKey ? bc.now.any : (SettingsLive.schemaValue(in: model.schema, key: baseKey)?.any ?? fallback)
                                    saveBase(keepOverride: [baseKey: val])
                                },
                                useTheirs: {
                                    base = b["base"].str ?? ""
                                    baseBase = nil
                                    baseConflict = nil
                                    model.useTheirs("base")
                                },
                            )
                        } else {
                            ErrorLine(key: "base")
                        }
                    }
                    let planLock = model.lockReason(for: "build.repos.\(slug).plan")
                    VStack(alignment: .leading, spacing: 4) {
                        let plan = b["plan"].str ?? "full"
                        Picker(selection: Binding(get: { plan }, set: { v in
                            Task { await model.change("plan", SettingsPatch.make("build", ["repos", slug, "plan"], v == "off" ? false : v)) }
                        })) {
                            Text("Full").tag("full")
                            Text("Summary").tag("summary")
                            Text("Off").tag("off")
                        } label: {
                            Described(title: "The plan on the PR", text: [
                                "full": "Its intent, acceptance, out of scope and notes go on the PR as they are.",
                                "summary": "In the builder's own words, without quoting the issue: for a public repo with a private tracker.",
                                "off": "No plan on the PR. The builder still writes one, for you and the checker.",
                            ][plan] ?? "")
                        }
                        .pickerStyle(.segmented).fixedSize()
                        .disabled(model.isBusy("plan") || planLock != nil)
                        .help(planLock ?? "")
                        SetHere(part: "build", path: ["repos", slug, "plan"], key: "plan")
                        ErrorLine(key: "plan")
                    }
                }
                Section {
                    ChecksTable(slug: slug, checks: checks, selected: $selectedCheck, edit: { editing = $0 }, add: { adding = true })
                } header: {
                    Text("Witnessed checks")
                } footer: {
                    Text("Wheelhouse runs these itself, at a Build's commit, before its PR opens or a round pushes, and when you press Run Checks on a docket in this repo. A required one that fails holds the PR; an optional one only informs.")
                        .font(.system(size: 11.5)).foregroundStyle(.secondary)
                }
                RepoPlacementSection(slug: slug, part: "build", targets: placementTargets)
            }
            if inReview {
                ReviewGuidePicker(slug: slug).id("posting")
                RepoPlacementSection(slug: slug, part: "review", targets: placementTargets)
            }
            let repoExtra = extraRepoEntries
            if !repoExtra.isEmpty {
                Section("More repo settings") {
                    ForEach(repoExtra, id: \.["key"].str) { entry in
                        RegistryEntryRow(entry: entry)
                    }
                }
            }
            WhereItLives()
        }
        .formStyle(.grouped)
        .onAppear {
            guard !loaded else { return }
            notes = savedNotes
            base = b["base"].str ?? ""
            notesBase = nil
            baseBase = nil
            loaded = true
        }
        .task(id: "\(slug):\(store.runBook.version)") {
            if let res = await store.runBook.fetchPlacementTargets(docket: nil) {
                placementTargets = res.targets
            }
        }
        .onChange(of: notes) { old, new in
            if loaded, notesBase == nil,
               old.trimmingCharacters(in: .whitespacesAndNewlines) == savedNotes.trimmingCharacters(in: .whitespacesAndNewlines),
               new.trimmingCharacters(in: .whitespacesAndNewlines) != savedNotes.trimmingCharacters(in: .whitespacesAndNewlines)
            {
                notesBase = SettingsLive.captureExpect(schema: model.schema, keys: notesKeys, fallback: savedNotes)
            }
        }
        .onChange(of: base) { old, new in
            let savedBase = b["base"].str ?? ""
            if loaded, baseBase == nil,
               old.trimmingCharacters(in: .whitespacesAndNewlines) == savedBase.trimmingCharacters(in: .whitespacesAndNewlines),
               new.trimmingCharacters(in: .whitespacesAndNewlines) != savedBase.trimmingCharacters(in: .whitespacesAndNewlines)
            {
                baseBase = SettingsLive.captureExpect(schema: model.schema, keys: [baseKey], fallback: savedBase.isEmpty ? NSNull() : savedBase)
            }
        }
        .onChange(of: savedNotes) { old, new in
            let update = SettingsLive.reconcileTextDraft(keys: notesKeys, draft: notes, oldServer: old, newServer: new)
            if let next = update.updateDraftTo {
                notes = next
                notesBase = nil
                notesConflict = nil
            } else {
                notesConflict = update.conflict
                if update.conflict == nil { notesBase = nil }
            }
        }
        .onChange(of: b["base"].str) { old, new in
            let update = SettingsLive.reconcileTextDraft(
                keys: [baseKey],
                draft: base,
                oldServer: old ?? "",
                newServer: new ?? "",
                focused: baseFocused,
            )
            if let next = update.updateDraftTo {
                base = next
                baseBase = nil
                baseConflict = nil
            } else {
                baseConflict = update.conflict
                if update.conflict == nil { baseBase = nil }
            }
        }
        .sheet(item: $editing) { c in CheckEditor(slug: slug, existing: c, taken: checks.map(\.name)) }
        .sheet(isPresented: $adding) { CheckEditor(slug: slug, existing: nil, taken: checks.map(\.name)) }
        .onReceive(NotificationCenter.default.publisher(for: .snapshotCheck)) { n in
            editing = checks.first { $0.name == n.object as? String }
        }
        .onReceive(NotificationCenter.default.publisher(for: .snapshotRepoDraft)) { n in
            if let s = n.object as? String {
                if notesBase == nil {
                    notesBase = SettingsLive.captureExpect(schema: model.schema, keys: notesKeys, fallback: savedNotes)
                }
                notes = s
            } else {
                notes = savedNotes
                notesBase = nil
                notesConflict = nil
                base = b["base"].str ?? ""
                baseBase = nil
                baseConflict = nil
            }
        }
    }

    private func saveNotes(keepOverride: [String: Any]? = nil) {
        let activeConflict = notesConflict ?? model.conflicts["notes"]?.conflict
        guard SettingsLive.canSaveDraft(conflict: activeConflict, hasExplicitKeepOverride: keepOverride != nil) else { return }
        let t = notes.trimmingCharacters(in: .whitespacesAndNewlines)
        guard t != savedNotes.trimmingCharacters(in: .whitespacesAndNewlines) else { return }
        var patch: [String: Any] = [:]
        // Both protocols' agents read the repo's notes.
        if inBuild || model.luaExists("build") { patch = SettingsPatch.make("build", ["repos", slug, "notes"], t) }
        if inReview, model.luaExists("review") { patch = SettingsPatch.merge(patch, SettingsPatch.make("review", ["repos", slug, "notes"], t)) }
        let expect = keepOverride ?? notesBase
        // Normalize local draft before awaiting so `savedNotes` updating mid-call
        // never triggers a false "Changed elsewhere" notice on trimmed whitespace.
        notes = t
        Task {
            if await model.change("notes", patch, expectOverride: expect) {
                notes = t
                notesBase = nil
                notesConflict = nil
            }
        }
    }

    private func revertNotes() {
        var patch: [String: Any] = [:]
        for part in ["build", "review"] where model.isSet(part, ["repos", slug, "notes"]) {
            patch = SettingsPatch.merge(patch, SettingsPatch.make(part, ["repos", slug, "notes"], nil))
        }
        notesBase = nil
        notesConflict = nil
        Task { await model.change("notes", patch) }
    }

    private func saveBase(keepOverride: [String: Any]? = nil) {
        let activeConflict = baseConflict ?? model.conflicts["base"]?.conflict
        guard SettingsLive.canSaveDraft(conflict: activeConflict, hasExplicitKeepOverride: keepOverride != nil) else { return }
        let t = base.trimmingCharacters(in: .whitespacesAndNewlines)
        guard t != (b["base"].str ?? "").trimmingCharacters(in: .whitespacesAndNewlines) else { return }
        let expect = keepOverride ?? baseBase
        base = t
        Task {
            if await model.change("base", SettingsPatch.make("build", ["repos", slug, "base"], t.isEmpty ? nil : t), expectOverride: expect) {
                base = t
                baseBase = nil
                baseConflict = nil
            }
        }
    }

    private var protocolsSummary: String {
        switch (inBuild, inReview) {
        case (true, true): "Enabled for Build and Review"
        case (true, false): "Enabled for Build"
        case (false, true): "Enabled for Review"
        case (false, false): ""
        }
    }

    private var extraRepoEntries: [JSON] {
        let handled: Set<String> = [
            "build.repos.\(slug).checkout",
            "build.repos.\(slug).notes",
            "build.repos.\(slug).base",
            "build.repos.\(slug).plan",
            "build.repos.\(slug).checks",
            "build.repos.\(slug).placement",
            "build.repos.\(slug).prereview_placement",
            "build.repos.\(slug).builder_placement",
            "build.repos.\(slug).checker_placement",
            "build.repos.\(slug).auto_pools",
            "build.repos.\(slug).requires",
            "review.repos.\(slug).checkout",
            "review.repos.\(slug).notes",
            "review.repos.\(slug).post",
            "review.repos.\(slug).guides.review",
            "review.repos.\(slug).placement",
            "review.repos.\(slug).reviewer_placement",
            "review.repos.\(slug).checker_placement",
            "review.repos.\(slug).auto_pools",
            "review.repos.\(slug).requires",
        ]
        guard let items = model.schema?["settings"].array else { return [] }
        let bPrefix = "build.repos.\(slug)."
        let rPrefix = "review.repos.\(slug)."
        return items.filter { entry in
            guard entry["access"].str != "hidden", let k = entry["key"].str, !k.contains("*") else { return false }
            guard k.hasPrefix(bPrefix) || k.hasPrefix(rPrefix) else { return false }
            return !handled.contains(k)
        }
    }

    private func removeRepo() {
        let key = "repo.remove.\(slug)"
        Task {
            var firstPatch: [String: Any] = [:]
            if inBuild {
                let inSettings = model.isSet("build", ["repos", slug])
                firstPatch = SettingsPatch.merge(firstPatch, SettingsPatch.make("build", ["repos", slug], inSettings ? nil : false))
            }
            if inReview {
                let inSettings = model.isSet("review", ["repos", slug])
                firstPatch = SettingsPatch.merge(firstPatch, SettingsPatch.make("review", ["repos", slug], inSettings ? nil : false))
            }
            guard !firstPatch.isEmpty else { return }
            let ok = await model.change(key, firstPatch)
            guard ok else { return }
            // If the repo still comes from review.lua or build.lua, hide it with `false`.
            var hidePatch: [String: Any] = [:]
            if model.build["repos"][slug].exists {
                hidePatch = SettingsPatch.merge(hidePatch, SettingsPatch.make("build", ["repos", slug], false))
            }
            if model.review["repos"][slug].exists {
                hidePatch = SettingsPatch.merge(hidePatch, SettingsPatch.make("review", ["repos", slug], false))
            }
            if !hidePatch.isEmpty {
                let hidden = await model.change(key, hidePatch)
                if hidden { onRemoved?() }
            } else {
                onRemoved?()
            }
        }
    }
}

/// A repo's checks: name, command, required, timeout; add, edit, remove, and dry-run test.
struct ChecksTable: View {
    let slug: String
    let checks: [CheckSpec]
    @Binding var selected: String?
    let edit: (CheckSpec) -> Void
    let add: () -> Void
    @Environment(SettingsModel.self) private var model
    @State private var viewingOutput: RepoCheckTestItem?

    private func setHere(_ name: String) -> Bool { model.isSet("build", ["repos", slug, "checks", name]) }

    var body: some View {
        let key = "checks"
        let sel = checks.first { $0.name == selected }
        let lock = model.lockReason(for: "build.repos.\(slug).checks")
        let running = model.testingChecks[slug]
        let results = model.checkTestResults[slug] ?? [:]
        VStack(alignment: .leading, spacing: 8) {
            VStack(spacing: 0) {
                HStack(spacing: 10) {
                    Text("Name").frame(width: 96, alignment: .leading)
                    Text("Command").frame(maxWidth: .infinity, alignment: .leading)
                    Text("Status").frame(width: 112, alignment: .leading)
                    Text("Required").frame(width: 60, alignment: .leading)
                    Text("Timeout").frame(width: 52, alignment: .trailing)
                }
                .font(.system(size: 11, weight: .medium)).foregroundStyle(.secondary)
                .padding(.horizontal, 10).padding(.vertical, 6)
                Divider()
                if checks.isEmpty {
                    Text("No checks yet. Add the commands that show this repo's work is sound: its tests, its linter.")
                        .font(.system(size: 12)).foregroundStyle(.secondary)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(10)
                }
                ForEach(checks) { c in
                    let isTesting = running == c.name || running == "__all__"
                    let res = results[c.name]
                    HStack(spacing: 10) {
                        Text(c.name).font(.system(size: 12, weight: .medium, design: .monospaced)).lineLimit(1).frame(width: 96, alignment: .leading)
                        HStack(spacing: 6) {
                            Text(c.run).font(.system(size: 12, design: .monospaced)).lineLimit(1).truncationMode(.middle).help(c.run)
                            if setHere(c.name) { Text("set here").font(.system(size: 10.5)).foregroundStyle(K.muted) }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        HStack(spacing: 5) {
                            if isTesting {
                                ProgressView().controlSize(.mini)
                                Text("Testing…").font(.system(size: 11.5)).foregroundStyle(K.muted)
                            } else if let res {
                                let tint = res.ok ? K.working : res.timedOut ? K.blocked : res.required ? K.error : K.muted
                                Image(systemName: res.ok ? "checkmark.circle.fill" : res.timedOut ? "clock.badge.exclamationmark" : "xmark.circle.fill")
                                    .font(.system(size: 11.5)).foregroundStyle(tint)
                                Button("\(res.ok ? "Passed" : res.timedOut ? "Timed out" : "Failed") · \(duration(ms: res.ms))") {
                                    viewingOutput = res
                                }
                                .buttonStyle(.link)
                                .font(.system(size: 11.5))
                                .foregroundStyle(res.ok ? K.text2 : tint)
                                .lineLimit(1)
                                .help("View output (\(res.outcome)\(res.shortHead.isEmpty ? "" : " at \(res.shortHead)"))")
                            } else {
                                Text("—").font(.system(size: 11.5)).foregroundStyle(K.faint)
                            }
                        }
                        .frame(width: 112, alignment: .leading)
                        Text(c.required ? "Required" : "Optional").font(.system(size: 12)).foregroundStyle(c.required ? K.text : K.muted).frame(width: 60, alignment: .leading)
                        Text(c.timeout % 60 == 0 ? "\(c.timeout / 60) min" : "\(c.timeout) s").font(.system(size: 12)).monospacedDigit().foregroundStyle(K.text2).frame(width: 52, alignment: .trailing)
                    }
                    .padding(.horizontal, 10).padding(.vertical, 6)
                    .background(selected == c.name ? K.accent.opacity(0.16) : .clear)
                    .contentShape(Rectangle())
                    .onTapGesture(count: 2) { if lock == nil { edit(c) } }
                    .onTapGesture { selected = c.name }
                    .contextMenu {
                        Button("Test") { Task { await model.testRepoChecks(slug: slug, check: c.name) } }.disabled(running != nil || lock != nil)
                        if let res {
                            Button("View Output…") { viewingOutput = res }
                        }
                        Divider()
                        Button("Edit…") { edit(c) }.disabled(lock != nil)
                        Button(setHere(c.name) ? "Remove from Settings" : "Remove") { remove(c) }.disabled(lock != nil)
                    }
                    if c.name != checks.last?.name { Divider().opacity(0.5) }
                }
            }
            .background(K.main, in: RoundedRectangle(cornerRadius: 7))
            .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(K.line2))
            HStack(spacing: 6) {
                ControlGroup {
                    Button { add() } label: { Image(systemName: "plus") }
                        .disabled(lock != nil)
                        .help(lock ?? "Add a check")
                    Button { if let sel { remove(sel) } } label: { Image(systemName: "minus") }
                        .disabled(sel == nil || lock != nil)
                        .help(lock ?? (sel.map { setHere($0.name) ? "Remove \($0.name) from Settings" : "Turn \($0.name) off: \(model.lua("build")) lists it, and Settings keeps it off" } ?? "Select a check"))
                }
                .controlSize(.small)
                .fixedSize()
                Button("Edit…") { if let sel { edit(sel) } }
                    .controlSize(.small)
                    .disabled(sel == nil || lock != nil)
                    .help(lock ?? "")
                Button(running != nil && running == sel?.name ? "Testing…" : "Test") {
                    if let sel { Task { await model.testRepoChecks(slug: slug, check: sel.name) } }
                }
                .controlSize(.small)
                .disabled(sel == nil || running != nil || lock != nil)
                .help(lock ?? "Dry-run the selected check behind Wheelhouse's wall in \(slug)'s checkout")
                if !checks.isEmpty {
                    Button(running == "__all__" ? "Testing All…" : "Test All") {
                        Task { await model.testRepoChecks(slug: slug) }
                    }
                    .controlSize(.small)
                    .disabled(running != nil || lock != nil)
                    .help(lock ?? "Dry-run all \(checks.count) checks behind Wheelhouse's wall in \(slug)'s checkout")
                }
                Spacer()
                if let sel, !setHere(sel.name) {
                    Text("From \(model.lua("build")): editing it sets it here.").font(.system(size: 11.5)).foregroundStyle(.secondary)
                } else if let note = model.notes[key] {
                    Text(note).font(.system(size: 11.5)).foregroundStyle(.secondary)
                }
            }
            if let testErr = model.checkTestErrors[slug] {
                Label(testErr, systemImage: "exclamationmark.triangle.fill")
                    .font(.system(size: 12))
                    .foregroundStyle(K.error)
                    .fixedSize(horizontal: false, vertical: true)
            }
            ErrorLine(key: key)
        }
        .sheet(item: $viewingOutput) { item in
            RepoCheckOutputSheet(slug: slug, item: item)
        }
    }

    private func remove(_ c: CheckSpec) {
        guard setHere(c.name) else {
            // build.lua lists it: `false` here keeps it off (settings.json wins).
            Task {
                if await model.change("checks", SettingsPatch.make("build", ["repos", slug, "checks", c.name], false)) {
                    model.clearRepoCheckResult(slug: slug, name: c.name)
                    model.notes["checks"] = "Removed \(c.name). \(model.lua("build")) still lists it; Settings keeps it off."
                    selected = nil
                }
            }
            return
        }
        Task {
            if await model.change("checks", SettingsPatch.make("build", ["repos", slug, "checks", c.name], nil)) {
                model.clearRepoCheckResult(slug: slug, name: c.name)
                // Removing what's set here brings back the Lua's check of that name, if it has one.
                let back = model.build["repos"][slug]["checks"].array.contains { $0["name"].str == c.name }
                model.notes["checks"] = back ? "\(model.lua("build"))'s \(c.name) applies again." : "Removed \(c.name)."
                if !back { selected = nil }
            }
        }
    }
}

/// Output sheet for a dry-run repo check test from Settings › Repos.
struct RepoCheckOutputSheet: View {
    let slug: String
    let item: RepoCheckTestItem
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 8) {
                let tint = item.ok ? K.working : item.timedOut ? K.blocked : item.required ? K.error : K.muted
                Image(systemName: item.ok ? "checkmark.circle.fill" : item.timedOut ? "clock.badge.exclamationmark" : "xmark.circle.fill")
                    .foregroundStyle(tint)
                Text(item.name).font(.system(size: 14, weight: .semibold, design: .monospaced))
                Text("\(item.outcome)\(item.shortHead.isEmpty ? "" : " at \(item.shortHead)")\(item.dirty ? "+" : "") · \(duration(ms: item.ms)) · \(slug)")
                    .font(.system(size: 12.5)).foregroundStyle(.secondary)
                Spacer()
                Button("Copy") {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(item.output, forType: .string)
                }
                Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            .padding(14)
            Divider()
            LogText(text: item.output.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? "(no output)" : item.output)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            Divider()
            HStack(spacing: 6) {
                Text("\(item.command) · dry-run behind Wheelhouse's wall (nothing written to any docket record)")
                    .font(.system(size: 11.5)).foregroundStyle(.secondary).lineLimit(1).truncationMode(.middle)
                Spacer()
            }
            .padding(.horizontal, 14).padding(.vertical, 9)
        }
        .frame(minWidth: 680, idealWidth: 760, minHeight: 420, idealHeight: 520)
    }
}

/// Add or edit a check: its command, whether it's required, and how long it may run.
struct CheckEditor: View {
    let slug: String
    let existing: CheckSpec?
    let taken: [String]
    @Environment(SettingsModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var name = ""
    @State private var run = ""
    @State private var required = true
    @State private var minutes = 20
    @State private var expectBase: [String: Any]?

    private var checksKey: String { "build.repos.\(slug).checks" }

    var body: some View {
        let n = name.trimmingCharacters(in: .whitespaces)
        let nameProblem: String? = n.isEmpty ? nil : !SettingsPatch.validCheckName(n) ? "Letters, digits, dashes and underscores" : existing == nil && taken.contains(n) ? "There's a check by that name already" : nil
        VStack(alignment: .leading, spacing: 0) {
            Text(existing == nil ? "Add a check to \(slug)" : "Edit \(existing?.name ?? "")").font(.system(size: 14, weight: .semibold)).padding([.horizontal, .top], 20)
            Form {
                TextField("Name", text: $name, prompt: Text("test"))
                    .disabled(existing != nil)
                    .font(.system(size: 13, design: .monospaced))
                if let nameProblem { Text(nameProblem).font(.system(size: 11.5)).foregroundStyle(K.error) }
                TextField("Command", text: $run, prompt: Text("pnpm test"))
                    .font(.system(size: 13, design: .monospaced))
                Toggle(isOn: $required) {
                    Described(title: "Required", text: required ? "If it fails, the PR doesn't open and a round doesn't push." : "It only informs: a failure holds nothing.")
                }
                LabeledContent("Timeout") {
                    Stepper(value: $minutes, in: 1 ... 120) { Text("\(minutes) min").monospacedDigit() }.fixedSize()
                }
                ErrorLine(key: "check.edit")
            }
            .formStyle(.grouped)
            .scrollDisabled(true)
            Text("It runs in the docket's worktree or folder, with your login shell, behind the same wall as the agents.")
                .font(.system(size: 11.5)).foregroundStyle(.secondary).padding(.horizontal, 20)
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button(existing == nil ? "Add Check" : "Save") { save() }
                    .buttonStyle(.borderedProminent).tint(K.accent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(n.isEmpty || nameProblem != nil || run.trimmingCharacters(in: .whitespaces).isEmpty || model.isBusy("check.edit") || model.lockReason(for: checksKey) != nil || model.conflicts["check.edit"] != nil)
            }
            .padding(20)
        }
        .frame(width: 480)
        .onAppear {
            model.errors["check.edit"] = nil
            model.conflicts["check.edit"] = nil
            expectBase = SettingsLive.captureExpect(schema: model.schema, keys: [checksKey], fallback: [:] as [String: Any])
            if let e = existing {
                name = e.name
                run = e.run
                required = e.required
                minutes = max(1, Int((Double(e.timeout) / 60).rounded(.up)))
            }
        }
    }

    private func save() {
        guard SettingsLive.canSaveDraft(conflict: model.conflicts["check.edit"]?.conflict) else { return }
        let n = name.trimmingCharacters(in: .whitespaces)
        Task {
            if await model.change("check.edit", SettingsPatch.make("build", ["repos", slug, "checks", n], SettingsPatch.check(run: run, required: required, timeout: minutes * 60)), expectOverride: expectBase) {
                model.clearRepoCheckResult(slug: slug, name: n)
                model.notes["checks"] = nil
                dismiss()
            }
        }
    }
}

// ---- who posts a checked review ----

/// Who posts a checked review, for every repo or (with a slug) one: Ask,
/// Auto, or When… (a rule: it posts itself when every condition holds,
/// and otherwise waits for you, saying why). docs/review.md#who-posts.
struct PostingPicker: View {
    let slug: String?
    @Environment(SettingsModel.self) private var model
    @State private var editing = false

    private var rule: JSON { slug.map { model.review["repos"][$0]["post"] } ?? model.review["post_rule"] }
    private var path: [String] { slug.map { ["repos", $0, "post"] } ?? ["post"] }
    private var key: String { slug.map { "repo.\($0).post" } ?? "review.post" }

    var body: some View {
        let mode = rule.exists ? (rule["mode"].str ?? "ask") : "same"
        let lock = model.lockReason(for: "review.\(path.joined(separator: "."))")
        let sentence = rule["fn"].text.map { "`\($0)` in review.lua decides, for each checked review. Pick Ask, Auto or When… to set it here instead." }
            ?? (rule.exists ? "A checked review \(rule["text"].str ?? "")." : "As every repo: a checked review \(model.review["post_rule"]["text"].str ?? "waits for you").")
        VStack(alignment: .leading, spacing: 4) {
            Picker(selection: Binding(get: { mode }, set: { pick($0) })) {
                if slug != nil { Text("Same as All").tag("same") }
                Text("Ask").tag("ask")
                Text("Auto").tag("auto")
                Text("When…").tag("rule")
            } label: {
                Described(title: "Posting", text: sentence)
            }
            .pickerStyle(.segmented)
            .fixedSize()
            .disabled(model.isBusy(key) || lock != nil)
            .help(lock ?? "")
            if mode == "rule", rule["auto"].exists {
                Button("Edit the Rule…") { editing = true }
                    .buttonStyle(.link)
                    .font(.system(size: 11.5))
                    .disabled(lock != nil)
                    .help(lock ?? "")
            }
            if slug == nil, let o = model.review["post_override"].text {
                HStack(spacing: 6) {
                    Text("`wh review post-mode \(o)` is on: every repo \(o == "auto" ? "posts itself" : "waits for you") until you change posting here.")
                        .foregroundStyle(.secondary)
                    Button("Follow These Settings") { Task { await model.toggle(key, "/api/review/settings", ["post": "config"]) } }
                        .buttonStyle(.link)
                        .disabled(model.isBusy(key))
                }
                .font(.system(size: 11.5))
            }
            SetHere(part: "review", path: path, key: key)
            ErrorLine(key: key)
        }
        .sheet(isPresented: $editing) { RuleEditor(slug: slug, rule: rule["mode"].str == "rule" ? rule["auto"] : .null) }
        .onReceive(NotificationCenter.default.publisher(for: .snapshotRule)) { n in
            if (n.object as? String) == (slug ?? "") { editing = true }
        }
    }

    private func pick(_ v: String) {
        switch v {
        case "rule": editing = true
        case "same": Task { await model.change(key, SettingsPatch.make("review", path, nil)) }
        default: Task { await model.change(key, SettingsPatch.make("review", path, v)) }
        }
    }
}

/// A posting rule's conditions: every one set must hold for a checked
/// review to post itself.
struct RuleEditor: View {
    let slug: String?
    let rule: JSON
    var keyOverride: String? = nil
    @Environment(SettingsModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var approve = true
    @State private var risk = "low"
    @State private var maxLines = ""
    @State private var authors = ""
    @State private var labels = ""
    @State private var notTouching = ""
    @State private var problem: String?
    @State private var expectBase: [String: Any]?

    private var key: String { "rule.edit" }
    private var schemaKey: String { keyOverride ?? slug.map { "review.repos.\($0).post" } ?? "review.post" }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text(slug.map { "When a review in \($0) posts itself" } ?? "When a review posts itself").font(.system(size: 14, weight: .semibold)).padding([.horizontal, .top], 20)
            Form {
                Picker("Verdict", selection: $approve) {
                    Text("Approves").tag(true)
                    Text("Any").tag(false)
                }
                .pickerStyle(.segmented)
                Picker("Merge risk", selection: $risk) {
                    Text("Low").tag("low")
                    Text("Medium or Lower").tag("medium")
                    Text("Any").tag("")
                }
                .pickerStyle(.segmented)
                TextField("At most, lines", text: $maxLines, prompt: Text("any"))
                TextField("By one of", text: $authors, prompt: Text("anyone"))
                TextField("Labeled one of", text: $labels, prompt: Text("any labels"))
                TextField("Not touching", text: $notTouching, prompt: Text("db/migrations/, auth/"))
                    .font(.system(size: 13, design: .monospaced))
                if let problem { Text(problem).font(.system(size: 11.5)).foregroundStyle(K.error) }
                ErrorLine(key: key)
            }
            .formStyle(.grouped)
            .scrollDisabled(true)
            Text("It posts itself only when every condition holds. Otherwise it waits for you, and the Inbox says why. Lists are comma-separated.")
                .font(.system(size: 11.5)).foregroundStyle(.secondary).padding(.horizontal, 20)
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Save") { save() }
                    .buttonStyle(.borderedProminent).tint(K.accent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(model.isBusy(key) || model.lockReason(for: schemaKey) != nil || model.conflicts[key] != nil)
            }
            .padding(20)
        }
        .frame(width: 480)
        .onAppear {
            model.errors[key] = nil
            model.conflicts[key] = nil
            expectBase = SettingsLive.captureExpect(schema: model.schema, keys: [schemaKey], fallback: NSNull())
            guard rule.exists else { return }
            approve = rule["verdict"].str == "approve"
            risk = rule["merge_risk"].str ?? ""
            maxLines = rule["max_lines"].int.map(String.init) ?? ""
            authors = rule["authors"].strings.joined(separator: ", ")
            labels = rule["labels"].strings.joined(separator: ", ")
            notTouching = rule["not_touching"].strings.joined(separator: ", ")
        }
    }

    private func save() {
        guard SettingsLive.canSaveDraft(conflict: model.conflicts[key]?.conflict) else { return }
        let r = SettingsPatch.rule(approve: approve, risk: risk, maxLines: maxLines, authors: authors, labels: labels, notTouching: notTouching)
        guard let v = r.value else {
            problem = r.error
            return
        }
        problem = nil
        let patch = keyOverride.map { SettingsLive.patchForDottedKey($0, value: v) }
            ?? SettingsPatch.make("review", slug.map { ["repos", $0, "post"] } ?? ["post"], v)
        Task {
            if await model.change(key, patch, expectOverride: expectBase) { dismiss() }
        }
    }
}

/// The repo's Review section: who posts its checked reviews, and its
/// review guide (one of your guides, or none).
struct ReviewGuidePicker: View {
    let slug: String
    @Environment(SettingsModel.self) private var model
    @AppStorage("settingsTab") private var tab = "general"
    @AppStorage("settingsGuide") private var guide = ""

    var body: some View {
        let mine = model.docs.filter { $0.kind == "guide" && $0.yours }
        let current = model.review["repos"][slug]["guides"]["review"].text
        let known = mine.contains { $0.path == current }
        let doc = mine.first { $0.path == current }
        let guideLock = model.lockReason(for: "review.repos.\(slug).guides.review")
        Section {
            PostingPicker(slug: slug)
            VStack(alignment: .leading, spacing: 4) {
                HStack {
                    Picker(selection: Binding(get: { current ?? "" }, set: { v in
                        Task { await model.change("guide", SettingsPatch.make("review", ["repos", slug, "guides", "review"], v.isEmpty ? nil : v)) }
                    })) {
                        Text("None").tag("")
                        if !mine.isEmpty { Divider() }
                        ForEach(mine) { d in Text(d.title).tag(d.path) }
                        if let current, !known { Text(shortPath(current)).tag(current) }
                    } label: {
                        Described(title: "Review guide", text: mine.isEmpty ? "Write a guide of your own in Guides & Briefs, then pick it here." : "What reviewers in this repo look for, beyond what they always do.")
                    }
                    .fixedSize()
                    .disabled(model.isBusy("guide") || guideLock != nil)
                    .help(guideLock ?? "")
                    if let doc {
                        Button("Edit…") {
                            guide = doc.id
                            tab = "guides"
                        }
                        .controlSize(.small)
                    }
                }
                SetHere(part: "review", path: ["repos", slug, "guides", "review"], key: "guide")
                ErrorLine(key: "guide")
            }
        } header: {
            Text("Review")
        }
    }
}

// ---- guides and briefs ----

struct GuidesSettings: View {
    @Environment(SettingsModel.self) private var model
    @AppStorage("settingsGuide") private var selected = ""
    /// Unsaved edits, by doc: switching doesn't lose them.
    @State private var drafts: [String: String] = [:]
    @State private var creating = false

    private static let slotsTag = "__guide_slots__"

    var body: some View {
        let docs = model.docs
        let groups: [(String, [SettingsDoc])] = [
            ("Your guides", docs.filter { $0.kind == "guide" && $0.yours }),
            ("Built-in guides", docs.filter { $0.kind == "guide" && !$0.yours }),
            ("Build's briefs", docs.filter { $0.kind == "brief" && $0.proto == "build" }),
            ("Review's briefs", docs.filter { $0.kind == "brief" && $0.proto == "review" }),
        ].filter { !$0.1.isEmpty }
        let slotEntries = model.unhandledEntries(section: "Guides", handledKeys: ["docs.guides", "docs.briefs.build", "docs.briefs.review"])
            .filter { !($0["key"].str ?? "").hasPrefix("review.repos.") }
        let showingSlots = selected == Self.slotsTag && !slotEntries.isEmpty
        let current = showingSlots ? nil : (docs.first { $0.id == selected } ?? docs.first)
        let activeTag: String? = showingSlots ? Self.slotsTag : current?.id
        HStack(spacing: 0) {
            VStack(spacing: 0) {
                List(selection: Binding<String?>(get: { activeTag }, set: { if let v = $0 { selected = v } })) {
                    if !slotEntries.isEmpty {
                        Section("Assignments") {
                            Label("Guide slots", systemImage: "slider.horizontal.3").tag(Self.slotsTag)
                        }
                    }
                    ForEach(groups, id: \.0) { title, items in
                        Section(title) {
                            ForEach(items) { d in DocRow(d: d, unsaved: drafts[d.id] != nil).tag(d.id) }
                        }
                    }
                }
                .listStyle(.sidebar)
                Divider()
                HStack(spacing: 6) {
                    Button { creating = true } label: { Label("New Guide…", systemImage: "plus") }
                        .buttonStyle(.borderless)
                        .help("Write a guide of your own: for a repo's reviews, say")
                    Spacer()
                }
                .font(.system(size: 12))
                .padding(.horizontal, 12).padding(.vertical, 8)
            }
            .frame(width: 300)
            Divider()
            Group {
                if showingSlots {
                    Form {
                        ConfigProblems()
                        Section {
                            ForEach(slotEntries, id: \.["key"].str) { entry in
                                RegistryEntryRow(entry: entry)
                            }
                        } header: {
                            Text("Guide slots")
                        } footer: {
                            Text("Paths or inline text assigned to Build and Review guide slots. Leave blank for defaults; use false on Review slots to disable.").font(.system(size: 11.5)).foregroundStyle(.secondary)
                        }
                    }
                    .formStyle(.grouped)
                } else if let current {
                    DocEditor(doc: current, draft: Binding(get: { drafts[current.id] }, set: { drafts[current.id] = $0 }))
                        .id(current.id)
                } else if model.view != nil {
                    ContentUnavailableView("No guides", systemImage: "text.book.closed")
                } else {
                    ProgressView().controlSize(.small).frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
        .frame(width: 1040, height: 700)
        .task { await model.load() }
        .sheet(isPresented: $creating) { NewGuideSheet { id in selected = id } }
    }
}

struct DocRow: View {
    let d: SettingsDoc
    let unsaved: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(spacing: 6) {
                Text(d.title).font(.system(size: 13, weight: .medium)).lineLimit(1)
                if unsaved { Circle().fill(K.accent).frame(width: 6, height: 6).help("Unsaved changes") }
                Spacer(minLength: 4)
                if d.kind == "brief" || !d.yours {
                    Text(d.origin).font(.system(size: 10.5, weight: .medium)).foregroundStyle(d.overridden ? K.blocked : .secondary)
                }
            }
            if let a = d.about {
                Text(inlineMarkdown(a)).font(.system(size: 11.5)).foregroundStyle(.secondary).lineLimit(2)
            }
            if !d.usedBy.isEmpty {
                Text("Used by \(d.usedBy.map(SettingsPatch.usedBy).joined(separator: ", "))").font(.system(size: 11)).foregroundStyle(K.accent).lineLimit(1)
            }
        }
        .padding(.vertical, 3)
    }
}

/// One guide or brief: edit it, compare it with the built-in, save, reset.
struct DocEditor: View {
    let doc: SettingsDoc
    @Binding var draft: String?
    @Environment(SettingsModel.self) private var model
    @State private var loaded: JSON?
    @State private var error: String?
    @State private var diskNotice: SettingsLive.DocNotice?
    @State private var ownSave = false
    @State private var busy = false
    @State private var compare = false
    @State private var confirmReset = false
    @State private var handledEventSeq = 0

    private var saved: String { loaded?["text"].str ?? "" }
    private var loadedHash: String? { loaded?["hash"].str }
    private var original: String? { loaded?["original"].str }
    private var text: String { draft ?? saved }
    private var dirty: Bool { draft != nil && draft != saved }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            VStack(alignment: .leading, spacing: 6) {
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    Text(doc.title).font(.system(size: 15, weight: .semibold))
                    Chip(text: doc.origin, color: doc.overridden ? K.blocked : doc.yours ? K.accent : K.muted)
                    Spacer()
                    if original != nil {
                        Picker("", selection: $compare) {
                            Text("Edit").tag(false)
                            Text("Compare with Built-in").tag(true)
                        }
                        .pickerStyle(.segmented).labelsHidden().fixedSize()
                    }
                }
                if let a = doc.about { Text(inlineMarkdown(a)).font(.system(size: 12.5)).foregroundStyle(K.text2).fixedSize(horizontal: false, vertical: true) }
                Text(doc.path).font(.system(size: 11, design: .monospaced)).foregroundStyle(.secondary).textSelection(.enabled)
                if !doc.usedBy.isEmpty {
                    Text("Used by \(doc.usedBy.map(SettingsPatch.usedBy).joined(separator: ", ")).").font(.system(size: 11.5)).foregroundStyle(K.muted)
                }
                if doc.kind == "brief" {
                    HStack(alignment: .top, spacing: 8) {
                        Image(systemName: "curlybraces").foregroundStyle(K.blocked).padding(.top, 1)
                        Text("A brief is what agents are told. Its `{{VARIABLES}}` are filled in by Wheelhouse when an agent starts, so keep them. A broken brief changes what every agent is told: compare with the built-in before you save.")
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    .font(.system(size: 12))
                    .foregroundStyle(K.text2)
                    .padding(10)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(K.warningTint.opacity(0.7), in: RoundedRectangle(cornerRadius: 8))
                }
            }
            .padding(.horizontal, 18).padding(.top, 16).padding(.bottom, 12)
            Divider()
            Group {
                if loaded == nil, error == nil {
                    ProgressView().controlSize(.small).frame(maxWidth: .infinity, maxHeight: .infinity)
                } else if compare, let original {
                    DiffView(lines: lineDiff(original, text), same: original == text)
                } else {
                    GeometryReader { g in
                        Editor(text: Binding(get: { text }, set: { draft = $0 == saved ? nil : $0 }),
                               minHeight: g.size.height - 20, maxHeight: g.size.height - 20,
                               font: .monospacedSystemFont(ofSize: 12.5, weight: .regular), onSubmit: { save() })
                            .padding(.horizontal, 14).padding(.vertical, 10)
                    }
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            Divider()
            VStack(alignment: .leading, spacing: 6) {
                if let original, doc.kind == "brief" {
                    let gone = SettingsPatch.dropped(from: original, in: text)
                    if !gone.isEmpty {
                        Label("This leaves out \(gone.joined(separator: ", ")), which the built-in uses: agents won't be told what it fills in.", systemImage: "exclamationmark.triangle.fill")
                            .font(.system(size: 11.5)).foregroundStyle(K.blocked)
                    }
                }
                if let notice = diskNotice {
                    HStack(alignment: .center, spacing: 8) {
                        Image(systemName: "arrow.triangle.2.circlepath")
                            .font(.system(size: 11.5))
                            .foregroundStyle(K.muted)
                        Text("This file changed on disk.")
                            .font(.system(size: 11.5))
                            .foregroundStyle(K.text)
                        Spacer(minLength: 4)
                        Button("Reload") { reloadFromDisk() }
                            .disabled(busy)
                        switch notice {
                        case .event:
                            Button("Keep editing") { diskNotice = nil }
                                .disabled(busy)
                        case let .conflict(hash, _):
                            Button("Keep mine") { save(overrideBase: hash) }
                                .disabled(busy)
                        }
                    }
                    .padding(.horizontal, 10).padding(.vertical, 6)
                    .background(K.recessed, in: RoundedRectangle(cornerRadius: 7))
                    .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(K.line2))
                }
                if let error {
                    Label(error, systemImage: "exclamationmark.triangle.fill").font(.system(size: 11.5)).foregroundStyle(K.error).textSelection(.enabled)
                }
                HStack(spacing: 8) {
                    Text(status).font(.system(size: 11.5)).foregroundStyle(.secondary).lineLimit(1)
                    Spacer()
                    if doc.builtin, doc.overridden {
                        Button("Reset to Built-in…") { confirmReset = true }.disabled(busy)
                    } else if doc.yours {
                        Button("Set Aside…") { confirmReset = true }
                            .disabled(busy || !doc.usedBy.isEmpty)
                            .help(doc.usedBy.isEmpty ? "Move it out of your guides; it's kept in the history" : "It's still used by \(doc.usedBy.map(SettingsPatch.usedBy).joined(separator: ", ")): point those elsewhere first")
                    }
                    if dirty { Button("Revert") { draft = nil } }
                    Button(busy ? "Saving…" : "Save") { save() }
                        .buttonStyle(.borderedProminent).tint(K.accent)
                        .keyboardShortcut("s", modifiers: .command)
                        .disabled(!dirty || busy)
                }
            }
            .controlSize(.small)
            .padding(.horizontal, 18).padding(.vertical, 12)
        }
        .task {
            handledEventSeq = model.lastEventSeq
            await load()
        }
        .onChange(of: model.lastEventSeq) { _, _ in
            let batch = model.eventsSince(handledEventSeq)
            handledEventSeq = batch.lastSeq
            if SettingsLive.docChanged(docId: doc.id, in: batch.changed) {
                if ownSave {
                    ownSave = false
                    return
                }
                if dirty {
                    diskNotice = .event
                } else {
                    Task { await load() }
                }
            } else if batch.reconnected {
                Task { await checkReconnectDrift() }
            }
        }
        .confirmationDialog(doc.yours ? "Set aside “\(doc.title)”?" : "Reset “\(doc.title)” to the built-in?", isPresented: $confirmReset) {
            Button(doc.yours ? "Set Aside" : "Reset", role: .destructive) { reset() }
        } message: {
            Text("Your text is kept in \(model.view?["history"].str ?? "the history").\(doc.yours ? "" : " Agents get the built-in from now on.")")
        }
        .onReceive(NotificationCenter.default.publisher(for: .snapshotGuide)) { n in
            // A made-up edit, to show the comparison.
            guard let s = n.object as? String else { return }
            draft = s.isEmpty ? nil : saved.replacingOccurrences(of: s, with: "")
            compare = !s.isEmpty
        }
        .onReceive(NotificationCenter.default.publisher(for: .snapshotGuideDraft)) { n in
            if let append = n.object as? String {
                draft = saved + append
                compare = false
            } else {
                draft = nil
                diskNotice = nil
            }
        }
    }

    private var status: String {
        if dirty { return "Unsaved changes" }
        if doc.yours { return "Your guide." }
        if doc.overridden { return "Edited: yours replaces the built-in." }
        return "Built in. Saving makes it yours, at \(doc.path)."
    }

    private func load() async {
        do {
            loaded = try await model.text(of: doc.id)
            error = nil
        } catch { self.error = Store.words(error) }
    }

    private func checkReconnectDrift() async {
        guard let currentHash = loadedHash, let latest = try? await model.text(of: doc.id) else { return }
        switch SettingsLive.reconnectedDocAction(loadedHash: currentHash, remoteHash: latest["hash"].str, dirty: dirty) {
        case .none:
            break
        case .reload:
            loaded = latest
            diskNotice = nil
            error = nil
        case .notice:
            diskNotice = .event
        }
    }

    private func reloadFromDisk() {
        Task {
            await load()
            draft = nil
            diskNotice = nil
        }
    }

    private func save(overrideBase: String? = nil) {
        guard dirty, !busy else { return }
        busy = true
        ownSave = true
        let base = overrideBase ?? loadedHash
        Task {
            do {
                loaded = try await model.save(doc.id, text, base: base)
                draft = nil
                error = nil
                diskNotice = nil
                Store.shared.toast("Saved \(doc.title): agents get it from their next brief")
            } catch let e as HubError {
                ownSave = false
                if let notice = SettingsLive.docConflictFrom409(e) {
                    error = nil
                    diskNotice = notice
                } else {
                    self.error = Store.words(e)
                }
            } catch {
                ownSave = false
                self.error = Store.words(error)
            }
            busy = false
        }
    }

    private func reset() {
        busy = true
        ownSave = true
        let base = loadedHash
        Task {
            do {
                let r = try await model.reset(doc.id, base: base)
                draft = nil
                error = nil
                diskNotice = nil
                if r["removed"].bool { loaded = nil } else { loaded = r }
                Store.shared.toast(doc.yours ? "Set aside \(doc.title)" : "\(doc.title) is the built-in again")
            } catch let e as HubError {
                ownSave = false
                if let notice = SettingsLive.docConflictFrom409(e) {
                    error = nil
                    diskNotice = notice
                } else {
                    self.error = Store.words(e)
                }
            } catch {
                ownSave = false
                self.error = Store.words(error)
            }
            busy = false
        }
    }
}

/// A line diff, wrapped: lines only, nothing sideways.
struct DiffView: View {
    let lines: [DiffLine]
    let same: Bool

    var body: some View {
        ScrollViewReader { proxy in
        ScrollView {
            if same {
                Text("Same as the built-in.").font(.system(size: 12.5)).foregroundStyle(.secondary).padding(18).frame(maxWidth: .infinity, alignment: .leading)
            } else {
                VStack(alignment: .leading, spacing: 0) {
                    ForEach(Array(lines.enumerated()), id: \.offset) { i, l in
                        HStack(alignment: .top, spacing: 8) {
                            Text(l.op == .add ? "+" : l.op == .del ? "−" : " ").foregroundStyle(l.op == .add ? K.working : l.op == .del ? K.error : K.faint)
                            Text(l.text.isEmpty ? " " : l.text).foregroundStyle(l.op == .same ? K.muted : K.text)
                                .fixedSize(horizontal: false, vertical: true)
                            Spacer(minLength: 0)
                        }
                        .font(.system(size: 12, design: .monospaced))
                        .padding(.horizontal, 10).padding(.vertical, 1.5)
                        .background(l.op == .add ? K.successTint : l.op == .del ? K.dangerTint : .clear)
                        .id(i)
                    }
                }
                .textSelection(.enabled)
                .padding(14)
            }
        }
        .onAppear {
            // To the first change, with a few lines before it.
            if let first = lines.firstIndex(where: { $0.op != .same }), first > 6 {
                DispatchQueue.main.async { proxy.scrollTo(first - 4, anchor: .top) }
            }
        }
        }
    }
}

/// A guide of your own: its name, and a first line to start from.
struct NewGuideSheet: View {
    let created: (String) -> Void
    @Environment(SettingsModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var title = ""
    @State private var error: String?
    @State private var busy = false

    var body: some View {
        let file = SettingsPatch.guideFile(title)
        let taken = file.map { f in model.docs.contains { $0.id == "guide/\(f)" } } ?? false
        VStack(alignment: .leading, spacing: 12) {
            Text("New guide").font(.system(size: 14, weight: .semibold))
            Text("A guide is Markdown agents read and follow: how to review a repo, say. Pick it as a repo's review guide in Repos.")
                .font(.system(size: 12.5)).foregroundStyle(K.text2).fixedSize(horizontal: false, vertical: true)
            TextField("Name", text: $title, prompt: Text("API review"))
                .textFieldStyle(.roundedBorder)
                .onSubmit(create)
            Text(file.map { taken ? "There's a guide called \($0) already." : "Saved as \(((model.view?["file"].str ?? "~/.config/wheelhouse/settings.json") as NSString).deletingLastPathComponent)/guides/\($0)" } ?? "Letters and digits; the file name is made from them.")
                .font(.system(size: 11.5, design: file == nil ? .default : .monospaced))
                .foregroundStyle(taken ? K.error : .secondary)
            if let error { Text(error).font(.system(size: 11.5)).foregroundStyle(K.error) }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button(busy ? "Creating…" : "Create Guide") { create() }
                    .buttonStyle(.borderedProminent).tint(K.accent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(file == nil || taken || busy)
            }
        }
        .padding(20)
        .frame(width: 460)
    }

    private func create() {
        guard let file = SettingsPatch.guideFile(title), !busy else { return }
        let name = title.trimmingCharacters(in: .whitespacesAndNewlines)
        busy = true
        Task {
            do {
                let r = try await model.save("guide/\(file)", "# \(name)\n\nWhat agents should look for, and how.\n", base: "")
                created(r["id"].str ?? "guide/\(file)")
                dismiss()
            } catch { self.error = Store.words(error) }
            busy = false
        }
    }
}

extension Notification.Name {
    static let snapshotGuide = Notification.Name("wheelhouse.snapshotGuide")
    static let snapshotGuideDraft = Notification.Name("wheelhouse.snapshotGuideDraft")
    static let snapshotRepoDraft = Notification.Name("wheelhouse.snapshotRepoDraft")
    static let snapshotCheck = Notification.Name("wheelhouse.snapshotCheck")
}

// ---- generic registry-driven settings renderer ----

/// Lock badge shown when an environment variable overrides a setting.
private struct EnvLockBadge: View {
    let reason: String

    var body: some View {
        let envName = reason.hasPrefix("Set by ") ? String(reason.dropFirst("Set by ".count)) : nil
        HStack(spacing: 4) {
            Image(systemName: "lock.fill")
                .font(.system(size: 9.5, weight: .medium))
            if let envName {
                Text("Set by")
                    .font(.system(size: 10.5, weight: .medium))
                Text(envName)
                    .font(.system(size: 10.5, weight: .medium, design: .monospaced))
                    .foregroundStyle(K.text)
            } else {
                Text(reason)
                    .font(.system(size: 10.5, weight: .medium))
            }
        }
        .foregroundStyle(K.muted)
        .padding(.horizontal, 7).padding(.vertical, 2)
        .background(K.recessed, in: Capsule())
        .overlay(Capsule().strokeBorder(K.line2))
    }
}

/// Revert link for a dotted registry key set in settings.json.
private struct RegistryRevertLine: View {
    let key: String
    let source: String
    let lock: String?
    let restart: Bool
    let envLock: String?
    @Environment(SettingsModel.self) private var model

    var body: some View {
        let canRevert = source == "settings" && !SettingsLive.isDbKey(key)
        if envLock != nil || canRevert || restart {
            HStack(spacing: 8) {
                if let envLock {
                    EnvLockBadge(reason: envLock)
                }
                if canRevert {
                    HStack(spacing: 6) {
                        Text("Set here").foregroundStyle(K.muted)
                        Text("·").foregroundStyle(K.faint)
                        Button("Revert") {
                            Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: nil)) }
                        }
                        .buttonStyle(.link)
                        .disabled(model.isBusy(key) || lock != nil)
                        .help(lock ?? "Remove from settings.json so the Lua or default applies again")
                    }
                    .font(.system(size: 11.5))
                }
                if restart {
                    Text("Takes effect on restart")
                        .font(.system(size: 11))
                        .foregroundStyle(.secondary)
                }
            }
        }
    }
}

/// Renders ANY schema entry from `GET /api/settings/schema` by its `type.kind`.
/// Supports all 18 `Kind`s in `SettingsLive.supportedSchemaKinds`, read-only
/// values, env locks, and restart notices so any new Rust registry setting
/// appears automatically with zero app code.
struct RegistryEntryRow: View {
    let entry: JSON
    var titleOverride: String? = nil
    @Environment(SettingsModel.self) private var model

    var body: some View {
        let key = entry["key"].str ?? ""
        let label = titleOverride ?? defaultTitle(for: entry, key: key)
        let help = entry["help"].str ?? ""
        let kind = entry["type"]["kind"].str ?? ""
        let access = entry["access"].str ?? "edit"
        let source = entry["source"].str ?? "default"
        let restart = entry["restart"].bool
        let envLock = SettingsLive.envLockReason(for: entry)
        let fileLock: String? = (kind == "secret" || kind == "lua_file" || kind == "doc") ? nil : model.lockReason(for: key)
        let lock = envLock ?? fileLock

        if kind == "lua_file" {
            LuaFileSettingRow(entry: entry, label: label, help: help)
        } else if access == "read_only" {
            ReadOnlySettingRow(entry: entry, label: label, help: help, restart: restart)
        } else {
            VStack(alignment: .leading, spacing: 5) {
                switch kind {
                case "bool":
                    BoolSettingRow(entry: entry, label: label, help: help, lock: lock)
                case "int", "float", "duration":
                    NumericSettingRow(entry: entry, label: label, help: help, lock: lock)
                case "choice":
                    ChoiceSettingRow(entry: entry, label: label, help: help, lock: lock)
                case "text":
                    TextSettingRow(entry: entry, label: label, help: help, lock: lock, monospaced: false)
                case "path":
                    PathSettingRow(entry: entry, label: label, help: help, lock: lock)
                case "list":
                    if key == "execution.auto_pools" || key.hasSuffix(".auto_pools") {
                        AutoPoolsSettingRow(entry: entry, label: label, help: help, lock: lock)
                    } else {
                        ListSettingRow(entry: entry, label: label, help: help, lock: lock)
                    }
                case "agent":
                    AgentSettingRow(entry: entry, label: label, help: help, lock: lock)
                case "agent_cfg":
                    AgentCfgSettingRow(entry: entry, label: label, help: help, lock: lock)
                case "post_rule":
                    GenericPostRuleRow(entry: entry, label: label, help: help, lock: lock)
                case "effort_rule":
                    EffortRuleRow(entry: entry, label: label, help: help, lock: lock)
                case "gates":
                    GenericGatesRow(entry: entry, label: label, help: help, lock: lock)
                case "checks":
                    GenericChecksRow(entry: entry, label: label, help: help, lock: lock)
                case "prices":
                    PricesSettingRow(entry: entry, label: label, help: help, lock: lock)
                case "doc":
                    DocSettingRow(entry: entry, label: label, help: help)
                case "secret":
                    SecretSettingRow(entry: entry, label: label, help: help)
                case "lua_file":
                    LuaFileSettingRow(entry: entry, label: label, help: help)
                case "saved_views":
                    SavedViewsSettingRow(entry: entry, label: label, help: help, lock: lock)
                case "accounts":
                    AccountsSettingRow(entry: entry, label: label, help: help, lock: lock)
                case "aging":
                    AgingSettingRow(entry: entry, label: label, help: help, lock: lock)
                case "admission":
                    AdmissionSettingRow(entry: entry, label: label, help: help, lock: lock)
                default:
                    ReadOnlySettingRow(entry: entry, label: label, help: help, restart: restart)
                }
                if !["secret", "lua_file", "doc"].contains(kind) {
                    RegistryRevertLine(key: key, source: source, lock: lock, restart: restart, envLock: envLock)
                } else if restart {
                    Text("Takes effect on restart").font(.system(size: 11)).foregroundStyle(.secondary)
                }
                ErrorLine(key: key)
            }
        }
    }

    private func defaultTitle(for entry: JSON, key: String) -> String {
        let base = entry["label"].str ?? key
        if key.hasPrefix("build.agents.") {
            let name = String(key.dropFirst("build.agents.".count))
            return "\(appName(name)) (Build)"
        }
        if key.hasPrefix("review.agents.") {
            let name = String(key.dropFirst("review.agents.".count))
            return "\(appName(name)) (Review)"
        }
        if key.hasPrefix("build.sources.linear.teams.") {
            let team = String(key.dropFirst("build.sources.linear.teams.".count))
            return "Linear team \(team)"
        }
        return base
    }
}

private struct ReadOnlySettingRow: View {
    let entry: JSON
    let label: String
    let help: String
    let restart: Bool

    var body: some View {
        let val = entry["value"]
        let envVar = entry["env"].text
        let fromEnv = entry["source"].str == "env"
        let source = entry["source"].str ?? "default"
        let readonlyReason = entry["readonly_reason"].text
        let formatted: (text: String, empty: Bool, mono: Bool) = {
            switch val {
            case .null:
                return ("None", true, false)
            case let .bool(b):
                return (b ? "On" : "Off", false, false)
            case let .string(s):
                return s.isEmpty ? ("None", true, false) : (s, false, true)
            case let .array(arr):
                if arr.isEmpty { return ("None", true, false) }
                let joined = arr.map { $0.str ?? SettingsLive.formatValue($0) }.joined(separator: ", ")
                return (joined, false, true)
            case let .object(obj):
                let nonNull = obj.filter { !$0.value.isNull }
                if nonNull.isEmpty { return ("None", true, false) }
                var parts: [String] = []
                if let p = obj["program"]?.text { parts.append(p) }
                if case let .array(a) = obj["args"], !a.isEmpty { parts.append("args: " + a.compactMap(\.str).joined(separator: " ")) }
                if case let .array(ea) = obj["extra_args"], !ea.isEmpty { parts.append("extra: " + ea.compactMap(\.str).joined(separator: " ")) }
                if !parts.isEmpty { return (parts.joined(separator: " · "), false, true) }
                return (SettingsLive.formatValue(val), false, true)
            default:
                return (SettingsLive.formatValue(val), false, true)
            }
        }()
        VStack(alignment: .leading, spacing: 3) {
            LabeledContent {
                Text(formatted.text)
                    .font(formatted.mono ? .system(size: 12, design: .monospaced) : .system(size: 12))
                    .foregroundStyle(formatted.empty ? .secondary : .primary)
                    .multilineTextAlignment(.trailing)
                    .textSelection(.enabled)
            } label: {
                Described(title: label, text: help)
            }
            HStack(spacing: 8) {
                if let envVar, fromEnv {
                    EnvLockBadge(reason: "Set by \(envVar)")
                } else if let envVar {
                    Text(envVar)
                        .font(.system(size: 10.5, design: .monospaced))
                        .foregroundStyle(K.muted)
                } else if readonlyReason != nil {
                    Text(source)
                        .font(.system(size: 10.5, weight: .medium))
                        .foregroundStyle(K.muted)
                        .padding(.horizontal, 6).padding(.vertical, 1)
                        .background(K.recessed, in: Capsule())
                        .overlay(Capsule().strokeBorder(K.line2))
                }
                if let readonlyReason {
                    Text(readonlyReason).font(.system(size: 11)).foregroundStyle(.secondary)
                }
                if restart {
                    Text("Takes effect on restart").font(.system(size: 10.5)).foregroundStyle(.secondary)
                }
            }
        }
    }
}

// MARK: - Structured Fleet v2 execution editors (`accounts`, `aging`, `admission`)

private struct AccountsSettingRow: View {
    let entry: JSON
    let label: String
    let help: String
    let lock: String?
    @Environment(SettingsModel.self) private var model
    @State private var adding = false
    @State private var editingName: String?
    @State private var draft = SettingsLive.ExecAccountDraft()
    @State private var localError: String?

    private var key: String { entry["key"].str ?? "execution.accounts" }
    private var rows: [SettingsLive.ExecAccountRow] { SettingsLive.parseAccountRows(entry["value"]) }
    private var busy: Bool { model.isBusy(key) }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(alignment: .top, spacing: 8) {
                Described(title: label, text: help)
                Spacer(minLength: 8)
                if !adding, editingName == nil {
                    Button {
                        draft = SettingsLive.ExecAccountDraft()
                        localError = nil
                        adding = true
                    } label: {
                        Label("Add Account", systemImage: "plus")
                    }
                    .controlSize(.small)
                    .disabled(busy || lock != nil)
                    .help(lock ?? "")
                }
            }

            if rows.isEmpty && !adding {
                Text("No account limits configured.")
                    .font(.system(size: 11.5))
                    .foregroundStyle(.secondary)
            } else {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(rows) { row in
                        if editingName == row.name {
                            editorCard(existingName: row.name)
                        } else {
                            HStack(alignment: .center, spacing: 8) {
                                VStack(alignment: .leading, spacing: 2) {
                                    HStack(spacing: 6) {
                                        Text(row.name)
                                            .font(.system(size: 12, weight: .semibold, design: .monospaced))
                                        Chip(text: "max \(row.max)", color: K.accent)
                                    }
                                    Text("apps: \(row.apps.map(appName).joined(separator: ", ")) · workers: \(row.workers.joined(separator: ", "))")
                                        .font(.system(size: 11.5))
                                        .foregroundStyle(.secondary)
                                }
                                Spacer(minLength: 8)
                                Button("Edit") {
                                    adding = false
                                    editingName = row.name
                                    draft = SettingsLive.ExecAccountDraft.from(row)
                                    localError = nil
                                }
                                .controlSize(.small)
                                .disabled(busy || lock != nil)
                                Button("Remove", role: .destructive) {
                                    removeRow(named: row.name)
                                }
                                .controlSize(.small)
                                .disabled(busy || lock != nil)
                            }
                            .padding(.horizontal, 10).padding(.vertical, 7)
                            .background(K.recessed, in: RoundedRectangle(cornerRadius: 7))
                            .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(K.line2))
                        }
                    }
                }
            }

            if adding {
                editorCard(existingName: nil)
            }
        }
    }

    private func editorCard(existingName: String?) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(existingName == nil ? "New agent account" : "Edit account \(existingName!)")
                .font(.system(size: 12, weight: .semibold))
            HStack(spacing: 10) {
                VStack(alignment: .leading, spacing: 3) {
                    Text("Name").font(.system(size: 11)).foregroundStyle(.secondary)
                    TextField("claude-sub", text: $draft.name)
                        .textFieldStyle(.roundedBorder)
                        .font(.system(size: 12, design: .monospaced))
                }
                VStack(alignment: .leading, spacing: 3) {
                    Text("Workers (* or labels)").font(.system(size: 11)).foregroundStyle(.secondary)
                    TextField("*", text: $draft.workersText)
                        .textFieldStyle(.roundedBorder)
                        .font(.system(size: 12, design: .monospaced))
                }
                VStack(alignment: .leading, spacing: 3) {
                    Text("Max").font(.system(size: 11)).foregroundStyle(.secondary)
                    TextField("4", text: $draft.maxText)
                        .textFieldStyle(.roundedBorder)
                        .font(.system(size: 12, design: .monospaced))
                        .frame(width: 64)
                }
            }
            VStack(alignment: .leading, spacing: 3) {
                Text("Apps").font(.system(size: 11)).foregroundStyle(.secondary)
                HStack(spacing: 10) {
                    ForEach(SettingsLive.execAgentApps, id: \.key) { app in
                        Toggle(app.label, isOn: Binding(
                            get: { draft.apps.contains(app.key) },
                            set: { on in if on { draft.apps.insert(app.key) } else { draft.apps.remove(app.key) } }
                        ))
                        .toggleStyle(.checkbox)
                        .font(.system(size: 12))
                    }
                }
            }
            if let localError {
                Text(localError).font(.system(size: 11.5)).foregroundStyle(K.error)
            }
            HStack(spacing: 8) {
                Button("Cancel") {
                    adding = false
                    editingName = nil
                    localError = nil
                }
                .controlSize(.small)
                .disabled(busy)
                Spacer()
                Button(busy ? "Saving…" : "Save") {
                    saveDraft(existingName: existingName)
                }
                .buttonStyle(.borderedProminent).tint(K.accent)
                .controlSize(.small)
                .disabled(busy || lock != nil)
            }
        }
        .padding(10)
        .background(K.elev, in: RoundedRectangle(cornerRadius: 8))
        .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(K.line2))
    }

    private func saveDraft(existingName: String?) {
        let res = SettingsLive.validateAccountDraft(draft, existingNames: rows.map(\.name), editingName: existingName)
        guard let nextRow = res.value else {
            localError = res.error
            return
        }
        localError = nil
        var nextRows = rows
        if let existingName, let idx = nextRows.firstIndex(where: { $0.name == existingName }) {
            nextRows[idx] = nextRow
        } else {
            nextRows.append(nextRow)
        }
        let payload = nextRows.map(\.jsonValue)
        Task {
            if await model.change(key, SettingsLive.patchForDottedKey(key, value: payload)) {
                adding = false
                editingName = nil
            }
        }
    }

    private func removeRow(named name: String) {
        let nextRows = rows.filter { $0.name != name }
        let payload = nextRows.map(\.jsonValue)
        Task { _ = await model.change(key, SettingsLive.patchForDottedKey(key, value: payload)) }
    }
}

private struct AgingSettingRow: View {
    let entry: JSON
    let label: String
    let help: String
    let lock: String?
    @Environment(SettingsModel.self) private var model
    @State private var draft = SettingsLive.ExecAgingDraft(normal: "10m", background: "30m")
    @State private var loaded = false
    @State private var localError: String?

    private var key: String { entry["key"].str ?? "execution.aging" }
    private var serverDraft: SettingsLive.ExecAgingDraft {
        SettingsLive.ExecAgingDraft.from(value: entry["value"], fallback: entry["default"])
    }
    private var dirty: Bool {
        draft.normal.trimmingCharacters(in: .whitespacesAndNewlines) != serverDraft.normal
            || draft.background.trimmingCharacters(in: .whitespacesAndNewlines) != serverDraft.background
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Described(title: label, text: help)
            HStack(spacing: 12) {
                HStack(spacing: 6) {
                    Text("Normal").font(.system(size: 11.5)).foregroundStyle(.secondary)
                    TextField("10m", text: $draft.normal)
                        .textFieldStyle(.roundedBorder)
                        .font(.system(size: 12, design: .monospaced))
                        .frame(width: 82)
                        .disabled(model.isBusy(key) || lock != nil)
                        .onSubmit { save() }
                }
                HStack(spacing: 6) {
                    Text("Background").font(.system(size: 11.5)).foregroundStyle(.secondary)
                    TextField("30m", text: $draft.background)
                        .textFieldStyle(.roundedBorder)
                        .font(.system(size: 12, design: .monospaced))
                        .frame(width: 82)
                        .disabled(model.isBusy(key) || lock != nil)
                        .onSubmit { save() }
                }
                Spacer(minLength: 4)
                if dirty {
                    Button("Revert") {
                        draft = serverDraft
                        localError = nil
                    }
                    .controlSize(.small)
                    Button(model.isBusy(key) ? "Saving…" : "Save") { save() }
                        .buttonStyle(.borderedProminent).tint(K.accent)
                        .controlSize(.small)
                        .disabled(model.isBusy(key) || lock != nil)
                }
            }
            if let localError {
                Text(localError).font(.system(size: 11.5)).foregroundStyle(K.error)
            }
        }
        .onAppear {
            if !loaded {
                draft = serverDraft
                loaded = true
            }
        }
        .onChange(of: serverDraft) { _, next in
            draft = next
            localError = nil
        }
    }

    private func save() {
        let res = SettingsLive.validateAgingDraft(draft)
        guard let val = res.value else {
            localError = res.error
            return
        }
        localError = nil
        Task { _ = await model.change(key, SettingsLive.patchForDottedKey(key, value: val)) }
    }
}

private struct AdmissionSettingRow: View {
    let entry: JSON
    let label: String
    let help: String
    let lock: String?
    @Environment(SettingsModel.self) private var model
    @State private var draft = SettingsLive.ExecAdmissionDraft(submitPerS: "20", submitBurst: "100", queuedMax: "1000", queuedPerProject: "200")
    @State private var loaded = false
    @State private var localError: String?

    private var key: String { entry["key"].str ?? "execution.admission" }
    private var serverDraft: SettingsLive.ExecAdmissionDraft {
        SettingsLive.ExecAdmissionDraft.from(value: entry["value"], fallback: entry["default"])
    }
    private var dirty: Bool {
        draft.submitPerS.trimmingCharacters(in: .whitespacesAndNewlines) != serverDraft.submitPerS
            || draft.submitBurst.trimmingCharacters(in: .whitespacesAndNewlines) != serverDraft.submitBurst
            || draft.queuedMax.trimmingCharacters(in: .whitespacesAndNewlines) != serverDraft.queuedMax
            || draft.queuedPerProject.trimmingCharacters(in: .whitespacesAndNewlines) != serverDraft.queuedPerProject
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Described(title: label, text: help)
            Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 6) {
                GridRow {
                    field("Submits / sec", text: $draft.submitPerS)
                    field("Submit burst", text: $draft.submitBurst)
                }
                GridRow {
                    field("Max queued (total)", text: $draft.queuedMax)
                    field("Max queued / project", text: $draft.queuedPerProject)
                }
            }
            HStack(spacing: 8) {
                if let localError {
                    Text(localError).font(.system(size: 11.5)).foregroundStyle(K.error)
                }
                Spacer(minLength: 4)
                if dirty {
                    Button("Revert") {
                        draft = serverDraft
                        localError = nil
                    }
                    .controlSize(.small)
                    Button(model.isBusy(key) ? "Saving…" : "Save") { save() }
                        .buttonStyle(.borderedProminent).tint(K.accent)
                        .controlSize(.small)
                        .disabled(model.isBusy(key) || lock != nil)
                }
            }
        }
        .onAppear {
            if !loaded {
                draft = serverDraft
                loaded = true
            }
        }
        .onChange(of: serverDraft) { _, next in
            draft = next
            localError = nil
        }
    }

    private func field(_ title: String, text: Binding<String>) -> some View {
        HStack(spacing: 6) {
            Text(title).font(.system(size: 11.5)).foregroundStyle(.secondary)
            Spacer(minLength: 4)
            TextField("0", text: text)
                .textFieldStyle(.roundedBorder)
                .font(.system(size: 12, design: .monospaced))
                .frame(width: 78)
                .disabled(model.isBusy(key) || lock != nil)
                .onSubmit { save() }
        }
    }

    private func save() {
        let res = SettingsLive.validateAdmissionDraft(draft)
        guard let val = res.value else {
            localError = res.error
            return
        }
        localError = nil
        Task { _ = await model.change(key, SettingsLive.patchForDottedKey(key, value: val)) }
    }
}

private struct BoolSettingRow: View {
    let entry: JSON
    let label: String
    let help: String
    let lock: String?
    @Environment(SettingsModel.self) private var model

    var body: some View {
        let key = entry["key"].str ?? ""
        let val = entry["value"].bool
        Toggle(isOn: Binding(get: { val }, set: { next in
            guard next != val else { return }
            Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: next)) }
        })) {
            Described(title: label, text: help)
        }
        .disabled(model.isBusy(key) || lock != nil)
        .help(lock ?? "")
    }
}

private struct NumericSettingRow: View {
    let entry: JSON
    let label: String
    let help: String
    let lock: String?
    @Environment(SettingsModel.self) private var model
    @State private var draft = ""
    @State private var loaded = false
    @State private var localError: String?

    private var key: String { entry["key"].str ?? "" }
    private var kind: String { entry["type"]["kind"].str ?? "int" }

    private var serverText: String {
        let v = entry["value"]
        if v.isNull { return "" }
        if kind == "float", let d = v.double {
            return String(format: "%g", d)
        }
        return v.int.map(String.init) ?? v.str ?? ""
    }

    var body: some View {
        let minI = kind == "duration" ? (entry["type"]["min_s"].int ?? 0) : (entry["type"]["min"].int ?? 0)
        let maxI = kind == "duration" ? (entry["type"]["max_s"].int ?? 3600) : (entry["type"]["max"].int ?? 100)
        let minF = entry["type"]["min"].double ?? 0
        let maxF = entry["type"]["max"].double ?? 1
        let allowNull = entry["default"].isNull
        let isUsd = key.hasSuffix("_usd")
        let useStepper = kind == "int" && !allowNull && (maxI - minI) <= 25

        VStack(alignment: .leading, spacing: 4) {
            if useStepper {
                let current = entry["value"].int ?? minI
                LabeledContent {
                    Stepper(value: Binding(get: { current }, set: { v in
                        Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: v)) }
                    }), in: minI ... maxI) {
                        Text("\(current)").monospacedDigit()
                    }
                    .fixedSize()
                    .disabled(model.isBusy(key) || lock != nil)
                    .help(lock ?? "")
                } label: {
                    Described(title: label, text: help)
                }
            } else {
                LabeledContent {
                    HStack(spacing: 6) {
                        if isUsd {
                            Text("$").font(.system(size: 12)).foregroundStyle(.secondary)
                        }
                        TextField(label, text: $draft, prompt: allowNull ? Text("Off") : nil)
                            .labelsHidden()
                            .textFieldStyle(.roundedBorder)
                            .font(.system(size: 12.5, design: .monospaced))
                            .frame(width: 96)
                            .disabled(model.isBusy(key) || lock != nil)
                            .help(lock ?? "")
                            .onSubmit { apply(minI: minI, maxI: maxI, minF: minF, maxF: maxF) }
                        if kind == "duration" {
                            Text("s").font(.system(size: 12)).foregroundStyle(.secondary)
                        }
                        if draft.trimmingCharacters(in: .whitespaces) != serverText {
                            Button("Save") { apply(minI: minI, maxI: maxI, minF: minF, maxF: maxF) }
                                .controlSize(.small)
                                .disabled(model.isBusy(key) || lock != nil)
                        }
                    }
                } label: {
                    Described(title: label, text: rangeNote(minI: minI, maxI: maxI, minF: minF, maxF: maxF))
                }
            }
            if let localError {
                Text(localError).font(.system(size: 11.5)).foregroundStyle(K.error)
            }
        }
        .onAppear {
            if !loaded {
                draft = serverText
                loaded = true
            }
        }
        .onChange(of: serverText) { _, next in
            draft = next
            localError = nil
        }
    }

    private func rangeNote(minI: Int, maxI: Int, minF: Double, maxF: Double) -> String {
        if kind == "float" {
            return "\(help) (\(String(format: "%g", minF))–\(String(format: "%g", maxF)))"
        }
        if kind == "duration" {
            return "\(help) (\(minI)–\(maxI) s)"
        }
        return "\(help) (\(minI)–\(maxI))"
    }

    private func apply(minI: Int, maxI: Int, minF: Double, maxF: Double) {
        let t = draft.trimmingCharacters(in: .whitespacesAndNewlines)
        if t.isEmpty, entry["default"].isNull {
            localError = nil
            Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: nil)) }
            return
        }
        if kind == "float" {
            guard let d = Double(t), d.isFinite, d >= minF, d <= maxF else {
                localError = "Enter a number from \(String(format: "%g", minF)) to \(String(format: "%g", maxF))."
                return
            }
            localError = nil
            Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: d)) }
        } else {
            guard let n = Int(t), n >= minI, n <= maxI else {
                localError = "Enter a whole number from \(minI) to \(maxI)."
                return
            }
            localError = nil
            Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: n)) }
        }
    }
}

private struct ChoiceSettingRow: View {
    let entry: JSON
    let label: String
    let help: String
    let lock: String?
    @Environment(SettingsModel.self) private var model

    var body: some View {
        let key = entry["key"].str ?? ""
        let options = entry["type"]["options"].strings
        let allowNull = entry["default"].isNull
        let current = entry["value"].str ?? ""
        Picker(selection: Binding(get: { current }, set: { next in
            guard next != current else { return }
            let val: Any? = next.isEmpty ? nil : next
            Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: val)) }
        })) {
            if allowNull {
                Text("Default").tag("")
            }
            ForEach(options, id: \.self) { opt in
                Text(choiceTitle(opt)).tag(opt)
            }
        } label: {
            Described(title: label, text: help)
        }
        .fixedSize()
        .disabled(model.isBusy(key) || lock != nil)
        .help(lock ?? "")
    }

    private func choiceTitle(_ opt: String) -> String {
        switch opt {
        case "by_size": "By size"
        case "rex": "Rex"
        case "claude": "Claude Code"
        case "api": "Anthropic API"
        default: opt.replacingOccurrences(of: "_", with: " ").capitalized
        }
    }
}

private struct TextSettingRow: View {
    let entry: JSON
    let label: String
    let help: String
    let lock: String?
    let monospaced: Bool
    @Environment(SettingsModel.self) private var model
    @State private var draft = ""
    @State private var loaded = false

    private var key: String { entry["key"].str ?? "" }
    private var multiline: Bool { entry["type"]["multiline"].bool }
    private var serverText: String { entry["value"].str ?? "" }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if multiline {
                Described(title: label, text: help)
                Editor(text: $draft, placeholder: help, minHeight: 64, maxHeight: 160, onSubmit: { save() })
                    .padding(6)
                    .background(lock != nil ? K.recessed : K.main, in: RoundedRectangle(cornerRadius: 7))
                    .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(K.line2))
                    .disabled(lock != nil)
                    .opacity(lock != nil ? 0.65 : 1)
                    .help(lock ?? "")
                HStack {
                    Spacer()
                    if draft != serverText {
                        Button("Revert") { draft = serverText }.controlSize(.small)
                        Button("Save") { save() }
                            .controlSize(.small)
                            .disabled(model.isBusy(key) || lock != nil)
                    }
                }
            } else {
                LabeledContent {
                    HStack(spacing: 6) {
                        TextField(label, text: $draft, prompt: Text(entry["default"].str ?? "default"))
                            .labelsHidden()
                            .textFieldStyle(.roundedBorder)
                            .font(monospaced ? .system(size: 12, design: .monospaced) : .system(size: 12.5))
                            .frame(width: 220)
                            .disabled(model.isBusy(key) || lock != nil)
                            .help(lock ?? "")
                            .onSubmit { save() }
                        if draft.trimmingCharacters(in: .whitespacesAndNewlines) != serverText.trimmingCharacters(in: .whitespacesAndNewlines) {
                            Button("Save") { save() }
                                .controlSize(.small)
                                .disabled(model.isBusy(key) || lock != nil)
                        }
                    }
                } label: {
                    Described(title: label, text: help)
                }
            }
        }
        .onAppear {
            if !loaded {
                draft = serverText
                loaded = true
            }
        }
        .onChange(of: serverText) { _, next in
            draft = next
        }
    }

    private func save() {
        let t = draft.trimmingCharacters(in: .whitespacesAndNewlines)
        let val: Any? = (t.isEmpty && entry["default"].isNull) ? nil : t
        Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: val)) }
    }
}

private struct PathSettingRow: View {
    let entry: JSON
    let label: String
    let help: String
    let lock: String?
    @Environment(SettingsModel.self) private var model
    @State private var draft = ""
    @State private var loaded = false

    private var key: String { entry["key"].str ?? "" }
    private var isReviewGuideSlot: Bool {
        key.hasPrefix("review.guides.") || (key.hasPrefix("review.repos.") && key.contains(".guides."))
    }
    private var isDisabled: Bool { entry["value"] == .bool(false) }
    private var serverText: String { entry["value"].str ?? "" }

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            LabeledContent {
                HStack(spacing: 6) {
                    TextField(label, text: $draft, prompt: Text(isDisabled ? "Disabled" : "~/path/to/file"))
                        .labelsHidden()
                        .textFieldStyle(.roundedBorder)
                        .font(.system(size: 12, design: .monospaced))
                        .frame(width: 230)
                        .disabled(model.isBusy(key) || lock != nil)
                        .help(lock ?? "")
                        .onSubmit { save() }
                    if draft.trimmingCharacters(in: .whitespacesAndNewlines) != serverText.trimmingCharacters(in: .whitespacesAndNewlines) {
                        Button("Save") { save() }
                            .controlSize(.small)
                            .disabled(model.isBusy(key) || lock != nil)
                    }
                    if isReviewGuideSlot {
                        Button(isDisabled ? "Enable" : "Disable") {
                            Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: isDisabled ? nil : false)) }
                        }
                        .controlSize(.small)
                        .disabled(model.isBusy(key) || lock != nil)
                    }
                }
            } label: {
                Described(title: label, text: isDisabled ? "\(help) Currently disabled (false)." : help)
            }
        }
        .onAppear {
            if !loaded {
                draft = serverText
                loaded = true
            }
        }
        .onChange(of: entry["value"]) { _, _ in
            draft = serverText
        }
    }

    private func save() {
        let t = draft.trimmingCharacters(in: .whitespacesAndNewlines)
        let val: Any? = t.isEmpty ? nil : t
        Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: val)) }
    }
}

private struct ListSettingRow: View {
    let entry: JSON
    let label: String
    let help: String
    let lock: String?
    @Environment(SettingsModel.self) private var model
    @State private var newItem = ""

    private var key: String { entry["key"].str ?? "" }
    private var itemKind: String { entry["type"]["item"]["kind"].str ?? "text" }
    private var items: [JSON] { entry["value"].array }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Described(title: label, text: help)
            if itemKind == "agent" {
                agentListBody
            } else {
                stringListBody
            }
        }
    }

    private var agentListBody: some View {
        let isRepoReviewers = key.hasPrefix("review.repos.") && key.hasSuffix(".reviewers")
        let isReviewers = key == "review.reviewers" || isRepoReviewers
        let minItems = key == "review.reviewers" ? 1 : 0
        let maxItems = isReviewers ? 4 : 8
        let isInherited = isRepoReviewers && entry["value"].isNull
        return VStack(alignment: .leading, spacing: 6) {
            if isInherited {
                Text("Using global")
                    .font(.system(size: 12))
                    .foregroundStyle(.secondary)
            }
            ForEach(Array(items.enumerated()), id: \.offset) { idx, item in
                let agentId = item.str ?? item["agent"].str ?? "claude"
                let customName = item["name"].text
                HStack(spacing: 8) {
                    Picker("", selection: Binding(get: { agentId }, set: { next in
                        updateAgent(at: idx, to: next)
                    })) {
                        ForEach(reviewAgents, id: \.self) { a in Text(appName(a)).tag(a) }
                    }
                    .labelsHidden()
                    .frame(width: 150)
                    .disabled(model.isBusy(key) || lock != nil)
                    if let customName {
                        Text(customName)
                            .font(.system(size: 11.5, design: .monospaced))
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button {
                        removeItem(at: idx)
                    } label: {
                        Image(systemName: "minus.circle")
                    }
                    .buttonStyle(.borderless)
                    .disabled(items.count <= minItems || model.isBusy(key) || lock != nil)
                    .help(items.count <= minItems ? "At least \(minItems) reviewer is required" : "Remove")
                }
            }
            HStack(spacing: 8) {
                if items.count < maxItems {
                    Menu {
                        ForEach(reviewAgents, id: \.self) { a in
                            Button(appName(a)) { appendAgent(a) }
                        }
                    } label: {
                        Label("Add Agent", systemImage: "plus")
                    }
                    .controlSize(.small)
                    .fixedSize()
                    .disabled(model.isBusy(key) || lock != nil)
                    .help(lock ?? "")
                }
                if isRepoReviewers && !isInherited {
                    Button("Use global") {
                        Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: nil)) }
                    }
                    .buttonStyle(.borderless)
                    .controlSize(.small)
                    .disabled(model.isBusy(key) || lock != nil)
                }
            }
        }
    }

    private var stringListBody: some View {
        let strings = items.compactMap(\.str)
        let isPath = itemKind == "path"
        return VStack(alignment: .leading, spacing: 6) {
            if !strings.isEmpty {
                VStack(spacing: 0) {
                    ForEach(Array(strings.enumerated()), id: \.offset) { idx, s in
                        HStack(spacing: 8) {
                            Text(s)
                                .font(isPath ? .system(size: 12, design: .monospaced) : .system(size: 12.5))
                                .lineLimit(1)
                                .truncationMode(.middle)
                                .textSelection(.enabled)
                            Spacer()
                            Button {
                                var next = strings
                                next.remove(at: idx)
                                Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: next)) }
                            } label: {
                                Image(systemName: "minus.circle")
                            }
                            .buttonStyle(.borderless)
                            .disabled(model.isBusy(key) || lock != nil)
                        }
                        .padding(.horizontal, 8).padding(.vertical, 5)
                        if idx < strings.count - 1 { Divider().opacity(0.5) }
                    }
                }
                .background(K.main, in: RoundedRectangle(cornerRadius: 6))
                .overlay(RoundedRectangle(cornerRadius: 6).strokeBorder(K.line2))
            }
            HStack(spacing: 6) {
                TextField("Add", text: $newItem, prompt: Text(isPath ? "/path/to/folder" : "Add entry…"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .font(isPath ? .system(size: 12, design: .monospaced) : .system(size: 12.5))
                    .disabled(model.isBusy(key) || lock != nil)
                    .onSubmit { addString(strings) }
                Button("Add") { addString(strings) }
                    .controlSize(.small)
                    .disabled(newItem.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || model.isBusy(key) || lock != nil)
            }
        }
    }

    private func addString(_ current: [String]) {
        let t = newItem.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !t.isEmpty else { return }
        newItem = ""
        let next = current + [t]
        Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: next)) }
    }

    private func updateAgent(at index: Int, to agent: String) {
        var next: [Any] = items.map(\.any)
        guard next.indices.contains(index) else { return }
        if var dict = next[index] as? [String: Any] {
            dict["agent"] = agent
            next[index] = dict
        } else {
            next[index] = agent
        }
        Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: next)) }
    }

    private func appendAgent(_ agent: String) {
        var next: [Any] = items.map(\.any)
        let isReviewers = key == "review.reviewers" || (key.hasPrefix("review.repos.") && key.hasSuffix(".reviewers"))
        if isReviewers {
            let used = Set(items.compactMap { $0["name"].text ?? $0["agent"].text ?? $0.str })
            if used.contains(agent) {
                var n = 2
                while used.contains("\(agent)-\(n)") { n += 1 }
                next.append(["agent": agent, "name": "\(agent)-\(n)"])
            } else {
                next.append(agent)
            }
        } else {
            next.append(agent)
        }
        Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: next)) }
    }

    private func removeItem(at index: Int) {
        var next: [Any] = items.map(\.any)
        guard next.indices.contains(index) else { return }
        next.remove(at: index)
        let isRepoReviewers = key.hasPrefix("review.repos.") && key.hasSuffix(".reviewers")
        let value: Any? = (isRepoReviewers && next.isEmpty) ? nil : next
        Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: value)) }
    }
}

private struct AgentSettingRow: View {
    let entry: JSON
    let label: String
    let help: String
    let lock: String?
    @Environment(SettingsModel.self) private var model

    var body: some View {
        let key = entry["key"].str ?? ""
        let options = entry["type"]["options"].strings.isEmpty ? reviewAgents : entry["type"]["options"].strings
        let isOptionalOverride = entry["default"].isNull && (key.hasPrefix("review.repos.") || key.hasPrefix("build.repos."))
        let current = isOptionalOverride
            ? (entry["value"].str ?? entry["value"]["agent"].str ?? "")
            : (entry["value"].str ?? entry["value"]["agent"].str ?? "claude")
        Picker(selection: Binding(get: { current }, set: { next in
            guard next != current else { return }
            let val: Any? = (isOptionalOverride && next.isEmpty) ? nil : ["agent": next]
            Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: val)) }
        })) {
            if isOptionalOverride {
                Text("Global (inherit)").tag("")
            }
            ForEach(options, id: \.self) { a in Text(appName(a)).tag(a) }
        } label: {
            Described(title: label, text: help)
        }
        .fixedSize()
        .disabled(model.isBusy(key) || lock != nil)
        .help(lock ?? "")
    }
}

private struct AgentCfgSettingRow: View {
    let entry: JSON
    let label: String
    let help: String
    let lock: String?
    @Environment(SettingsModel.self) private var model
    @State private var expanded = false
    @State private var program = ""
    @State private var args: [String] = []
    @State private var extraArgs: [String] = []
    @State private var newArg = ""
    @State private var newExtraArg = ""
    @State private var loaded = false

    private var key: String { entry["key"].str ?? "" }

    private var summary: String {
        let v = entry["value"]
        var parts: [String] = []
        if let p = v["program"].text { parts.append(p) }
        let a = v["args"].strings
        if !a.isEmpty { parts.append("args: \(a.joined(separator: " "))") }
        let ea = v["extra_args"].strings
        if !ea.isEmpty { parts.append("extra: \(ea.joined(separator: " "))") }
        return parts.isEmpty ? "Default" : parts.joined(separator: " · ")
    }

    var body: some View {
        DisclosureGroup(isExpanded: $expanded) {
            VStack(alignment: .leading, spacing: 10) {
                LabeledContent("Program") {
                    TextField("Program", text: $program, prompt: Text("default command"))
                        .labelsHidden()
                        .textFieldStyle(.roundedBorder)
                        .font(.system(size: 12, design: .monospaced))
                        .frame(width: 240)
                        .disabled(lock != nil)
                }
                tokenList("Args (replaces defaults)", items: $args, input: $newArg, placeholder: "--flag")
                tokenList("Extra args (appended)", items: $extraArgs, input: $newExtraArg, placeholder: "-m / gpt-5.6")
                HStack {
                    Spacer()
                    Button("Save") { save() }
                        .controlSize(.small)
                        .buttonStyle(.borderedProminent).tint(K.accent)
                        .disabled(model.isBusy(key) || lock != nil)
                }
            }
            .padding(.top, 6)
        } label: {
            HStack {
                Described(title: label, text: help)
                Spacer(minLength: 8)
                Text(summary)
                    .font(.system(size: 11.5, design: .monospaced))
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.tail)
            }
        }
        .onAppear { syncFromEntry() }
        .onChange(of: entry["value"]) { _, _ in syncFromEntry() }
    }

    private func tokenList(_ title: String, items: Binding<[String]>, input: Binding<String>, placeholder: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title).font(.system(size: 11.5, weight: .medium)).foregroundStyle(.secondary)
            if !items.wrappedValue.isEmpty {
                HStack(spacing: 6) {
                    ForEach(Array(items.wrappedValue.enumerated()), id: \.offset) { idx, tok in
                        HStack(spacing: 4) {
                            Text(tok).font(.system(size: 11.5, design: .monospaced))
                            Button {
                                items.wrappedValue.remove(at: idx)
                            } label: {
                                Image(systemName: "xmark.circle.fill").font(.system(size: 11))
                            }
                            .buttonStyle(.plain)
                            .disabled(lock != nil)
                        }
                        .padding(.horizontal, 6).padding(.vertical, 2)
                        .background(K.recessed, in: RoundedRectangle(cornerRadius: 5))
                        .overlay(RoundedRectangle(cornerRadius: 5).strokeBorder(K.line2))
                    }
                }
            }
            HStack(spacing: 6) {
                TextField(title, text: input, prompt: Text(placeholder))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .font(.system(size: 12, design: .monospaced))
                    .disabled(lock != nil)
                    .onSubmit { appendToken(to: items, from: input) }
                Button("Add") { appendToken(to: items, from: input) }
                    .controlSize(.small)
                    .disabled(input.wrappedValue.trimmingCharacters(in: .whitespaces).isEmpty || lock != nil)
            }
        }
    }

    private func appendToken(to items: Binding<[String]>, from input: Binding<String>) {
        let t = input.wrappedValue.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !t.isEmpty else { return }
        items.wrappedValue.append(t)
        input.wrappedValue = ""
    }

    private func syncFromEntry() {
        let v = entry["value"]
        program = v["program"].str ?? ""
        args = v["args"].strings
        extraArgs = v["extra_args"].strings
        loaded = true
    }

    private func save() {
        let p = program.trimmingCharacters(in: .whitespacesAndNewlines)
        var obj: [String: Any] = [:]
        if !p.isEmpty { obj["program"] = p } else if entry["value"]["program"].exists { obj["program"] = NSNull() }
        if !args.isEmpty { obj["args"] = args } else if entry["value"]["args"].exists { obj["args"] = NSNull() }
        if !extraArgs.isEmpty { obj["extra_args"] = extraArgs } else if entry["value"]["extra_args"].exists { obj["extra_args"] = NSNull() }
        let val: Any? = obj.isEmpty ? nil : obj
        Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: val)) }
    }
}

private struct GenericPostRuleRow: View {
    let entry: JSON
    let label: String
    let help: String
    let lock: String?
    @Environment(SettingsModel.self) private var model
    @State private var editing = false

    private var key: String { entry["key"].str ?? "" }

    var body: some View {
        let v = entry["value"]
        let isFn = entry["lua_fn"].bool || v["$fn"].exists
        let allowNull = entry["default"].isNull
        let mode: String = {
            if isFn { return "fn" }
            if v.isNull { return allowNull ? "default" : "ask" }
            if let s = v.str { return s }
            if v["auto"].exists { return "rule" }
            return "ask"
        }()
        let subtitle: String = {
            if let note = entry["fn_note"].text {
                return "\(note.prefix(1).uppercased())\(note.dropFirst()). Pick Ask, Auto, or When… to replace it here."
            }
            return help
        }()
        VStack(alignment: .leading, spacing: 4) {
            Picker(selection: Binding(get: { mode }, set: { next in
                switch next {
                case "rule": editing = true
                case "default": Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: nil)) }
                case "ask", "auto": Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: next)) }
                default: break
                }
            })) {
                if allowNull { Text("Inherit").tag("default") }
                Text("Ask").tag("ask")
                Text("Auto").tag("auto")
                Text("When…").tag("rule")
            } label: {
                Described(title: label, text: subtitle)
            }
            .pickerStyle(.segmented)
            .fixedSize()
            .disabled(model.isBusy(key) || lock != nil)
            .help(lock ?? "")
            if mode == "rule" {
                Button("Edit the Rule…") { editing = true }
                    .buttonStyle(.link)
                    .font(.system(size: 11.5))
                    .disabled(lock != nil)
            }
        }
        .sheet(isPresented: $editing) {
            RuleEditor(slug: nil, rule: v["auto"], keyOverride: key)
        }
    }
}

private struct EffortRuleRow: View {
    let entry: JSON
    let label: String
    let help: String
    let lock: String?
    @Environment(SettingsModel.self) private var model
    @State private var editingTiers = false

    private var key: String { entry["key"].str ?? "" }
    private var levels: [String] {
        let fromSchema = entry["type"]["levels"].strings
        return fromSchema.isEmpty ? SettingsLive.effortLevels : fromSchema
    }

    var body: some View {
        let v = entry["value"]
        let isFn = entry["lua_fn"].bool || v["$fn"].exists
        let mode: String = {
            if isFn { return "fn" }
            if v.isNull || v == .bool(false) { return "default" }
            if v.str != nil { return "fixed" }
            if v["by_size"].exists { return "by_size" }
            return "default"
        }()
        let subtitle: String = {
            if let note = entry["fn_note"].text {
                return "\(note.prefix(1).uppercased())\(note.dropFirst()). Pick Default, Fixed, or By PR Size to set it here instead."
            }
            if mode == "by_size" {
                return "\(help) (\(bySizeSummary(v)))"
            }
            return help
        }()
        VStack(alignment: .leading, spacing: 5) {
            Picker(selection: Binding(get: { mode }, set: { next in
                switch next {
                case "default":
                    Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: nil)) }
                case "fixed":
                    let lvl = v.str ?? "high"
                    Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: lvl)) }
                case "by_size":
                    editingTiers = true
                default: break
                }
            })) {
                Text("Default").tag("default")
                Text("Fixed").tag("fixed")
                Text("By PR Size…").tag("by_size")
            } label: {
                Described(title: label, text: subtitle)
            }
            .pickerStyle(.segmented)
            .fixedSize()
            .disabled(model.isBusy(key) || lock != nil)
            .help(lock ?? "")

            if mode == "fixed" {
                let currentLevel = v.str ?? "high"
                HStack(spacing: 8) {
                    Text("Level").font(.system(size: 11.5)).foregroundStyle(.secondary)
                    Picker("Level", selection: Binding(get: { currentLevel }, set: { next in
                        guard next != currentLevel else { return }
                        Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: next)) }
                    })) {
                        ForEach(levels, id: \.self) { l in Text(l).tag(l) }
                    }
                    .labelsHidden()
                    .frame(width: 110)
                    .disabled(model.isBusy(key) || lock != nil)
                }
            } else if mode == "by_size" {
                Button("Edit Size Tiers…") { editingTiers = true }
                    .buttonStyle(.link)
                    .font(.system(size: 11.5))
                    .disabled(lock != nil)
            }
        }
        .sheet(isPresented: $editingTiers) {
            EffortRuleSheet(key: key, title: label, value: v, levels: levels)
        }
    }

    private func bySizeSummary(_ v: JSON) -> String {
        let tiers = v["by_size"].array.compactMap { t -> String? in
            guard let n = t["max_lines"].int, let l = t["level"].str else { return nil }
            return "≤\(n): \(l)"
        }
        let fb = v["default"].str ?? "high"
        return (tiers + ["else \(fb)"]).joined(separator: ", ")
    }
}

struct EffortRuleSheet: View {
    let key: String
    let title: String
    let value: JSON
    let levels: [String]
    @Environment(SettingsModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var tiers: [(id: UUID, maxLines: String, level: String)] = []
    @State private var fallback = "xhigh"
    @State private var problem: String?
    @State private var expectBase: [String: Any]?

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text("\(title) by PR size").font(.system(size: 14, weight: .semibold)).padding([.horizontal, .top], 20)
            Form {
                Section("Size tiers (changed lines)") {
                    ForEach($tiers, id: \.id) { $tier in
                        HStack(spacing: 8) {
                            Text("Up to").font(.system(size: 12)).foregroundStyle(.secondary)
                            TextField("Lines", text: $tier.maxLines, prompt: Text("200"))
                                .labelsHidden()
                                .textFieldStyle(.roundedBorder)
                                .font(.system(size: 12.5, design: .monospaced))
                                .frame(width: 80)
                            Text("lines →").font(.system(size: 12)).foregroundStyle(.secondary)
                            Picker("Level", selection: $tier.level) {
                                ForEach(levels, id: \.self) { l in Text(l).tag(l) }
                            }
                            .labelsHidden()
                            .frame(width: 110)
                            Spacer()
                            Button {
                                tiers.removeAll { $0.id == tier.id }
                            } label: {
                                Image(systemName: "minus.circle")
                            }
                            .buttonStyle(.borderless)
                            .disabled(tiers.count <= 1)
                        }
                    }
                    Button {
                        tiers.append((UUID(), "800", "high"))
                    } label: {
                        Label("Add Tier", systemImage: "plus")
                    }
                    .controlSize(.small)
                }
                Section("Larger PRs") {
                    Picker("Default level", selection: $fallback) {
                        ForEach(levels, id: \.self) { l in Text(l).tag(l) }
                    }
                }
                if let problem {
                    Text(problem).font(.system(size: 11.5)).foregroundStyle(K.error)
                }
                ErrorLine(key: key)
            }
            .formStyle(.grouped)
            .scrollDisabled(true)
            Text("Tiers are sorted from smallest to largest; the first tier with lines ≤ max_lines applies, else the default level.")
                .font(.system(size: 11.5)).foregroundStyle(.secondary).padding(.horizontal, 20)
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Save") { save() }
                    .buttonStyle(.borderedProminent).tint(K.accent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(model.isBusy(key))
            }
            .padding(20)
        }
        .frame(width: 480)
        .onAppear {
            model.errors[key] = nil
            model.conflicts[key] = nil
            expectBase = SettingsLive.captureExpect(schema: model.schema, keys: [key], fallback: NSNull())
            let existing = value["by_size"].array.compactMap { t -> (UUID, String, String)? in
                guard let n = t["max_lines"].int, let l = t["level"].str else { return nil }
                return (UUID(), String(n), l)
            }
            tiers = existing.isEmpty ? [(UUID(), "200", "medium"), (UUID(), "800", "high")] : existing
            fallback = value["default"].str ?? "xhigh"
        }
    }

    private func save() {
        let built = SettingsLive.effortRuleValue(
            mode: "by_size",
            fixed: "",
            tiers: tiers.map { ($0.maxLines, $0.level) },
            fallback: fallback,
        )
        guard let v = built.value else {
            problem = built.error
            return
        }
        problem = nil
        Task {
            if await model.change(key, SettingsLive.patchForDottedKey(key, value: v), expectOverride: expectBase) {
                dismiss()
            }
        }
    }
}

private struct GenericGatesRow: View {
    let entry: JSON
    let label: String
    let help: String
    let lock: String?
    @Environment(SettingsModel.self) private var model

    var body: some View {
        let key = entry["key"].str ?? "build.gates"
        let gateKeys = entry["type"]["keys"].strings
        let values = entry["value"].object ?? [:]
        VStack(alignment: .leading, spacing: 6) {
            Described(title: label, text: help)
            ForEach(gateKeys, id: \.self) { gk in
                let cur = values[gk]?.str ?? "ask"
                Picker(selection: Binding(get: { cur }, set: { next in
                    guard next != cur else { return }
                    Task { await model.change("\(key).\(gk)", SettingsLive.patchForDottedKey("\(key).\(gk)", value: next)) }
                })) {
                    Text("Ask").tag("ask")
                    Text("Auto").tag("auto")
                } label: {
                    Text(gk.replacingOccurrences(of: "_", with: " ").capitalized)
                }
                .pickerStyle(.segmented)
                .fixedSize()
                .disabled(model.isBusy("\(key).\(gk)") || lock != nil)
            }
        }
    }
}

private struct GenericChecksRow: View {
    let entry: JSON
    let label: String
    let help: String
    let lock: String?
    @Environment(SettingsModel.self) private var model
    @State private var adding = false
    @State private var newName = ""
    @State private var newRun = ""

    private var key: String { entry["key"].str ?? "" }

    var body: some View {
        let dict = entry["value"].object ?? [:]
        let names = dict.keys.sorted()
        VStack(alignment: .leading, spacing: 6) {
            Described(title: label, text: help)
            ForEach(names, id: \.self) { name in
                let c = dict[name] ?? .null
                let cmd = c.str ?? c["run"].str ?? ""
                HStack(spacing: 8) {
                    Text(name).font(.system(size: 12, weight: .medium, design: .monospaced))
                    Text(cmd).font(.system(size: 12, design: .monospaced)).foregroundStyle(.secondary).lineLimit(1)
                    Spacer()
                    Button {
                        Task { await model.change(key, SettingsLive.patchForDottedKey("\(key).\(name)", value: nil)) }
                    } label: {
                        Image(systemName: "minus.circle")
                    }
                    .buttonStyle(.borderless)
                    .disabled(model.isBusy(key) || lock != nil)
                }
            }
            if adding {
                HStack(spacing: 6) {
                    TextField("Name", text: $newName, prompt: Text("test"))
                        .labelsHidden().textFieldStyle(.roundedBorder).frame(width: 90)
                        .font(.system(size: 12, design: .monospaced))
                    TextField("Command", text: $newRun, prompt: Text("cargo test"))
                        .labelsHidden().textFieldStyle(.roundedBorder)
                        .font(.system(size: 12, design: .monospaced))
                    Button("Add") {
                        let n = newName.trimmingCharacters(in: .whitespaces)
                        let r = newRun.trimmingCharacters(in: .whitespaces)
                        guard SettingsPatch.validCheckName(n), !r.isEmpty else { return }
                        newName = ""
                        newRun = ""
                        adding = false
                        Task {
                            await model.change(key, SettingsLive.patchForDottedKey("\(key).\(n)", value: SettingsPatch.check(run: r, required: true, timeout: 1200)))
                        }
                    }
                    .controlSize(.small)
                    .disabled(lock != nil)
                }
            } else {
                Button { adding = true } label: { Label("Add Check", systemImage: "plus") }
                    .controlSize(.small)
                    .disabled(lock != nil)
            }
        }
    }
}

private struct PriceEntryItem: Identifiable {
    var id: String { "\(provider)/\(modelName)" }
    let provider: String
    let modelName: String
    let input: Double?
    let cacheRead: Double?
    let cacheWrite: Double?
    let output: Double?
    let cacheWrite1h: Double?
}

private struct PricesSettingRow: View {
    let entry: JSON
    let label: String
    let help: String
    let lock: String?
    @Environment(SettingsModel.self) private var model
    @State private var editing: PriceEntryItem?
    @State private var adding = false

    private var key: String { entry["key"].str ?? "prices" }

    private var rows: [PriceEntryItem] {
        var out: [PriceEntryItem] = []
        let providers = entry["value"].object ?? [:]
        for prov in providers.keys.sorted() {
            let models = providers[prov]?.object ?? [:]
            for m in models.keys.sorted() {
                let p = models[m] ?? .null
                out.append(PriceEntryItem(
                    provider: prov,
                    modelName: m,
                    input: p["input"].double,
                    cacheRead: p["cache_read"].double,
                    cacheWrite: p["cache_write"].double,
                    output: p["output"].double,
                    cacheWrite1h: p["cache_write_1h"].double,
                ))
            }
        }
        return out
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Described(title: label, text: help)
            if rows.isEmpty {
                Text("No overrides yet. Built-in provider prices are used.")
                    .font(.system(size: 11.5)).foregroundStyle(.secondary)
            } else {
                VStack(spacing: 0) {
                    ForEach(Array(rows.enumerated()), id: \.element.id) { idx, item in
                        HStack(spacing: 8) {
                            VStack(alignment: .leading, spacing: 1) {
                                Text("\(item.provider) / \(item.modelName)")
                                    .font(.system(size: 12, weight: .medium, design: .monospaced))
                                Text(priceSummary(item))
                                    .font(.system(size: 11, design: .monospaced))
                                    .foregroundStyle(.secondary)
                            }
                            Spacer()
                            Button("Edit") { editing = item }
                                .controlSize(.small)
                                .disabled(lock != nil)
                            Button {
                                Task { await model.change(key, ["prices": [item.provider: [item.modelName: NSNull()]]]) }
                            } label: {
                                Image(systemName: "minus.circle")
                            }
                            .buttonStyle(.borderless)
                            .disabled(model.isBusy(key) || lock != nil)
                        }
                        .padding(.horizontal, 8).padding(.vertical, 6)
                        if idx < rows.count - 1 { Divider().opacity(0.5) }
                    }
                }
                .background(K.main, in: RoundedRectangle(cornerRadius: 6))
                .overlay(RoundedRectangle(cornerRadius: 6).strokeBorder(K.line2))
            }
            Button { adding = true } label: { Label("Add Model Price…", systemImage: "plus") }
                .controlSize(.small)
                .disabled(lock != nil)
                .help(lock ?? "")
        }
        .sheet(isPresented: $adding) { PriceEditorSheet(existing: nil) }
        .sheet(item: $editing) { item in PriceEditorSheet(existing: item) }
    }

    private func priceSummary(_ item: PriceEntryItem) -> String {
        let fmt: (String, Double?) -> String? = { k, v in v.map { "\(k) $\(String(format: "%g", $0))" } }
        return [
            fmt("in", item.input),
            fmt("read", item.cacheRead),
            fmt("write", item.cacheWrite),
            fmt("out", item.output),
            fmt("1h", item.cacheWrite1h),
        ].compactMap { $0 }.joined(separator: " · ") + " / MTok"
    }
}

private struct PriceEditorSheet: View {
    let existing: PriceEntryItem?
    @Environment(SettingsModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var provider = "anthropic"
    @State private var modelName = ""
    @State private var input = ""
    @State private var cacheRead = ""
    @State private var cacheWrite = ""
    @State private var output = ""
    @State private var cacheWrite1h = ""
    @State private var problem: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text(existing == nil ? "Add model price ($ / million tokens)" : "Edit \(existing?.modelName ?? "") price")
                .font(.system(size: 14, weight: .semibold))
                .padding([.horizontal, .top], 20)
            Form {
                TextField("Provider", text: $provider, prompt: Text("anthropic"))
                    .disabled(existing != nil)
                    .font(.system(size: 12.5, design: .monospaced))
                TextField("Model", text: $modelName, prompt: Text("Opus 5.5"))
                    .disabled(existing != nil)
                    .font(.system(size: 12.5, design: .monospaced))
                TextField("Input ($/MTok)", text: $input, prompt: Text("4.0"))
                TextField("Cache read ($/MTok)", text: $cacheRead, prompt: Text("0.20"))
                TextField("Cache write ($/MTok)", text: $cacheWrite, prompt: Text("5.0"))
                TextField("Output ($/MTok)", text: $output, prompt: Text("20.0"))
                TextField("1h cache write (optional)", text: $cacheWrite1h, prompt: Text("optional"))
                if let problem {
                    Text(problem).font(.system(size: 11.5)).foregroundStyle(K.error)
                }
                ErrorLine(key: "prices")
            }
            .formStyle(.grouped)
            .scrollDisabled(true)
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Save") { save() }
                    .buttonStyle(.borderedProminent).tint(K.accent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(model.isBusy("prices"))
            }
            .padding(20)
        }
        .frame(width: 460)
        .onAppear {
            model.errors["prices"] = nil
            if let e = existing {
                provider = e.provider
                modelName = e.modelName
                input = e.input.map { String(format: "%g", $0) } ?? ""
                cacheRead = e.cacheRead.map { String(format: "%g", $0) } ?? ""
                cacheWrite = e.cacheWrite.map { String(format: "%g", $0) } ?? ""
                output = e.output.map { String(format: "%g", $0) } ?? ""
                cacheWrite1h = e.cacheWrite1h.map { String(format: "%g", $0) } ?? ""
            }
        }
    }

    private func save() {
        let p = provider.trimmingCharacters(in: .whitespacesAndNewlines)
        let m = modelName.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !p.isEmpty, !m.isEmpty else {
            problem = "Provider and model name are required."
            return
        }
        var obj: [String: Any] = [:]
        for (k, raw) in [("input", input), ("cache_read", cacheRead), ("cache_write", cacheWrite), ("output", output), ("cache_write_1h", cacheWrite1h)] {
            let t = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            if t.isEmpty { continue }
            guard let n = Double(t), n.isFinite, n >= 0, n <= 10_000 else {
                problem = "\(k) must be a number from 0 to 10000."
                return
            }
            obj[k] = n
        }
        guard !obj.isEmpty else {
            problem = "Enter at least one price field."
            return
        }
        problem = nil
        Task {
            if await model.change("prices", ["prices": [p: [m: obj]]]) { dismiss() }
        }
    }
}

private struct DocSettingRow: View {
    let entry: JSON
    let label: String
    let help: String
    @AppStorage("settingsTab") private var tab = "general"

    var body: some View {
        let count = entry["value"].array.count
        LabeledContent {
            HStack(spacing: 8) {
                Text("\(count) file\(count == 1 ? "" : "s")")
                    .font(.system(size: 12)).foregroundStyle(.secondary)
                Button("Open in Guides & Briefs") { tab = "guides" }
                    .controlSize(.small)
            }
        } label: {
            Described(title: label, text: help)
        }
    }
}

private struct SecretSettingRow: View {
    let entry: JSON
    let label: String
    let help: String
    @Environment(SettingsModel.self) private var model
    @State private var draft = ""
    @State private var busy = false
    @State private var error: String?

    private var key: String { entry["key"].str ?? "" }
    private var secretName: String {
        switch key {
        case "linear.api_key": "linear"
        case "memory.anthropic_key": "anthropic"
        default: key.split(separator: ".").last.map(String.init) ?? key
        }
    }

    var body: some View {
        let configured = entry["value"]["configured"].bool
        let source = entry["value"]["source"].str ?? "none"
        let envVar = entry["locked_by"].text ?? model.setup?["secrets"][secretName]["locked_by"].text ?? entry["env"].text
        let disabledReason = SettingsLive.secretDisabledReason(entry: entry, setup: model.setup, secretName: secretName)
        let footerReason = SettingsLive.secretFooterReason(entry: entry, setup: model.setup, secretName: secretName)
        let locked = disabledReason != nil
        let noteText = source == "env"
            ? "Takes precedence over the Keychain."
            : "Kept in your login Keychain; never shown again."
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .top, spacing: 8) {
                Described(title: label, text: noteText)
                Spacer(minLength: 8)
                if source == "env", let envVar {
                    EnvLockBadge(reason: "Set by \(envVar)")
                } else {
                    Chip(
                        text: configured ? "Saved in Keychain" : "Not set",
                        color: configured ? K.working : K.faint,
                    )
                }
            }
            if let footerReason {
                Label(footerReason, systemImage: "lock.fill")
                    .font(.system(size: 11.5))
                    .foregroundStyle(.secondary)
            } else if !locked {
                HStack(spacing: 6) {
                    SecureField(configured ? "Enter new key to replace…" : "Paste API key…", text: $draft)
                        .textFieldStyle(.roundedBorder)
                        .disabled(locked || busy)
                        .onSubmit { save() }
                    Button(busy ? "Saving…" : "Save") { save() }
                        .controlSize(.small)
                        .disabled(draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || locked || busy)
                    if configured, source == "keychain" {
                        Button("Clear", role: .destructive) { clear() }
                            .controlSize(.small)
                            .disabled(locked || busy)
                    }
                }
            }
            if let error {
                Label(error, systemImage: "exclamationmark.triangle.fill")
                    .font(.system(size: 11.5))
                    .foregroundStyle(K.error)
                    .textSelection(.enabled)
            }
        }
    }

    private func save() {
        let trimmed = draft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !busy else { return }
        busy = true
        error = nil
        Task {
            do {
                _ = try await model.setSecret(name: secretName, value: trimmed, clear: false)
                draft = ""
                Store.shared.toast("Saved \(label) to Keychain")
            } catch {
                self.error = Store.words(error)
            }
            busy = false
        }
    }

    private func clear() {
        guard !busy else { return }
        busy = true
        error = nil
        Task {
            do {
                _ = try await model.setSecret(name: secretName, value: nil, clear: true)
                draft = ""
                Store.shared.toast("Cleared \(label)")
            } catch {
                self.error = Store.words(error)
            }
            busy = false
        }
    }
}

private struct LuaFileSettingRow: View {
    let entry: JSON
    let label: String
    let help: String
    @State private var viewing = false
    @State private var showingHistory = false

    private var fileName: String {
        entry["value"]["file"].str ?? (entry["key"].str == "lua.build" ? "build.lua" : "review.lua")
    }

    var body: some View {
        let exists = entry["value"]["exists"].bool
        let reason = entry["readonly_reason"].text
        VStack(alignment: .leading, spacing: 4) {
            LabeledContent {
                HStack(spacing: 8) {
                    Text(exists ? "On disk" : "Not created")
                        .font(.system(size: 11.5)).foregroundStyle(.secondary)
                    Button("History…") { showingHistory = true }
                        .controlSize(.small)
                    Button("View \(fileName)…") { viewing = true }
                        .controlSize(.small)
                }
            } label: {
                Described(title: label, text: help)
            }
            if let reason {
                Text(reason).font(.system(size: 11)).foregroundStyle(.secondary)
            }
        }
        .sheet(isPresented: $viewing) { LuaEditorSheet(file: fileName) }
        .sheet(isPresented: $showingHistory) { SettingsHistorySheet(file: fileName) }
    }
}

private struct SavedViewsSettingRow: View {
    let entry: JSON
    let label: String
    let help: String
    let lock: String?
    @Environment(SettingsModel.self) private var model

    private var key: String { entry["key"].str ?? "ui.views" }
    private var views: [JSON] { entry["value"].array }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Described(title: label, text: help)
            if views.isEmpty {
                Text("No custom saved views yet. Built-in starter views are always available.")
                    .font(.system(size: 11.5))
                    .foregroundStyle(.secondary)
            } else {
                VStack(alignment: .leading, spacing: 5) {
                    ForEach(Array(views.enumerated()), id: \.offset) { idx, view in
                        let id = view["id"].str ?? "\(idx)"
                        let name = view["name"].text ?? id
                        HStack(spacing: 8) {
                            Text(name)
                                .font(.system(size: 12, weight: .medium))
                            Text(id)
                                .font(.system(size: 11, design: .monospaced))
                                .foregroundStyle(.secondary)
                            Text(summary(view))
                                .font(.system(size: 11, design: .monospaced))
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                                .truncationMode(.tail)
                            Spacer(minLength: 4)
                            Button("Remove") {
                                remove(id: id)
                            }
                            .buttonStyle(.link)
                            .font(.system(size: 11.5))
                            .disabled(model.isBusy(key) || lock != nil)
                            .help(lock ?? "Remove saved view \(name)")
                        }
                    }
                }
            }
        }
    }

    private func summary(_ view: JSON) -> String {
        var parts: [String] = []
        let f = view["filters"]
        if let repo = f["repo"].text { parts.append("repo:\(repo)") }
        if let session = f["session"].text { parts.append("session:\(session)") }
        if let runtime = f["runtime"].text { parts.append("runtime:\(runtime)") }
        if let proto = f["protocol"].text { parts.append("protocol:\(proto)") }
        let statuses = f["status"].strings
        if !statuses.isEmpty { parts.append("status:\(statuses.joined(separator: ","))") }
        if f["needs_me"].bool { parts.append("needs me") }
        if f["stalled"].bool { parts.append("stalled") }
        if let gb = view["group_by"].text { parts.append("group:\(gb)") }
        return parts.isEmpty ? "All dockets" : parts.joined(separator: " · ")
    }

    private func remove(id: String) {
        let remaining = views.filter { $0["id"].str != id }.map(\.any)
        Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: remaining)) }
    }
}

// ---- add repo sheet ----

struct AddRepoSheet: View {
    let added: (String) -> Void
    @Environment(SettingsModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var slug = ""
    @State private var checkout = ""
    @State private var forBuild = true
    @State private var forReview = true
    @State private var localError: String?

    var body: some View {
        let trimmedSlug = slug.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedPath = checkout.trimmingCharacters(in: .whitespacesAndNewlines)
        let slugValid = trimmedSlug.split(separator: "/").count == 2 && !trimmedSlug.contains(where: \.isWhitespace)
        VStack(alignment: .leading, spacing: 0) {
            Text("Add a repo").font(.system(size: 14, weight: .semibold)).padding([.horizontal, .top], 20)
            Form {
                TextField("GitHub repo", text: $slug, prompt: Text("owner/name"))
                    .font(.system(size: 12.5, design: .monospaced))
                HStack(spacing: 6) {
                    TextField(Store.shared.hub.isLocalHub ? "Local checkout" : "Checkout on hub", text: $checkout, prompt: Text("~/code/repo"))
                        .font(.system(size: 12.5, design: .monospaced))
                    if Store.shared.hub.isLocalHub {
                        Button("Choose…") { pickFolder() }.controlSize(.small)
                    }
                }
                Toggle("Enable for Build", isOn: $forBuild)
                Toggle("Enable for Review", isOn: $forReview)
                if let localError {
                    Text(localError).font(.system(size: 11.5)).foregroundStyle(K.error)
                }
                ErrorLine(key: "repo.add")
            }
            .formStyle(.grouped)
            .scrollDisabled(true)
            Text(Store.shared.hub.isLocalHub ? "The checkout must be an existing git repository on this Mac." : "Enter the path to an existing git checkout on the remote hub.")
                .font(.system(size: 11.5)).foregroundStyle(.secondary).padding(.horizontal, 20)
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button(model.isBusy("repo.add") ? "Adding…" : "Add Repo") { save() }
                    .buttonStyle(.borderedProminent).tint(K.accent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(!slugValid || trimmedPath.isEmpty || (!forBuild && !forReview) || model.isBusy("repo.add"))
            }
            .padding(20)
        }
        .frame(width: 480)
        .onAppear {
            model.errors["repo.add"] = nil
            model.conflicts["repo.add"] = nil
        }
    }

    private func pickFolder() {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.allowsMultipleSelection = false
        panel.prompt = "Select Checkout"
        if panel.runModal() == .OK, let url = panel.url {
            checkout = shortPath(url.path)
        }
    }

    private func save() {
        let s = slug.trimmingCharacters(in: .whitespacesAndNewlines)
        let c = checkout.trimmingCharacters(in: .whitespacesAndNewlines)
        guard s.split(separator: "/").count == 2 else {
            localError = "Use owner/name, like acme/api."
            return
        }
        guard forBuild || forReview else {
            localError = "Enable Build, Review, or both."
            return
        }
        localError = nil
        var patch: [String: Any] = [:]
        if forBuild {
            patch = SettingsPatch.merge(patch, SettingsPatch.make("build", ["repos", s, "checkout"], c))
        }
        if forReview {
            patch = SettingsPatch.merge(patch, SettingsPatch.make("review", ["repos", s, "checkout"], c))
        }
        Task {
            if await model.change("repo.add", patch) {
                added(s)
                dismiss()
            }
        }
    }
}

// ---- lua editor sheet ----

struct LuaEditorSheet: View {
    let file: String
    @Environment(SettingsModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var loaded: JSON?
    @State private var error: String?
    @State private var handledEventSeq = 0
    @State private var showingHistory = false

    private var saved: String { loaded?["text"].str ?? "" }
    private var rawPath: String { loaded?["path"].str ?? "~/.config/wheelhouse/\(file)" }
    private var reason: String { loaded?["readonly_reason"].text ?? "Reaches outside the wall: edit \(file) yourself." }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                VStack(alignment: .leading, spacing: 2) {
                    Text(file).font(.system(size: 14, weight: .semibold))
                    Text(rawPath)
                        .font(.system(size: 11, design: .monospaced))
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                }
                Spacer()
                Button(Store.shared.hub.isLocalHub ? "Open in your editor" : "Copy path") { openLocally() }
                    .controlSize(.small)
                    .disabled(loaded?["exists"].bool == false)
                    .help(Store.shared.hub.isLocalHub ? "Open \(file) in your default editor" : "Remote hub path — copy path to clipboard")
                Button("History…") { showingHistory = true }.controlSize(.small)
                Button("Close") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            .padding(16)
            Divider()
            Group {
                if loaded == nil, error == nil {
                    ProgressView().controlSize(.small).frame(maxWidth: .infinity, maxHeight: .infinity)
                } else if loaded?["exists"].bool == false {
                    ContentUnavailableView("\(file) not created yet", systemImage: "doc.text", description: Text(rawPath))
                } else {
                    ScrollView {
                        Text(saved)
                            .font(.system(size: 12.5, design: .monospaced))
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .textSelection(.enabled)
                            .padding(16)
                    }
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            Divider()
            VStack(alignment: .leading, spacing: 6) {
                if let error {
                    Label(error, systemImage: "exclamationmark.triangle.fill")
                        .font(.system(size: 11.5)).foregroundStyle(K.error)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                }
                HStack(spacing: 8) {
                    Text("\(reason) Changes made on disk update here automatically.")
                        .font(.system(size: 11)).foregroundStyle(.secondary)
                    Spacer()
                    Button("Reload") { Task { await load() } }
                }
            }
            .controlSize(.small)
            .padding(.horizontal, 16).padding(.vertical, 12)
        }
        .frame(width: 720, height: 520)
        .task {
            handledEventSeq = model.lastEventSeq
            await load()
        }
        .onChange(of: model.lastEventSeq) { _, _ in
            let batch = model.eventsSince(handledEventSeq)
            handledEventSeq = batch.lastSeq
            if SettingsLive.luaChanged(file: file, in: batch.changed) || batch.reconnected {
                Task { await load() }
            }
        }
        .sheet(isPresented: $showingHistory) { SettingsHistorySheet(file: file) }
    }

    private func load() async {
        do {
            loaded = try await model.readLua(file)
            error = nil
        } catch {
            self.error = Store.words(error)
        }
    }

    private func openLocally() {
        guard Store.shared.hub.isLocalHub else {
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(rawPath, forType: .string)
            Store.shared.toast("Copied remote path \(rawPath)")
            return
        }
        let expanded = (rawPath as NSString).expandingTildeInPath
        NSWorkspace.shared.open(URL(fileURLWithPath: expanded))
    }
}

// ---- review.lua migration sheet ----

struct MigrateSheet: View {
    @Environment(SettingsModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var preview: JSON?
    @State private var loading = true
    @State private var applying = false
    @State private var error: String?
    @State private var needsRefresh = false

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Move review.lua data to settings.json").font(.system(size: 14, weight: .semibold))
                    Text("Copies pure data from review.lua into settings.json, backs up both files to .history/, and keeps Lua functions intact.")
                        .font(.system(size: 11.5)).foregroundStyle(.secondary)
                }
                Spacer()
                Button("Close") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            .padding(18)
            Divider()
            Group {
                if loading {
                    ProgressView().controlSize(.small).frame(maxWidth: .infinity, maxHeight: .infinity)
                } else if let p = preview {
                    ScrollView {
                        VStack(alignment: .leading, spacing: 12) {
                            if !p["lua_exists"].bool {
                                Text("No review.lua file was found. Nothing to move.")
                                    .font(.system(size: 12.5)).foregroundStyle(.secondary)
                            } else if p["nothing_to_move"].bool {
                                Text("Nothing left to move: all review.lua data is already in settings.json.")
                                    .font(.system(size: 12.5)).foregroundStyle(.secondary)
                            } else {
                                let keys = p["keys"].strings
                                VStack(alignment: .leading, spacing: 4) {
                                    Text("Keys moving to settings.json (\(keys.count))")
                                        .font(.system(size: 12, weight: .semibold))
                                    Text(keys.joined(separator: ", "))
                                        .font(.system(size: 11.5, design: .monospaced))
                                        .foregroundStyle(.secondary)
                                        .textSelection(.enabled)
                                }
                                VStack(alignment: .leading, spacing: 4) {
                                    Text("Settings patch preview").font(.system(size: 12, weight: .semibold))
                                    Text(p["settings_patch"].pretty)
                                        .font(.system(size: 11.5, design: .monospaced))
                                        .frame(maxWidth: .infinity, alignment: .leading)
                                        .padding(10)
                                        .background(K.recessed, in: RoundedRectangle(cornerRadius: 7))
                                        .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(K.line2))
                                        .textSelection(.enabled)
                                }
                                Text("Review pauses briefly while writing, both files are backed up to .history/, and review.lua keeps its entries behind a comment so an older hub still works.")
                                    .font(.system(size: 11.5)).foregroundStyle(.secondary)
                            }
                            let fns = p["functions"].strings
                            if !fns.isEmpty {
                                VStack(alignment: .leading, spacing: 4) {
                                    Text("Lua functions staying in review.lua").font(.system(size: 12, weight: .semibold))
                                    Text(fns.joined(separator: ", "))
                                        .font(.system(size: 11.5, design: .monospaced))
                                        .foregroundStyle(K.blocked)
                                }
                            }
                        }
                        .padding(18)
                    }
                } else {
                    Text(error ?? "Unable to preview migration.")
                        .foregroundStyle(K.error)
                        .padding(18)
                        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            if let error {
                Divider()
                HStack(spacing: 8) {
                    Label(error, systemImage: "exclamationmark.triangle.fill")
                        .font(.system(size: 11.5)).foregroundStyle(K.error)
                        .textSelection(.enabled)
                    Spacer()
                    if needsRefresh {
                        Button("Refresh Preview") { Task { await loadPreview() } }.controlSize(.small)
                    }
                }
                .padding(.horizontal, 18).padding(.vertical, 8)
            }
            Divider()
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }
                let canApply = preview?["lua_exists"].bool == true && preview?["nothing_to_move"].bool == false
                Button(applying ? "Moving…" : "Move to settings.json") { apply() }
                    .buttonStyle(.borderedProminent).tint(K.accent)
                    .disabled(!canApply || applying || loading)
            }
            .padding(16)
        }
        .frame(width: 620, height: 460)
        .task { await loadPreview() }
    }

    private func loadPreview() async {
        loading = true
        error = nil
        needsRefresh = false
        do {
            preview = try await model.migratePreview()
        } catch {
            self.error = Store.words(error)
        }
        loading = false
    }

    private func apply() {
        guard let p = preview, !applying else { return }
        let sBase = p["settings_base"].str ?? ""
        let lBase = p["lua_base"].str ?? ""
        applying = true
        error = nil
        Task {
            do {
                let res = try await model.migrateApply(settingsBase: sBase, luaBase: lBase)
                let count = res["keys"].array.count
                Store.shared.toast("Moved \(count) review.lua setting\(count == 1 ? "" : "s") to settings.json")
                dismiss()
            } catch let e as HubError {
                self.error = Store.words(e)
                if e.status == 409 { needsRefresh = true }
            } catch {
                self.error = Store.words(error)
            }
            applying = false
        }
    }
}

// ---- memory settings tab ----

struct MemorySettings: View {
    @Environment(SettingsModel.self) private var model
    @State private var downloading = false
    @State private var modelError: String?

    var body: some View {
        let memEntries = model.schemaEntries(section: "Memory")
        let memSetup = model.setup?["memory"] ?? .null
        let modelInstalled = memSetup["model_installed"].bool
        let modelDownloading = memSetup["model_downloading"].bool || downloading
        let modelName = memSetup["model"].text ?? "bge-small-en-v1.5"
        let modelDir = memSetup["model_dir"].text
        let remoteError = memSetup["model_error"].text

        Form {
            ConfigProblems()
            Section {
                LabeledContent {
                    HStack(spacing: 8) {
                        if modelDownloading {
                            ProgressView().controlSize(.small)
                            Text("Downloading…").font(.system(size: 12)).foregroundStyle(.secondary)
                        } else if modelInstalled {
                            Chip(text: "Installed", color: K.working)
                        } else {
                            Button("Download Model") { downloadModel() }
                                .controlSize(.small)
                        }
                    }
                } label: {
                    Described(
                        title: "Embedding model (\(modelName))",
                        text: modelDir.map { "Stored in \($0) for local semantic memory matching." } ?? "Local embedding model used to rank memories by meaning.",
                    )
                }
                if let err = modelError ?? remoteError {
                    Label(err, systemImage: "exclamationmark.triangle.fill")
                        .font(.system(size: 11.5)).foregroundStyle(K.error)
                        .textSelection(.enabled)
                }
            } header: {
                Text("Local embedding model")
            }
            if !memEntries.isEmpty {
                Section("Memory settings") {
                    ForEach(memEntries, id: \.["key"].str) { entry in
                        RegistryEntryRow(entry: entry)
                    }
                }
            }
            WhereItLives()
        }
        .formStyle(.grouped)
        .frame(width: 660, height: 680)
        .task { await model.load() }
    }

    private func downloadModel() {
        guard !downloading else { return }
        downloading = true
        modelError = nil
        Task {
            do {
                _ = try await model.setupAction("/api/setup/memory/model", body: ["action": "install"])
                Store.shared.toast("Started downloading embedding model")
            } catch {
                modelError = Store.words(error)
            }
            downloading = false
        }
    }
}

// ---- setup, lua/migration, and read-only hub sections ----

struct SetupHubSections: View {
    @Environment(SettingsModel.self) private var model
    @State private var busyAction: String?
    @State private var actionErrors: [String: String] = [:]
    @State private var migrating = false

    private static let knownSections: Set<String> = [
        "Review", "Build", "Agents", "Memory", "Notifications",
        "Costs", "Guides", "Lua", "Setup", "Hub", "Display",
    ]

    var body: some View {
        let setup = model.setup ?? .null
        let setupEntries = model.schemaEntries(section: "Setup")
        let luaEntries = model.schemaEntries(section: "Lua")
        let hubSplit = SettingsLive.splitHubEntries(model.schemaEntries(section: "Hub"))
        let extraSecs = model.extraSections(excluding: Self.knownSections)

        Section("Setup") {
            ForEach(setupEntries, id: \.["key"].str) { entry in
                RegistryEntryRow(entry: entry)
            }
            hooksRow(setup["hooks"])
            skillRow(setup["skill"])
            powerRow(setup["power"])
            tailnetRow(setup["tailnet"])
            teamRow(setup["team"])
            panesRow(setup["panes"].array)
        }

        Section("Lua & Migration") {
            ForEach(luaEntries, id: \.["key"].str) { entry in
                RegistryEntryRow(entry: entry)
            }
            LabeledContent {
                Button("Move review.lua data to settings.json…") { migrating = true }
                    .controlSize(.small)
                    .disabled(!model.luaExists("review"))
                    .help(model.luaExists("review") ? "Preview and move review.lua data into settings.json" : "No review.lua file on disk")
            } label: {
                Described(
                    title: "One-time migration",
                    text: "Moves pure data from review.lua into settings.json while keeping Lua functions and backups intact.",
                )
            }
        }
        .sheet(isPresented: $migrating) { MigrateSheet() }

        if !hubSplit.editable.isEmpty {
            Section {
                ForEach(hubSplit.editable, id: \.["key"].str) { entry in
                    RegistryEntryRow(entry: entry)
                }
            } header: {
                Text("Hub & Fleet")
            } footer: {
                Text("Saved in settings.json. Node id and Docket prefix take effect on restart.")
                    .font(.system(size: 11.5)).foregroundStyle(.secondary)
            }
        }

        if !hubSplit.readOnly.isEmpty {
            Section {
                ForEach(hubSplit.readOnly, id: \.["key"].str) { entry in
                    RegistryEntryRow(entry: entry)
                }
            } header: {
                Text("Hub environment")
            } footer: {
                Text("Read-only startup environment variables. Changes take effect after restarting the hub.")
                    .font(.system(size: 11.5)).foregroundStyle(.secondary)
            }
        }

        ForEach(extraSecs, id: \.self) { sec in
            let items = model.schemaEntries(section: sec)
            if !items.isEmpty {
                Section(sec) {
                    ForEach(items, id: \.["key"].str) { entry in
                        RegistryEntryRow(entry: entry)
                    }
                }
            }
        }
    }

    private func hooksRow(_ h: JSON) -> some View {
        let installed = h["installed"].bool
        let complete = h["claude"].bool && h["agy"].bool && (!h["pi_present"].bool || h["pi"].bool)
        let disabledReason = SettingsLive.setupDisabledReason(in: model.setup, path: ["hooks"])
        let details = [
            h["claude"].bool ? "Claude Code" : nil,
            h["agy"].bool ? "Antigravity" : nil,
            h["pi"].bool ? "Pi" : nil,
        ].compactMap { $0 }
        let desc = details.isEmpty ? "Not installed in agent configs yet." : "Installed for \(details.joined(separator: ", "))."
        return VStack(alignment: .leading, spacing: 4) {
            LabeledContent {
                HStack(spacing: 6) {
                    if !installed || !complete {
                        Button(busyAction == "hooks.install" ? "Installing…" : installed ? "Reinstall" : "Install") {
                            runSetup("hooks.install", path: "/api/setup/hooks", body: ["action": "install"], toast: "Installed agent hooks")
                        }
                        .controlSize(.small)
                        .disabled(busyAction != nil || disabledReason != nil)
                        .help(disabledReason ?? "Install Wheelhouse hooks into Claude Code, Antigravity, and Pi")
                    }
                    if installed {
                        Button(busyAction == "hooks.remove" ? "Removing…" : "Remove") {
                            runSetup("hooks.remove", path: "/api/setup/hooks", body: ["action": "remove"], toast: "Removed agent hooks")
                        }
                        .controlSize(.small)
                        .disabled(busyAction != nil || disabledReason != nil)
                        .help(disabledReason ?? "Remove Wheelhouse hooks from agent configs")
                    }
                }
            } label: {
                Described(title: "Agent hooks", text: desc)
            }
            if let disabledReason {
                Label(disabledReason, systemImage: "lock.fill").font(.system(size: 11.5)).foregroundStyle(.secondary)
            }
            if let err = actionErrors["hooks"] {
                Label(err, systemImage: "exclamationmark.triangle.fill").font(.system(size: 11.5)).foregroundStyle(K.error)
            }
        }
    }

    private func skillRow(_ s: JSON) -> some View {
        let installed = s["installed"].bool
        let disabledReason = SettingsLive.setupDisabledReason(in: model.setup, path: ["skill"])
        let pathDesc = s["path"].text.map { installed ? "Installed at \($0)." : "Not installed (\($0))." } ?? (installed ? "Installed." : "Not installed.")
        return VStack(alignment: .leading, spacing: 4) {
            LabeledContent {
                HStack(spacing: 6) {
                    if !installed {
                        Button(busyAction == "skill.install" ? "Installing…" : "Install") {
                            runSetup("skill.install", path: "/api/setup/skill", body: ["action": "install"], toast: "Installed Wheelhouse skill")
                        }
                        .controlSize(.small)
                        .disabled(busyAction != nil || disabledReason != nil)
                        .help(disabledReason ?? "Install the Wheelhouse SKILL.md for coding agents")
                    }
                    if installed {
                        Button(busyAction == "skill.remove" ? "Removing…" : "Remove") {
                            runSetup("skill.remove", path: "/api/setup/skill", body: ["action": "remove"], toast: "Removed Wheelhouse skill")
                        }
                        .controlSize(.small)
                        .disabled(busyAction != nil || disabledReason != nil)
                        .help(disabledReason ?? "Remove the Wheelhouse skill")
                    }
                }
            } label: {
                Described(title: "Wheelhouse skill", text: pathDesc)
            }
            if let disabledReason {
                Label(disabledReason, systemImage: "lock.fill").font(.system(size: 11.5)).foregroundStyle(.secondary)
            }
            if let err = actionErrors["skill"] {
                Label(err, systemImage: "exclamationmark.triangle.fill").font(.system(size: 11.5)).foregroundStyle(K.error)
            }
        }
    }

    /// What the hub holds for `power.keep_awake`; the toggles are the
    /// registry rows above.
    @ViewBuilder
    private func powerRow(_ p: JSON) -> some View {
        if let pill = SettingsLive.powerPill(p) {
            VStack(alignment: .leading, spacing: 4) {
                LabeledContent {
                    Text(pill.text)
                        .font(.system(size: 11.5, weight: .medium))
                        .foregroundStyle(pill.warn ? K.blocked : p["holding"].bool ? K.working : K.muted)
                } label: {
                    Described(title: "Keep awake", text: p["note"].text ?? "")
                }
                if let env = p["locked_by"].text {
                    Label("Set by \(env): change it there and restart the hub.", systemImage: "lock.fill")
                        .font(.system(size: 11.5)).foregroundStyle(.secondary)
                }
            }
        }
    }

    private func tailnetRow(_ t: JSON) -> some View {
        let installed = t["installed"].bool
        let running = t["running"].bool
        let published = t["published"].bool
        let disabledReason = SettingsLive.setupDisabledReason(in: model.setup, path: ["tailnet"])
        let desc: String = {
            if !installed { return "Tailscale isn't installed." }
            if !running { return "Tailscale isn't running or signed in." }
            if published, let url = t["url"].text { return "Published at \(url)." }
            return "Ready to publish over Tailscale HTTPS."
        }()
        return VStack(alignment: .leading, spacing: 4) {
            LabeledContent {
                HStack(spacing: 6) {
                    if published {
                        Button(busyAction == "tailnet.unpublish" ? "Unpublishing…" : "Unpublish") {
                            runSetup("tailnet.unpublish", path: "/api/setup/tailnet", body: ["action": "unpublish"], toast: "Unpublished from tailnet")
                        }
                        .controlSize(.small)
                        .disabled(busyAction != nil || disabledReason != nil)
                        .help(disabledReason ?? "Stop serving Wheelhouse on your tailnet")
                    } else {
                        Button(busyAction == "tailnet.publish" ? "Publishing…" : "Publish") {
                            runSetup("tailnet.publish", path: "/api/setup/tailnet", body: ["action": "publish"], toast: "Published to tailnet")
                        }
                        .controlSize(.small)
                        .disabled(!installed || !running || busyAction != nil || disabledReason != nil)
                        .help(disabledReason ?? "Serve Wheelhouse to your phone over Tailscale HTTPS")
                    }
                }
            } label: {
                Described(title: "Tailnet access", text: desc)
            }
            if let disabledReason {
                Label(disabledReason, systemImage: "lock.fill").font(.system(size: 11.5)).foregroundStyle(.secondary)
            }
            if let err = actionErrors["tailnet"] {
                Label(err, systemImage: "exclamationmark.triangle.fill").font(.system(size: 11.5)).foregroundStyle(K.error)
            }
        }
    }

    private func teamRow(_ team: JSON) -> some View {
        let joined = team["joined"].bool
        let text: String = {
            guard joined else { return "Not joined to a team workspace." }
            let name = team["name"].text ?? "Team"
            let me = team["me"].text.map { " as @\($0)" } ?? ""
            let url = team["url"].text.map { " (\($0))" } ?? ""
            return "\(name)\(me)\(url)"
        }()
        return LabeledContent("Team") {
            Text(text)
                .font(.system(size: 12))
                .foregroundStyle(joined ? .primary : .secondary)
                .textSelection(.enabled)
        }
    }

    private func panesRow(_ panes: [JSON]) -> some View {
        let names = panes.compactMap { p -> String? in
            let n = p["name"].text ?? p["block"].text ?? ""
            guard !n.isEmpty else { return nil }
            if let sess = p["session"].text { return "\(sess)/\(n)" }
            return n
        }
        return LabeledContent("Agent panes") {
            Text(names.isEmpty ? "None running" : names.joined(separator: ", "))
                .font(.system(size: 11.5, design: names.isEmpty ? .default : .monospaced))
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.trailing)
                .lineLimit(3)
                .textSelection(.enabled)
        }
    }

    private func runSetup(_ id: String, path: String, body: [String: Any], toast: String) {
        let group = id.split(separator: ".").first.map(String.init) ?? id
        busyAction = id
        actionErrors[group] = nil
        Task {
            do {
                _ = try await model.setupAction(path, body: body)
                Store.shared.toast(toast)
            } catch {
                actionErrors[group] = Store.words(error)
            }
            busyAction = nil
        }
    }
}

// MARK: - S-180 Structured Placement, Auto-Pools & Requires Controls

private struct SettingsChipFlow: Layout {
    var spacing: CGFloat = 6

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let maxW = proposal.width ?? .infinity
        var x: CGFloat = 0
        var y: CGFloat = 0
        var rowH: CGFloat = 0
        var usedW: CGFloat = 0
        for sub in subviews {
            let sz = sub.sizeThatFits(.unspecified)
            if x > 0 && x + sz.width > maxW {
                x = 0
                y += rowH + spacing
                rowH = 0
            }
            usedW = max(usedW, x + sz.width)
            x += sz.width + spacing
            rowH = max(rowH, sz.height)
        }
        return CGSize(width: usedW, height: y + rowH)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        var x = bounds.minX
        var y = bounds.minY
        var rowH: CGFloat = 0
        for sub in subviews {
            let sz = sub.sizeThatFits(.unspecified)
            if x > bounds.minX && x + sz.width > bounds.maxX {
                x = bounds.minX
                y += rowH + spacing
                rowH = 0
            }
            sub.place(at: CGPoint(x: x, y: y), proposal: ProposedViewSize(sz))
            x += sz.width + spacing
            rowH = max(rowH, sz.height)
        }
    }
}

/// Structured placement pickers, auto-pools toggle chips, and requires chips for one repo protocol (`build` or `review`).
private struct RepoPlacementSection: View {
    let slug: String
    let part: String
    let targets: [PlacementTarget]

    var body: some View {
        Section {
            if part == "build" {
                PlacementSettingRow(
                    slug: slug, part: part, field: "placement",
                    title: "Build placement",
                    help: "Default placement for Build roles in this repo.",
                    allowInherit: false, targets: targets
                )
                PlacementSettingRow(
                    slug: slug, part: part, field: "prereview_placement",
                    title: "Pre-review placement",
                    help: "Override placement for blind pre-reviewers.",
                    allowInherit: true, targets: targets
                )
                PlacementSettingRow(
                    slug: slug, part: part, field: "builder_placement",
                    title: "Builder placement",
                    help: "Override placement for the builder role.",
                    allowInherit: true, targets: targets
                )
                PlacementSettingRow(
                    slug: slug, part: part, field: "checker_placement",
                    title: "Build checker placement",
                    help: "Override placement for the Build checker.",
                    allowInherit: true, targets: targets
                )
            } else {
                PlacementSettingRow(
                    slug: slug, part: part, field: "placement",
                    title: "Review placement",
                    help: "Default placement for Review roles in this repo.",
                    allowInherit: false, targets: targets
                )
                PlacementSettingRow(
                    slug: slug, part: part, field: "reviewer_placement",
                    title: "Reviewer placement",
                    help: "Override placement for blind reviewers.",
                    allowInherit: true, targets: targets
                )
                PlacementSettingRow(
                    slug: slug, part: part, field: "checker_placement",
                    title: "Review checker placement",
                    help: "Override placement for the Review checker.",
                    allowInherit: true, targets: targets
                )
            }
            RepoAutoPoolsRow(slug: slug, part: part, targets: targets)
            RepoRequiresRow(slug: slug, part: part)
        } header: {
            Text(part == "build" ? "Build placement" : "Review placement")
        } footer: {
            Text("Pick Auto, a Sandbox or Host pool, or a pinned Mac. Unset role overrides inherit the repo default.")
                .font(.system(size: 11.5)).foregroundStyle(.secondary)
        }
    }
}

private struct PlacementSettingRow: View {
    let slug: String
    let part: String
    let field: String
    let title: String
    let help: String
    let allowInherit: Bool
    let targets: [PlacementTarget]

    @Environment(SettingsModel.self) private var model
    @Environment(Store.self) private var store

    private var key: String { "\(part).repos.\(slug).\(field)" }
    private var path: [String] { ["repos", slug, field] }

    var body: some View {
        let entry = model.schemaEntry(key)
        let saved = entry?["value"].str?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let effective = saved.isEmpty ? (allowInherit ? "" : "auto") : saved
        let lock = (entry.flatMap(SettingsLive.envLockReason)) ?? model.lockReason(for: key)
        let options = PlacementState.settingOptions(
            from: targets,
            workers: store.runBook.orderedWorkers,
            allowInherit: allowInherit,
            currentValue: saved.isEmpty ? nil : saved
        )
        let topOpts = options.filter { $0.group == .inherit || $0.group == .auto }
        let groups: [(PlacementState.PlacementSettingOption.Group, String)] = [
            (.sandboxPools, "Sandbox pools (Yard)"),
            (.hostPools, "Host pools"),
            (.workers, "Macs"),
            (.custom, "Saved"),
        ]
        let selectedLabel = options.first(where: { $0.value == effective })?.label ?? (effective.isEmpty ? "Inherit repo default" : effective)

        VStack(alignment: .leading, spacing: 4) {
            LabeledContent {
                Menu {
                    ForEach(topOpts) { opt in
                        optionButton(opt, selected: opt.value == effective)
                    }
                    ForEach(groups, id: \.0) { grp, heading in
                        let items = options.filter { $0.group == grp }
                        if !items.isEmpty {
                            Section(heading) {
                                ForEach(items) { opt in
                                    optionButton(opt, selected: opt.value == effective)
                                }
                            }
                        }
                    }
                } label: {
                    Text(selectedLabel)
                        .lineLimit(1)
                        .truncationMode(.tail)
                }
                .menuStyle(.button)
                .frame(maxWidth: 280, alignment: .trailing)
                .disabled(model.isBusy(key) || lock != nil)
                .help(lock ?? selectedLabel)
            } label: {
                Described(title: title, text: help)
            }
            SetHere(part: part, path: path, key: key)
            ErrorLine(key: key)
        }
    }

    @ViewBuilder
    private func optionButton(_ opt: PlacementState.PlacementSettingOption, selected: Bool) -> some View {
        Button {
            let val: Any? = opt.value.isEmpty ? nil : opt.value
            Task { await model.change(key, SettingsPatch.make(part, path, val)) }
        } label: {
            if selected {
                Label(opt.label, systemImage: "checkmark")
            } else {
                Text(opt.label)
            }
        }
    }
}

private struct RepoAutoPoolsRow: View {
    let slug: String
    let part: String
    let targets: [PlacementTarget]

    @Environment(SettingsModel.self) private var model

    private var key: String { "\(part).repos.\(slug).auto_pools" }
    private var path: [String] { ["repos", slug, "auto_pools"] }

    var body: some View {
        let entry = model.schemaEntry(key)
        let lock = (entry.flatMap(SettingsLive.envLockReason)) ?? model.lockReason(for: key)
        let inherited = entry == nil || entry!["value"].isNull
        let saved = entry?["value"].strings ?? []
        AutoPoolsEditor(
            key: key,
            label: part == "build" ? "Build auto pools" : "Review auto pools",
            help: "Sandbox pools opted into Auto placement for this repo (unset inherits execution.auto_pools).",
            saved: saved,
            inherited: inherited,
            inheritActionLabel: inherited ? nil : "Inherit global",
            targets: targets,
            lock: lock,
            onSave: { next in
                Task { await model.change(key, SettingsPatch.make(part, path, next)) }
            },
            onInherit: {
                Task { await model.change(key, SettingsPatch.make(part, path, nil)) }
            }
        )
    }
}

/// Registry-rendered control for `execution.auto_pools` (and any `*.auto_pools` schema entry).
private struct AutoPoolsSettingRow: View {
    let entry: JSON
    let label: String
    let help: String
    let lock: String?

    @Environment(SettingsModel.self) private var model
    @Environment(Store.self) private var store
    @State private var targets: [PlacementTarget] = []

    private var key: String { entry["key"].str ?? "execution.auto_pools" }

    var body: some View {
        let saved = entry["value"].strings
        AutoPoolsEditor(
            key: key,
            label: label,
            help: help,
            saved: saved,
            inherited: false,
            inheritActionLabel: nil,
            targets: targets,
            lock: lock,
            onSave: { next in
                Task { await model.change(key, SettingsLive.patchForDottedKey(key, value: next)) }
            },
            onInherit: nil
        )
        .task(id: store.runBook.version) {
            if let res = await store.runBook.fetchPlacementTargets(docket: nil) {
                targets = res.targets
            }
        }
    }
}

private struct AutoPoolsEditor: View {
    let key: String
    let label: String
    let help: String
    let saved: [String]
    let inherited: Bool
    let inheritActionLabel: String?
    let targets: [PlacementTarget]
    let lock: String?
    let onSave: ([String]) -> Void
    let onInherit: (() -> Void)?

    @Environment(SettingsModel.self) private var model
    @State private var manual = ""
    @State private var problem: String?

    var body: some View {
        let available = PlacementState.providerPoolOptions(from: targets)
        let availableNames = Set(available.map(\.name))
        let extraSaved = saved.filter { !availableNames.contains($0) }
        let disabled = model.isBusy(key) || lock != nil

        VStack(alignment: .leading, spacing: 6) {
            Described(title: label, text: help)

            if !available.isEmpty || !extraSaved.isEmpty {
                SettingsChipFlow(spacing: 6) {
                    ForEach(available) { pool in
                        let on = saved.contains(pool.name)
                        Button {
                            let next = on ? saved.filter { $0 != pool.name } : saved + [pool.name]
                            problem = nil
                            onSave(next)
                        } label: {
                            HStack(spacing: 4) {
                                Text(pool.name)
                                    .font(.system(size: 11.5, weight: .medium, design: .monospaced))
                                if !pool.subtitle.isEmpty {
                                    Text("· \(pool.subtitle)")
                                        .font(.system(size: 10.5))
                                        .foregroundStyle(on ? K.accent.opacity(0.85) : K.muted)
                                }
                            }
                            .foregroundStyle(on ? K.accent : K.text2)
                            .padding(.horizontal, 9)
                            .padding(.vertical, 4)
                            .background(on ? K.accentSoft : K.recessed, in: Capsule())
                            .overlay(Capsule().strokeBorder(on ? K.accent.opacity(0.45) : K.line2))
                        }
                        .buttonStyle(.plain)
                        .disabled(disabled)
                        .help(lock ?? (pool.subtitle.isEmpty ? pool.name : "\(pool.name) — \(pool.subtitle)"))
                    }
                    ForEach(extraSaved, id: \.self) { name in
                        HStack(spacing: 4) {
                            Text(name)
                                .font(.system(size: 11.5, weight: .medium, design: .monospaced))
                            Button {
                                problem = nil
                                onSave(saved.filter { $0 != name })
                            } label: {
                                Image(systemName: "xmark")
                                    .font(.system(size: 9, weight: .semibold))
                            }
                            .buttonStyle(.plain)
                            .disabled(disabled)
                        }
                        .foregroundStyle(K.accent)
                        .padding(.horizontal, 9)
                        .padding(.vertical, 4)
                        .background(K.accentSoft, in: Capsule())
                        .overlay(Capsule().strokeBorder(K.accent.opacity(0.45)))
                        .help("Saved pool (provider currently offline)")
                    }
                }
            } else if inherited {
                Text("Inheriting execution.auto_pools")
                    .font(.system(size: 11.5))
                    .foregroundStyle(.secondary)
            }

            HStack(spacing: 6) {
                TextField(
                    "Pool",
                    text: $manual,
                    prompt: Text(available.isEmpty ? "yard:review (no providers enrolled yet)" : "Add pool (provider:pool)")
                )
                .labelsHidden()
                .textFieldStyle(.roundedBorder)
                .font(.system(size: 12, design: .monospaced))
                .disabled(disabled)
                .onSubmit { addManual() }
                Button("Add") { addManual() }
                    .controlSize(.small)
                    .disabled(manual.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || disabled)
                if let inheritActionLabel, let onInherit {
                    Button(inheritActionLabel) {
                        problem = nil
                        onInherit()
                    }
                    .buttonStyle(.link)
                    .font(.system(size: 11.5))
                    .disabled(disabled)
                }
            }

            if let problem {
                Text(problem).font(.system(size: 11.5)).foregroundStyle(K.error)
            }
            ErrorLine(key: key)
        }
    }

    private func addManual() {
        let raw = manual.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !raw.isEmpty else { return }
        guard PlacementState.isValidAutoPool(raw) else {
            problem = "Use <provider>:<pool> (for example, yard:review) with no spaces."
            return
        }
        manual = ""
        problem = nil
        if !saved.contains(raw) {
            onSave(saved + [raw])
        }
    }
}

private struct RepoRequiresRow: View {
    let slug: String
    let part: String

    @Environment(SettingsModel.self) private var model
    @State private var adding = ""
    @State private var problem: String?

    private var key: String { "\(part).repos.\(slug).requires" }
    private var path: [String] { ["repos", slug, "requires"] }

    var body: some View {
        let entry = model.schemaEntry(key)
        let saved = entry?["value"].strings ?? []
        let suggestedSet = Set(PlacementState.suggestedRequires)
        let customSaved = saved.filter { !suggestedSet.contains($0) }
        let lock = (entry.flatMap(SettingsLive.envLockReason)) ?? model.lockReason(for: key)
        let disabled = model.isBusy(key) || lock != nil

        VStack(alignment: .leading, spacing: 6) {
            Described(
                title: part == "build" ? "Build requires" : "Review requires",
                text: "Tools, labels, or platform tags workers need for this repo."
            )

            SettingsChipFlow(spacing: 6) {
                ForEach(PlacementState.suggestedRequires, id: \.self) { tag in
                    let on = saved.contains(tag)
                    Button {
                        let next = on ? saved.filter { $0 != tag } : saved + [tag]
                        problem = nil
                        Task { await model.change(key, SettingsPatch.make(part, path, next)) }
                    } label: {
                        Text(tag)
                            .font(.system(size: 11.5, weight: .medium, design: .monospaced))
                            .foregroundStyle(on ? K.accent : K.text2)
                            .padding(.horizontal, 9)
                            .padding(.vertical, 4)
                            .background(on ? K.accentSoft : K.recessed, in: Capsule())
                            .overlay(Capsule().strokeBorder(on ? K.accent.opacity(0.45) : K.line2))
                    }
                    .buttonStyle(.plain)
                    .disabled(disabled)
                }
                ForEach(customSaved, id: \.self) { tag in
                    HStack(spacing: 4) {
                        Text(tag)
                            .font(.system(size: 11.5, weight: .medium, design: .monospaced))
                        Button {
                            problem = nil
                            Task { await model.change(key, SettingsPatch.make(part, path, saved.filter { $0 != tag })) }
                        } label: {
                            Image(systemName: "xmark")
                                .font(.system(size: 9, weight: .semibold))
                        }
                        .buttonStyle(.plain)
                        .disabled(disabled)
                    }
                    .foregroundStyle(K.accent)
                    .padding(.horizontal, 9)
                    .padding(.vertical, 4)
                    .background(K.accentSoft, in: Capsule())
                    .overlay(Capsule().strokeBorder(K.accent.opacity(0.45)))
                }
            }

            HStack(spacing: 6) {
                TextField("Tag", text: $adding, prompt: Text("tool:cargo, label:gpu"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .font(.system(size: 12, design: .monospaced))
                    .disabled(disabled)
                    .onSubmit { addTag(saved: saved) }
                Button("Add") { addTag(saved: saved) }
                    .controlSize(.small)
                    .disabled(adding.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || disabled)
            }

            if let problem {
                Text(problem).font(.system(size: 11.5)).foregroundStyle(K.error)
            }
            SetHere(part: part, path: path, key: key)
            ErrorLine(key: key)
        }
    }

    private func addTag(saved: [String]) {
        let raw = adding.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !raw.isEmpty else { return }
        guard !raw.contains(where: \.isWhitespace) else {
            problem = "Requirement tags cannot contain spaces."
            return
        }
        adding = ""
        problem = nil
        if !saved.contains(raw) {
            Task { await model.change(key, SettingsPatch.make(part, path, saved + [raw])) }
        }
    }
}
