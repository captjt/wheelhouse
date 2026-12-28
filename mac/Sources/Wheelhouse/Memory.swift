import SwiftUI

// Memory: what agents should know about each repo (src/memory.rs), as the
// app shows it (src/memory_view.rs). The same place as the web app's: a
// repo's memories as a list or a map by meaning, one memory's story beside
// them, and a preview of what an agent would be handed for a question.
// Docket pages show what their agents were given (`MemoryGivenSection`).

// ---- words ----

enum Whose: String, CaseIterable {
    case person, agent, waiting

    init(tier: String) {
        self = tier == "accepted" ? .person : tier == "agent" ? .agent : .waiting
    }

    var label: String {
        switch self {
        case .person: "Yours"
        case .agent: "Agents'"
        case .waiting: "Waiting"
        }
    }

    var long: String {
        switch self {
        case .person: "Yours: written, imported or accepted by you"
        case .agent: "An agent's note: handed out at once, labelled as an agent's"
        case .waiting: "Waiting for you: shaped by untrusted input, or an agent's change to one of yours"
        }
    }

    var color: Color {
        switch self {
        case .person: K.memPerson
        case .agent: K.memAgent
        case .waiting: K.memWaiting
        }
    }
}

func memTierWords(_ t: String) -> String {
    switch t {
    case "accepted": "Yours"
    case "agent": "An agent's note"
    case "proposed": "Proposed change: waits for you"
    default: "Quarantined: written after untrusted input"
    }
}

/// How the hub found what it handed out (`memory_log.how`).
func memHowWords(_ how: String?) -> String {
    guard let how, !how.isEmpty else { return "" }
    let failed = how.contains("(pick failed)")
    let base = how.replacingOccurrences(of: " (pick failed)", with: "")
    let w = switch base {
    case "shortlist": "keywords and meaning"
    case "keywords": "keywords"
    case "pick:api": "picked by Haiku"
    case "pick:claude": "picked by Haiku (claude -p)"
    case "id": "by id"
    default: base
    }
    return failed ? "\(w), the pick failed" : w
}

private func eventWords(_ e: String) -> String {
    switch e {
    case "UserPromptSubmit", "PreInvocation": "With a prompt"
    case "recall": "wh recall"
    case "SessionStart": "At session start"
    default: e
    }
}

private func shortId(_ id: String) -> String {
    String(id.replacingOccurrences(of: "sha256:", with: "").prefix(12))
}

private func q(_ s: String) -> String {
    s.addingPercentEncoding(withAllowedCharacters: .alphanumerics.union(CharacterSet(charactersIn: "-._~"))) ?? s
}

struct WhoseDot: View {
    let tier: String
    var size: CGFloat = 8
    var body: some View {
        Circle().fill(Whose(tier: tier).color).frame(width: size, height: size).help(memTierWords(tier))
    }
}

// ---- the place ----

struct MemoryScreen: View {
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    @AppStorage("memory:repo") private var savedRepo = ""
    @AppStorage("memory:mode") private var mode = "list"
    @State private var filter = "all"
    @State private var repos: [JSON] = []
    @State private var mems: [JSON] = []
    @State private var listed = ""
    @State private var error: String?
    @State private var question = ""
    @State private var preview: JSON?
    @State private var asking = false

    private var repo: String? {
        repos.contains { $0["repo"].str == savedRepo } ? savedRepo : repos.first?["repo"].str
    }

    private var shown: [JSON] {
        mems.filter { m in
            switch filter {
            case "all": true
            case "new": m["new"].bool
            default: Whose(tier: m["tier"].str ?? "").rawValue == filter
            }
        }
    }

