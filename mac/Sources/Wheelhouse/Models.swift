import Foundation
import os

// The hub's answers, as the app reads them (see src/server.rs and
// web/src/api.ts). Each type wraps its JSON and reads fields on demand, so a
// field the hub adds or drops never breaks the app.

/// A docket's status.
enum Status: String, CaseIterable, Identifiable {
    case todo, in_progress, done, dropped
    var id: String { rawValue }
    var label: String {
        switch self {
        case .todo: "To do"
        case .in_progress: "In progress"
        case .done: "Done"
        case .dropped: "Dropped"
        }
    }

    var isOpen: Bool { self == .todo || self == .in_progress }
}

/// What an agent is doing, from its program status in its runtime.
enum LiveState: String {
    case working, blocked, error, done, idle, starting, waking, suspended

    var word: String {
        switch self {
        case .working: "Working"
        case .blocked: "Needs you"
        case .error: "Failed"
        case .done: "Finished"
        case .idle: "Idle"
        case .starting: "Starting"
        case .waking: "Waking"
        case .suspended: "Suspended"
        }
    }
}

/// The runtime a pane runs in, for people: Rex (docs/runtimes.md).
func runtimeTitle(block _: String?) -> String { "Rex" }

/// Put Rex first wherever runtimes are listed.
func orderRuntimes(_ rs: [RuntimeLink]) -> [RuntimeLink] {
    let rank: (String) -> Int = { $0 == "rex" ? 0 : 1 }
    return rs.sorted { rank($0.name) < rank($1.name) }
}

/// A runtime as the hub follows it: `runtimes` in /api/state.
struct RuntimeLink: Hashable {
    let j: JSON
    var name: String { j["name"].str ?? "" }
    var title: String { j["title"].str ?? name }
    var connected: Bool { j["connected"].bool }
    var installed: Bool { j["installed"].bool }
    var error: String? { j["error"].text }
    var agents: Int { j["agents"].int ?? 0 }
    var spawn: Bool { j["spawn"].bool }
}

/// The agents Review and Build run, by their config names (src/review/config.rs).
let reviewAgents = ["claude", "codex", "agy", "pi"]

/// The agents Wheelhouse starts (src/start.rs), in the order its pickers show them.
let startApps = ["claude-code", "codex", "agy", "pi"]

/// The agent to start on a docket: the kind already on it, else Claude Code.
func startApp(for app: String?) -> String {
    app == "antigravity" ? "agy" : startApps.contains(app ?? "") ? app! : "claude-code"
}

/// An agent's app from the name a message gives it (`from_app`: "Codex").
func appOfName(_ name: String?) -> String {
    startApps.first { appName($0) == name } ?? "claude-code"
}

func appName(_ app: String?) -> String {
    switch app {
    case "claude-code", "claude": "Claude Code"
    case "codex": "Codex"
    case "agy", "antigravity": "Antigravity"
    case "pi": "Pi"
    case let a? where !a.isEmpty: a
    default: "Agent"
    }
}

/// Whether an agent app supports mid-turn steering (`Delivery { steer: true }`).
func supportsSteer(_ app: String?) -> Bool {
    guard let app else { return false }
    return ["claude-code", "claude", "codex", "agy", "antigravity"].contains(app)
}

/// Extract the worker label from a `worker:<label>` host string, if it is one.
func workerFromHost(_ host: String?) -> String? {
    guard let host, host.hasPrefix("worker:") else { return nil }
    let label = String(host.dropFirst("worker:".count))
    return label.isEmpty ? nil : label
}

/// One selectable numbered option on an agent's permission prompt (e.g. Antigravity's `1..=N`).
struct PromptOption: Hashable, Sendable, Codable, Identifiable {
    let n: Int
    let label: String
    let kind: String

    var id: Int { n }
    var isApprove: Bool { kind == "approve" || kind == "always_allow" }

    /// True when a permission prompt offers more than binary Approve/Deny (e.g. Antigravity's 4 numbered options).
    static func hasMultiOptions(_ options: [PromptOption]) -> Bool {
        !options.isEmpty && (options.count > 2 || options.contains { $0.kind == "always_allow" || $0.kind == "always_deny" })
    }

    static func parseList(_ j: JSON) -> [PromptOption] {
        j.array.compactMap { o in
            guard let n = o["n"].int, let label = o["label"].str, !label.isEmpty, let kind = o["kind"].str else { return nil }
            return PromptOption(n: n, label: label, kind: kind)
        }
    }
}

struct Live: Hashable {
    let j: JSON
    var block: String { j["block"].str ?? "" }
    var record: String? { j["record"].str ?? j["prompt"]["record"].str }
    var answerable: Bool { j["answerable"].bool }
    /// A question picker the hub reads and answers (Claude Code's): `QuestionPicker`.
    var pickable: Bool { j["pickable"].bool }
    /// It takes a message mid-turn (steering): Claude Code, Codex, Antigravity.
    var steer: Bool { j["steer"].bool }
    /// Answerable where it's shown cut short (a banner, a menu, a row): its
    /// text is short and on one line. An older hub doesn't say: answerable.
    var short: Bool { j["short"].exists ? j["short"].bool : answerable }
    /// Fleet v2 remote worker binding metadata (projected in `/api/state`'s `agents[]`, `remote_live`, `remote_agents[]`).
    var remote: Bool { j["remote"].bool }
    var worker: String? { j["worker"].text ?? workerFromHost(host) }
    var binding: String? { j["binding"].text }
    var run: String? { j["run"].text }
    var alias: String? { j["alias"].text }
    var generation: Int? { j["generation"].int }
    var unreachable: Bool { j["unreachable"].bool }
    var promptDigest: String? { j["prompt_digest"].text ?? j["prompt"]["digest"].text }
    var updatedAt: String? { j["updated_at"].text ?? j["prompt"]["updated_at"].text }
    var stateSince: String? { j["state_since"].text ?? j["since"].text }
    var blockedBy: RunBinding.BlockedBy? {
        guard let del = j["blocked_by"]["delivery"].text, !del.isEmpty else { return nil }
        return RunBinding.BlockedBy(delivery: del, state: j["blocked_by"]["state"].str ?? "uncertain")
    }
    var promptObj: RunLive.Prompt? {
        guard j["prompt"].object != nil else { return nil }
        let opts = PromptOption.parseList(j["prompt"]["options"])
        return RunLive.Prompt(
            record: j["prompt"]["record"].text,
            updatedAt: j["prompt"]["updated_at"].text,
            kind: j["prompt"]["kind"].text,
            words: j["prompt"]["words"].text,
            digest: j["prompt"]["digest"].text,
            options: opts.isEmpty ? nil : opts
        )
    }
    /// Numbered permission options read off the pane's screen (e.g. Antigravity's `1..=N`).
    var options: [PromptOption] {
        let direct = PromptOption.parseList(j["options"])
        if !direct.isEmpty { return direct }
        return PromptOption.parseList(j["prompt"]["options"])
    }
    /// The runtime that owns this pane is disconnected, or its remote worker is unreachable:
    /// its state is kept, and actions wait for it to come back.
    var stale: Bool { j["stale"].bool || unreachable }
    /// A permission prompt that says nothing of what it asks, said plainly
    /// (never a blank card); nil when it has words.
    func wordlessAsk(app: String? = nil) -> String? {
        guard state == .blocked, kind == "permission", (msg ?? "").trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return nil }
        return "\(host.map { "\($0)'s agent" } ?? appName(app ?? self.app)) asks permission; it didn't say for what"
    }
    /// The machine it runs on (a Rex host, another Mac, or `worker:<label>`),
    /// none for this Mac.
    var host: String? { j["host"].text }
    var app: String { j["app"].str ?? "" }
    var state: LiveState { LiveState(rawValue: j["state"].str ?? "") ?? .idle }
    var attemptPhase: String? { j["attempt_phase"].text }
    var kind: String? { j["kind"].text ?? j["prompt"]["kind"].text }
    var msg: String? { j["msg"].text ?? j["prompt"]["words"].text }
    var since: String? { j["since"].text ?? j["state_since"].text }
    /// The runtime key ("rex").
    var runtimeName: String { "rex" }
    /// Where it runs, for people: "Rex".
    var runtime: String { "Rex" }
    /// Quiet stale badge ("Rex lost" or "<worker> unreachable"), or nil when live.
    var staleBadge: String? {
        if unreachable { return "\(worker ?? "worker") unreachable" }
        return stale ? "\(runtime) lost" : nil
    }
    var rexSession: String { j["rex_session"].str ?? (remote ? (worker ?? "") : "") }
    var pane: String { j["pane"].str ?? (remote ? (alias ?? "") : "") }
    var cwd: String? { j["cwd"].text }
    var docket: String? { j["docket"].text }
    /// Its role on its docket, in /api/state's `agents`: builder, checker…
    var role: String? { j["role"].text }
    /// The binding ID for remote agents, else the local block.
    var effectiveBlock: String { binding ?? block }

    /// Project a `/api/state` `remote_live` or `remote_agents[]` object into a unified `Live`
    /// matching `web/src/api.ts`'s `effectiveLive`.
    static func fromRemoteLive(_ j: JSON) -> Live? {
        guard case var .object(o) = j else { return nil }
        let unreachable = j["unreachable"].bool
        let kind = j["prompt"]["kind"].text ?? j["kind"].text
        let isPerm = (kind ?? "permission") == "permission"
        let state = j["state"].str ?? "idle"
        let digest = j["prompt"]["digest"].text ?? j["prompt_digest"].text
        let words = j["msg"].text ?? j["prompt"]["words"].text
        let app = j["app"].str ?? ""
        o["remote"] = .bool(true)
        if o["runtime"] == nil { o["runtime"] = .string("rex") }
        o["answerable"] = .bool(!unreachable && state == "blocked" && digest != nil && isPerm)
        let shortWords = words.map { $0.split(separator: "\n", omittingEmptySubsequences: false).count <= 4 } ?? false
        o["short"] = .bool(!unreachable && state == "blocked" && digest != nil && isPerm && shortWords)
        o["pickable"] = .bool(!unreachable && state == "blocked" && kind == "question")
        o["steer"] = .bool(!unreachable && supportsSteer(app))
        if o["rex_session"] == nil, let w = j["worker"].text { o["rex_session"] = .string(w) }
        if o["pane"] == nil, let a = j["alias"].text { o["pane"] = .string(a) }
        return Live(j: .object(o))
    }
}

