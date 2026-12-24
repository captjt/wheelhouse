import AppKit
import SwiftUI

// Where an agent starts: the host (this Mac, a Herdr machine, a Rex host) and
// a folder on it, typed or browsed. New docket's Agent mode and Start an
// agent both use it, as the web app's (web/src/Where.tsx) does. The hub
// lists hosts and folders (GET /api/hosts, /api/hosts/browse; src/hosts.rs).

/// A place an agent can start, as GET /api/hosts lists it.
struct HostInfo: Hashable, Identifiable {
    /// `local`, `herdr:<machine>` or `rex:<label>`.
    let id: String
    /// `local`, `herdr` or `rex`.
    let kind: String
    let name: String
    let title: String
    /// An agent can start there now.
    let ready: Bool
    /// Why it isn't ready, or what's odd about it.
    let note: String?

    static let local = HostInfo(id: "local", kind: "local", name: "This Mac", title: "This Mac", ready: true, note: nil)

    /// One the hub listed: nothing it can't be (a host's id is what the hub
    /// takes back, so an odd one is left out, not sent).
    init?(_ j: JSON) {
        guard let id = j["id"].str, Where.hostOk(id), let kind = j["kind"].str, ["local", "herdr", "rex"].contains(kind) else { return nil }
        let name = j["name"].text ?? id
        self.init(id: id, kind: kind, name: Where.shown(name, max: 64), title: Where.shown(j["title"].text ?? name, max: 120), ready: j["ready"].bool, note: j["note"].text.map { Where.shown($0, max: 160) })
    }

    init(id: String, kind: String, name: String, title: String, ready: Bool, note: String?) {
        (self.id, self.kind, self.name, self.title, self.ready, self.note) = (id, kind, name, title, ready, note)
    }

    /// One picked before that the hub hasn't answered for yet: shown as
    /// being checked, never taken for This Mac.
    static func pending(_ id: String) -> HostInfo {
        let (kind, name) = Where.split(id)
        return HostInfo(id: id, kind: kind == "rex" ? "rex" : "herdr", name: name, title: name, ready: false, note: "checking")
    }

    var isLocal: Bool { kind == "local" }
    /// What the picker calls it: "This Mac", or its name.
    var label: String { isLocal ? "This Mac" : name }
    /// Its runtime, in words.
    var kindWords: String { kind == "herdr" ? "Herdr machine" : kind == "rex" ? "Rex host" : "this Mac" }
    var symbol: String { isLocal ? "desktopcomputer" : kind == "rex" ? "server.rack" : "externaldrive.connected.to.line.below" }
}

/// One folder's listing on a host, as GET /api/hosts/browse answers.
struct FolderListing: Equatable {
    struct Dir: Hashable, Identifiable {
        let name: String
        let path: String
        let repo: Bool
        var id: String { path }
    }

    /// The folder, as the picker shows it (`~/git` under the host's home).
    let path: String
    let dirs: [Dir]
    /// There were more folders than the hub lists.
    let more: Bool

    /// What the hub read from the host, which is untrusted: a folder that
    /// isn't one (`folderOk`), or a name with a line break, a direction
    /// mark or a slash in it, is left out.
    init?(_ j: JSON) {
        guard let path = j["path"].str, Where.folderOk(path), !Where.hasHidden(path) else { return nil }
        self.path = path
        dirs = j["dirs"].array.prefix(Where.maxDirs).compactMap { d in
            guard let name = d["name"].str, let p = d["path"].str, Where.nameOk(name), Where.folderOk(p), !Where.hasHidden(p) else { return nil }
            return Dir(name: name, path: p, repo: d["repo"].bool)
        }
        more = j["more"].bool || j["dirs"].array.count > Where.maxDirs
    }
}

enum Where {
    /// The most folders one listing shows (the hub sends at most 400).
    static let maxDirs = 400
    static let recentMax = 6

    /// `kind:name` → (kind, name); `local` → ("local", "").
    static func split(_ id: String) -> (String, String) {
        guard let i = id.firstIndex(of: ":") else { return (id, "") }
        return (String(id[..<i]), String(id[id.index(after: i)...]))
    }

    /// A host's id as the hub takes it (src/hosts.rs `Host::parse`).
    static func hostOk(_ id: String) -> Bool {
        if id == "local" { return true }
        let (kind, name) = split(id)
        guard kind == "herdr" || kind == "rex", !name.isEmpty, name.count <= 64, !name.hasPrefix("-") else { return false }
        return name.unicodeScalars.allSatisfy { $0.isASCII && (CharacterSet.alphanumerics.contains($0) || ".-_".unicodeScalars.contains($0)) }
    }