    var body: some View {
        // A [[link]] selects by short id: the list's full one, once it's known.
        let sel = nav.selected(.memory).map { s in mems.first { shortId($0["id"].str ?? "") == shortId(s) }?["id"].str ?? s }
        Group {
            if let error, repos.isEmpty {
                ContentUnavailableView("Couldn't read memory", systemImage: "exclamationmark.triangle", description: Text(error))
            } else if repos.isEmpty && listed == "-" {
                ContentUnavailableView("No memories yet", systemImage: Place.memory.symbol, description: Text("Agents keep what later work on a repo should know with wh remember; a Claude Code memory folder comes in with wh memory import."))
            } else if mode == "map", let repo {
                // The map takes the room; the memory open beside it, as in the web app.
                HStack(spacing: 0) {
                    VStack(spacing: 0) {
                        ask
                        Divider()
                        if let p = preview {
                            PreviewList(p: p, selected: sel) { nav.select($0, in: .memory) }.frame(height: 250)
                            Divider()
                        }
                        MemoryMapView(repo: repo, mems: mems, shown: shown, selected: sel, preview: preview) { nav.select($0, in: .memory) }
                    }
                    if let sel {
                        Rectangle().fill(K.line).frame(width: 1)
                        MemoryDetail(id: sel) { nav.select($0, in: .memory) } changed: { Task { await loadList() } }
                            .id(sel)
                            .frame(width: 460)
                    }
                }
            } else {
                SplitPane {
                    VStack(spacing: 0) {
                        ask
                        Divider()
                        if let p = preview {
                            PreviewList(p: p, selected: sel) { nav.select($0, in: .memory) }
                        } else {
                            list(sel)
                        }
                    }
                } detail: {
                    if let sel {
                        MemoryDetail(id: sel) { nav.select($0, in: .memory) } changed: { Task { await loadList() } }
                            .id(sel)
                    } else {
                        ContentUnavailableView("No memory selected", systemImage: Place.memory.symbol, description: Text("Pick one to see where it came from, its versions, and the agents it was handed to."))
                    }
                }
            }
        }
        .navigationSubtitle(repo.map { "\($0) · \(mems.count)" } ?? "")
        // As it opens, and when memory may have changed (a refresh, a
        // `memory` event). An agent's `wh remember` sends no event of its own
        // yet: look again once a minute while it's on screen.
        .task(id: store.memoryChanges) {
            await loadRepos()
            await loadList()
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(60))
                if Task.isCancelled { return }
                if onScreen() {
                    await loadRepos()
                    await loadList()
                }
            }
        }
        .task(id: repo) {
            preview = nil
            await loadList()
            // A snapshot of a preview (`WH_SNAP_ASK`: the question).
            if Snapshot.requested != nil, let a = ProcessInfo.processInfo.environment["WH_SNAP_ASK"], repo != nil {
                question = a
                await runPreview()
            }
        }
        .toolbar {
            ToolbarItemGroup {
                Menu {
                    ForEach(repos, id: \.self) { r in
                        let name = r["repo"].str ?? ""
                        Button { savedRepo = name; nav.select(nil, in: .memory) } label: {
                            Text("\(name)  \(r["live"].int ?? 0)")
                        }
                    }
                } label: {
                    Label(repo ?? "Repo", systemImage: "folder").labelStyle(.titleAndIcon)
                }
                .help("Show another repo's memory")
                Picker("Show", selection: $filter) {
                    Text("All").tag("all")
                    ForEach(Whose.allCases, id: \.self) { w in Text(w.label).tag(w.rawValue) }
                    Text("New this week").tag("new")
                }
                .pickerStyle(.segmented)
                .help("Yours: written, imported or accepted by you. Agents': an agent's notes, handed out at once. Waiting: for you to accept.")
                Picker("View", selection: $mode) {
                    Image(systemName: "list.bullet").tag("list")
                    Image(systemName: "point.3.connected.trianglepath.dotted").tag("map")
                }
                .pickerStyle(.segmented)
                .help("As a list, or as a map: close together means close in meaning")
            }
        }
    }

    private var ask: some View {
        HStack(spacing: 8) {
            Image(systemName: "magnifyingglass").foregroundStyle(K.muted)
            TextField("What would an agent get for…", text: $question)
                .textFieldStyle(.plain)
                .onSubmit { Task { await runPreview() } }
            if preview != nil {
                Button("Clear") { preview = nil }.buttonStyle(.link)
            }
            Button(asking ? "Finding…" : "Preview") { Task { await runPreview() } }
                .disabled(question.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || asking)
        }
        .padding(.horizontal, 12)
        .frame(height: 40)
    }

    private func list(_ sel: String?) -> some View {
        let groups = Dictionary(grouping: shown) { $0["type"].str ?? "" }
            .map { (key: $0.key, mems: $0.value.sorted { a, b in
                let x = String((a["recorded_at"].str ?? "").prefix(16)), y = String((b["recorded_at"].str ?? "").prefix(16))
                return x != y ? x > y : (a["subject"].str ?? "") < (b["subject"].str ?? "")
            }) }
            .sorted { $0.mems.count != $1.mems.count ? $0.mems.count > $1.mems.count : $0.key < $1.key }
        return Group {
            if shown.isEmpty && listed == repo {
                ContentUnavailableView(filter == "new" ? "Nothing new this week" : "Nothing here", systemImage: Place.memory.symbol)
            } else {
                List(selection: Binding<String?>(get: { sel }, set: { nav.select($0, in: .memory) })) {
                    ForEach(groups, id: \.key) { g in
                        Section {
                            ForEach(g.mems, id: \.self) { m in
                                MemoryRow(m: m).tag(m["id"].str ?? "")
                            }
                        } header: {
                            HStack(spacing: 7) {
                                Text(g.key.capitalized).font(.system(size: 12, weight: .semibold)).foregroundStyle(K.text)
                                Text("\(g.mems.count)").font(.system(size: 11.5)).foregroundStyle(.tertiary)
                            }
                        }
                    }
                }
                .listStyle(.inset)
                .scrollContentBackground(.hidden)
            }
        }
    }

    private func loadRepos() async {
        do {
            let d = try await store.hub.get("/api/memory/repos")
            if d["repos"].array != repos { repos = d["repos"].array }
            error = nil
            if repos.isEmpty { listed = "-" }
        } catch {
            self.error = Store.words(error)
        }
    }

    private func loadList() async {
        guard let repo else { return }
        do {
            let d = try await store.hub.get("/api/memory/list?repo=\(q(repo))")
            guard d["repo"].str == repo else { return }
            if d["memories"].array != mems { mems = d["memories"].array }
            listed = repo
        } catch {
            store.toast("Couldn't read \(repo)'s memory: \(Store.words(error))", error: true)
        }
    }

    private func runPreview() async {
        let text = question.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty, let repo else { return }
        asking = true
        defer { asking = false }
        do {
            preview = try await store.hub.post("/api/memory/preview", ["repo": repo, "query": String(text.prefix(2000))], slow: true)
        } catch {
            store.toast("Couldn't preview: \(Store.words(error))", error: true)
        }
    }
}