/// Something asking you in /api/state's `asks`: a blocked or failed agent,
/// by its block (local or remote Fleet v2 binding).
struct Ask: Hashable {
    let j: JSON
    var docket: String { j["docket"].str ?? "" }
    var block: String? { j["block"].text }
    var what: String { j["what"].str ?? "" }
    var kind: String? { j["kind"].text }
    var msg: String? { j["msg"].text }
    var since: String? { j["since"].text }
    var stale: Bool { j["stale"].bool }
    var app: String { j["app"].str ?? "" }
    var remote: Bool { j["remote"].bool }
    var binding: String? { j["binding"].text }
    var worker: String? { j["worker"].text }
    var run: String? { j["run"].text }
    var alias: String? { j["alias"].text }
    var generation: Int? { j["generation"].int }
    var record: String? { j["record"].text }
    var updatedAt: String? { j["updated_at"].text }
    var promptDigest: String? { j["prompt_digest"].text }
    var unreachable: Bool { j["unreachable"].bool }
    var blockedBy: RunBinding.BlockedBy? {
        guard let del = j["blocked_by"]["delivery"].text, !del.isEmpty else { return nil }
        return RunBinding.BlockedBy(delivery: del, state: j["blocked_by"]["state"].str ?? "uncertain")
    }
    var options: [PromptOption] { PromptOption.parseList(j["options"]) }
}

/// One agent on a docket (`agents` on a docket): a docket can have several,
/// side by side, each in its own pane. An older hub has none of these, only
/// `agent`, and `Docket.crew` stands one in for it.
struct DocketAgent: Hashable, Identifiable {
    let j: JSON
    /// Its pane, and on a shared docket whose it is: two Macs can share a
    /// pane id on one docket.
    var id: String { member.map { "\($0)/\(block)" } ?? block }
    /// On a shared docket, the workspace member whose agent it is.
    var member: String? { j["member"].text }
    var app: String { j["app"].str ?? "" }
    var host: String? { j["host"].text }
    var block: String { j["block"].str ?? "" }
    var rexSession: String { j["rex_session"].str ?? "" }
    var pane: String { j["pane"].str ?? "" }
    var cwd: String? { j["cwd"].text }
    var session: String? { j["session"].text }
    var role: String? { j["role"].text }
    var round: Int? { j["round"].int }
    var joinedAt: String? { j["joined_at"].text }
    var activeAt: String? { j["active_at"].text }
    var leftAt: String? { j["left_at"].text }
    /// Why it left, when it has.
    var left: String? { j["left"].text }
    /// Still on the docket.
    var on: Bool { j["on"].exists ? j["on"].bool : leftAt == nil && left == nil }
    var live: Live? { j["live"].object == nil ? nil : Live(j: j["live"]) }
    /// Fleet v2 remote live projection on this agent, when it runs on a remote worker.
    var remoteLive: Live? { Live.fromRemoteLive(j["remote_live"]) }
    /// Local `live` when present, else Fleet v2 `remoteLive`.
    var effectiveLive: Live? { live ?? remoteLive }
    /// Its message address, for `wh send`.
    var addr: String? { j["addr"].text }
    /// Where it runs, for people: "Rex".
    var runtime: String { "Rex" }

    /// What to call it among the others: its role, else its pane, else its app.
    var label: String { role ?? (pane.isEmpty ? nil : pane) ?? appName(app) }
    /// Its pane, for people: "wheelhouse / D-4".
    var place: String { "\(rexSession.isEmpty ? "pane" : rexSession) / \(pane.isEmpty ? "pane" : pane)" }
}

struct AgentRef: Hashable {
    let j: JSON
    var app: String { j["app"].str ?? "" }
    var block: String { j["block"].str ?? "" }
    var runtime: String { "Rex" }
    var rexSession: String { j["rex_session"].str ?? "" }
    var pane: String { j["pane"].str ?? "" }
    var cwd: String? { j["cwd"].text }
    /// Where it runs: `local`, `rex:<host>`, or `worker:<label>` (none from an older hub: this Mac).
    var host: String? { j["host"].text }
    var isLocal: Bool { host == nil || host == "local" }
}

struct LinearRef: Hashable, Identifiable {
    let j: JSON
    var id: String { key }
    var key: String { j["key"].str ?? j["identifier"].str ?? "" }
    var url: URL? { j["url"].str.flatMap(URL.init(string:)) }
    var title: String? { j["title"].text }
    var state: String? { j["state"].text }
    var stateType: String? { j["state_type"].text }
    var priority: String? { j["priority"].text }
    var assignee: String? { j["assignee"].text }
    var description: String? { j["description"].text }
    var team: String? { j["team"].text }
}

struct Intent: Hashable {
    let j: JSON
    var body: String { j["body"].str ?? "" }
    var source: String { j["source"].str ?? "" }
    var at: String { j["at"].str ?? "" }
}

struct ReviewRef: Hashable {
    let j: JSON
    var key: String { j["key"].str ?? "" }
    var url: URL? { j["url"].str.flatMap(URL.init(string:)) }
    var title: String? { j["title"].text }
    var round: Int? { j["round"].int }
    var verdict: String? { j["verdict"].text }
    var phase: String? { j["phase"].text }
    var mergeRisk: String? { j["merge_risk"].text }
}

struct Docket: Hashable, Identifiable {
    let j: JSON
    var id: String { j["id"].str ?? "" }
    var title: String { j["title"].str ?? id }
    var titleSource: String { j["title_source"].str ?? "" }
    var status: Status { Status(rawValue: j["status"].str ?? "") ?? .todo }
    var proto: String { j["protocol"].str ?? "none" }
    var agent: AgentRef? { j["agent"].object == nil ? nil : AgentRef(j: j["agent"]) }
    /// Where its agent runs, for people: "Rex".
    var runtime: String { live?.runtime ?? agent?.runtime ?? "Rex" }
    /// The Open button's label ("Open in Rex").
    static func openTitle(for docket: Docket?, block: String? = nil) -> String {
        if let block, !block.isEmpty { return "Open in \(runtimeTitle(block: block))" }
        return "Open in \(docket?.runtime ?? "Rex")"
    }
    var session: String? { j["session"].text }
    var prompts: Int { j["prompts"].int ?? 0 }
    var turns: Int { j["turns"].int ?? 0 }
    var lastTurn: String? { j["last_turn"].text }
    var released: String? { j["released"].text }
    var createdAt: String { j["created_at"].str ?? "" }
    var updatedAt: String { j["updated_at"].str ?? "" }
    var entries: Int { j["entries"].int ?? 0 }
    var head: String { j["head"].str ?? "" }
    var shortHead: String { j["short_head"].str ?? "" }
    var live: Live? { j["live"].object == nil ? nil : Live(j: j["live"]) }
    /// Lead active Fleet v2 remote binding on this docket from `/api/state`.
    var remoteLive: Live? { Live.fromRemoteLive(j["remote_live"]) }
    /// Active Fleet v2 remote bindings on this docket from `/api/state`.
    var remoteAgents: [Live] { j["remote_agents"].array.compactMap(Live.fromRemoteLive) }
    /// Unified live state: local `live` first, else Fleet v2 `remoteLive`.
    var effectiveLive: Live? { live ?? remoteLive }
    var intent: Intent? { j["intent"].object == nil ? nil : Intent(j: j["intent"]) }
    var intentVersions: Int { j["intent_versions"].int ?? 0 }
    var linear: LinearRef? { j["linear"].object == nil ? nil : LinearRef(j: j["linear"]) }
    var linearAlso: [LinearRef] { j["linear_also"].array.map(LinearRef.init) }
    var review: ReviewRef? { j["review"].object == nil ? nil : ReviewRef(j: j["review"]) }
    /// Per-docket usage and cost/sandbox budget summary (`GET /api/dockets/{id}`).
    var usage: DocketUsage? { DocketUsage(json: j["usage"]) }
    var isOpen: Bool { status.isOpen }
    /// It can take an agent now: open, not a Review's or a call's, and no agent working on it.
    /// A hub that lists agents adds one beside those on it.
    var canStartAgent: Bool { isOpen && proto != "review" && !isCall && (hasAgents || live == nil) }
    /// A call's docket (src/calls.rs): it keeps a transcript about no one
    /// docket, and has no intent, Build or agents of its own.
    var isCall: Bool { proto == "call" }
    /// A call's transcript can be kept on it: one of your own, not shared
    /// with the team, open, not itself a call (web/src/Palette.tsx `callable`).
    var callable: Bool { Fleet.isOwn(id) && sharedAs == nil && isOpen && !isCall }
    /// On hold: Build and Review take no steps on it. The reason, or nil.
    var hold: String? { j["hold"].text }
    /// A local docket that was shared: the shared docket it went on as.
    var sharedAs: String? { j["shared_as"].text }
    /// A shared docket: who shared it, from which of their dockets.
    var sharedFrom: String? { j["shared_from"].text }
    var owners: [String] { j["owners"].strings }
    var members: [String] { j["members"].strings }
    /// Closed on your word, with nothing witnessed or checkable: why.
    var closedOn: String? { j["closed_on"].text }
    var talks: Bool { proto == "agent" && (agent != nil || !agents.isEmpty || remoteLive != nil || !remoteAgents.isEmpty) }

    // ---- its agents ----

    /// The hub lists each agent (one from before several agents doesn't).
    var hasAgents: Bool { j["agents"].exists }
    /// Every agent the hub lists: on /api/state only those on it, on its
    /// page those that left too.
    var agents: [DocketAgent] { j["agents"].array.map(DocketAgent.init) }
    /// The block of the agent the apps put first: the one that needs you most.
    var lead: String? { j["lead"].text }