    /// A folder the hub takes: absolute, or under the home folder.
    static func folderOk(_ f: String) -> Bool {
        let s = f.trimmingCharacters(in: .whitespaces)
        return !s.isEmpty && s.count <= 4096 && (s == "~" || s.hasPrefix("~/") || s.hasPrefix("/")) && !s.contains("\0")
    }

    /// One folder's name from a host: nothing that moves out of its folder,
    /// and nothing that hides or reorders what's shown.
    static func nameOk(_ n: String) -> Bool {
        !n.isEmpty && n != "." && n != ".." && !n.contains("/") && !hasHidden(n)
    }

    /// Control characters, and the format ones that reorder or hide text
    /// (direction marks and overrides, zero-width joiners): a name with one
    /// could show as another.
    static func hasHidden(_ s: String) -> Bool {
        // A zero-width joiner only joins an emoji's parts: it hides nothing.
        s.unicodeScalars.contains { $0.value != 0x200D && ($0.properties.generalCategory == .control || $0.properties.generalCategory == .format) }
    }

    /// Words from the hub or a host, to show: one line, nothing hidden, held to `max`.
    static func shown(_ s: String, max: Int) -> String {
        let clean = String(String.UnicodeScalarView(s.unicodeScalars.map { hasHidden(String($0)) ? " " : $0 }))
        let one = clean.split(whereSeparator: \.isWhitespace).joined(separator: " ")
        return one.count > max ? String(one.prefix(max - 1)) + "…" : one
    }

    /// The address of one folder's listing on a host.
    static func browsePath(host: String, path: String) -> String {
        var c = URLComponents()
        c.queryItems = [URLQueryItem(name: "host", value: host), URLQueryItem(name: "path", value: path)]
        // `+` would read as a space.
        let q = (c.percentEncodedQuery ?? "").replacingOccurrences(of: "+", with: "%2B")
        return "/api/hosts/browse?\(q)"
    }

    /// A folder's steps, each one to go back to: `~/git/app` is ~, git, app; `/srv/app` is /, srv, app.
    static func crumbs(_ path: String) -> [(label: String, path: String)] {
        var p = path.trimmingCharacters(in: .whitespaces)
        while p.count > 1, p.hasSuffix("/") { p.removeLast() }
        if p.isEmpty { p = "/" }
        if p == "~" || p.hasPrefix("~/") {
            let parts = p == "~" ? [] : p.dropFirst(2).split(separator: "/").map(String.init)
            return [("~", "~")] + parts.indices.map { i in (parts[i], "~/" + parts[...i].joined(separator: "/")) }
        }
        let parts = p.split(separator: "/").map(String.init)
        return [("/", "/")] + parts.indices.map { i in (parts[i], "/" + parts[...i].joined(separator: "/")) }
    }

    /// The folders whose names have `q` in them, any case, in the order people count: exp-2 before exp-10.
    static func filter(_ dirs: [FolderListing.Dir], _ q: String) -> [FolderListing.Dir] {
        let s = q.trimmingCharacters(in: .whitespaces)
        let kept = s.isEmpty ? dirs : dirs.filter { $0.name.localizedCaseInsensitiveContains(s) }
        return kept.sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
    }

    /// The folders used last on each host, newest first, at most `max`.
    static func remember(_ recent: [String: [String]], host: String, folder: String, max: Int = recentMax) -> [String: [String]] {
        let f = folder.trimmingCharacters(in: .whitespaces)
        guard !f.isEmpty else { return recent }
        var r = recent
        r[host] = Array(([f] + (recent[host] ?? []).filter { $0 != f }).prefix(max))
        return r
    }

    /// The host to start on: the one asked for when it's ready, else This Mac.
    static func pick(_ wanted: String, from hosts: [HostInfo]) -> String {
        hosts.contains { $0.id == wanted && $0.ready } ? wanted : "local"
    }

    /// A docket's agent's folder as the picker takes it: `studio:/srv/app` is `/srv/app`.
    static func folder(ofAgent cwd: String?, host: String?) -> String {
        guard let cwd else { return "" }
        guard let host, host != "local" else { return shortPath(cwd) }
        let name = split(host).1
        return cwd.hasPrefix(name + ":") ? String(cwd.dropFirst(name.count + 1)) : cwd
    }

    /// Where a new agent's pane opens, in words, for the line beside Start.
    static func words(_ host: HostInfo, runtime: String) -> String {
        switch host.kind {
        case "herdr": "A new terminal on \(host.name), in Herdr's wheelhouse space"
        case "rex": "A new tab in \(host.name)'s wheelhouse session, in Rex"
        default: "A new tab in \(runtime)'s wheelhouse session"
        }
    }

    /// What an agent on another machine gets instead of `wh`.
    static func elsewhereWords(_ host: HostInfo) -> String? {
        host.isLocal ? nil : "\(host.name) has no wh: Wheelhouse puts the docket's brief in its first prompt, and it answers messages in its pane."
    }