struct MemoryRow: View {
    let m: JSON
    var body: some View {
        let handed = m["handed"].int ?? 0
        let tier = m["tier"].str ?? ""
        HStack(alignment: .top, spacing: 9) {
            WhoseDot(tier: tier).padding(.top, 5)
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 6) {
                    Text(m["subject"].str ?? "").font(.system(size: 13, weight: .medium)).lineLimit(1)
                    if tier == "proposed" || tier == "quarantined" {
                        Chip(text: tier == "proposed" ? "Proposed" : "Quarantined", color: K.memWaiting)
                    }
                    Spacer(minLength: 4)
                    if handed > 0 {
                        Text("\(handed)×").font(.system(size: 11.5)).foregroundStyle(.secondary).monospacedDigit()
                            .help("Handed to agents \(plural(handed, "time")), last \(agoLong(m["last_handed"].str))")
                    }
                    Text(ago(m["recorded_at"].str)).font(.system(size: 11.5)).foregroundStyle(.tertiary)
                }
                Text(m["summary"].str ?? "").font(.system(size: 11.5)).foregroundStyle(.secondary).lineLimit(2)
            }
        }
        .padding(.vertical, 3)
    }
}

// ---- the preview ----

struct PreviewList: View {
    let p: JSON
    let selected: String?
    let open: (String) -> Void

    var body: some View {
        let floor = p["floor"].double ?? 0
        let rows = p["shortlist"].array
        let handed = rows.filter { $0["handed"].int != nil }.sorted { ($0["handed"].int ?? 0) < ($1["handed"].int ?? 0) }
        let rest = rows.filter { $0["handed"].int == nil }
        VStack(alignment: .leading, spacing: 0) {
            VStack(alignment: .leading, spacing: 3) {
                Text(handed.isEmpty ? "An agent would get nothing" : "An agent would get \(handed.count)").font(.system(size: 13, weight: .semibold))
                Text(p["off"].text
                    ?? (handed.isEmpty && rows.contains { $0["cut"].bool } ? "What it found doesn't fit the hook's budget (WH_MEMORY_AUTO_BUDGET)" : nil)
                    ?? (handed.isEmpty
                    ? (p["by_meaning"].bool ? "Nothing on the shortlist is close enough in meaning (\(String(format: "%.2f", floor)))" : "No keywords matched")
                    : p["how"].str == "shortlist"
                    ? "The first on the shortlist close enough in meaning (\(String(format: "%.2f", floor)) or more)"
                    : "Found by \(memHowWords(p["how"].str))"))
                    .font(.system(size: 11.5)).foregroundStyle(.secondary)
            }
            .padding(.horizontal, 14).padding(.vertical, 10)
            Divider()
            List(selection: Binding<String?>(get: { selected }, set: { if let v = $0 { open(v) } })) {
                ForEach(handed + rest, id: \.self) { r in
                    PreviewRow(r: r, floor: floor).tag(r["id"].str ?? "")
                }
                if rows.isEmpty {
                    Text("No memory on \(p["repo"].str ?? "this repo") matches it by words or meaning.").foregroundStyle(.secondary)
                }
            }
            .listStyle(.inset)
            .scrollContentBackground(.hidden)
        }
    }
}

private struct PreviewRow: View {
    let r: JSON
    let floor: Double
    var body: some View {
        let n = r["handed"].int
        HStack(alignment: .top, spacing: 8) {
            Text(n.map(String.init) ?? "").font(.system(size: 12, weight: .bold)).monospacedDigit().frame(width: 14, alignment: .trailing)
            WhoseDot(tier: r["tier"].str ?? "").padding(.top, 5)
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 6) {
                    Text(r["subject"].str ?? "").font(.system(size: 13, weight: .medium)).lineLimit(1)
                    if r["cut"].bool { Chip(text: "Over budget").help("Found, but the hook's text had no room left for it") }
                }
                HStack(spacing: 8) {
                    Text("words \(r["keywords"].int.map { "#\($0)" } ?? "–")").help("Rank among keyword matches")
                    Text("meaning \(r["meaning"].int.map { "#\($0)" } ?? "–")").help("Rank by closeness in meaning")
                    Spacer(minLength: 4)
                    if let c = r["cos"].double { ClosenessBar(cos: c, floor: floor) }
                }
                .font(.system(size: 11)).foregroundStyle(.secondary).monospacedDigit()
            }
        }
        .opacity(n == nil ? 0.72 : 1)
        .padding(.vertical, 2)
    }
}