    /// This hub's member handle in its workspace (docs/teams.md), set as
    /// state arrives: a shared docket's teammates' agents aren't this hub's.
    nonisolated(unsafe) static var me: String?

    /// Its agents (this hub's own: a teammate's are on their Mac), the lead
    /// first. An older hub's one agent stands in.
    var crew: [DocketAgent] {
        guard hasAgents else {
            guard var o = j["agent"].object else { return [] }
            o["live"] = j["live"]
            o["on"] = .bool(released == nil)
            if let r = released { o["left"] = .string(r) }
            if let s = session { o["session"] = .string(s) }
            return [DocketAgent(j: .object(o))]
        }
        let all = agents.filter { $0.member == nil || $0.member == Docket.me }
        guard let lead, let i = all.firstIndex(where: { $0.block == lead }) else { return all }
        return [all[i]] + all.enumerated().filter { $0.offset != i }.map(\.element)
    }

    /// The agents still on it, the lead first.
    var onAgents: [DocketAgent] { crew.filter(\.on) }
    /// Those that left, latest first.
    var leftAgents: [DocketAgent] { crew.filter { !$0.on }.sorted { ($0.leftAt ?? "") > ($1.leftAt ?? "") } }
    /// More than one is on it: say which, wherever one is named.
    var several: Bool { onAgents.count > 1 }

    /// The block a pane action names for this agent: its own on a hub that
    /// lists agents; nil (the hub's lead, or its one agent) on an older one.
    func blockFor(_ a: DocketAgent?) -> String? {
        guard hasAgents, let b = a?.block, !b.isEmpty else { return nil }
        return b
    }

    func member(block: String?) -> DocketAgent? {
        guard let block, !block.isEmpty else { return nil }
        return crew.first { $0.block == block }
    }

    /// The agent an entry is by or about: its block's, else (an older
    /// entry, with none) the docket's agent, when it has only had one. On a
    /// docket that's had several, an entry with no block is no one's in
    /// particular, never whichever agent leads now.
    func member(for e: Entry) -> DocketAgent? {
        if let a = member(block: e.block ?? e.actorBlock) { return a }
        if let b = e.block, e.actorType == "agent" {
            // An agent this page doesn't list: what the entry says of it.
            return DocketAgent(j: .object(["block": .string(b), "app": .string(e.actorApp)]))
        }
        if e.actorType == "agent", let a = agent, !e.actorApp.isEmpty, e.actorApp != a.app {
            // Another app than the docket's agent wrote it: say that app.
            return DocketAgent(j: .object(["app": .string(e.actorApp)]))
        }
        if crew.count > 1 { return nil }
        return agent.flatMap { a in crew.first { $0.block == a.block } } ?? agent.map { DocketAgent(j: $0.j) }
    }

    /// The block of the agent an entry is by or about, or nil when it's no
    /// agent's in particular (your notes, Linear, checks). An older entry
    /// about an agent, with no block, is the docket's agent's, when it has
    /// only had one.
    func blockOf(_ e: Entry) -> String? {
        if let b = e.block ?? member(block: e.actorBlock)?.block { return b }
        let x = e.data
        let about: Bool
        switch e.kind {
        case "turn", "release": about = true
        case "observed": about = x["what"].str == "blocked" || x["what"].str == "error" || !x["what"].exists
        case "approval": about = x["kind"].str != "review" && x["what"].str != "post-review"
        case "note": about = x["via"].str == "prompt" || x["via"].str == "message"
        case "claim": about = x["source"].str != "rex-reviewer" && x["role"].str == nil
        default: about = false
        }
        return (about || e.actorType == "agent") && crew.count <= 1 ? agent?.block : nil
    }

    /// What to call the agent an entry is by: its label among several,
    /// its app's name when there's one.
    func agentName(_ a: DocketAgent?) -> String {
        guard let a else { return appName(agent?.app) }
        return crew.count > 1 ? a.label : appName(a.app)
    }

    /// Each live agent on it and what it's doing, the lead first. An
    /// older hub says only the docket's `live`: one, with no agent.
    var lives: [(agent: DocketAgent?, live: Live)] {
        if hasAgents { return onAgents.compactMap { a in a.live.map { (a, $0) } } }
        return live.map { [(nil, $0)] } ?? []
    }

    /// The live agents asking you: blocked on a prompt.
    var asking: [(agent: DocketAgent?, live: Live)] { lives.filter { $0.live.state == .blocked } }
    var hasIntent: Bool { !(intent?.body.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ?? true) }
}

struct Msg: Hashable, Identifiable {
    let j: JSON
    var id: Int { j["id"].int ?? 0 }
    var docket: String? { j["docket"].text }
    var from: String { j["from"].str ?? "" }
    var fromApp: String? { j["from_app"].text }
    var subject: String? { j["subject"].text }
    var body: String { j["body"].str ?? "" }
    var options: [String] { j["options"].strings }
    var createdAt: String { j["created_at"].str ?? "" }
    var preview: JSON { j["preview"] }
    /// A teammate's agent's message (docs/teams.md): whose agent it is.
    var fromMember: String? { j["from_member"].text }
    var who: String {
        if from == "wheelhouse" { return "Wheelhouse" }
        if let m = fromMember { return "\(m)'s \(fromApp ?? "agent")" }
        return fromApp ?? appName(from)
    }
    var title: String {
        subject ?? body.split(separator: "\n").map { $0.trimmingCharacters(in: .whitespaces) }.first { !$0.isEmpty } ?? "Message #\(id)"
    }
}

struct Attention: Hashable {
    let j: JSON
    var kind: String { j["kind"].str ?? "" }
    var text: String { j["text"].str ?? "" }
    var round: Int { j["round"].int ?? 0 }
}

struct Draft: Hashable {
    let j: JSON
    var event: String { j["event"].str ?? "" }
    var verdict: String? { j["verdict"].text }
    var blocking: Int { j["blocking"].int ?? 0 }
    var nonBlocking: Int { j["non_blocking"].int ?? 0 }
    var mergeRisk: String? { j["merge_risk"].text }
    var digest: String? { j["digest"].text }
}

struct ReviewRound: Hashable, Identifiable {
    let j: JSON
    var id: String { "\(round)-\(at ?? "")" }
    var round: Int { j["round"].int ?? 0 }
    var verdict: String? { j["verdict"].text }
    var by: String? { j["by"].text }
    var at: String? { j["at"].text }
    var url: URL? { j["url"].str.flatMap(URL.init(string:)) }
    var blocking: Int? { j["blocking"].int }
    var nonBlocking: Int? { j["non_blocking"].int }
    var mergeRisk: String? { j["merge_risk"].text }
    var tokens: Int? { j["tokens"]["total"].int }
    var found: String {
        (j["reviewers"].object ?? [:]).sorted { $0.key < $1.key }.map { name, r in
            let kept = r["kept"].int ?? r["drafted"].int ?? 0
            return "\(name): \(kept)" + ((r["only"].int ?? 0) > 0 ? " (\(r["only"].int!) alone)" : "")
        }.joined(separator: " · ")
    }
}

struct ReviewPr: Hashable, Identifiable {
    let j: JSON
    var id: String { fullKey }
    var key: String { j["key"].str ?? "" }
    var fullKey: String { j["full_key"].str ?? key }
    var repo: String { j["repo"].str ?? "" }
    var pr: Int { j["pr"].int ?? 0 }
    var url: URL? { j["url"].str.flatMap(URL.init(string:)) }
    var title: String? { j["title"].text }
    var author: String? { j["author"].text }
    var state: String { j["state"].str ?? "" }
    var phase: String? { j["phase"].text }
    var round: Int { j["round"].int ?? 0 }
    var verdict: String? { j["verdict"].text }
    var mergeRisk: String? { j["merge_risk"].text }
    var implementation: String? { j["implementation"].text }
    var docket: String? { j["docket"].text }
    var reviewersDone: Int { j["reviewers_done"].int ?? 0 }
    var reviewersTotal: Int { j["reviewers_total"].int ?? reviewers.count }
    var reviewers: [(name: String, agent: String, effort: String?)] {
        j["reviewers"].array.map { ($0["name"].str ?? "", $0["agent"].str ?? "", $0["effort"].text) }
    }

    var checkerEffort: String? { j["checker_effort"].text }
    var startError: String? { j["start_error"].text }
    var attention: Attention? { j["attention"].object == nil ? nil : Attention(j: j["attention"]) }
    var postedAt: String? { j["posted_at"].text }
    var updatedAt: String? { j["updated_at"].text }
    var history: [ReviewRound] { j["history"].array.map(ReviewRound.init) }
    var draft: Draft? { j["draft"].object == nil ? nil : Draft(j: j["draft"]) }
    var ready: Bool { state == "reviewing" && phase == "awaiting" }
    /// How a checked review posts in this PR's repo now: ask, auto or rule.
    var post: String? { j["post"].text }
    /// Why its checked review waits for you under a posting rule, or nil.
    var waitsWhy: String? {
        let d = j["post_decision"]
        if let r = d["refused"].text { return "your rule would post it, but the post was refused: \(r)" }
        return d.exists && !d["auto"].bool ? d["why"].text : nil
    }

    static func == (a: ReviewPr, b: ReviewPr) -> Bool { a.j == b.j }
    func hash(into h: inout Hasher) { h.combine(j) }
}

struct ReviewStatus: Hashable {
    let j: JSON
    var enabled: Bool { j["enabled"].bool }
    var paused: Bool { j["paused"].bool }
    var auto: Bool { j["post"].str == "auto" }
    var config: JSON { j["config"] }
    /// `wh review post-mode ask|auto`, over every repo's rule.
    var postOverride: String? { j["post_override"].text }
    /// A rule, or a repo that posts its own way.
    var ruled: Bool { config["post"].str == "rule" || !(config["repo_posts"].object ?? [:]).isEmpty }
    /// What the toolbar's switch shows: the override, else rule, auto or ask.
    var posting: String { postOverride ?? (ruled ? "rule" : config["post"].str == "auto" ? "auto" : "ask") }
    var configError: String? { j["config_error"].text }
    var lastScanAt: String? { j["last_scan_at"].text }
    var scanError: String? { j["scan_error"].text }
    var doing: String? { j["doing"].text }
    var rexReviewerRunning: Bool { j["rex_reviewer_running"].bool }
    var prs: [ReviewPr] { j["prs"].array.map(ReviewPr.init) }
}