    // ---- what's remembered, in this app's defaults ----

    static let hostKey = "startHost"
    static let foldersKey = "startFolders"

    static func lastHost(_ d: UserDefaults = .standard) -> String {
        let h = d.string(forKey: hostKey) ?? "local"
        return hostOk(h) ? h : "local"
    }

    static func recent(_ host: String, _ d: UserDefaults = .standard) -> [String] {
        let all = d.dictionary(forKey: foldersKey) as? [String: [String]] ?? [:]
        return (all[host] ?? []).filter(folderOk)
    }

    /// An agent started in `folder` on `host`: offered first next time.
    static func remember(host: String, folder: String, _ d: UserDefaults = .standard) {
        let all = d.dictionary(forKey: foldersKey) as? [String: [String]] ?? [:]
        d.set(remember(all, host: host, folder: folder), forKey: foldersKey)
        d.set(host, forKey: hostKey)
    }
}

/// The Host and Folder rows: pick a host (when there's more than one), and
/// type, pick or browse a folder on it.
struct WherePicker: View {
    @Binding var host: String
    @Binding var cwd: String
    /// Folders the hub suggests on this Mac (where agents have worked).
    var suggested: [String] = []
    var labelWidth: CGFloat = 52
    @Environment(Store.self) private var store
    @State private var hosts: [HostInfo] = [.local]
    @State private var browsing = false
    @State private var asked = false

    private var current: HostInfo { hosts.first { $0.id == host } ?? .local }

    private var offered: [String] {
        var seen = Set<String>()
        let all = Where.recent(current.id) + (current.isLocal ? suggested.map(shortPath) : [])
        return all.filter { seen.insert($0).inserted }.prefix(8).map { $0 }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            if hosts.count > 1 {
                HStack(spacing: 12) {
                    Text("Host").foregroundStyle(.secondary).frame(width: labelWidth, alignment: .leading)
                    hostMenu
                    Text(current.isLocal ? "" : current.kindWords).font(.system(size: 11.5)).foregroundStyle(.secondary)
                    Spacer(minLength: 0)
                }
            }
            HStack(spacing: 12) {
                Text("Folder").foregroundStyle(.secondary).frame(width: labelWidth, alignment: .leading)
                HStack(spacing: 6) {
                    TextField(current.isLocal ? "~/git/project" : "A folder on \(current.name)", text: $cwd)
                        .textFieldStyle(.roundedBorder)
                        .accessibilityLabel("Folder")
                    if !offered.isEmpty || (current.isLocal && store.hub.isLocalHub) {
                        Menu {
                            ForEach(offered, id: \.self) { f in Button(f) { cwd = f } }
                            if current.isLocal && store.hub.isLocalHub {
                                if !offered.isEmpty { Divider() }
                                Button("Choose in Finder…") { choose() }
                            }
                        } label: { Image(systemName: "clock.arrow.circlepath") }
                            .menuStyle(.borderlessButton).fixedSize()
                            .help("Recent folders on \(current.label)")
                    }
                    Button {
                        browsing.toggle()
                    } label: {
                        Label("Browse", systemImage: "folder")
                    }
                    .controlSize(.small)
                    .background(browsing ? K.accent.opacity(0.14) : .clear, in: RoundedRectangle(cornerRadius: 5))
                    .help("Browse \(current.label)'s folders")
                }
            }
            if browsing {
                FolderBrowser(host: current, start: Where.folderOk(cwd) ? cwd.trimmingCharacters(in: .whitespaces) : "~") { f in
                    cwd = f
                    browsing = false
                }
                .id(current.id)
                .padding(.leading, labelWidth + 12)
            }
        }
        .task {
            guard !asked else { return }
            asked = true
            if host != "local" { hosts = [.local, .pending(host)] }
            await loadHosts()
        }
    }

    private var hostMenu: some View {
        Menu {
            ForEach(hosts) { h in
                Button {
                    pickHost(h)
                } label: {
                    if h.id == current.id {
                        Label(h.label, systemImage: "checkmark")
                    } else {
                        Text(h.ready ? h.label : "\(h.label) (\(h.note ?? "away"))")
                    }
                }
                .disabled(!h.ready)
            }
        } label: {
            Label(current.label, systemImage: current.symbol)
        }
        .menuStyle(.button)
        .fixedSize()
        .accessibilityLabel("Host")
        .help(current.isLocal ? "Where the agent runs" : "\(current.title), a \(current.kindWords)")
    }

    private func pickHost(_ h: HostInfo) {
        guard h.ready, h.id != host else { return }
        host = h.id
        cwd = Where.recent(h.id).first ?? ""
        // Another machine's folders aren't in anyone's head: show them.
        browsing = !h.isLocal
    }

    /// The hosts, once, when it opens. The one picked may have gone or not be
    /// ready: then This Mac, and none of that host's folder.
    private func loadHosts() async {
        let listed: [HostInfo]
        do {
            listed = try await store.hub.get("/api/hosts").array.compactMap(HostInfo.init)
        } catch {
            listed = []
        }
        var seen = Set<String>()
        let hs = listed.filter { seen.insert($0.id).inserted }
        hosts = hs.contains { $0.isLocal } ? hs : [.local] + hs
        let picked = Where.pick(host, from: hosts)
        if picked != host {
            host = picked
            cwd = ""
            browsing = false
        } else if !current.isLocal, cwd.trimmingCharacters(in: .whitespaces).isEmpty {
            // Another machine and no folder yet: its folders, to pick one.
            browsing = true
        }
    }

    private func choose() {
        let p = NSOpenPanel()
        p.canChooseDirectories = true
        p.canChooseFiles = false
        p.prompt = "Choose"
        if p.runModal() == .OK, let u = p.url { cwd = shortPath(u.path) }
    }
}

