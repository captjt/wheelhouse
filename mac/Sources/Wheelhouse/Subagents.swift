import SwiftUI

/// What the docket's agents spawned (src/subagents.rs): persisted finished
/// summaries merged with live local scans and remote-worker caches.
struct SubagentsSection: View {
    let d: Docket
    @Environment(Store.self) private var store
    @State private var answer: JSON?
    @State private var loadedDocket: String?
    @State private var earlier = false
    @State private var open: String?

    struct Group: Identifiable, Equatable {
        let id: String
        let round: Int?
        var agents: [JSON]
    }

    private struct KeyedAgent: Identifiable {
        let id: String
        let agent: JSON
    }

    var body: some View {
        let current = loadedDocket == d.id ? answer : nil
        let agents = Self.visibleAgents(current?["agents"].array ?? [])
        let groups = Self.group(agents)
        SwiftUI.Group {
            if !agents.isEmpty, let a = current {
                let summary = Self.summaryText(a)
                VStack(alignment: .leading, spacing: 10) {
                    HStack(spacing: 8) {
                        Text("Subagents").font(.system(size: 13, weight: .semibold)).foregroundStyle(K.text)
                        if !summary.isEmpty {
                            Text(summary).font(.system(size: 12)).foregroundStyle(K.muted)
                        }
                    }
                    ForEach(earlier ? groups : Array(groups.prefix(1))) { g in
                        let keyed = g.agents.map { KeyedAgent(id: Self.agentKey($0), agent: $0) }
                        VStack(alignment: .leading, spacing: 8) {
                            if groups.count > 1, let r = g.round { Text("Round \(r)").sectionLabel() }
                            ForEach(keyed) { item in AgentCard(agent: item.agent, open: $open) }
                        }
                    }
                    if groups.count > 1 {
                        let rest = groups.dropFirst().reduce(0) { $0 + $1.agents.reduce(0) { $0 + $1["subagents"].array.count } }
                        Button(Self.earlierLabel(earlier: earlier, earlierRounds: groups.count - 1, restSubagents: rest)) { earlier.toggle() }
                            .buttonStyle(.link).font(.system(size: 12))
                    }
                }
            }
        }
        .task(id: "\(d.id):\(d.head):\(d.updatedAt)") {
            let target = d.id
            if loadedDocket != target {
                answer = nil
                earlier = false
                open = nil
            }
            while !Task.isCancelled {
                if let a = try? await store.hub.get("/api/dockets/\(target)/subagents") {
                    if !Task.isCancelled {
                        answer = a
                        loadedDocket = target
                    }
                }
                try? await Task.sleep(for: .seconds(10))
            }
        }
    }

    static func agentKey(_ a: JSON) -> String {
        if let s = a["session"].text {
            if let r = a["round"].int { return "\(s):r\(r)" }
            return s
        }
        let app = a["app"].str ?? "agent"
        let label = a["label"].str ?? "agent"
        let worker = a["worker"].text ?? "local"
        let round = a["round"].int.map(String.init) ?? "now"
        return "\(app):\(label):\(worker):\(round)"
    }

    static func visibleAgents(_ agents: [JSON]) -> [JSON] {
        agents.filter { !$0["subagents"].array.isEmpty || $0["tracking_note"].text != nil }
    }

    static func group(_ agents: [JSON]) -> [Group] {
        var out: [Group] = []
        for a in agents {
            let round = a["round"].int
            let key = round.map { "r\($0)" } ?? "now"
            if let i = out.firstIndex(where: { $0.id == key }) { out[i].agents.append(a) } else { out.append(Group(id: key, round: round, agents: [a])) }
        }
        return out
    }

    static func tokens(_ n: Int) -> String {
        guard n > 0 else { return "" }
        if n >= 1_000_000 { return String(format: "%.1fM", Double(n) / 1e6) }
        if n >= 1_000 { return "\(Int((Double(n) / 1000.0).rounded()))k" }
        return "\(n)"
    }

    static func callerName(agent: JSON, sub: JSON) -> String {
        let depth = sub["depth"].int ?? 1
        if depth > 1, let parent = sub["parent"].text {
            if let found = agent["subagents"].array.first(where: { $0["id"].text == parent }) {
                return found["name"].text ?? parent
            }
            return parent
        }
        return agent["label"].text ?? "agent"
    }

    static func summaryText(_ a: JSON) -> String {
        let total = a["total"].int ?? 0
        guard total > 0 else { return "" }
        let running = a["running"].int ?? 0
        let tok = a["tokens"].int ?? 0
        var parts: [String] = []
        if running > 0 { parts.append("\(running) running") }
        parts.append("\(total) in all")
        if tok > 0 { parts.append("\(tokens(tok)) tokens") }
        return parts.joined(separator: " · ")
    }

    static func earlierLabel(earlier: Bool, earlierRounds: Int, restSubagents: Int) -> String {
        if earlier { return "Show the latest only" }
        let rounds = "\(earlierRounds) earlier round\(earlierRounds == 1 ? "" : "s")"
        let subs = "\(restSubagents) subagent\(restSubagents == 1 ? "" : "s")"
        return "Show \(rounds) · \(subs)"
    }
}

private struct AgentCard: View {
    let agent: JSON
    @Binding var open: String?