struct BuildTask: Hashable, Identifiable {
    let j: JSON
    var id: String { docket }
    var docket: String { j["docket"].str ?? "" }
    var key: String { j["key"].str ?? "" }
    var title: String { j["title"].str ?? "" }
    var repo: String { j["repo"].str ?? "" }
    var state: String { j["state"].str ?? "" }
    var phase: String? { j["phase"].text }
    var branch: String? { j["branch"].text }
    var base: String? { j["base"].text }
    var planVersion: Int { j["plan_version"].int ?? 0 }
    var checkN: Int { j["check_n"].int ?? 0 }
    var fixUsed: Int { j["fix_used"].int ?? 0 }
    var lastCheck: JSON { j["last_check"] }
    var prNumber: Int? { j["pr_number"].int }
    var prURL: URL? { j["pr_url"].str.flatMap(URL.init(string:)) }
    var builder: JSON { j["builder"] }
    var checker: JSON { j["checker"] }
    var decisions: [JSON] { j["decisions"].array }
    var asks: [String] { j["asks"].strings }
    var why: String? { j["why"].text }
    var startError: String? { j["start_error"].text }
    var updatedAt: String? { j["updated_at"].text }
    var attention: Attention? { j["attention"].object == nil ? nil : Attention(j: j["attention"]) }
    var needsYou: Bool { attention != nil || (!asks.isEmpty && (state == "active" || state == "open")) }
    /// Address rounds since the PR opened, and the one in progress.
    var rounds: Int { j["rounds"].int ?? 0 }
    var round: JSON { j["round"] }
    var finished: Bool { ["merged", "closed", "discarded"].contains(state) }
}

struct BuildStatus: Hashable {
    let j: JSON
    var paused: Bool { j["paused"].bool }
    var doing: String? { j["doing"].text }
    var config: JSON { j["config"] }
    var repos: [String] { j["config"]["repos"].strings }
    var configError: String? { j["config_error"].text }
    var tasks: [BuildTask] { j["tasks"].array.map(BuildTask.init) }
}

/// What `/api/state` says: every docket, what needs you, and the protocols.
struct HubState: Hashable {
    let j: JSON
    let dockets: [Docket]
    let byId: [String: Docket]
    let messages: [Msg]
    let review: ReviewStatus?
    let build: BuildStatus?

    init(_ j: JSON) {
        self.j = j
        dockets = j["dockets"].array.map(Docket.init)
        byId = Dictionary(dockets.map { ($0.id, $0) }, uniquingKeysWith: { a, _ in a })
        messages = j["messages"].array.map(Msg.init)
        review = j["review"].object == nil ? nil : ReviewStatus(j: j["review"])
        build = j["build"].object == nil ? nil : BuildStatus(j: j["build"])
    }

    static func == (a: HubState, b: HubState) -> Bool { a.j == b.j }
    func hash(into h: inout Hasher) { h.combine(j) }

    /// /api/state's bytes, read over the state before: what didn't change
    /// (a docket, the Review list) keeps its value from before, so views
    /// given it compare it equal at once and don't draw it again; and with
    /// the last answer's `memo`, it isn't even parsed again. With the
    /// dockets that changed, came or went, and the memo for the next read.
    /// Off the main thread.
    /// An answer to /api/state, asked `since` a cursor (or not), over the
    /// state held: a delta folded over it, the whole state read as ever.
    /// After a delta the memo of the last whole read is let go: the rows
    /// held aren't the ones it read, so a later whole read must compare
    /// every row afresh (a row back to what that read had has changed since
    /// what's held). Throws `Unplaceable` for a delta it can't place.
    nonisolated static func answer(_ bytes: Data, since: String?, over before: HubState?, memo: JSONMemo) throws -> (state: HubState, changed: Set<String>, memo: JSONMemo) {
        if since != nil, let before, let (s, changed) = try fold(bytes, over: before) { return (s, changed, [:]) }
        return try read(bytes, over: before, memo: memo)
    }

    nonisolated static func read(_ bytes: Data, over before: HubState?, memo: JSONMemo = [:]) throws -> (state: HubState, changed: Set<String>, memo: JSONMemo) {
        if let (j, next, fresh) = try JSON.parse(bytes, memo: memo, lists: ["dockets"]) {
            var changed = Set(fresh.compactMap { $0["id"].str })
            let now = Set(j["dockets"].array.compactMap { $0["id"].str })
            for d in before?.dockets ?? [] where !now.contains(d.id) { changed.insert(d.id) }
            return (HubState(j), changed, next)
        }
        let (state, changed) = try merged(bytes, over: before)
        return (state, changed, [:])
    }

    /// The same, parsing it all: for an answer `JSON.parse(_:memo:lists:)`
    /// can't split.
    nonisolated static func merged(_ bytes: Data, over before: HubState?) throws -> (state: HubState, changed: Set<String>) {
        let j = try JSON.parse(bytes)
        guard case var .object(o) = j else { return (HubState(j), Set((before?.dockets ?? []).map(\.id))) }
        let old = before?.j.object ?? [:]
        for (k, v) in o where k != "dockets" {
            if let w = old[k], w == v { o[k] = w }
        }
        var was: [String: JSON] = [:]
        for d in before?.dockets ?? [] { was[d.id] = d.j }
        var changed = Set<String>()
        var seen = Set<String>()
        let list = (o["dockets"] ?? .null).array.map { d -> JSON in
            let id = d["id"].str ?? ""
            seen.insert(id)
            if let w = was[id], w == d { return w }
            changed.insert(id)
            return d
        }
        for id in was.keys where !seen.contains(id) { changed.insert(id) }
        if o["dockets"] != nil {
            let now = JSON.array(list)
            o["dockets"] = old["dockets"].flatMap { $0 == now ? $0 : nil } ?? now
        }
        return (HubState(.object(o)), changed)
    }

    /// What to ask with next, for only what changed since (`?since=`,
    /// src/listing.rs). An older hub sends none.
    var cursor: String? { j["cursor"].text }

    /// A delta names a docket the state before doesn't hold: read it whole.
    struct Unplaceable: Error {}

    /// An answer to `?since=` laid over `before` (src/listing.rs): the parts
    /// it sends replace those before, the rest stay; `dockets` are the rows
    /// that changed; `ids`, when there, is every docket in order (one came
    /// or went), else the order before stands. What's equal to before keeps
    /// its value from before (equal at once). Nil when the answer is the
    /// whole state (`read` it then). Off the main thread.
    nonisolated static func fold(_ bytes: Data, over before: HubState) throws -> (state: HubState, changed: Set<String>)? {
        guard case let .object(got) = try JSON.parse(bytes), got["delta"]?.bool == true else { return nil }
        guard case var .object(out) = before.j else { throw Unplaceable() }
        var was: [String: JSON] = [:]
        for d in before.dockets { was[d.id] = d.j }
        var fresh: [String: JSON] = [:]
        for d in (got["dockets"] ?? .null).array {
            if let id = d["id"].str { fresh[id] = d }
        }
        let order = got["ids"].map(\.strings) ?? before.dockets.map(\.id)
        var changed = Set<String>()
        var list: [JSON] = []
        list.reserveCapacity(order.count)
        for id in order {
            if let d = fresh[id] {
                if let w = was[id], w == d {
                    list.append(w)
                } else {
                    list.append(d)
                    changed.insert(id)
                }
            } else if let w = was[id] {
                list.append(w)
            } else {
                throw Unplaceable()
            }
        }
        let now = Set(order)
        for id in was.keys where !now.contains(id) { changed.insert(id) }
        for (k, v) in got where !["dockets", "delta", "ids"].contains(k) {
            if out[k] != v { out[k] = v }
        }
        let rows = JSON.array(list)
        if out["dockets"] != rows { out["dockets"] = rows }
        return (HubState(.object(out)), changed)
    }