/// One host's folders: go into one, back up the path, and use one.
struct FolderBrowser: View {
    let host: HostInfo
    let start: String
    let use: (String) -> Void
    @Environment(Store.self) private var store
    @State private var at: String
    @State private var listing: FolderListing?
    @State private var error: String?
    @State private var loading = true
    @State private var filter = ""
    @State private var triedHome = false

    init(host: HostInfo, start: String, use: @escaping (String) -> Void) {
        self.host = host
        self.start = start
        self.use = use
        _at = State(initialValue: start)
    }

    private var here: String { listing?.path ?? at }
    private var dirs: [FolderListing.Dir] { listing.map { Where.filter($0.dirs, filter) } ?? [] }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            crumbs.padding(.horizontal, 8).padding(.vertical, 6)
            Divider()
            if let l = listing, l.dirs.count > 10 {
                TextField("Filter folders", text: $filter)
                    .textFieldStyle(.plain).font(.system(size: 12))
                    .padding(.horizontal, 10).padding(.vertical, 6)
                Divider()
            }
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    if let error {
                        Text(verbatim: error).foregroundStyle(K.error).font(.system(size: 12)).padding(10)
                            .fixedSize(horizontal: false, vertical: true)
                    } else if let l = listing, dirs.isEmpty {
                        Text(filter.isEmpty ? "No folders in here" : "No folder by that name").foregroundStyle(.secondary).font(.system(size: 12)).padding(10)
                        if l.more { moreNote }
                    }
                    ForEach(dirs) { d in
                        Button {
                            at = d.path
                        } label: {
                            HStack(spacing: 8) {
                                Image(systemName: d.repo ? "arrow.triangle.branch" : "folder").frame(width: 16).foregroundStyle(d.repo ? K.accent : .secondary)
                                Text(verbatim: d.name).lineLimit(1).truncationMode(.middle)
                                Spacer(minLength: 4)
                                Image(systemName: "chevron.right").font(.system(size: 9, weight: .semibold)).foregroundStyle(.tertiary)
                            }
                            .font(.system(size: 12.5))
                            .padding(.horizontal, 10).padding(.vertical, 5)
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel(d.repo ? "\(d.name), a git checkout" : d.name)
                    }
                    if let l = listing, l.more, !dirs.isEmpty { moreNote }
                }
            }
            .frame(height: 188)
            .overlay {
                if loading {
                    VStack(spacing: 6) {
                        ProgressView().controlSize(.small)
                        if !host.isLocal { Text("Reading \(host.name)'s folders…").font(.system(size: 11)).foregroundStyle(.secondary) }
                    }
                    .padding(10)
                    .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 6))
                }
            }
            Divider()
            HStack(spacing: 8) {
                Text(verbatim: here).font(.system(size: 11.5, design: .monospaced)).foregroundStyle(.secondary)
                    .lineLimit(1).truncationMode(.head)
                Spacer(minLength: 8)
                Button("Use This Folder") { use(here) }
                    .controlSize(.small)
                    .buttonStyle(.borderedProminent).tint(K.accent)
                    .disabled(listing == nil || loading || error != nil)
            }
            .padding(.horizontal, 8).padding(.vertical, 6)
        }
        .background(Color(nsColor: .textBackgroundColor).opacity(0.6))
        .clipShape(RoundedRectangle(cornerRadius: 7))
        .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(Color(nsColor: .separatorColor)))
        .task(id: at) { await load() }
    }

    private var moreNote: some View {
        Text("Not every folder is shown: filter, or type a path").foregroundStyle(.secondary).font(.system(size: 11.5)).padding(10)
    }

    private var crumbs: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 2) {
                let all = Where.crumbs(here)
                ForEach(Array(all.enumerated()), id: \.offset) { i, c in
                    if i > 0 { Image(systemName: "chevron.right").font(.system(size: 8, weight: .semibold)).foregroundStyle(.tertiary) }
                    Button {
                        at = c.path
                    } label: {
                        Text(verbatim: Where.shown(c.label, max: 40)).font(.system(size: 12, weight: i == all.count - 1 ? .semibold : .regular))
                    }
                    .buttonStyle(.plain)
                    .padding(.horizontal, 4).padding(.vertical, 2)
                    .disabled(c.path == at && i == all.count - 1)
                }
            }
        }
    }

    /// One folder, read again each time you go to one. A host that's slow
    /// keeps the spinner up; going elsewhere meanwhile drops its answer.
    private func load() async {
        let asked = at
        loading = true
        do {
            let j = try await store.hub.get(Where.browsePath(host: host.id, path: asked), slow: true)
            guard !Task.isCancelled, asked == at else { return }
            guard let l = FolderListing(j) else { throw HubError(message: "\(host.label) answered with something that isn't a folder") }
            listing = l
            error = nil
            filter = ""
        } catch {
            guard !Task.isCancelled, asked == at else { return }
            self.error = Store.words(error)
            // A folder that isn't there: its host's home instead, once.
            if listing == nil, asked != "~", !triedHome {
                triedHome = true
                loading = false
                at = "~"
                return
            }
        }
        loading = false
    }
}