/// A memory's closeness to a question: a bar, with the floor marked.
struct ClosenessBar: View {
    let cos: Double
    let floor: Double
    private func at(_ v: Double) -> Double { max(0, min(1, (v - 0.4) / 0.5)) }
    var body: some View {
        HStack(spacing: 6) {
            ZStack(alignment: .leading) {
                Capsule().fill(K.sel).frame(width: 70, height: 5)
                Capsule().fill(cos >= floor ? K.accent : K.faint).frame(width: 70 * at(cos), height: 5)
                Rectangle().fill(K.text2).frame(width: 1.5, height: 10).offset(x: 70 * at(floor) - 0.75)
            }
            Text(String(format: "%.2f", cos)).frame(width: 28, alignment: .trailing)
        }
        .help("\(String(format: "%.3f", cos)), \(cos >= floor ? "above" : "below") the floor of \(String(format: "%.3f", floor))")
    }
}

// ---- the map ----

struct MemoryMapView: View {
    @Environment(Store.self) private var store
    let repo: String
    let mems: [JSON]
    let shown: [JSON]
    let selected: String?
    let preview: JSON?
    let open: (String) -> Void
    @State private var data: JSON?
    @State private var error: String?
    @State private var hover: String?
    @State private var zoom: CGFloat = 1
    @State private var zoomAt: CGFloat = 1
    @State private var pan: CGSize = .zero
    @State private var panAt: CGSize = .zero