    var owner: String { j["owner"].str ?? "you" }
    var hooks: Bool { j["hooks"].bool }
    var linear: Bool { j["linear"].bool }
    var rexConnected: Bool { j["rex"]["connected"].bool }
    var rexError: String? { j["rex"]["error"].text }
    /// Every runtime; an older hub says only Rex's.
    var runtimes: [RuntimeLink] {
        let a = j["runtimes"].array.map(RuntimeLink.init)
        return a.isEmpty ? [RuntimeLink(j: .object(["name": .string("rex"), "title": .string("Rex"), "connected": .bool(rexConnected), "error": j["rex"]["error"], "installed": .bool(true), "spawn": .bool(true)]))] : a
    }
    /// Where new agents open, for people.
    var spawnRuntime: String { runtimes.first { $0.spawn }?.title ?? "Rex" }
    /// The runtimes followed now (e.g. "Rex").
    var followed: String {
        let on = orderRuntimes(runtimes).filter(\.connected).map(\.title)
        return on.isEmpty ? "Rex" : on.joined(separator: " and ")
    }
    /// Plain-text reason actions are disabled on a stale pane, from `runtimes[].error`.
    func staleReason(for live: Live?) -> String? {
        guard let live, live.stale else { return nil }
        if live.unreachable {
            let w = live.worker ?? "the worker"
            return "Not heard from \(w): actions come back once it reconnects"
        }
        let title = live.runtime
        let err = runtimes.first { $0.name == live.runtimeName }?.error?.trimmingCharacters(in: .whitespacesAndNewlines)
        let msg = (err?.isEmpty == false ? err! : "\(title) isn't running")
        return msg.hasSuffix("isn't running") ? "\(msg): actions come back when it does" : "\(msg): actions come back when \(title) reconnects"
    }
    /// One-line muted reason inside a stale ask callout.
    func staleAnswerReason(for live: Live?) -> String? {
        guard let live, live.stale else { return nil }
        if live.unreachable {
            let w = live.worker ?? "the worker"
            return "Not heard from \(w): you can answer once it reconnects."
        }
        let title = live.runtime
        let err = runtimes.first { $0.name == live.runtimeName }?.error?.trimmingCharacters(in: .whitespacesAndNewlines)
        let msg = (err?.isEmpty == false ? err! : "\(title) isn't running")
        return "\(msg): you can answer once it's back."
    }
    /// Which pane actions are enabled right now, and why not when stale.
    struct PaneActions: Equatable {
        let stale: Bool
        let badge: String?
        let reason: String?
        let canApprove: Bool
        let canDeny: Bool
        let canPick: Bool
        let canSend: Bool
        let canSteer: Bool
        let canOpen: Bool
    }
    func paneActions(for live: Live?) -> PaneActions {
        let stale = live?.stale == true
        let state = live?.state
        return PaneActions(
            stale: stale,
            badge: live?.staleBadge,
            reason: staleReason(for: live),
            canApprove: live?.answerable == true && !stale,
            canDeny: live?.answerable == true && !stale,
            canPick: live?.pickable == true && state == .blocked && !stale,
            canSend: live != nil && state != .error && !stale,
            canSteer: (state == .working || state == .starting) && live?.steer == true && !stale,
            canOpen: live != nil && !stale,
        )
    }
    /// Every lost runtime (installed, disconnected) that still has agents.
    /// `text` fits one sidebar line ("Rex lost · 2 agents"); `detail` carries the full reason.
    var lostRuntimes: [(name: String, title: String, agents: Int, text: String, detail: String)] {
        orderRuntimes(runtimes)
            .filter { $0.installed && !$0.connected && $0.agents > 0 }
            .map { r in
                let count = "\(r.agents) agent\(r.agents == 1 ? "" : "s")"
                let msg = r.error?.trimmingCharacters(in: .whitespacesAndNewlines)
                let base = (msg?.isEmpty == false ? msg! : "\(r.title) isn't running")
                return (r.name, r.title, r.agents, "\(r.title) lost · \(count)", "\(base) · \(count)")
            }
    }
    /// The status line: every lost runtime that still has agents, else a down
    /// spawn runtime (or all down), else the runtimes followed.
    var connection: (ok: Bool, text: String) {
        let rs = orderRuntimes(runtimes)
        let lost = lostRuntimes
        if !lost.isEmpty {
            return (false, lost.map(\.text).joined(separator: "; "))
        }
        if let down = rs.first(where: { $0.installed && !$0.connected && ($0.spawn || rs.allSatisfy { !$0.connected }) }) {
            let err = down.error?.trimmingCharacters(in: .whitespacesAndNewlines)
            if let err, !err.isEmpty, err.localizedCaseInsensitiveContains(down.title) {
                return (false, err)
            }
            return (false, "\(down.title): \(err ?? "connecting")")
        }
        let on = rs.filter(\.connected).map(\.title)
        return on.isEmpty ? (false, "\(spawnRuntime) isn't installed") : (true, on.count > 1 ? on.joined(separator: " · ") : "Following \(on[0])")
    }
    var agents: [Live] { j["agents"].array.map(Live.init) }
    var asks: [Ask] { j["asks"].array.map(Ask.init) }
    var prs: [ReviewPr] { review?.prs ?? [] }
    var tasks: [BuildTask] { build?.tasks ?? [] }
    /// What needs a look beyond your asks, worst first.
    var attention: [Concern] { j["attention"].array.map(Concern.init) }
    /// The workspace this hub is in, if any (docs/teams.md).
    var team: TeamStatus? { j["team"].object == nil ? nil : TeamStatus(j: j["team"]) }
    func task(for docket: String) -> BuildTask? { tasks.first { $0.docket == docket } }
    func pr(for docket: String) -> ReviewPr? { prs.first { $0.docket == docket } }
}

/// One entry of a docket's record, as its page shows it.
struct Entry: Hashable, Identifiable {
    let j: JSON
    var id: Int { seq }
    var seq: Int { j["seq"].int ?? 0 }
    var entryId: String { j["id"].str ?? "" }
    var chain: String { j["chain"].str ?? "" }
    var kind: String { j["kind"].str ?? "" }
    var at: String { j["at"].str ?? "" }
    var actorType: String { j["actor"]["type"].str ?? "" }
    var actorId: String { j["actor"]["id"].str ?? "" }
    /// The app an agent actor speaks for (`claude-code@block` → `claude-code`).
    var actorApp: String { String(actorId.split(separator: "@").first ?? "") }
    /// On a shared docket (docs/teams.md), the teammate who wrote it (`sam`,
    /// `hub@sam`, `codex@sam`); nil when it's yours, or the docket isn't shared.
    func mate(on docket: String) -> String? {
        // On a fleet docket (`D-12`, `S-3`) what follows `@` is a Mac, never a teammate.
        if Fleet.isFleet(docket) { return nil }
        let member: String? = actorId.contains("@") ? actorId.split(separator: "@").last.map(String.init) : actorType == "person" ? actorId : nil
        guard let member, member != "local", member != Docket.me else { return nil }
        return member
    }
    /// Who wrote it, in words: "You", "sam", "Codex", "sam's Codex", "Wheelhouse".
    func writer(on docket: String) -> String {
        let mate = mate(on: docket)
        if actorType == "person" { return mate ?? "You" }
        let whose = mate.map { "\($0)'s " } ?? ""
        return whose + (actorType == "agent" ? appName(actorApp) : "Wheelhouse")
    }
    /// The agent that wrote it (`actor.block`), or that the hub wrote it
    /// about (`data.block`). Older entries have neither.
    /// The agent's pane: an agent's own entries name it in the actor, the
    /// hub's in `data.block`, and a claim in its `data.agent`.
    var block: String? { j["actor"]["block"].text ?? j["data"]["block"].text ?? j["data"]["agent"]["block"].text }
    /// An agent actor's id names its block too (`claude-code@block`).
    var actorBlock: String? {
        guard actorType == "agent", let at = actorId.firstIndex(of: "@") else { return nil }
        let b = actorId[actorId.index(after: at)...]
        return b.isEmpty ? nil : String(b)
    }
    var body: String? { j["body"].str }
    var data: JSON { j["data"] }
    var mark: String { j["mark"].str ?? "said" }
    var key: String? { j["key"].text }
    // The record view's extras.
    var blobs: [String] { j["blobs"].strings }
    var keyid: String? { j["keyid"].text }
    var problems: [String] { j["problems"].strings }
}

struct Verify: Hashable {
    let j: JSON
    var ok: Bool { j["ok"].bool }
    var entries: Int { j["entries"].int ?? 0 }
    var head: String? { j["head"].text }
    var problems: [String] { j["problems"].strings }
}

struct DocketPage: Hashable {
    let j: JSON
    let docket: Docket
    let entries: [Entry]
    /// Its images, newest first (`DocketImage.all`), and the digests its
    /// entries carry (`DocketImage.carried`): worked out once a page.
    let images: [DocketImage]
    let carried: Set<String>
    init(_ j: JSON) {
        self.j = j
        docket = Docket(j: j["docket"])
        entries = j["entries"].array.map(Entry.init)
        images = DocketImage.all(entries)
        carried = DocketImage.carried(entries)
    }

    static func == (a: DocketPage, b: DocketPage) -> Bool { a.j == b.j }
    func hash(into h: inout Hasher) { h.combine(j) }

    /// A page's bytes, read over the page before: entries that didn't
    /// change keep their values from before, so their rows compare equal at
    /// once and aren't drawn again; and with the last answer's `memo`, they
    /// aren't even parsed again. With the memo for the next read. Off the
    /// main thread.
    nonisolated static func read(_ bytes: Data, over before: DocketPage?, memo: JSONMemo) throws -> (page: DocketPage, memo: JSONMemo) {
        if let (j, next, _) = try JSON.parse(bytes, memo: memo, lists: ["entries"]) {
            return (DocketPage(j), next)
        }
        return (try read(bytes, over: before), [:])
    }

    /// An answer to `?after=asked` (nil: asked for the whole page), read
    /// over the page held. The hub sends only the entries past `after` then
    /// (entries never change once on the record): they go on the end of the
    /// page held, when it ends where it was asked from. Nil when that can't
    /// be: read the page whole. A hub that doesn't know `after` sends the
    /// whole page, which replaces the one held.
    nonisolated static func read(_ bytes: Data, asked: Int?, over held: DocketPage?, memo: JSONMemo) throws -> (page: DocketPage, memo: JSONMemo)? {
        guard asked != nil else { return try read(bytes, over: held, memo: memo) }
        let (j, next): (JSON, JSONMemo)
        if let (v, m, _) = try JSON.parse(bytes, memo: memo, lists: ["entries"]) {
            (j, next) = (v, m)
        } else {
            (j, next) = (try JSON.parse(bytes), [:])
        }
        // The whole page (no `after`): it's this answer's memo now.
        guard j["after"].exists else { return (DocketPage(j), next) }
        guard let merged = merged(j, asked: asked, over: held) else { return nil }
        // Some entries: the memo of the last whole page stays.
        return (DocketPage(merged), memo)
    }

    /// The rules for an answer to `?after=asked` over the page held: the
    /// answer itself when it's the whole page (no `after`); the page held
    /// with the new entries on its end when the answer's `after` is what was
    /// asked, the page held ends there, and the docket's head isn't behind
    /// it; else nil (read it whole).
    nonisolated static func merged(_ j: JSON, asked: Int?, over held: DocketPage?) -> JSON? {
        guard case var .object(o) = j else { return nil }
        guard j["after"].exists else { return j }
        o["after"] = nil
        guard let asked else { return .object(o) }
        guard j["after"].int == asked, let held, held.entries.last?.seq == asked else { return nil }
        if let head = j["head"].int, head < asked { return nil }
        let new = j["entries"].array.filter { ($0["seq"].int ?? 0) > asked }
        let seqs = new.compactMap { $0["seq"].int }
        // In order, each past the one before (as the record is): else read it whole.
        guard seqs.count == new.count, zip(seqs, seqs.dropFirst()).allSatisfy({ $0 < $1 }) else { return nil }
        let was = held.j["entries"]
        o["entries"] = new.isEmpty ? was : .array(was.array + new)
        // What didn't change keeps its value from before.
        if let old = held.j.object {
            for (k, v) in o where k != "entries" {
                if let w = old[k], w == v { o[k] = w }
            }
        }
        return .object(o)
    }