/// The line beside Start: where the pane opens, then `tail`, and for another
/// machine, that its brief comes with its prompt.
struct StartWords: View {
    let host: String
    let tail: String
    @Environment(Store.self) private var store

    var body: some View {
        let (kind, name) = Where.split(host)
        let h = host == "local" || !Where.hostOk(host) ? HostInfo.local : HostInfo(id: host, kind: kind, name: name, title: name, ready: true, note: nil)
        let first = Where.words(h, runtime: store.state?.spawnRuntime ?? "Rex")
        let joined = tail.first.map { $0.isUppercase } == true ? "\(first). \(tail)" : "\(first), \(tail)"
        VStack(alignment: .leading, spacing: 3) {
            Text(verbatim: joined)
            if let more = Where.elsewhereWords(h) { Text(verbatim: more) }
        }
        .font(.system(size: 11.5)).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
    }
}

// MARK: - M3 Placement picker & 300 ms debounced preview

enum WorkspaceChoice: String, CaseIterable, Identifiable, Hashable, Sendable {
    case folder
    case git

    var id: String { rawValue }
    var label: String {
        switch self {
        case .folder: "Folder"
        case .git: "Git repo"
        }
    }
}

enum TargetChoice: Hashable, Sendable {
    case auto
    case thisDevice
    case pin(worker: String, label: String?)
    case pool(String)

    var key: String {
        switch self {
        case .auto: "auto"
        case .thisDevice: "this_device"
        case let .pin(w, _): "worker:\(w)"
        case let .pool(p): "pool:\(p)"
        }
    }
}

/// Pure placement picker state shared by NewDocketSheet (Agent tab) and StartAgentSheet.
struct PlacementState: Equatable, Sendable {
    var workspace: WorkspaceChoice = .folder
    var host: String = "local"
    var cwd: String = ""
    var repo: String = ""
    var head: String = ""
    var target: TargetChoice = .thisDevice
    var requires: String = ""
    var priority: Priority = .interactive

    static func isValidRepo(_ s: String) -> Bool {
        let t = s.trimmingCharacters(in: .whitespacesAndNewlines)
        let parts = t.split(separator: "/", omittingEmptySubsequences: false)
        guard parts.count == 2 else { return false }
        func ok(_ p: Substring) -> Bool {
            !p.isEmpty && p.count <= 100 && p.unicodeScalars.allSatisfy {
                CharacterSet.alphanumerics.contains($0) || $0 == "." || $0 == "_" || $0 == "-"
            }
        }
        return ok(parts[0]) && ok(parts[1])
    }

    static func isValidGitOid(_ s: String) -> Bool {
        let t = s.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard t.count == 40 || t.count == 64 else { return false }
        return t.unicodeScalars.allSatisfy {
            ($0.value >= 48 && $0.value <= 57) || ($0.value >= 97 && $0.value <= 102)
        }
    }

    static func parseRequires(_ s: String) -> [String] {
        var out: [String] = []
        for raw in s.split(whereSeparator: { $0 == "," || $0.isWhitespace }) {
            let t = String(raw).trimmingCharacters(in: .whitespacesAndNewlines)
            if !t.isEmpty && !out.contains(t) { out.append(t) }
        }
        return out
    }