    var body: some View {
        GeometryReader { geo in
            let pts = places(in: geo.size)
            let byId = Dictionary(mems.map { ($0["id"].str ?? "", $0) }, uniquingKeysWith: { a, _ in a })
            let on = Set(shown.compactMap { $0["id"].str })
            let listed = preview.map { Set($0["shortlist"].array.compactMap { $0["id"].str }) }
            let handed = preview?["handed"].strings ?? []
            let focus = hover ?? selected
            let lines = (data?["links"].array ?? []).compactMap { l -> (String, String)? in
                guard let a = l[0].str, let b = l[1].str, a == focus || b == focus else { return nil }
                return (a, b)
            }
            let linked = Set(lines.flatMap { [$0.0, $0.1] })
            ZStack(alignment: .bottomLeading) {
                K.recessed
                Canvas { ctx, _ in
                    for (a, b) in lines {
                        guard let pa = pts[a], let pb = pts[b], on.contains(a), on.contains(b) else { continue }
                        var path = Path()
                        path.move(to: pa)
                        path.addLine(to: pb)
                        ctx.stroke(path, with: .color(K.text2.opacity(0.7)), lineWidth: 1.2)
                    }
                    if let star = star(pts) {
                        for id in handed {
                            guard let p = pts[id] else { continue }
                            var path = Path()
                            path.move(to: star)
                            path.addLine(to: p)
                            ctx.stroke(path, with: .color(K.text), style: StrokeStyle(lineWidth: 1, dash: [3, 3]))
                        }
                    }
                    for (id, p) in pts {
                        guard let m = byId[id], on.contains(id) else { continue }
                        let r = radius(m)
                        let dim = listed.map { !$0.contains(id) } ?? (selected != nil && hover == nil && id != selected && !linked.contains(id))
                        let rect = CGRect(x: p.x - r, y: p.y - r, width: 2 * r, height: 2 * r)
                        ctx.opacity = dim ? 0.14 : 1
                        ctx.fill(Path(ellipseIn: rect.insetBy(dx: -1.5, dy: -1.5)), with: .color(K.recessed))
                        ctx.fill(Path(ellipseIn: rect), with: .color(Whose(tier: m["tier"].str ?? "").color))
                        if id == selected || listed?.contains(id) == true {
                            ctx.stroke(Path(ellipseIn: rect.insetBy(dx: -2, dy: -2)), with: .color(K.text), lineWidth: id == selected ? 2.5 : 1.5)
                        }
                        ctx.opacity = 1
                    }
                    for (i, id) in handed.enumerated() {
                        guard let p = pts[id], let m = byId[id] else { continue }
                        ctx.draw(Text("\(i + 1)").font(.system(size: 11, weight: .bold)).foregroundStyle(K.text), at: CGPoint(x: p.x + radius(m) + 6, y: p.y - radius(m)))
                    }
                    if let s = star(pts) {
                        ctx.draw(Text("★").font(.system(size: 16)).foregroundStyle(K.text), at: s)
                    }
                }
                .contentShape(Rectangle())
                .onContinuousHover { phase in
                    if case let .active(at) = phase { hover = nearest(at, pts, on) } else { hover = nil }
                }
                .gesture(SpatialTapGesture().onEnded { v in if let id = nearest(v.location, pts, on) { open(id) } })
                .gesture(DragGesture(minimumDistance: 4)
                    .onChanged { v in pan = CGSize(width: panAt.width + v.translation.width, height: panAt.height + v.translation.height) }
                    .onEnded { _ in panAt = pan })
                .gesture(MagnifyGesture()
                    .onChanged { v in zoom = min(8, max(0.5, zoomAt * v.magnification)) }
                    .onEnded { _ in zoomAt = zoom })

                legend(pts, byId)
                if let id = hover, let m = byId[id], let p = pts[id] {
                    tip(m).position(x: min(p.x + 170, geo.size.width - 170), y: min(p.y + 50, geo.size.height - 50))
                }
                if data == nil {
                    Text(error.map { "Couldn't lay out the map: \($0)" } ?? "Laying out the map…").foregroundStyle(K.muted).frame(maxWidth: .infinity, maxHeight: .infinity)
                } else if data?["too_many"].bool == true {
                    Text("Too many memories to map here; the list has them all.").foregroundStyle(K.muted).frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
            .clipped()
        }
        .task(id: repo) { zoom = 1; zoomAt = 1; pan = .zero; panAt = .zero }
        // Again when memories come or go: the hub keeps the old places, so it's quick.
        .task(id: "\(repo) \(mems.count) \(mems.first?["id"].str ?? "")") {
            if data?["repo"].str != repo { data = nil }
            error = nil
            do {
                let d = try await store.hub.get("/api/memory/map?repo=\(q(repo))", slow: true)
                if d["repo"].str == repo { data = d }
            } catch {
                self.error = Store.words(error)
            }
        }
    }

    private func places(in size: CGSize) -> [String: CGPoint] {
        let pad: CGFloat = 36
        let side = max(10, min(size.width, size.height) - 2 * pad)
        let ox = (size.width - side) / 2, oy = (size.height - side) / 2
        let cx = size.width / 2, cy = size.height / 2
        var out: [String: CGPoint] = [:]
        for p in data?["points"].array ?? [] {
            guard let id = p["id"].str, let x = p["x"].double, let y = p["y"].double else { continue }
            let bx = ox + x * side, by = oy + y * side
            out[id] = CGPoint(x: cx + (bx - cx) * zoom + pan.width, y: cy + (by - cy) * zoom + pan.height)
        }
        return out
    }

    private func radius(_ m: JSON) -> CGFloat {
        4 + min(7, 1.6 * sqrt(CGFloat(m["handed"].int ?? 0)))
    }

    private func nearest(_ at: CGPoint, _ pts: [String: CGPoint], _ on: Set<String>) -> String? {
        var best: (String, CGFloat)?
        for (id, p) in pts where on.contains(id) {
            let d = hypot(p.x - at.x, p.y - at.y)
            if d < 14, d < (best?.1 ?? .infinity) { best = (id, d) }
        }
        return best?.0
    }

    /// Where a question lands: among the closest it found by meaning, weighted.
    private func star(_ pts: [String: CGPoint]) -> CGPoint? {
        guard let p = preview else { return nil }
        let top = p["shortlist"].array.compactMap { r -> (CGPoint, Double)? in
            guard let id = r["id"].str, let c = r["cos"].double, let at = pts[id] else { return nil }
            return (at, c)
        }.sorted { $0.1 > $1.1 }.prefix(5)
        guard !top.isEmpty else { return nil }
        let w = top.map { exp($0.1 * 25) }
        let sw = w.reduce(0, +)
        return CGPoint(x: zip(top, w).map { $0.0.0.x * $0.1 }.reduce(0, +) / sw, y: zip(top, w).map { $0.0.0.y * $0.1 }.reduce(0, +) / sw)
    }

    private func legend(_ pts: [String: CGPoint], _ byId: [String: JSON]) -> some View {
        var counts: [Whose: Int] = [:]
        for id in pts.keys { if let m = byId[id] { counts[Whose(tier: m["tier"].str ?? ""), default: 0] += 1 } }
        return HStack(spacing: 14) {
            ForEach(Whose.allCases, id: \.self) { w in
                HStack(spacing: 5) {
                    Circle().fill(w.color).frame(width: 8, height: 8)
                    Text(w.label)
                    Text("\(counts[w] ?? 0)").foregroundStyle(.tertiary)
                }
                .help(w.long)
            }
            Text("Close: alike in meaning · bigger: handed out more · point at one for its links").foregroundStyle(.secondary).lineLimit(1)
            if let n = data?["unplaced"].int, n > 0 { Text("\(n) not placed yet").foregroundStyle(.secondary) }
        }
        .font(.system(size: 11.5))
        .padding(.horizontal, 10).padding(.vertical, 6)
        .background(K.elev, in: RoundedRectangle(cornerRadius: 8))
        .shadow(color: .black.opacity(0.12), radius: 6, y: 2)
        .padding(12)
    }

    private func tip(_ m: JSON) -> some View {
        VStack(alignment: .leading, spacing: 3) {
            Text(m["subject"].str ?? "").font(.system(size: 12.5, weight: .semibold))
            Text("\(memTierWords(m["tier"].str ?? "")) · \(m["type"].str ?? "")\((m["handed"].int ?? 0) > 0 ? " · handed out \(m["handed"].int ?? 0)×" : "")")
                .font(.system(size: 11.5)).foregroundStyle(.secondary)
            Text(m["summary"].str ?? "").font(.system(size: 12)).lineLimit(4)
        }
        .padding(9)
        .frame(width: 320, alignment: .leading)
        .background(K.elev, in: RoundedRectangle(cornerRadius: 8))
        .shadow(color: .black.opacity(0.15), radius: 8, y: 3)
        .allowsHitTesting(false)
    }
}

// ---- one memory ----

struct MemoryDetail: View {
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    let id: String
    let open: (String) -> Void
    let changed: () -> Void
    @State private var one: JSON?
    @State private var error: String?
    @State private var retiring = false
    @State private var why = ""
    @State private var busy = false

    var body: some View {
        Group {
            if let o = one {
                content(o)
            } else if let error {
                ContentUnavailableView("Can't open it", systemImage: "exclamationmark.triangle", description: Text(error))
            } else {
                ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .background(K.main)
        // As it opens, when memory changes, and once a minute while it's on screen.
        .task(id: store.memoryChanges) {
            await load()
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(60))
                if Task.isCancelled { return }
                if onScreen() { await load() }
            }
        }
    }

    private func load() async {
        do {
            let o = try await store.hub.get("/api/memory/one?id=\(q(shortId(id)))")
            guard shortId(o["memory"]["id"].str ?? "") == shortId(id) else { return }
            if o != one { one = o }
            error = nil
        } catch {
            self.error = Store.words(error)
        }
    }

    @ViewBuilder
    private func content(_ o: JSON) -> some View {
        let m = o["memory"]
        let tier = m["tier"].str ?? ""
        let live = m["expired_at"].isNull
        ScrollView {
            VStack(alignment: .leading, spacing: 0) {
                HStack(spacing: 6) {
                    Chip(text: (m["type"].str ?? "").capitalized)
                    HStack(spacing: 4) {
                        WhoseDot(tier: tier, size: 7)
                        Text(memTierWords(tier)).font(.system(size: 11, weight: .medium)).foregroundStyle(K.text2)
                    }
                    .padding(.horizontal, 6).padding(.vertical, 1.5)
                    .background(Whose(tier: tier).color.opacity(0.12), in: Capsule())
                    if m["new"].bool { Chip(text: "New", color: K.accent) }
                }
                Text(m["subject"].str ?? "").font(.system(size: 18, weight: .semibold)).textSelection(.enabled).padding(.top, 10)
                if let s = m["summary"].text { Text(s).foregroundStyle(K.text2).textSelection(.enabled).padding(.top, 4) }
                if !live {
                    note {
                        HStack(spacing: 4) {
                            Text(o["retired"].bool ? "Retired: it isn't handed out any more." : "Replaced by")
                            if let n = o["newer"]["id"].str { Button(o["newer"]["subject"].str ?? "the newer one") { open(n) }.buttonStyle(.link) }
                        }
                    }
                }
                if tier == "proposed", let p = o["proposes"]["id"].str {
                    note {
                        HStack(spacing: 4) {
                            Text("An agent proposes this in place of")
                            Button(o["proposes"]["subject"].str ?? "yours") { open(p) }.buttonStyle(.link)
                            Text("Until you accept it, yours stands.")
                        }
                    }
                }
                if tier == "quarantined" { note { Text("Written after reading untrusted input. It isn't handed out until you accept it.") } }
                if live, m["conflict"].str != nil {
                    note {
                        VStack(alignment: .leading, spacing: 4) {
                            Text(o["rivals"].array.isEmpty
                                ? "It corrects a memory that was also forgotten. It's handed out, marked, until you keep it or write the one that stands."
                                : "Another version of the same memory is live too. All are handed out, labelled, until you keep one or write the one that stands.")
                            ForEach(o["rivals"].array, id: \.self) { r in
                                HStack(spacing: 4) {
                                    Button(r["subject"].str ?? "the other version") { open(r["id"].str ?? "") }.buttonStyle(.link)
                                    if let node = r["node"].str { Text("(\(node), \(r["signer"].str ?? ""))").foregroundStyle(K.muted) }
                                }
                            }
                            Button("Keep this one") { Task { await keep(m) } }
                                .disabled(busy)
                                .controlSize(.small)
                                .help("Keep this version: the others are retired, on this Mac's memory docket")
                        }
                    }
                }
                if live { actions(m, tier) }
                Divider().padding(.vertical, 12)
                MarkdownView(text: linkNames(m["body"].str ?? "", o["links"].array), images: false)
                if let aka = m["aka"].text {
                    head("Other words")
                    Text(aka).foregroundStyle(K.muted)
                }
                head("Where it came from")
                Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 4) {
                    row("Kept by", Text([m["actor"].str, m["node"].str.map { "\($0), \(m["signer"].str ?? "")" }].compactMap { $0 }.joined(separator: " · ")))
                    row("Recorded", Text(stamp(m["recorded_at"].str)))
                    if let f = m["source"].text { row("File", Text(f).font(.system(size: 11.5, design: .monospaced))) }
                    if !m["cites"].strings.isEmpty { row("Cites", Text(m["cites"].strings.joined(separator: ", "))) }
                    if let d = m["docket"].str {
                        GridRow {
                            Text("On the record").foregroundStyle(K.muted)
                            Button("\(d) #\(m["seq"].int ?? 0)") { nav.show(d, store: store) }.buttonStyle(.link)
                        }
                    }
                    row("Id", Text(shortId(m["id"].str ?? "")).font(.system(size: 11.5, design: .monospaced)))
                }
                if !o["versions"].array.isEmpty {
                    head("Earlier versions")
                    ForEach(o["versions"].array, id: \.self) { v in
                        DisclosureGroup("\(stamp(v["recorded_at"].str)) · \(v["actor"].str ?? "") · \(memTierWords(v["tier"].str ?? ""))") {
                            Text(v["body"].str ?? "").foregroundStyle(K.muted).textSelection(.enabled).frame(maxWidth: .infinity, alignment: .leading)
                        }
                    }
                }
                head("Handed to agents" + ((m["handed"].int ?? 0) > 0 ? "  \(m["handed"].int ?? 0)" : ""))
                if o["handed"].array.isEmpty {
                    Text("Not yet.").foregroundStyle(K.muted)
                } else {
                    ForEach(Array(o["handed"].array.enumerated()), id: \.offset) { _, h in
                        HStack(alignment: .firstTextBaseline, spacing: 8) {
                            Text(ago(h["at"].str)).foregroundStyle(K.muted).monospacedDigit().frame(width: 34, alignment: .leading).help(stamp(h["at"].str))
                            Text(eventWords(h["event"].str ?? "") + (h["how"].text.map { ", \(memHowWords($0))" } ?? "")).foregroundStyle(K.text2).fixedSize()
                            if let d = h["docket"].text {
                                Button("\(d)\(h["title"].text.map { " \($0)" } ?? "")") { nav.show(d, store: store) }.buttonStyle(.link).lineLimit(1)
                            }
                        }
                        .padding(.vertical, 1.5)
                    }
                }
                briefs("Links to", o["links"].array)
                briefs("Linked from", o["backlinks"].array)
                briefs("Closest in meaning", o["near"].array, cos: true)
            }
            .font(.system(size: 13))
            .padding(22)
            .frame(maxWidth: 760, alignment: .leading)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    @ViewBuilder
    private func actions(_ m: JSON, _ tier: String) -> some View {
        HStack(spacing: 8) {
            if tier != "accepted" {
                Button(tier == "agent" ? "Make it mine" : tier == "proposed" ? "Accept the change" : "Accept") { Task { await accept(m) } }
                    .disabled(busy)
                    .help(tier == "agent" ? "Make it yours: agents can no longer retire it, only propose changes" : "Accept it: it's handed out, as yours")
            }
            if retiring {
                TextField("Why (optional): it's signed, keep secrets out", text: $why).textFieldStyle(.roundedBorder).frame(maxWidth: 320)
                    .onSubmit { Task { await retire(m) } }
                Button("Retire") { Task { await retire(m) } }.disabled(busy)
                Button("Cancel") { retiring = false }
            } else {
                Button("Retire…") { retiring = true }.disabled(busy).help("Stop handing it out. It stays on the record.")
            }
        }
        .controlSize(.small)
        .padding(.top, 12)
    }

    private func keep(_ m: JSON) async {
        busy = true
        defer { busy = false }
        if await store.act("/api/memory/keep", ["id": m["id"].str ?? ""], done: "Kept: the other versions are set aside, on this Mac's memory docket") != nil {
            changed()
        }
    }

    private func accept(_ m: JSON) async {
        busy = true
        defer { busy = false }
        if let r = await store.act("/api/memory/accept", ["id": m["id"].str ?? ""], done: m["tier"].str == "proposed" ? "Accepted: it replaces the memory it proposed to change" : "Accepted: it's yours now") {
            changed()
            if let n = r["id"].str { open(n) }
        }
    }

    private func retire(_ m: JSON) async {
        busy = true
        defer { busy = false }
        let w = why.trimmingCharacters(in: .whitespacesAndNewlines)
        var body: [String: Any] = ["id": m["id"].str ?? ""]
        if !w.isEmpty { body["why"] = String(w.prefix(300)) }
        if await store.act("/api/memory/forget", body, done: "Retired: it stays on the record, and isn't handed out again") != nil {
            retiring = false
            changed()
            await load()
        }
    }

    private func note(@ViewBuilder _ c: () -> some View) -> some View {
        c().font(.system(size: 12.5)).padding(.horizontal, 10).padding(.vertical, 8)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(K.warningTint, in: RoundedRectangle(cornerRadius: 6))
            .padding(.top, 10)
    }

    private func head(_ s: String) -> some View {
        Text(s).sectionLabel().padding(.top, 20).padding(.bottom, 6)
    }

    private func row(_ k: String, _ v: Text) -> some View {
        GridRow {
            Text(k).foregroundStyle(K.muted)
            v.textSelection(.enabled)
        }
    }

    @ViewBuilder
    private func briefs(_ title: String, _ items: [JSON], cos: Bool = false) -> some View {
        if !items.isEmpty {
            head(title)
            ForEach(items, id: \.self) { b in
                Button { if let i = b["id"].str { open(i) } } label: {
                    HStack(spacing: 8) {
                        WhoseDot(tier: b["tier"].str ?? "")
                        Text(b["subject"].str ?? "").lineLimit(1).foregroundStyle(K.text)
                        Spacer(minLength: 4)
                        if cos, let c = b["cos"].double { Text(String(format: "%.2f", c)).foregroundStyle(K.muted).monospacedDigit() }
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .padding(.vertical, 2.5)
                .help(b["summary"].str ?? "")
            }
        }
    }

    /// `[[name]]` in a memory's text, as a link to the memory it names. The
    /// app's own scheme opens it here.
    private func linkNames(_ body: String, _ links: [JSON]) -> String {
        var out = body
        for l in links {
            guard let name = l["name"].str, let i = l["id"].str else { continue }
            let label = name.replacingOccurrences(of: "[", with: "").replacingOccurrences(of: "]", with: "")
            let link = "[\(label)](\(Flavor.scheme)://memory/\(shortId(i)))"
            // As the hub reads them: the name, trimmed, between the brackets.
            out = out.replacingOccurrences(of: #"\[\[\s*"# + NSRegularExpression.escapedPattern(for: name) + #"\s*\]\]"#, with: NSRegularExpression.escapedTemplate(for: link), options: .regularExpression)
        }
        return out
    }
}

// ---- on a docket: what its agents were given ----

struct MemoryGivenSection: View {
    @Environment(Store.self) private var store
    @Environment(Nav.self) private var nav
    let docket: String
    @State private var given: JSON?
    @State private var all = false

    var body: some View {
        // A stack, not a Group: a Group with nothing in it runs no task, so it would never load.
        VStack(alignment: .leading, spacing: 0) {
            if let g = given, g["docket"].str == docket, !g["memories"].array.isEmpty {
                let ms = g["memories"].array
                let hs = g["handouts"].array
                VStack(alignment: .leading, spacing: 0) {
                    Text("Memory").sectionLabel().padding(.top, 18).padding(.bottom, 6)
                    Text("\(ms.count) given over \(plural(hs.count, "hand-out"))\(hs.first.map { ", last \(agoLong($0["at"].str))" } ?? "")")
                        .foregroundStyle(K.muted).font(.system(size: 12)).padding(.bottom, 4)
                    ForEach(all ? ms : Array(ms.prefix(5)), id: \.self) { m in
                        Button {
                            if let r = m["repo"].str { UserDefaults.standard.set(r, forKey: "memory:repo") }
                            nav.select(m["id"].str, in: .memory)
                            nav.go(.memory)
                            Windows.showMain()
                        } label: {
                            HStack(spacing: 8) {
                                WhoseDot(tier: m["tier"].str ?? "")
                                Text(m["subject"].str ?? "").lineLimit(1).strikethrough(!m["live"].bool).foregroundStyle(m["live"].bool ? K.text : K.muted)
                                Spacer(minLength: 4)
                                if (m["times"].int ?? 0) > 1 { Text("\(m["times"].int ?? 0)×").foregroundStyle(K.muted).monospacedDigit() }
                            }
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .padding(.vertical, 3)
                        .help("\(m["summary"].str ?? "")\n\(memTierWords(m["tier"].str ?? ""))\(m["live"].bool ? "" : " · since replaced or retired")")
                    }
                    if ms.count > 5 {
                        Button(all ? "Fewer" : "All \(ms.count)") { all.toggle() }.buttonStyle(.link).padding(.top, 4)
                    }
                }
            }
        }
        // Hand-outs come with the docket's agents' prompts: again when it changes.
        .task(id: "\(docket) \(store.changes(of: docket))") {
            let g = try? await store.hub.get("/api/memory/given?docket=\(q(docket))")
            if g != given { given = g }
        }
    }
}