    /// The same, parsing it all.
    nonisolated static func read(_ bytes: Data, over before: DocketPage?) throws -> DocketPage {
        let j = try JSON.parse(bytes)
        guard case var .object(o) = j, let old = before?.j.object else { return DocketPage(j) }
        for (k, v) in o where k != "entries" {
            if let w = old[k], w == v { o[k] = w }
        }
        if let now = o["entries"] {
            var was: [Int: JSON] = [:]
            for e in before?.entries ?? [] { was[e.seq] = e.j }
            let list = JSON.array(now.array.map { e in
                if let s = e["seq"].int, let w = was[s], w == e { return w }
                return e
            })
            o["entries"] = old["entries"].flatMap { $0 == list ? $0 : nil } ?? list
        }
        return DocketPage(.object(o))
    }

    var verify: Verify { Verify(j: j["verify"]) }
    /// What its done rests on: its checks, the checker's verdicts, its hold.
    var evidence: Evidence { Evidence(j: j["evidence"]) }
    /// What agents asked, and the answers that stand (src/decisions.rs).
    var decisions: [JSON] { j["decisions"].array }
    /// Its calls, newest first: each one's proposals and how listening went
    /// (src/calls.rs `view`). Nil for a docket that has had no call and
    /// isn't one.
    var calls: [CallView]? {
        guard case let .array(a) = j["calls"] else { return nil }
        return a.map(CallView.init)
    }
    var queued: [(id: Int, body: String, at: String)] { j["queued"].array.map { ($0["id"].int ?? 0, $0["body"].str ?? "", $0["at"].str ?? "") } }
    /// Optional top-level usage object on `GET /api/dockets/{id}` (falls back to `docket.usage`).
    var usage: DocketUsage? { DocketUsage(json: j["usage"]) }
    var resolvedUsage: DocketUsage? { docket.usage ?? usage }
}

// ---- Usage & Budget Caps ----

/// Per-model token and cost slice inside `DocketUsage.byModel`.
struct DocketUsageModel: Codable, Equatable, Hashable, Sendable {
    var provider: String
    var model: String
    var tokens: Int
    var costMicros: Int64
    var costUsd: Double

    enum CodingKeys: String, CodingKey {
        case provider, model, tokens
        case costMicros = "cost_micros"
        case costUsd = "cost_usd"
    }

    init(provider: String, model: String, tokens: Int, costMicros: Int64, costUsd: Double) {
        self.provider = provider
        self.model = model
        self.tokens = tokens
        self.costMicros = costMicros
        self.costUsd = costUsd
    }

    init?(json j: JSON) {
        guard j.object != nil else { return nil }
        provider = j["provider"].str ?? ""
        model = j["model"].str ?? ""
        tokens = j["tokens"].int ?? 0
        costMicros = j["cost_micros"].double.map { Int64($0.rounded()) } ?? 0
        costUsd = j["cost_usd"].double ?? 0
    }
}

/// Per-docket cost and sandbox budget cap state (`DocketUsage.budget`).
struct DocketBudget: Codable, Equatable, Hashable, Sendable {
    var warnUsd: Double?
    var capUsd: Double?
    var maxSandboxes: Int?
    var overrideCapUsd: Double?
    var unlimited: Bool?
    var effectiveCapUsd: Double?
    var warnExceeded: Bool?
    var capExceeded: Bool?
    var sandboxCapExceeded: Bool?

    enum CodingKeys: String, CodingKey {
        case warnUsd = "warn_usd"
        case capUsd = "cap_usd"
        case maxSandboxes = "max_sandboxes"
        case overrideCapUsd = "override_cap_usd"
        case unlimited
        case effectiveCapUsd = "effective_cap_usd"
        case warnExceeded = "warn_exceeded"
        case capExceeded = "cap_exceeded"
        case sandboxCapExceeded = "sandbox_cap_exceeded"
    }

    init(
        warnUsd: Double? = nil,
        capUsd: Double? = nil,
        maxSandboxes: Int? = nil,
        overrideCapUsd: Double? = nil,
        unlimited: Bool? = nil,
        effectiveCapUsd: Double? = nil,
        warnExceeded: Bool? = nil,
        capExceeded: Bool? = nil,
        sandboxCapExceeded: Bool? = nil
    ) {
        self.warnUsd = warnUsd
        self.capUsd = capUsd
        self.maxSandboxes = maxSandboxes
        self.overrideCapUsd = overrideCapUsd
        self.unlimited = unlimited
        self.effectiveCapUsd = effectiveCapUsd
        self.warnExceeded = warnExceeded
        self.capExceeded = capExceeded
        self.sandboxCapExceeded = sandboxCapExceeded
    }

    init?(json j: JSON) {
        guard j.object != nil else { return nil }
        warnUsd = j["warn_usd"].double
        capUsd = j["cap_usd"].double
        maxSandboxes = j["max_sandboxes"].int
        overrideCapUsd = j["override_cap_usd"].double
        unlimited = j["unlimited"].exists ? j["unlimited"].bool : nil
        effectiveCapUsd = j["effective_cap_usd"].double
        warnExceeded = j["warn_exceeded"].exists ? j["warn_exceeded"].bool : nil
        capExceeded = j["cap_exceeded"].exists ? j["cap_exceeded"].bool : nil
        sandboxCapExceeded = j["sandbox_cap_exceeded"].exists ? j["sandbox_cap_exceeded"].bool : nil
    }
}

/// Per-docket token, cost, sandbox, and budget telemetry (`docket.usage` and `GET /api/v1/dockets/{id}/usage`).
struct DocketUsage: Codable, Equatable, Hashable, Sendable {
    var docket: String
    var tokens: Int
    var inputTokens: Int?
    var outputTokens: Int?
    var cacheReadTokens: Int?
    var cacheWriteTokens: Int?
    var costMicros: Int64
    var costUsd: Double
    var unpricedTokens: Int?
    var byModel: [DocketUsageModel]?
    var sandboxRuns: Int
    var sandboxActiveRuns: Int?
    var sandboxActiveSecs: Double?
    var budget: DocketBudget?

    enum CodingKeys: String, CodingKey {
        case docket, tokens
        case inputTokens = "input_tokens"
        case outputTokens = "output_tokens"
        case cacheReadTokens = "cache_read_tokens"
        case cacheWriteTokens = "cache_write_tokens"
        case costMicros = "cost_micros"
        case costUsd = "cost_usd"
        case unpricedTokens = "unpriced_tokens"
        case byModel = "by_model"
        case sandboxRuns = "sandbox_runs"
        case sandboxActiveRuns = "sandbox_active_runs"
        case sandboxActiveSecs = "sandbox_active_secs"
        case budget
    }

    init(
        docket: String,
        tokens: Int = 0,
        inputTokens: Int? = nil,
        outputTokens: Int? = nil,
        cacheReadTokens: Int? = nil,
        cacheWriteTokens: Int? = nil,
        costMicros: Int64 = 0,
        costUsd: Double = 0,
        unpricedTokens: Int? = nil,
        byModel: [DocketUsageModel]? = nil,
        sandboxRuns: Int = 0,
        sandboxActiveRuns: Int? = nil,
        sandboxActiveSecs: Double? = nil,
        budget: DocketBudget? = nil
    ) {
        self.docket = docket
        self.tokens = tokens
        self.inputTokens = inputTokens
        self.outputTokens = outputTokens
        self.cacheReadTokens = cacheReadTokens
        self.cacheWriteTokens = cacheWriteTokens
        self.costMicros = costMicros
        self.costUsd = costUsd
        self.unpricedTokens = unpricedTokens
        self.byModel = byModel
        self.sandboxRuns = sandboxRuns
        self.sandboxActiveRuns = sandboxActiveRuns
        self.sandboxActiveSecs = sandboxActiveSecs
        self.budget = budget
    }

    init?(json j: JSON) {
        guard j.object != nil else { return nil }
        guard j["docket"].str != nil || j["tokens"].exists || j["sandbox_runs"].exists || j["budget"].object != nil else {
            return nil
        }
        docket = j["docket"].str ?? ""
        tokens = j["tokens"].int ?? 0
        inputTokens = j["input_tokens"].int
        outputTokens = j["output_tokens"].int
        cacheReadTokens = j["cache_read_tokens"].int
        cacheWriteTokens = j["cache_write_tokens"].int
        costMicros = j["cost_micros"].double.map { Int64($0.rounded()) } ?? 0
        costUsd = j["cost_usd"].double ?? 0
        unpricedTokens = j["unpriced_tokens"].int
        let models = j["by_model"].array.compactMap(DocketUsageModel.init(json:))
        byModel = j["by_model"].exists ? models : nil
        sandboxRuns = j["sandbox_runs"].int ?? 0
        sandboxActiveRuns = j["sandbox_active_runs"].int
        sandboxActiveSecs = j["sandbox_active_secs"].double
        budget = DocketBudget(json: j["budget"])
    }

    enum Tone: String, Equatable, Sendable {
        case idle, warn, error
    }

    struct Summary: Equatable, Sendable {
        var visible: Bool
        var tone: Tone
        var costPct: Double?
        var sandboxPct: Double?
        var effectiveCapUsd: Double?
        var maxSandboxes: Int?
        var warnExceeded: Bool
        var capExceeded: Bool
        var sandboxCapExceeded: Bool
        var unlimited: Bool
        var hasOverride: Bool
    }