    static func targetsForWorkspace(_ targets: [PlacementTarget], workspace: WorkspaceChoice) -> [PlacementTarget] {
        if workspace == .folder {
            if let local = targets.first(where: { $0.kind == .worker && $0.label == "This Mac" }) {
                return [local]
            }
            return [PlacementTarget(
                kind: .worker,
                worker: nil,
                pool: nil,
                label: "This Mac",
                reachable: true,
                slots: nil,
                members: [],
                note: "this Mac"
            )]
        }
        return targets
    }

    static func targetKey(_ t: PlacementTarget) -> String {
        switch t.kind {
        case .auto: "auto"
        case .pool: "pool:\(t.pool ?? t.label)"
        case .worker:
            if t.label == "This Mac", t.worker == nil { "this_device" }
            else { "worker:\(t.worker ?? t.label)" }
        case let .other(k): "\(k):\(t.label)"
        }
    }

    static func choice(from t: PlacementTarget) -> TargetChoice {
        switch t.kind {
        case .auto: .auto
        case .pool: .pool(t.pool ?? t.label)
        case .worker:
            if let w = t.worker { .pin(worker: w, label: t.label) }
            else { .thisDevice }
        case .other: .auto
        }
    }

    static func choice(fromDefault def: PlacementDefault, targets: [PlacementTarget], workspace: WorkspaceChoice) -> TargetChoice {
        if workspace == .folder {
            if let local = targets.first(where: { $0.kind == .worker && $0.label == "This Mac" }), let w = local.worker {
                return .pin(worker: w, label: "This Mac")
            }
            return .thisDevice
        }
        switch def {
        case .auto, .other:
            return .auto
        case let .pool(p):
            return .pool(p)
        case let .worker(w):
            let match = targets.first(where: { $0.kind == .worker && $0.worker == w })
            return .pin(worker: w, label: match?.label)
        }
    }

    static func targetNote(_ t: PlacementTarget) -> String {
        if t.kind == .pool {
            return t.members.isEmpty ? t.note : "\(t.note) (\(t.members.joined(separator: ", ")))"
        }
        if let slots = t.slots {
            let ratio = "\(slots.used)/\(slots.total)"
            if t.note.localizedCaseInsensitiveContains("free") { return t.note }
            return t.note.isEmpty ? ratio : "\(ratio) · \(t.note)"
        }
        return t.note
    }

    /// Merge server default without clobbering user edits.
    mutating func applyTargetsDefault(_ res: PlacementTargets) {
        if workspace == .folder {
            guard host == "local" else { return }
            target = Self.choice(fromDefault: res.default, targets: res.targets, workspace: .folder)
        } else {
            target = Self.choice(fromDefault: res.default, targets: res.targets, workspace: .git)
        }
    }

    var problem: String? {
        if workspace == .folder {
            if cwd.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                return host == "local" ? "Pick a folder on this Mac." : "Pick a folder on that host."
            }
            return nil
        }
        let r = repo.trimmingCharacters(in: .whitespacesAndNewlines)
        if r.isEmpty { return "Enter a repository as owner/name." }
        if !Self.isValidRepo(r) { return "A repository is owner/name (for example, acme/api)." }
        let h = head.trimmingCharacters(in: .whitespacesAndNewlines)
        if h.isEmpty { return "Enter the commit SHA (40 hex digits)." }
        if !Self.isValidGitOid(h) { return "Head must be a 40- or 64-character hex commit SHA." }
        return nil
    }

    func buildRawPlacement() -> [String: Any] {
        let reqs = Self.parseRequires(requires)
        if workspace == .folder {
            if host != "local", host.hasPrefix("rex:") {
                return ["mode": "basic", "host": host]
            }
            var obj: [String: Any] = ["mode": "this_device"]
            if !reqs.isEmpty { obj["requires"] = reqs }
            return obj
        }
        var obj: [String: Any]
        switch target {
        case .auto:
            obj = ["mode": "auto"]
        case .thisDevice:
            obj = ["mode": "this_device"]
        case let .pin(worker, _):
            obj = ["mode": "pin", "worker": worker]
        case let .pool(pool):
            obj = ["mode": "pool", "pool": pool]
        }
        if !reqs.isEmpty { obj["requires"] = reqs }
        return obj
    }

    /// Build a `RawRunSpec` for `/api/v1/placement/preview` or `/api/v1/runs`.
    /// Returns nil when incomplete or for a Herdr host.
    func buildRawRunSpec(docket: String?, app: String, prompt: String? = nil, title: String? = nil) -> [String: Any]? {
        guard problem == nil else { return nil }
        if workspace == .folder && host.hasPrefix("herdr:") { return nil }
        let targetObj: [String: Any] = docket.map { ["kind": "docket", "docket": $0] } ?? ["kind": "new_docket"]
        let workspaceObj: [String: Any] = workspace == .git
            ? [
                "kind": "git",
                "repo": repo.trimmingCharacters(in: .whitespacesAndNewlines),
                "head": head.trimmingCharacters(in: .whitespacesAndNewlines).lowercased(),
                "mode": "isolated",
            ]
            : ["kind": "folder", "path": cwd.trimmingCharacters(in: .whitespacesAndNewlines)]
        var spec: [String: Any] = [
            "v": 1,
            "target": targetObj,
            "role": ["kind": "agent"],
            "agent": ["app": app],
            "workspace": workspaceObj,
            "placement": buildRawPlacement(),
            "priority": priority.rawValue,
        ]
        if let p = prompt?.trimmingCharacters(in: .whitespacesAndNewlines), !p.isEmpty {
            spec["prompt"] = ["text": p]
        }
        if docket == nil, let t = title?.trimmingCharacters(in: .whitespacesAndNewlines), !t.isEmpty {
            spec["title"] = t
        }
        return spec
    }

    /// Stable key driving the 300 ms debounced preview task.
    func previewKey(docket: String?, app: String) -> String {
        "\(docket ?? "new")|\(app)|\(workspace.rawValue)|\(host)|\(cwd.trimmingCharacters(in: .whitespacesAndNewlines))|\(repo.trimmingCharacters(in: .whitespacesAndNewlines))|\(head.trimmingCharacters(in: .whitespacesAndNewlines).lowercased())|\(target.key)|\(requires.trimmingCharacters(in: .whitespacesAndNewlines))|\(priority.rawValue)"
    }
}