    private var metaText: String {
        let subs = agent["subagents"].array
        var parts: [String] = []
        if !subs.isEmpty { parts.append("\(subs.count) subagent\(subs.count == 1 ? "" : "s")") }
        if let worker = agent["worker"].text { parts.append("on \(worker)") }
        if let began = agent["began_at"].text { parts.append(ago(began)) }
        return parts.joined(separator: " · ")
    }

    var body: some View {
        let subs = agent["subagents"].array
        let ak = SubagentsSection.agentKey(agent)
        let session = agent["session"].text ?? ""
        let tip = "\(agent["cwd"].str ?? "")\(session.isEmpty ? "" : "\nsession \(session)")"
        let meta = metaText

        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 8) {
                AppAvatar(app: agent["app"].str, size: 16)
                Text(agent["label"].str ?? "agent").font(.system(size: 12.5, weight: .medium)).foregroundStyle(K.text).lineLimit(1)
                if !meta.isEmpty {
                    Text(meta)
                        .font(.system(size: 11.5)).foregroundStyle(K.muted)
                }
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 11).padding(.vertical, 7)
            .background(K.group)
            .help(tip)
            if subs.isEmpty, let note = agent["tracking_note"].text {
                Rectangle().fill(K.line).frame(height: 1)
                Text(note)
                    .font(.system(size: 12))
                    .foregroundStyle(K.muted)
                    .padding(.horizontal, 11).padding(.vertical, 8)
            } else {
                ForEach(Array(subs.enumerated()), id: \.offset) { _, s in
                    Rectangle().fill(K.line).frame(height: 1)
                    SubRow(agent: agent, s: s, key: "\(ak)/\(s["id"].str ?? "")", open: $open)
                }
            }
        }
        .background(K.elev, in: RoundedRectangle(cornerRadius: 9, style: .continuous))
        .clipShape(RoundedRectangle(cornerRadius: 9, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 9, style: .continuous).strokeBorder(K.line))
    }
}

private struct SubRow: View {
    let agent: JSON
    let s: JSON
    let key: String
    @Binding var open: String?
    @State private var hover = false

    var body: some View {
        let state = s["state"].str ?? "idle"
        let expanded = open == key
        let quiet = state == "idle" || state == "stopped"
        let depth = max(1, s["depth"].int ?? 1)
        let lastAt = s["last_at"].text ?? ""
        VStack(alignment: .leading, spacing: 6) {
            Button { open = expanded ? nil : key } label: {
                HStack(spacing: 8) {
                    if depth > 1 {
                        Text("↳").font(.system(size: 11)).foregroundStyle(K.muted)
                    }
                    LiveIcon(state: Self.live(state), size: 12).help(Self.word(state))
                    Text(s["name"].str ?? "subagent").font(.system(size: 12.5, weight: .medium)).foregroundStyle(quiet ? K.muted : K.text)
                    if let t = s["task"].text { Text(t).font(.system(size: 12.5)).foregroundStyle(K.text2).lineLimit(1).truncationMode(.tail) }
                    Spacer(minLength: 8)
                    HStack(spacing: 10) {
                        Text([s["model"].str, s["effort"].str].compactMap { $0 }.joined(separator: " · "))
                        if let n = s["tokens"].int, n > 0 { Text(SubagentsSection.tokens(n)).frame(minWidth: 38, alignment: .trailing) }
                        Text(state == "running" ? "Running" : (!lastAt.isEmpty ? ago(lastAt) : ""))
                            .foregroundStyle(state == "running" ? K.accent : K.muted)
                            .frame(minWidth: 52, alignment: .trailing)
                            .help(lastAt)
                    }
                    .font(.system(size: 11.5).monospacedDigit()).foregroundStyle(K.muted).lineLimit(1)
                }
                .padding(.leading, 6 + CGFloat(depth - 1) * 16).padding(.trailing, 11).padding(.vertical, 7)
                .background(hover ? K.hover : .clear)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .onHover { hover = $0 }
            .help(s["title"].text ?? s["task"].text ?? s["name"].str ?? "")
            if expanded {
                let caller = SubagentsSection.callerName(agent: agent, sub: s)
                let metaPrefix = "\(Self.word(state))\(s["started_at"].text.map { " · started \(ago($0))" } ?? "") · spawned by \(caller)\(s["background"].bool ? " · in the background" : "") · "
                VStack(alignment: .leading, spacing: 6) {
                    if let w = s["words"].text { MarkdownView(text: w, size: 12.5) } else { Text("Nothing said yet.").font(.system(size: 12)).foregroundStyle(K.muted) }
                    (Text(metaPrefix) + Text(s["id"].str ?? "").monospaced())
                        .font(.system(size: 11.5)).foregroundStyle(K.muted).textSelection(.enabled)
                }
                .padding(.leading, 26).padding(.trailing, 14).padding(.bottom, 10)
            }
        }
    }

    static func live(_ s: String) -> LiveState {
        switch s {
        case "running": .working
        case "done": .done
        case "stopped": .error
        default: .idle
        }
    }

    static func word(_ s: String) -> String {
        switch s {
        case "running": "Running"
        case "done": "Done"
        case "stopped": "Stopped"
        default: "Quiet"
        }
    }
}