    var summary: Summary {
        let unlimited = budget?.unlimited == true
        let effectiveCapUsd: Double? = {
            guard !unlimited else { return nil }
            if let v = budget?.effectiveCapUsd, v > 0 { return v }
            if let v = budget?.overrideCapUsd, v > 0 { return v }
            if let v = budget?.capUsd, v > 0 { return v }
            return nil
        }()
        let maxSandboxes: Int? = {
            guard !unlimited, let v = budget?.maxSandboxes, v > 0 else { return nil }
            return v
        }()
        let costPct = effectiveCapUsd.map { min(1.0, max(0.0, costUsd / $0)) }
        let sandboxPct = maxSandboxes.map { min(1.0, max(0.0, Double(sandboxRuns) / Double($0))) }
        let capExceeded = budget?.capExceeded == true
        let sandboxCapExceeded = budget?.sandboxCapExceeded == true
        let warnExceeded = budget?.warnExceeded == true
        let hasOverride = unlimited || ((budget?.overrideCapUsd ?? 0) > 0)
        let visible = tokens > 0
            || costMicros > 0
            || costUsd > 0
            || sandboxRuns > 0
            || effectiveCapUsd != nil
            || maxSandboxes != nil
            || capExceeded
            || warnExceeded
            || sandboxCapExceeded
            || hasOverride
        let tone: Tone = (capExceeded || sandboxCapExceeded) ? .error : (warnExceeded ? .warn : .idle)
        return Summary(
            visible: visible,
            tone: tone,
            costPct: costPct,
            sandboxPct: sandboxPct,
            effectiveCapUsd: effectiveCapUsd,
            maxSandboxes: maxSandboxes,
            warnExceeded: warnExceeded,
            capExceeded: capExceeded,
            sandboxCapExceeded: sandboxCapExceeded,
            unlimited: unlimited,
            hasOverride: hasOverride
        )
    }

    /// Compact token count formatter (`420`, `14k`, `1.2M`, `1.5B`).
    static func formatCompactTokens(_ n: Int) -> String {
        guard n > 0 else { return "0" }
        if n >= 1_000_000_000 { return String(format: "%.1fB", Double(n) / 1e9) }
        if n >= 1_000_000 { return String(format: n >= 10_000_000 ? "%.0fM" : "%.1fM", Double(n) / 1e6) }
        if n >= 10_000 { return "\(Int((Double(n) / 1000.0).rounded()))k" }
        return n.formatted()
    }

    /// Compact active duration formatter (`0s`, `45s`, `12m`, `2h 15m`, `1d 3h`).
    static func formatActiveDuration(_ secs: Double?) -> String {
        guard let secs, secs.isFinite, secs > 0 else { return "0s" }
        let s = Int(secs.rounded())
        if s < 60 { return "\(s)s" }
        if s < 3600 { return "\(Int((Double(s) / 60.0).rounded()))m" }
        if s < 86_400 {
            let h = s / 3600
            let m = Int((Double(s % 3600) / 60.0).rounded())
            return m > 0 ? "\(h)h \(m)m" : "\(h)h"
        }
        let d = s / 86_400
        let h = Int((Double(s % 86_400) / 3600.0).rounded())
        return h > 0 ? "\(d)d \(h)h" : "\(d)d"
    }
}

/// Sandboxes breakdown on `GET /api/recap`.
struct RecapSandboxes: Codable, Equatable, Hashable, Sendable {
    var runs: Int
    var dockets: Int
    var activeSecs: Double
    var tokens: Int
    var costMicros: Int64
    var costUsd: Double

    enum CodingKeys: String, CodingKey {
        case runs, dockets, tokens
        case activeSecs = "active_secs"
        case costMicros = "cost_micros"
        case costUsd = "cost_usd"
    }

    init(runs: Int, dockets: Int, activeSecs: Double, tokens: Int, costMicros: Int64, costUsd: Double) {
        self.runs = runs
        self.dockets = dockets
        self.activeSecs = activeSecs
        self.tokens = tokens
        self.costMicros = costMicros
        self.costUsd = costUsd
    }

    init?(json j: JSON) {
        guard j.object != nil else { return nil }
        runs = j["runs"].int ?? 0
        dockets = j["dockets"].int ?? 0
        activeSecs = j["active_secs"].double ?? 0
        tokens = j["tokens"].int ?? 0
        costMicros = j["cost_micros"].double.map { Int64($0.rounded()) } ?? 0
        costUsd = j["cost_usd"].double ?? 0
    }
}

// ---- Verify ----

/// What a docket's done rests on (src/evidence.rs): witnessed checks, the
/// checker's verdicts, and whether it's held or was closed on your word.
struct Evidence: Hashable {
    let j: JSON
    /// The intent has acceptance items, so done needs evidence.
    var needs: Bool { j["needs"].bool }
    /// Every evidence line returned by the hub (verified and reported).
    var lines: [EvidenceLine] { j["evidence"].array.map(EvidenceLine.init) }
    /// Lines that satisfy the done gate (`witnessed` or `checkable`).
    var verifiedLines: [EvidenceLine] { lines.filter(\.isVerified) }
    /// Reported lines (`said`), such as unrepeated worker checks.
    var reportedLines: [EvidenceLine] { lines.filter(\.isReported) }
    /// Each check's latest run.
    var checks: [CheckRun] { j["checks"].array.map(CheckRun.init) }
    var repo: String? { j["repo"].text }
    /// The checks its repo has, run or not.
    var configured: [(name: String, run: String, required: Bool)] {
        j["configured"].array.map { ($0["name"].str ?? "", $0["run"].str ?? "", $0["required"].exists ? $0["required"].bool : true) }
    }
    var running: Bool { j["running"].bool }
    var verdicts: [Verdict] { j["verdicts"].array.map(Verdict.init) }
    var hold: String? { j["hold"].text }
    var closedOn: String? { j["closed_on"].text }

    /// Nothing to show: no checks run, no verdicts, and done doesn't need
    /// evidence. Checks its repo has but never ran don't count: Run Checks
    /// is in the Docket menu, the context menu and the palette.
    var isEmpty: Bool {
        !needs && lines.isEmpty && checks.isEmpty && verdicts.isEmpty && closedOn == nil
    }

    /// Why Run checks can't run now, or nil when it can.
    var cantRun: String? {
        if running { return "They're running" }
        if configured.isEmpty {
            return repo.map { "\($0) has no checks: add them in Settings › Repos" } ?? "Its folder isn't in one of Build's repos, so it has no checks"
        }
        return nil
    }
}

struct EvidenceLine: Hashable {
    let j: JSON
    /// `witnessed`, `checkable`, or `said`.
    var how: String { j["how"].str ?? "said" }
    var isVerified: Bool { how == "witnessed" || how == "checkable" }
    var isReported: Bool { !isVerified }
    var what: String { j["what"].str ?? "" }
    var seq: Int? { j["seq"].int }
    var at: String? { j["at"].text }
}

/// One witnessed check: the hub ran it, at a commit, and kept its output.
struct CheckRun: Hashable, Identifiable {
    let j: JSON
    var id: String { name }
    var name: String { j["name"].str ?? "" }
    var command: String { j["command"].str ?? "" }
    var required: Bool { j["required"].exists ? j["required"].bool : true }
    var ok: Bool { j["ok"].bool }
    /// Its exit code; nil when it timed out.
    var exit: Int? { j["exit"].int }
    var timedOut: Bool { j["exit"].isNull }
    var ms: Int? { j["ms"].int }
    var head: String { j["head"].str ?? "" }
    var shortHead: String { String(head.prefix(7)) }
    /// The folder had uncommitted changes: it covered more than the commit.
    var dirty: Bool { j["dirty"].bool }
    /// Its output's hash, without `sha256:`.
    var output: String? { j["output"].text.map { $0.replacingOccurrences(of: "sha256:", with: "") } }
    var why: String? { j["why"].text }
    var seq: Int { j["seq"].int ?? 0 }
    var at: String? { j["at"].text }
    var mark: String? { j["mark"].text }
    var isVerified: Bool { mark != "said" }

    /// How it went, in a few words: passed, failed (exit 1), timed out.
    var outcome: String {
        if ok { return dirty ? "passed, with uncommitted changes" : "passed" }
        if timedOut { return "timed out" }
        return "failed\(exit.map { ", exit \($0)" } ?? "")"
    }
}

/// A checker's verdict: said by the checker, signed for its session.
struct Verdict: Hashable, Identifiable {
    let j: JSON
    var id: Int { seq }
    var seq: Int { j["seq"].int ?? 0 }
    var at: String? { j["at"].text }
    var n: Int? { j["n"].int }
    var verdict: String { j["verdict"].str ?? "" }
    var passed: Bool { verdict == "pass" }
    /// How many findings: a list, or a count.
    var findings: Int { j["findings"].int ?? j["findings"].array.count }
    var summary: String? { j["summary"].text }
    var by: String { j["by"].str ?? "" }
    var role: String? { j["role"].text }
    /// From a session other than the builder's; nil when it can't be told.
    var independent: Bool? { j["independent"].isNull ? nil : j["independent"].bool }
    var head: String? { j["head"].text }
    var mark: String { j["mark"].str ?? "said" }
}