extension PlacementTarget {
    init(
        kind: TargetKind,
        worker: String?,
        pool: String?,
        label: String,
        reachable: Bool,
        slots: SlotPair?,
        members: [String],
        note: String
    ) {
        self.kind = kind
        self.worker = worker
        self.pool = pool
        self.label = label
        self.reachable = reachable
        self.slots = slots
        self.members = members
        self.note = note
    }
}

/// Workspace + placement target + priority + 300 ms debounced placement preview.
struct PlacementPicker: View {
    @Binding var state: PlacementState
    let docket: String?
    let app: String
    var suggestedFolders: [String] = []
    var labelWidth: CGFloat = 58

    @Environment(Store.self) private var store
    @State private var targetsResponse: PlacementTargets?
    @State private var preview: Explanation?
    @State private var previewError: String?
    @State private var previewLoading = false
    @State private var showWhy = false

    private static let priorityOptions: [(Priority, String)] = [
        (.interactive, "Interactive"),
        (.normal, "Normal"),
        (.background, "Background"),
    ]

    var body: some View {
        let allTargets = targetsResponse?.targets ?? []
        let shownTargets = PlacementState.targetsForWorkspace(allTargets, workspace: state.workspace)
        let selectedRow = shownTargets.first { PlacementState.targetKey($0) == state.target.key }

        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 12) {
                Text("Source")
                    .foregroundStyle(.secondary)
                    .frame(width: labelWidth, alignment: .leading)
                Picker("", selection: $state.workspace) {
                    ForEach(WorkspaceChoice.allCases) { choice in
                        Text(choice.label).tag(choice)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
                Spacer(minLength: 0)
            }

            if state.workspace == .folder {
                WherePicker(
                    host: $state.host,
                    cwd: $state.cwd,
                    suggested: suggestedFolders,
                    labelWidth: labelWidth
                )
            } else {
                HStack(spacing: 12) {
                    Text("Repo")
                        .foregroundStyle(.secondary)
                        .frame(width: labelWidth, alignment: .leading)
                    TextField("acme/api", text: $state.repo)
                        .textFieldStyle(.roundedBorder)
                        .font(.system(size: 12.5, design: .monospaced))
                }
                HStack(spacing: 12) {
                    Text("Head")
                        .foregroundStyle(.secondary)
                        .frame(width: labelWidth, alignment: .leading)
                    TextField("40-character commit SHA", text: $state.head)
                        .textFieldStyle(.roundedBorder)
                        .font(.system(size: 12, design: .monospaced))
                }
            }

            if state.workspace == .git || state.host == "local" {
                HStack(spacing: 12) {
                    Text("Target")
                        .foregroundStyle(.secondary)
                        .frame(width: labelWidth, alignment: .leading)
                    if state.workspace == .folder {
                        Text("This Mac (folder runs stay local)")
                            .font(.system(size: 12))
                            .foregroundStyle(K.text2)
                    } else {
                        Menu {
                            ForEach(shownTargets, id: \.label) { t in
                                let key = PlacementState.targetKey(t)
                                let note = PlacementState.targetNote(t)
                                Button {
                                    state.target = PlacementState.choice(from: t)
                                } label: {
                                    let text = note.isEmpty ? t.label : "\(t.label) (\(note))"
                                    if key == state.target.key {
                                        Label(text, systemImage: "checkmark")
                                    } else {
                                        Text(text)
                                    }
                                }
                            }
                        } label: {
                            Text(selectedRow?.label ?? fallbackTargetLabel)
                        }
                        .menuStyle(.button)
                        .fixedSize()
                        if let row = selectedRow {
                            let note = PlacementState.targetNote(row)
                            if !note.isEmpty {
                                Text(note)
                                    .font(.system(size: 11.5))
                                    .foregroundStyle(row.reachable ? K.muted : K.blocked)
                                    .lineLimit(1)
                            }
                        }
                    }
                    Spacer(minLength: 0)
                }

                HStack(spacing: 12) {
                    Text("Priority")
                        .foregroundStyle(.secondary)
                        .frame(width: labelWidth, alignment: .leading)
                    Picker("", selection: $state.priority) {
                        ForEach(Self.priorityOptions, id: \.0) { opt in
                            Text(opt.1).tag(opt.0)
                        }
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()
                    .fixedSize()
                    Spacer(minLength: 0)
                }

                HStack(spacing: 12) {
                    Text("Requires")
                        .foregroundStyle(.secondary)
                        .frame(width: labelWidth, alignment: .leading)
                    TextField("Optional: tool:xcodebuild, label:gpu", text: $state.requires)
                        .textFieldStyle(.roundedBorder)
                        .font(.system(size: 12))
                }
            }

            previewStrip
        }
        .task(id: docket ?? "new") {
            if let loaded = await store.runBook.fetchPlacementTargets(docket: docket) {
                targetsResponse = loaded
                state.applyTargetsDefault(loaded)
            }
        }
        .onChange(of: state.workspace) { _, next in
            if let targetsResponse {
                state.target = PlacementState.choice(fromDefault: targetsResponse.default, targets: targetsResponse.targets, workspace: next)
            } else {
                state.target = next == .folder ? .thisDevice : .auto
            }
        }
        .task(id: state.previewKey(docket: docket, app: app)) {
            guard let spec = state.buildRawRunSpec(docket: docket, app: app) else {
                preview = nil
                previewError = nil
                previewLoading = false
                return
            }
            previewLoading = true
            try? await Task.sleep(for: .milliseconds(300))
            guard !Task.isCancelled else { return }
            let res = await store.runBook.previewPlacement(spec: spec)
            guard !Task.isCancelled else { return }
            previewLoading = false
            switch res {
            case let .success(exp):
                preview = exp
                previewError = nil
            case let .failure(err):
                preview = nil
                if case let .http(_, msg, _) = err {
                    previewError = msg
                } else {
                    previewError = "Placement preview unavailable."
                }
            }
        }
    }

    private var fallbackTargetLabel: String {
        switch state.target {
        case .auto: "Auto"
        case .thisDevice: "This Mac"
        case let .pin(w, label): label ?? String(w.prefix(8))
        case let .pool(p): p
        }
    }

    @ViewBuilder
    private var previewStrip: some View {
        if previewLoading {
            HStack(spacing: 6) {
                ProgressView().controlSize(.mini)
                Text("Checking placement…")
                    .font(.system(size: 11.5))
                    .foregroundStyle(K.muted)
            }
            .padding(.leading, labelWidth + 12)
        } else if let previewError {
            Text(previewError)
                .font(.system(size: 11.5))
                .foregroundStyle(K.blocked)
                .padding(.leading, labelWidth + 12)
        } else if let preview {
            let toneColor: Color = preview.text.hasPrefix("Would start")
                ? K.working
                : (preview.stage == .placed ? K.working : preview.stage == .held || preview.stage == .eligibility || preview.stage == .capacity || preview.stage == .permits ? K.blocked : K.progress)

            VStack(alignment: .leading, spacing: 6) {
                HStack(spacing: 6) {
                    Circle().fill(toneColor).frame(width: 7, height: 7)
                    Text(preview.text)
                        .font(.system(size: 12))
                        .foregroundStyle(K.text)
                        .lineLimit(2)
                        .fixedSize(horizontal: false, vertical: true)
                    Spacer(minLength: 4)
                    if !preview.candidates.isEmpty || !preview.permits.isEmpty {
                        Button(showWhy ? "Hide why" : "Why") {
                            showWhy.toggle()
                        }
                        .buttonStyle(.link)
                        .font(.system(size: 11.5))
                    }
                }
                if showWhy {
                    ExplanationPanel(explanation: preview)
                }
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 8)
            .background(K.recessed, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: 8, style: .continuous).strokeBorder(K.line))
            .padding(.leading, labelWidth + 12)
        }
    }
}

