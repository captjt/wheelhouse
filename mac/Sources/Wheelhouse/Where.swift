import AppKit
import SwiftUI

// Where an agent starts: the host (this Mac, an enrolled worker, a Rex host) and
// a folder on it, typed or browsed. New docket's Agent mode and Start an
// agent both use it, as the web app's (web/src/Where.tsx) does. The hub
// lists hosts and folders (GET /api/hosts, /api/hosts/browse; src/hosts.rs).

/// A place an agent can start, as GET /api/hosts or enrolled Owner host workers list it.
struct HostInfo: Hashable, Identifiable {
    /// `local`, `worker:<id>`, or `rex:<label>`.
    let id: String
    /// `local`, `worker`, or `rex`.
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
        guard let id = j["id"].str, Where.hostOk(id), let kind = j["kind"].str, ["local", "worker", "rex"].contains(kind) else { return nil }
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
        let resolvedKind = kind == "worker" ? "worker" : "rex"
        return HostInfo(id: id, kind: resolvedKind, name: name, title: name, ready: false, note: "checking")
    }

    var isLocal: Bool { kind == "local" }
    var isWorker: Bool { kind == "worker" }
    /// What the picker calls it: "This Mac", or its name.
    var label: String { isLocal ? "This Mac" : name }
    /// Its kind, in words.
    var kindWords: String {
        switch kind {
        case "worker": "Enrolled worker"
        case "rex": "Rex host"
        default: "this Mac"
        }
    }
    var symbol: String {
        switch kind {
        case "local": "desktopcomputer"
        case "worker": "macmini"
        default: "server.rack"
        }
    }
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

    /// A host's id as the hub takes it (`src/hosts.rs` `Host::parse`, plus `worker:<id>` for enrolled Owner host workers).
    static func hostOk(_ id: String) -> Bool {
        if id == "local" { return true }
        let (kind, name) = split(id)
        guard kind == "rex" || kind == "worker", !name.isEmpty, name.count <= 64, !name.hasPrefix("-") else { return false }
        return name.unicodeScalars.allSatisfy { $0.isASCII && (CharacterSet.alphanumerics.contains($0) || ".-_".unicodeScalars.contains($0)) }
    }

    /// Active/enrolled Owner-trust host workers eligible for remote folder browsing & pinned runs.
    static func ownerFolderHosts(workers: [WorkerView]) -> [HostInfo] {
        workers
            .filter {
                $0.kind == .host
                    && $0.state != .revoked
                    && $0.grant.trust == "owner"
                    && ($0.capabilities?.workspace.folder ?? true)
            }
            .sorted { $0.label.localizedCaseInsensitiveCompare($1.label) == .orderedAscending }
            .map { w in
                let unreachable = w.observation.isUnreachable
                let ready = w.state == .active && !unreachable
                let note: String? = w.state != .active ? w.state.rawValue : (unreachable ? "unreachable" : nil)
                let shownLabel = Where.shown(w.label, max: 64)
                return HostInfo(
                    id: "worker:\(w.worker)",
                    kind: "worker",
                    name: shownLabel,
                    title: shownLabel,
                    ready: ready,
                    note: note
                )
            }
    }

    /// Merge server-listed repos with fallback repo slugs from worker capabilities.
    static func mergeKnownRepos(_ serverRepos: [PlacementRepoInfo], fallbackSlugs: [String] = []) -> [PlacementRepoInfo] {
        var bySlug: [String: PlacementRepoInfo] = [:]
        for r in serverRepos where PlacementState.isValidRepo(r.repo) {
            bySlug[r.repo] = r
        }
        for slug in fallbackSlugs {
            let s = slug.trimmingCharacters(in: .whitespacesAndNewlines)
            guard PlacementState.isValidRepo(s), bySlug[s] == nil else { continue }
            bySlug[s] = PlacementRepoInfo(repo: s)
        }
        return bySlug.values.sorted { $0.repo.localizedCaseInsensitiveCompare($1.repo) == .orderedAscending }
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
        case "worker": "A managed run pinned to \(host.name)'s folder"
        case "rex": "A new tab in \(host.name)'s wheelhouse session, in Rex"
        default: "A new tab in \(runtime)'s wheelhouse session"
        }
    }

    /// What an agent on another machine gets instead of `wh`.
    static func elsewhereWords(_ host: HostInfo) -> String? {
        if host.isLocal || host.isWorker { return nil }
        return "\(host.name) has no wh: Wheelhouse puts the docket's brief in its first prompt, and it answers messages in its pane."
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
    @State private var legacyHosts: [HostInfo] = [.local]
    @State private var browsing = false
    @State private var asked = false

    private var workerHosts: [HostInfo] {
        Where.ownerFolderHosts(workers: store.runBook.orderedWorkers)
    }

    private var hosts: [HostInfo] {
        var seen = Set<String>()
        var out: [HostInfo] = []
        let base = legacyHosts.contains { $0.isLocal } ? legacyHosts : [.local] + legacyHosts
        for h in base where seen.insert(h.id).inserted { out.append(h) }
        for w in workerHosts where seen.insert(w.id).inserted { out.append(w) }
        if host != "local", !seen.contains(host), !asked {
            out.append(.pending(host))
        }
        return out
    }

    private var current: HostInfo {
        if let exact = hosts.first(where: { $0.id == host }) { return exact }
        if host.hasPrefix("worker:") {
            let suffix = Where.split(host).1
            if let byLabel = workerHosts.first(where: { $0.name == suffix }) { return byLabel }
        }
        return .local
    }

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
            await loadHosts()
        }
        .onChange(of: store.runBook.version) { _, _ in
            reconcileWorkerHost()
        }
    }

    private func reconcileWorkerHost() {
        guard host.hasPrefix("worker:") else { return }
        let suffix = Where.split(host).1
        if workerHosts.contains(where: { $0.id == host && $0.ready }) { return }
        if let byLabel = workerHosts.first(where: { $0.name == suffix && $0.ready }) {
            host = byLabel.id
            return
        }
        if store.runBook.hasSnapshot {
            host = "local"
            cwd = ""
            browsing = false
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
        legacyHosts = hs.contains { $0.isLocal } ? hs : [.local] + hs
        reconcileWorkerHost()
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
            let j: JSON
            if host.isWorker {
                let workerId = Where.split(host.id).1
                j = try await store.runBook.browseWorker(worker: workerId, path: asked)
            } else {
                j = try await store.hub.get(Where.browsePath(host: host.id, path: asked), slow: true)
            }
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
    /// Optional Git branch or ref resolved server-side (empty = repo default branch).
    var gitRef: String = ""
    /// Optional explicit 40- or 64-char commit SHA override (takes precedence over `gitRef`).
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

    /// Valid Git branch or ref name for server-side resolution (mirrors Rust `valid_git_ref_name`).
    static func isValidGitRef(_ s: String) -> Bool {
        let t = s.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !t.isEmpty, t.count <= 256, !t.hasPrefix("-"), !t.contains("..") else { return false }
        return t.unicodeScalars.allSatisfy { !$0.properties.isWhitespace && $0.value >= 0x20 && $0.value != 0x7F }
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
        if t.isSandboxPool {
            var parts: [String] = []
            if let prov = t.providerLabel, !prov.isEmpty, !t.label.hasPrefix("\(prov):") {
                parts.append(prov)
            }
            if let active = t.activeSandboxes, active > 0, (t.maxSandboxes ?? 0) <= 0 {
                parts.append("\(active) active")
            }
            let base = t.note.trimmingCharacters(in: .whitespacesAndNewlines)
            if !base.isEmpty { parts.append(base) }
            return parts.joined(separator: " · ")
        }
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

    static func targetBadges(_ t: PlacementTarget) -> [PlacementTargetBadge] {
        if t.kind == .auto {
            let pools = (t.autoPools ?? []).filter { !$0.isEmpty }
            guard !pools.isEmpty else { return [] }
            return [
                PlacementTargetBadge(
                    key: "auto_pools",
                    label: "Includes sandbox pools",
                    tone: .done,
                    help: "Opted-in sandbox pools: \(pools.joined(separator: ", "))"
                )
            ]
        }
        guard t.isSandboxPool else {
            return t.kind == .pool
                ? [PlacementTargetBadge(key: "pool", label: "pool", tone: .idle, help: nil)]
                : []
        }
        var badges: [PlacementTargetBadge] = []
        if let iso = t.formattedIsolation {
            badges.append(PlacementTargetBadge(
                key: "isolation",
                label: iso,
                tone: iso == "gVisor" ? .working : .idle,
                help: "Isolation: \(iso)"
            ))
        }
        if let profile = t.egressProfile?.trimmingCharacters(in: .whitespacesAndNewlines), !profile.isEmpty {
            badges.append(PlacementTargetBadge(
                key: "egress",
                label: profile,
                tone: .idle,
                help: "Egress profile: \(profile)"
            ))
        }
        if t.autoEligible == true {
            badges.append(PlacementTargetBadge(
                key: "auto",
                label: "auto",
                tone: .done,
                help: "Opted into Auto placement"
            ))
        }
        let cap = t.sandboxCapacityLabel
        let atCap = (t.maxSandboxes ?? 0) > 0 && (t.activeSandboxes ?? 0) >= (t.maxSandboxes ?? 0)
        badges.append(PlacementTargetBadge(
            key: "capacity",
            label: cap,
            tone: atCap ? .warn : .idle,
            help: cap == "elastic" ? "Elastic sandbox capacity" : "\(t.activeSandboxes ?? 0) of \(t.maxSandboxes ?? 0) sandboxes active"
        ))
        return badges
    }

    static func groupTargets(_ targets: [PlacementTarget]) -> [PlacementTargetGroup] {
        var auto: [PlacementTarget] = []
        var workers: [PlacementTarget] = []
        var hostPools: [PlacementTarget] = []
        var sandboxPools: [PlacementTarget] = []
        for t in targets {
            switch t.kind {
            case .auto: auto.append(t)
            case .worker: workers.append(t)
            case .pool where t.isSandboxPool: sandboxPools.append(t)
            default: hostPools.append(t)
            }
        }
        return [
            PlacementTargetGroup(id: .auto, title: "Auto", targets: auto),
            PlacementTargetGroup(id: .workers, title: "Macs", targets: workers),
            PlacementTargetGroup(id: .hostPools, title: "Host pools", targets: hostPools),
            PlacementTargetGroup(id: .sandboxPools, title: "Sandbox pools (Yard)", targets: sandboxPools),
        ].filter { !$0.targets.isEmpty }
    }

    static func targetMenuText(_ t: PlacementTarget) -> String {
        let badges = targetBadges(t)
        let note = targetNote(t)
        if t.isSandboxPool {
            let meta = (badges.map(\.label) + (note.isEmpty ? [] : [note])).joined(separator: " · ")
            return meta.isEmpty ? t.label : "\(t.label) — \(meta)"
        }
        if t.kind == .auto, let first = badges.first {
            return "\(t.label) (\(first.label))"
        }
        return note.isEmpty ? t.label : "\(t.label) (\(note))"
    }

    static let suggestedRequires: [String] = ["os:macos", "os:linux", "xcode", "gvisor"]

    static func isValidAutoPool(_ raw: String) -> Bool {
        let s = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let colon = s.firstIndex(of: ":"),
              colon > s.startIndex,
              s.index(after: colon) < s.endIndex,
              s.lastIndex(of: ":") == colon
        else { return false }
        return s.unicodeScalars.allSatisfy { !$0.properties.isWhitespace && $0.value >= 0x20 && $0.value != 0x7F }
    }

    struct ProviderPoolOption: Equatable, Hashable, Sendable, Identifiable {
        let name: String
        let label: String
        let subtitle: String
        let reachable: Bool
        let autoEligible: Bool
        var id: String { name }
    }

    struct PlacementSettingOption: Equatable, Hashable, Sendable, Identifiable {
        enum Group: String, Equatable, Hashable, Sendable {
            case inherit
            case auto
            case sandboxPools = "sandbox_pools"
            case hostPools = "host_pools"
            case workers
            case custom
        }

        let value: String
        let label: String
        let group: Group
        var id: String { value.isEmpty ? "__inherit" : value }
    }

    static func providerPoolOptions(from targets: [PlacementTarget]) -> [ProviderPoolOption] {
        var out: [ProviderPoolOption] = []
        var seen = Set<String>()
        for t in targets where t.isSandboxPool {
            let rawName = (t.pool ?? t.label).trimmingCharacters(in: .whitespacesAndNewlines)
            let name: String
            if isValidAutoPool(rawName) {
                name = rawName
            } else if let prov = t.providerLabel?.trimmingCharacters(in: .whitespacesAndNewlines),
                      !prov.isEmpty,
                      !rawName.isEmpty,
                      isValidAutoPool("\(prov):\(rawName)")
            {
                name = "\(prov):\(rawName)"
            } else {
                continue
            }
            guard seen.insert(name).inserted else { continue }
            let egress = t.egressProfile?.trimmingCharacters(in: .whitespacesAndNewlines)
            let bits = [
                t.formattedIsolation,
                egress?.isEmpty == false ? egress : nil,
                t.sandboxCapacityLabel,
                t.reachable ? nil : "offline",
            ].compactMap { $0 }
            out.append(ProviderPoolOption(
                name: name,
                label: t.label.isEmpty ? name : t.label,
                subtitle: bits.joined(separator: " · "),
                reachable: t.reachable,
                autoEligible: t.autoEligible == true
            ))
        }
        return out
    }

    static func settingOptions(
        from targets: [PlacementTarget],
        workers: [WorkerView] = [],
        allowInherit: Bool = false,
        currentValue: String? = nil
    ) -> [PlacementSettingOption] {
        var out: [PlacementSettingOption] = []
        var seen = Set<String>()
        func push(_ opt: PlacementSettingOption) {
            if seen.insert(opt.value).inserted { out.append(opt) }
        }

        if allowInherit {
            push(PlacementSettingOption(value: "", label: "Inherit repo default", group: .inherit))
        }

        let autoPools = targets.first(where: { $0.kind == .auto })?.autoPools?.filter { !$0.isEmpty } ?? []
        push(PlacementSettingOption(
            value: "auto",
            label: autoPools.isEmpty ? "Auto" : "Auto (includes sandbox pools)",
            group: .auto
        ))

        for t in targets where t.isSandboxPool {
            let poolName = (t.pool ?? t.label).trimmingCharacters(in: .whitespacesAndNewlines)
            guard !poolName.isEmpty, !poolName.contains(where: \.isWhitespace) else { continue }
            let egress = t.egressProfile?.trimmingCharacters(in: .whitespacesAndNewlines)
            let bits = [
                "Sandbox",
                t.formattedIsolation,
                egress?.isEmpty == false ? egress : nil,
                t.sandboxCapacityLabel,
                t.reachable ? nil : "offline",
            ].compactMap { $0 }
            push(PlacementSettingOption(
                value: "pool:\(poolName)",
                label: "\(poolName) — \(bits.joined(separator: " · "))",
                group: .sandboxPools
            ))
        }

        for t in targets where t.kind == .pool && !t.isSandboxPool {
            let poolName = (t.pool ?? t.label).trimmingCharacters(in: .whitespacesAndNewlines)
            guard !poolName.isEmpty, !poolName.contains(where: \.isWhitespace) else { continue }
            let members = t.members.isEmpty ? "" : " (\(t.members.joined(separator: ", ")))"
            let off = t.reachable ? "" : " · offline"
            push(PlacementSettingOption(
                value: "pool:\(poolName)",
                label: "\(poolName) — Host pool\(members)\(off)",
                group: .hostPools
            ))
        }

        for t in targets where t.kind == .worker {
            var token: String?
            if !t.label.isEmpty, !t.label.contains(where: \.isWhitespace) {
                token = t.label
            } else if let wid = t.worker {
                if let match = workers.first(where: { $0.worker == wid }), !match.label.isEmpty, !match.label.contains(where: \.isWhitespace) {
                    token = match.label
                } else if !wid.isEmpty, !wid.contains(where: \.isWhitespace) {
                    token = wid
                }
            }
            guard let pinToken = token else { continue }
            let off = t.reachable ? "" : " (offline)"
            let display = t.label == pinToken ? "\(t.label)\(off)" : "\(t.label) (\(pinToken))\(off)"
            push(PlacementSettingOption(value: "pin:\(pinToken)", label: display, group: .workers))
        }

        if let cur = currentValue?.trimmingCharacters(in: .whitespacesAndNewlines), !cur.isEmpty, !seen.contains(cur) {
            push(PlacementSettingOption(value: cur, label: "\(cur) (saved)", group: .custom))
        }

        return out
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
        if !h.isEmpty {
            if !Self.isValidGitOid(h) { return "Commit SHA must be 40 or 64 hex characters." }
            return nil
        }
        let ref = gitRef.trimmingCharacters(in: .whitespacesAndNewlines)
        if !ref.isEmpty, !Self.isValidGitRef(ref) {
            return "Branch/ref must not contain spaces, .., or start with -."
        }
        return nil
    }

    func buildRawPlacement() -> [String: Any] {
        let reqs = Self.parseRequires(requires)
        if workspace == .folder {
            if host.hasPrefix("worker:") {
                let workerId = Where.split(host).1
                var obj: [String: Any] = ["mode": "pin", "worker": workerId]
                if !reqs.isEmpty { obj["requires"] = reqs }
                return obj
            }
            if host != "local", host.hasPrefix("rex:") {
                var obj: [String: Any] = ["mode": "basic", "host": host]
                if !reqs.isEmpty { obj["requires"] = reqs }
                return obj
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
    /// Returns nil when incomplete or for an invalid host.
    func buildRawRunSpec(docket: String?, app: String, prompt: String? = nil, title: String? = nil) -> [String: Any]? {
        guard problem == nil else { return nil }
        if workspace == .folder && !Where.hostOk(host) { return nil }
        let targetObj: [String: Any] = docket.map { ["kind": "docket", "docket": $0] } ?? ["kind": "new_docket"]
        let workspaceObj: [String: Any]
        if workspace == .git {
            var git: [String: Any] = [
                "kind": "git",
                "repo": repo.trimmingCharacters(in: .whitespacesAndNewlines),
                "mode": "isolated",
            ]
            let h = head.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            let ref = gitRef.trimmingCharacters(in: .whitespacesAndNewlines)
            if !h.isEmpty {
                git["head"] = h
            } else if !ref.isEmpty {
                git["ref"] = ref
            }
            workspaceObj = git
        } else {
            workspaceObj = ["kind": "folder", "path": cwd.trimmingCharacters(in: .whitespacesAndNewlines)]
        }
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
        "\(docket ?? "new")|\(app)|\(workspace.rawValue)|\(host)|\(cwd.trimmingCharacters(in: .whitespacesAndNewlines))|\(repo.trimmingCharacters(in: .whitespacesAndNewlines))|\(gitRef.trimmingCharacters(in: .whitespacesAndNewlines))|\(head.trimmingCharacters(in: .whitespacesAndNewlines).lowercased())|\(target.key)|\(requires.trimmingCharacters(in: .whitespacesAndNewlines))|\(priority.rawValue)"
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
    @State private var serverRepos: [PlacementRepoInfo] = []
    @State private var repoRefs: PlacementRepoRefs?
    @State private var loadingRefs = false
    @State private var showSha = false
    @State private var preview: Explanation?
    @State private var previewError: String?
    @State private var previewLoading = false
    @State private var showWhy = false

    private static let priorityOptions: [(Priority, String)] = [
        (.interactive, "Interactive"),
        (.normal, "Normal"),
        (.background, "Background"),
    ]

    private var knownRepos: [PlacementRepoInfo] {
        let fallback = store.runBook.orderedWorkers.flatMap { $0.capabilities?.workspace.repos ?? [] }
        return Where.mergeKnownRepos(serverRepos, fallbackSlugs: fallback)
    }

    private var pinnedWorkerLabel: String? {
        guard state.host.hasPrefix("worker:") else { return nil }
        let wid = Where.split(state.host).1
        return store.runBook.workers[wid]?.label ?? wid
    }

    var body: some View {
        let allTargets = targetsResponse?.targets ?? []
        let shownTargets = PlacementState.targetsForWorkspace(allTargets, workspace: state.workspace)
        let selectedRow = shownTargets.first { PlacementState.targetKey($0) == state.target.key }
        let trimmedRepo = state.repo.trimmingCharacters(in: .whitespacesAndNewlines)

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
                    HStack(spacing: 6) {
                        TextField("acme/api", text: $state.repo)
                            .textFieldStyle(.roundedBorder)
                            .font(.system(size: 12.5, design: .monospaced))
                        if !knownRepos.isEmpty {
                            Menu {
                                ForEach(knownRepos) { r in
                                    Button {
                                        if state.repo != r.repo {
                                            state.repo = r.repo
                                            state.gitRef = r.defaultBranch ?? ""
                                            state.head = ""
                                        }
                                    } label: {
                                        let suffix = r.defaultBranch.map { " (\($0))" } ?? ""
                                        if r.repo == trimmedRepo {
                                            Label(r.repo + suffix, systemImage: "checkmark")
                                        } else {
                                            Text(r.repo + suffix)
                                        }
                                    }
                                }
                            } label: {
                                Label("Repos", systemImage: "chevron.down")
                                    .labelStyle(.iconOnly)
                            }
                            .menuStyle(.borderlessButton)
                            .fixedSize()
                            .help("Pick a known repository")
                        }
                    }
                }
                HStack(spacing: 12) {
                    Text("Branch")
                        .foregroundStyle(.secondary)
                        .frame(width: labelWidth, alignment: .leading)
                    HStack(spacing: 6) {
                        TextField(repoRefs?.defaultBranch ?? "default branch", text: $state.gitRef)
                            .textFieldStyle(.roundedBorder)
                            .font(.system(size: 12.5, design: .monospaced))
                        if loadingRefs {
                            ProgressView().controlSize(.mini)
                        } else if let branches = repoRefs?.branches, !branches.isEmpty {
                            Menu {
                                ForEach(branches) { b in
                                    Button {
                                        state.gitRef = b.name
                                        state.head = ""
                                    } label: {
                                        let shortSha = String(b.head.prefix(7))
                                        let label = "\(b.name)  (\(shortSha))"
                                        if state.gitRef == b.name {
                                            Label(label, systemImage: "checkmark")
                                        } else {
                                            Text(label)
                                        }
                                    }
                                }
                            } label: {
                                Label("Branches", systemImage: "arrow.triangle.branch")
                            }
                            .menuStyle(.borderlessButton)
                            .fixedSize()
                            .help("Pick a branch on \(trimmedRepo)")
                        }
                    }
                }
                DisclosureGroup("Commit SHA (optional)", isExpanded: $showSha) {
                    HStack(spacing: 12) {
                        Text("SHA")
                            .foregroundStyle(.secondary)
                            .frame(width: labelWidth, alignment: .leading)
                        TextField("Optional 40-character commit SHA (overrides branch)", text: $state.head)
                            .textFieldStyle(.roundedBorder)
                            .font(.system(size: 12, design: .monospaced))
                    }
                    .padding(.top, 4)
                }
                .font(.system(size: 11.5))
                .foregroundStyle(.secondary)
                .padding(.leading, labelWidth + 12)
            }

            HStack(spacing: 12) {
                Text("Target")
                    .foregroundStyle(.secondary)
                    .frame(width: labelWidth, alignment: .leading)
                if state.workspace == .folder {
                    if let wLabel = pinnedWorkerLabel {
                        Text("Pinned to \(wLabel) (enrolled worker)")
                            .font(.system(size: 12))
                            .foregroundStyle(K.text2)
                    } else if state.host.hasPrefix("rex:") {
                        Text("\(Where.split(state.host).1) (Rex host)")
                            .font(.system(size: 12))
                            .foregroundStyle(K.text2)
                    } else {
                        Text("This Mac (folder runs stay local)")
                            .font(.system(size: 12))
                            .foregroundStyle(K.text2)
                    }
                } else {
                    let groups = PlacementState.groupTargets(shownTargets)
                    Menu {
                        ForEach(groups) { group in
                            Section(group.title) {
                                ForEach(group.targets, id: \.self) { t in
                                    let key = PlacementState.targetKey(t)
                                    let text = PlacementState.targetMenuText(t)
                                    Button {
                                        state.target = PlacementState.choice(from: t)
                                    } label: {
                                        if key == state.target.key {
                                            Label(text, systemImage: "checkmark")
                                        } else {
                                            Text(text)
                                        }
                                    }
                                }
                            }
                        }
                    } label: {
                        Text(selectedRow?.label ?? fallbackTargetLabel)
                    }
                    .menuStyle(.button)
                    .fixedSize()
                    if let row = selectedRow {
                        let badges = PlacementState.targetBadges(row)
                        let note = PlacementState.targetNote(row)
                        HStack(spacing: 4) {
                            ForEach(badges) { badge in
                                Chip(text: badge.label, color: K.execution(badge.tone))
                                    .help(badge.help ?? badge.label)
                            }
                            if !note.isEmpty {
                                Text(note)
                                    .font(.system(size: 11.5))
                                    .foregroundStyle(row.reachable ? K.muted : K.blocked)
                                    .lineLimit(1)
                            }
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

            previewStrip
        }
        .task(id: docket ?? "new") {
            async let loadedTargets = store.runBook.fetchPlacementTargets(docket: docket)
            async let loadedRepos = store.runBook.fetchPlacementRepos()
            let (targets, repos) = await (loadedTargets, loadedRepos)
            serverRepos = repos
            if let targets {
                targetsResponse = targets
                state.applyTargetsDefault(targets)
            }
        }
        .task(id: "\(state.workspace.rawValue)|\(trimmedRepo)") {
            guard state.workspace == .git, PlacementState.isValidRepo(trimmedRepo) else {
                repoRefs = nil
                loadingRefs = false
                return
            }
            loadingRefs = true
            let loaded = await store.runBook.fetchPlacementRefs(repo: trimmedRepo)
            guard !Task.isCancelled else { return }
            loadingRefs = false
            repoRefs = loaded
            if let defBranch = loaded?.defaultBranch,
               !defBranch.isEmpty,
               state.head.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
               state.gitRef.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            {
                state.gitRef = defBranch
            }
        }
        .onChange(of: state.head) { _, next in
            if !next.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                showSha = true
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