/// Something worth a look that isn't an ask: a failing check, a hold, an
/// agent working long, a quiet docket, a close on your word, a quarantined
/// run or worker, or a fleet health item.
struct Concern: Hashable, Identifiable {
    let j: JSON
    var id: String {
        if kind == "prompt" { return "at:prompt:\(binding ?? run ?? docket ?? title)" }
        if let run, !run.isEmpty { return "at:run:\(run):\(kind)" }
        if let worker, !worker.isEmpty { return "at:worker:\(worker):\(kind)" }
        if let effect, !effect.isEmpty { return "at:effect:\(effect):\(kind)" }
        if let alert, !alert.isEmpty { return "at:alert:\(alert):\(kind)" }
        if let lineage, !lineage.isEmpty { return "at:lineage:\(lineage):\(kind)" }
        if kind == "fleet" { return "at:fleet:\(check ?? title):\(subject ?? title)" }
        return "at:\(docket ?? title):\(kind)"
    }
    var docket: String? { j["docket"].text }
    var title: String { j["title"].str ?? "" }
    /// build, review, failing, held, long, quiet, word, quarantined, worker, fleet, effect, lineage, prompt.
    var kind: String { j["kind"].str ?? "" }
    var text: String { j["text"].str ?? "" }
    var at: String? { j["at"].text }
    /// Quarantined run ID (`kind == "quarantined"`) or prompt run ID (`kind == "prompt"`).
    var run: String? { j["run"].text }
    /// Run alias (`D-12/r1`), when provided by the hub.
    var alias: String? { j["alias"].text }
    /// Worker ID (`kind == "worker"`) or worker label (`kind == "prompt"`).
    var worker: String? { j["worker"].text }
    /// Remote binding ID & generation (`kind == "prompt"`).
    var binding: String? { j["binding"].text }
    var generation: Int? { j["generation"].int }
    /// Remote prompt payload (`kind == "prompt"`).
    var prompt: RunLive.Prompt? {
        guard j["prompt"].object != nil else { return nil }
        let opts = PromptOption.parseList(j["prompt"]["options"])
        return RunLive.Prompt(
            record: j["prompt"]["record"].text,
            updatedAt: j["prompt"]["updated_at"].text,
            kind: j["prompt"]["kind"].text,
            words: j["prompt"]["words"].text,
            digest: j["prompt"]["digest"].text,
            options: opts.isEmpty ? nil : opts
        )
    }
    /// Answerable `RemotePromptAsk` when this is a `kind == "prompt"` item with complete fields and non-empty actions.
    var promptAsk: RemotePromptAsk? {
        guard kind == "prompt" else { return nil }
        if case let .array(arr) = j["actions"], arr.isEmpty { return nil }
        guard let docket, !docket.isEmpty,
              let run, !run.isEmpty,
              let binding, !binding.isEmpty,
              let generation,
              let p = prompt,
              let digest = p.digest, !digest.isEmpty,
              let updatedAt = p.updatedAt, !updatedAt.isEmpty
        else { return nil }
        return RemotePromptAsk(
            docket: docket,
            run: run,
            alias: alias ?? docket,
            binding: binding,
            generation: generation,
            worker: worker ?? "another Mac",
            prompt: RunLive.Prompt(
                record: p.record ?? "",
                updatedAt: updatedAt,
                kind: p.kind ?? "permission",
                words: p.words,
                digest: digest,
                options: p.options
            ),
            at: at ?? updatedAt
        )
    }
    /// Fleet health check name (`kind == "fleet"`): `workers_reporting`, `duplicate_rex`, `rotation`, `stopped_streams`.
    var check: String? { j["check"].text }
    /// Fleet item subject (`worker:<id>`, etc.).
    var subject: String? { j["subject"].text }
    /// M4 effect attention item fields.
    var effect: String? { j["effect"].text }
    var alert: String? { j["alert"].text }
    var state: String? { j["state"].text }
    var effectKind: String? { j["effect_kind"].text }
    var target: String? { j["target"].text }
    var permitted: [EffectAction] { j["permitted"].strings.compactMap(EffectAction.init(rawValue:)) }
    /// M4 lineage attention item fields.
    var lineage: String? { j["lineage"].text }
    var reason: String? { j["reason"].text }
    /// Suggested CLI actions from the hub.
    var actions: [String] { j["actions"].strings }
    /// A memory conflict's memory: the id in its link (`/memory/<repo>/@<id>`).
    var memory: String? {
        guard kind == "memory-conflict", let h = j["href"].str, let r = h.range(of: "/@") else { return nil }
        let id = String(h[r.upperBound...])
        return id.isEmpty ? nil : id
    }

    /// Worker ID targeted by this item (either `worker` or `subject: "worker:<id>"`).
    var targetWorkerId: String? {
        if let worker, !worker.isEmpty { return worker }
        if let subject, subject.hasPrefix("worker:") {
            let id = String(subject.dropFirst("worker:".count))
            return id.isEmpty ? nil : id
        }
        return nil
    }

    /// Run ID targeted by this item (either `run` or `subject: "run:<id>"`).
    var targetRunId: String? {
        if let run, !run.isEmpty { return run }
        if let subject, subject.hasPrefix("run:") {
            let id = String(subject.dropFirst("run:".count))
            return id.isEmpty ? nil : id
        }
        return nil
    }

    /// Whether this quarantined run item expects Resolve rather than Retry (stalled while stopping).
    var prefersResolve: Bool {
        actions.contains { $0.hasPrefix("wh run resolve ") }
    }

    var symbol: String {
        switch kind {
        case "build": "hammer"
        case "review": "arrow.triangle.pull"
        case "failing": "xmark.octagon"
        case "held": "pause.circle"
        case "long": "clock"
        case "quiet": "moon.zzz"
        case "word": "quote.bubble"
        case "memory-conflict": "arrow.triangle.branch"
        case "quarantined": "exclamationmark.triangle"
        case "worker", "fleet": "server.rack"
        case "prompt": "hand.raised"
        default: "exclamationmark.circle"
        }
    }

    var label: String {
        switch kind {
        case "build": "Build"
        case "review": "Review"
        case "failing": "Failing"
        case "held": "On hold"
        case "long": "Working long"
        case "quiet": "Quiet"
        case "word": "Your word"
        case "quarantined": "Quarantined run"
        case "worker": "Quarantined worker"
        case "fleet": "Fleet"
        case "prompt": "Permission prompt"
        default: kind.capitalized
        }
    }
}

/// How long a check took: 153 ms, 4.2 s, 3m 05s.
func duration(ms: Int?) -> String {
    guard let ms else { return "" }
    if ms < 1000 { return "\(ms) ms" }
    if ms < 60000 { return String(format: "%.1f s", Double(ms) / 1000) }
    let s = ms / 1000
    return String(format: "%dm %02ds", s / 60, s % 60)
}

// ---- dates ----

private let isoFrac: ISO8601DateFormatter = {
    let f = ISO8601DateFormatter()
    f.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
    return f
}()

private let isoPlain = ISO8601DateFormatter()

/// Times read and written before: the same few hundred come again on each
/// draw of a long docket, and reading one (or writing a stamp) is slow.
private let seen = OSAllocatedUnfairLock(initialState: (dates: [String: Date](), stamps: [String: String]()))

func date(_ iso: String?) -> Date? {
    guard let iso, !iso.isEmpty else { return nil }
    if let d = seen.withLock({ $0.dates[iso] }) { return d }
    guard let d = isoFrac.date(from: iso) ?? isoPlain.date(from: iso) else { return nil }
    seen.withLock {
        if $0.dates.count > 20000 { $0.dates.removeAll() }
        $0.dates[iso] = d
    }
    return d
}

/// How long ago, in the list's few characters: now, 5m, 3h, 2d, Mar 4.
func ago(_ iso: String?, now: Date = Date()) -> String {
    guard let d = date(iso) else { return "" }
    let s = max(0, now.timeIntervalSince(d))
    if s < 60 { return "now" }
    if s < 3600 { return "\(Int(s / 60))m" }
    if s < 86400 { return "\(Int(s / 3600))h" }
    if s < 86400 * 7 { return "\(Int(s / 86400))d" }
    return d.formatted(.dateTime.month(.abbreviated).day())
}

/// The same, in words: just now, 5m ago, Mar 4.
func agoLong(_ iso: String?) -> String {
    let a = ago(iso)
    if a.isEmpty { return "" }
    if a == "now" { return "just now" }
    return a.last.map { "mhd".contains($0) } == true && a.first?.isNumber == true ? "\(a) ago" : a
}

/// A timestamp: Mar 4, 14:05.
func stamp(_ iso: String?) -> String {
    guard let d = date(iso) else { return iso ?? "" }
    // In the time zone it's written in: a new zone writes it anew.
    let key = TimeZone.current.identifier + " " + (iso ?? "")
    if let s = seen.withLock({ $0.stamps[key] }) { return s }
    let s = d.formatted(.dateTime.month(.abbreviated).day().hour(.twoDigits(amPM: .omitted)).minute())
    seen.withLock {
        if $0.stamps.count > 20000 { $0.stamps.removeAll() }
        $0.stamps[key] = s
    }
    return s
}

func shortPath(_ p: String?) -> String {
    guard let p else { return "" }
    let home = NSHomeDirectory()
    return p.hasPrefix(home) ? "~" + p.dropFirst(home.count) : p
}

func plural(_ n: Int, _ word: String, _ many: String? = nil) -> String {
    "\(n) \(n == 1 ? word : many ?? word + "s")"
}

/// The first line worth showing of an agent's turn: no Markdown marks.
func firstLine(_ s: String?) -> String? {
    s?.split(separator: "\n").lazy.map {
        $0.replacingOccurrences(of: "**", with: "").trimmingCharacters(in: CharacterSet(charactersIn: "#>*- \t"))
    }.first { !$0.isEmpty }
}

/// A historical `pen` entry, said plainly (docs/record.md): what was done
/// with the pen, after who did it. `hub` when the fleet log brought it home,
/// not a person. Display only; anything not a string reads as missing.
func penSaid(_ data: JSON) -> (hub: Bool, text: String) {
    // Strings only: `str` would read a number as one.
    func s(_ j: JSON) -> String? { if case let .string(v) = j { return v } else { return nil } }
    let req = data["request"]
    let to = s(data["to"]).flatMap { $0.isEmpty ? nil : $0 } ?? "another Mac"
    if s(req["how"]) == "reclaim" {
        let revoked = s(req["revoked"]).flatMap { $0.isEmpty ? nil : $0 } ?? "another Mac"
        return (true, "brought the pen home to \(to): the fleet log revoked \(revoked)")
    }
    let w = data["work"]
    let work = w.object != nil ? ", with its work on \(s(w["branch"]).flatMap { $0.isEmpty ? nil : $0 } ?? "its branch")\(w["snapshot"].bool ? " and changes not committed" : "")" : ""
    return (false, "\(s(req["how"]) == "ask" ? "asked for the pen on \(to)" : "handed the pen to \(to)")\(work)")
}
