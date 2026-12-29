import Foundation
import Testing
@testable import Wheelhouse

// The app's logic that doesn't need a window: Markdown's task boxes and
// wrapping, the intent's diff, the Inbox's order, and reading the hub's JSON.

/// Every box the renderer shows, as (line, checked), in order.
private func boxes(_ text: String) -> [(Int, Bool)] {
    var out: [(Int, Bool)] = []
    func walk(_ bs: [MDBlock]) {
        for b in bs {
            switch b {
            case let .list(_, _, items):
                for i in items {
                    if let c = i.checked, let l = i.line { out.append((l, c)) }
                    walk(i.blocks)
                }
            case let .quote(inner), let .alert(_, inner): walk(inner)
            default: break
            }
        }
    }
    walk(MD.blocks(text, size: 13))
    return out
}

@Test func ticksTheBoxYouSee() {
    let text = """
    ## Acceptance
    - [ ] first
    - [x] second
    ```
    - [ ] not a box: it's code
    ```
    - [ ]
    <!-- - [ ] a comment -->
    - \\[ ] escaped, not a box
    1. [ ] third

    > - [ ] quoted
    >   - [ ] nested
    """
    let shown = boxes(text)
    // Only the boxes that render, each by its line.
    #expect(shown.map(\.0) == [2, 3, 10, 12, 13])
    // Ticking each changes that line, and only it.
    for (line, checked) in shown {
        let next = MD.toggleTask(text, line: line, checked: !checked)
        let before = text.components(separatedBy: "\n"), after = next?.components(separatedBy: "\n") ?? []
        #expect(after.count == before.count)
        #expect(zip(before, after).enumerated().filter { $0.element.0 != $0.element.1 }.map { $0.offset + 1 } == [line])
    }
    #expect(MD.toggleTask(text, line: 2, checked: true)?.contains("- [x] first") == true)
    #expect(MD.toggleTask(text, line: 13, checked: true)?.contains(">   - [x] nested") == true)
    // An escaped bracket is text, not a box: nothing to tick.
    #expect(MD.toggleTask(text, line: 9, checked: true) == nil)
}

@Test func tellsHardWrappedProse() {
    let wrapped = """
    Deliveries that fail with a 5xx or time out are retried three times, waiting
    one second, then two, then four, each with up to a quarter second of jitter
    so that one outage doesn't make every retry land at the very same moment.
    """
    #expect(MD.hardWrapped(wrapped))
    #expect(!MD.hardWrapped("Line one.\nLine two.\nLine three."))
    #expect(!MD.hardWrapped("One line only"))
}

@Test func readsAlerts() {
    let blocks = MD.blocks("> [!WARNING]\n> Don't run this on main.", size: 13)
    guard case let .alert(kind, inner)? = blocks.first else {
        Issue.record("not an alert: \(blocks)")
        return
    }
    #expect(kind == "WARNING")
    #expect(inner.count == 1)
}

@Test func diffsLines() {
    let d = lineDiff("a\nb\nc", "a\nc\nd")
    #expect(d.map(\.op) == [.same, .del, .same, .add])
    #expect(d.map(\.text) == ["a", "b", "c", "d"])
}

@Test func readsJSONLeniently() throws {
    let j = try JSON.parse(Data(#"{"id":"D-1","turns":"3","live":null,"ok":true,"n":2.0}"#.utf8))
    #expect(j["id"].str == "D-1")
    #expect(j["turns"].int == 3)
    #expect(j["live"].isNull)
    #expect(j["missing"]["deeper"].str == nil)
    #expect(j["ok"].bool)
    #expect(j["n"].str == "2")
    let d = Docket(j: j)
    #expect(d.live == nil)
    #expect(d.status == .todo)
}

@Test func ordersTheInbox() throws {
    let state = HubState(try JSON.parse(Data("""
    {"dockets": [
      {"id": "D-1", "title": "done turn", "status": "in_progress", "live": {"state": "done", "since": "2026-11-17T10:00:00Z"}},
      {"id": "D-2", "title": "blocked", "status": "in_progress", "live": {"state": "blocked", "msg": "Bash: ls", "since": "2026-11-17T09:00:00Z"}},
      {"id": "D-3", "title": "failed but closed", "status": "done", "live": {"state": "error"}},
      {"id": "D-4", "title": "failed", "status": "todo", "live": {"state": "error", "since": "2026-11-17T08:00:00Z"}}
    ], "messages": [{"id": 7, "docket": "D-1", "from": "t/a", "body": "Ship it?", "options": ["Ship"], "created_at": "2026-11-17T11:00:00Z"}]}
    """.utf8)))
    let items = Store.inbox(state)
    // Waiting on you first, then messages, then failures, then finished turns;
    // a failure on a docket you closed isn't your move.
    #expect(items.map(\.id) == ["D-2", "m7", "D-4", "D-1"])
    #expect(items.first?.line == "Bash: ls")
}

@Test func agesInFewCharacters() {
    let now = Date(timeIntervalSince1970: 1_800_000_000)
    let iso = { (s: Double) in ISO8601DateFormatter().string(from: now.addingTimeInterval(-s)) }
    #expect(ago(iso(20), now: now) == "now")
    #expect(ago(iso(5 * 60), now: now) == "5m")
    #expect(ago(iso(3 * 3600), now: now) == "3h")
    #expect(ago(iso(2 * 86400), now: now) == "2d")
}

/// Unbundled (tests, `swift run`, `--snapshot`) it's the daily Wheelhouse:
/// only Wheelhouse Dev's Info.plist (`build.sh --dev`) makes it Dev.
@Test func isTheDailyFlavorUnbundled() {
    #expect(!Flavor.isDev)
    #expect(Flavor.name == "Wheelhouse")
    #expect(Flavor.scheme == "wheelhouse")
    #expect(Flavor.defaultHub == "http://127.0.0.1:7500")
    #expect(Flavor.command == nil)
    #expect(Flavor.chord == "⌥⌘K")
    #expect(HubClient.defaultAddress == "http://127.0.0.1:7500")
}

@Test func namesEachPanesRuntime() throws {
    let rex = Docket(j: try JSON.parse(Data(#"{"id":"D-3","agent":{"block":"block:01a2"},"live":{"block":"block:01a2","runtime":"rex"}}"#.utf8)))
    #expect(rex.runtime == "Rex")
    #expect(Docket.openTitle(for: rex) == "Open in Rex")
    // Historical or arbitrary runtime strings never crash and resolve to Rex.
    let legacy = Docket(j: try JSON.parse(Data(#"{"id":"D-2","agent":{"block":"legacy:t2","rex_session":"wheelhouse","pane":"D-2"},"live":{"block":"legacy:t2","runtime":"legacy"}}"#.utf8)))
    #expect(legacy.runtime == "Rex")
    #expect(Docket.openTitle(for: legacy) == "Open in Rex")
    // Fallback with no pane is Rex.
    #expect(Docket(j: .null).runtime == "Rex")
    #expect(Docket.openTitle(for: nil) == "Open in Rex")
    #expect(Docket.openTitle(for: nil, block: "block:01a2") == "Open in Rex")
}

@Test func followsRexAndFlagsLostAgents() throws {
    let s = { (json: String) throws in HubState(try JSON.parse(Data(json.utf8))) }
    let connected = try s(#"{"rex":{"connected":true},"runtimes":[{"name":"rex","title":"Rex","connected":true,"installed":true,"spawn":true}]}"#)
    #expect(connected.connection.ok && connected.connection.text == "Following Rex")
    #expect(connected.spawnRuntime == "Rex")
    #expect(orderRuntimes(connected.runtimes).map(\.name) == ["rex"])
    // Rex lost with 3 agents: single-line footer with full detail for tooltip.
    let rexLost = try s(#"{"runtimes":[{"name":"rex","title":"Rex","connected":false,"installed":true,"agents":3,"error":"Rex isn't running","spawn":true}]}"#)
    #expect(!rexLost.connection.ok && rexLost.connection.text == "Rex lost · 3 agents")
    #expect(rexLost.lostRuntimes.first?.detail == "Rex isn't running · 3 agents")
    // Rex down with 0 agents: still flagged.
    let down = try s(#"{"runtimes":[{"name":"rex","title":"Rex","connected":false,"installed":true,"agents":0,"error":"no server","spawn":true}]}"#)
    #expect(!down.connection.ok && down.connection.text == "Rex: no server")
    #expect(down.spawnRuntime == "Rex")
    // Rex not installed.
    let missing = try s(#"{"runtimes":[{"name":"rex","title":"Rex","connected":false,"installed":false,"agents":0,"spawn":true}]}"#)
    #expect(!missing.connection.ok && missing.connection.text == "Rex isn't installed")
    // An older hub says only Rex's.
    let old = try s(#"{"rex":{"connected":true}}"#)
    #expect(old.connection.text == "Following Rex")
}

@Test func stalePaneDisablesEveryActionAndShowsReason() throws {
    let state = HubState(try JSON.parse(Data("""
    {"runtimes": [
      {"name": "rex", "title": "Rex", "connected": false, "installed": true, "agents": 2, "error": "Rex isn't running", "spawn": true}
    ]}
    """.utf8)))
    let liveBlocked = Live(j: try JSON.parse(Data(#"{"block":"block:2","runtime":"rex","app":"claude-code","state":"blocked","answerable":true,"pickable":true,"steer":true,"stale":false}"#.utf8)))
    let staleBlocked = Live(j: try JSON.parse(Data(#"{"block":"block:2","runtime":"rex","app":"claude-code","state":"blocked","answerable":true,"pickable":true,"steer":true,"stale":true}"#.utf8)))
    let staleWorking = Live(j: try JSON.parse(Data(#"{"block":"block:1","runtime":"rex","app":"codex","state":"working","steer":true,"stale":true}"#.utf8)))

    #expect(liveBlocked.staleBadge == nil)
    #expect(staleBlocked.staleBadge == "Rex lost")
    #expect(state.staleReason(for: liveBlocked) == nil)
    #expect(state.staleReason(for: staleBlocked) == "Rex isn't running: actions come back when it does")
    #expect(state.staleAnswerReason(for: liveBlocked) == nil)
    #expect(state.staleAnswerReason(for: staleBlocked) == "Rex isn't running: you can answer once it's back.")

    let on = state.paneActions(for: liveBlocked)
    #expect(on.canApprove && on.canDeny && on.canPick && on.canSend && on.canOpen)

    let off = state.paneActions(for: staleBlocked)
    #expect(off.stale)
    #expect(off.badge == "Rex lost")
    #expect(off.reason == "Rex isn't running: actions come back when it does")
    #expect(!off.canApprove && !off.canDeny && !off.canPick && !off.canSend && !off.canOpen)

    let offWork = state.paneActions(for: staleWorking)
    #expect(!offWork.canSend && !offWork.canSteer && !offWork.canOpen)

    // Composer @agent warning blocks sending to a stale pane, while notes stay allowed.
    let warn = Compose.warning("@a11y run tests", agents: [(pane: "a11y", role: nil, app: "claude-code")], stale: [off.reason])
    #expect(warn?.blocked == true)
    #expect(warn?.text == "Rex isn't running: actions come back when it does")
    #expect(Compose.warning("Local note", agents: [(pane: "a11y", role: nil, app: "claude-code")], stale: [off.reason]) == nil)
}

// ---- several agents on a docket ----

private func docket(_ json: String) throws -> Docket { Docket(j: try JSON.parse(Data(json.utf8))) }

@Test func readsEachAgentOnADocket() throws {
    let d = try docket("""
    {"id": "D-5", "status": "in_progress", "protocol": "agent", "lead": "b2",
     "agent": {"app": "claude-code", "block": "b1", "pane": "D-5"},
     "live": {"block": "b2", "state": "blocked", "answerable": true, "msg": "Bash: rm", "record": "r2"},
     "agents": [
       {"app": "claude-code", "host": "mac", "block": "b1", "rex_session": "wheelhouse", "pane": "D-5", "joined_at": "2026-11-20T10:00:00Z", "active_at": "2026-11-20T11:00:00Z", "on": true, "runtime": "rex", "live": {"block": "b1", "state": "working"}, "addr": "wheelhouse/D-5"},
       {"app": "codex", "host": "mac", "block": "block:t2", "rex_session": "wheelhouse", "pane": "D-5-2", "role": "checker", "round": 2, "joined_at": "2026-11-20T10:30:00Z", "on": true, "runtime": "rex", "live": null, "addr": null},
       {"app": "codex", "block": "b2", "pane": "D-5-3", "on": true, "runtime": "rex", "live": {"block": "b2", "state": "blocked", "answerable": true, "msg": "Bash: rm", "record": "r2"}},
       {"app": "agy", "block": "b0", "pane": "D-5-0", "on": false, "left_at": "2026-11-20T09:00:00Z", "left": "pane closed", "runtime": "rex", "live": null}
     ]}
    """)
    #expect(d.hasAgents)
    #expect(d.agents.count == 4)
    // The lead first, then the others in the hub's order.
    #expect(d.crew.map(\.block) == ["b2", "b1", "block:t2", "b0"])
    #expect(d.onAgents.map(\.block) == ["b2", "b1", "block:t2"])
    #expect(d.leftAgents.map(\.block) == ["b0"])
    #expect(d.leftAgents.first?.left == "pane closed")
    #expect(d.several)
    // Named by role, else pane, else app.
    let checker = try #require(d.member(block: "block:t2"))
    #expect(checker.label == "checker")
    #expect(checker.round == 2)
    #expect(checker.runtime == "Rex")
    #expect(checker.addr == nil)
    #expect(d.member(block: "b1")?.label == "D-5")
    #expect(d.member(block: "b1")?.addr == "wheelhouse/D-5")
    // Each live agent, the lead first; and who's asking.
    #expect(d.lives.map { $0.agent?.block } == ["b2", "b1"])
    #expect(d.asking.map { $0.agent?.block } == ["b2"])
    // Pane actions name the agent's own block.
    #expect(d.blockFor(checker) == "block:t2")
    // A hub that lists agents adds one beside those on it.
    #expect(d.canStartAgent)
}

@Test func tellsWhichAgentWroteAnEntry() throws {
    let d = try docket("""
    {"id": "D-5", "agent": {"app": "claude-code", "block": "b1"},
     "agents": [{"app": "claude-code", "block": "b1", "pane": "D-5", "on": true}, {"app": "codex", "block": "b2", "pane": "D-5-2", "role": "checker", "on": true}]}
    """)
    let entry = { (json: String) throws in Entry(j: try JSON.parse(Data(json.utf8))) }
    // An agent's own entry says its block; the hub's says it in data.
    let turn = try entry(#"{"seq": 3, "kind": "turn", "actor": {"type": "hub", "id": "wheelhouse"}, "data": {"block": "b2"}}"#)
    #expect(d.member(for: turn)?.label == "checker")
    #expect(d.blockOf(turn) == "b2")
    #expect(d.agentName(d.member(for: turn)) == "checker")
    let note = try entry(#"{"seq": 4, "kind": "note", "actor": {"type": "agent", "id": "codex@b2", "block": "b2"}}"#)
    #expect(d.member(for: note)?.block == "b2")
    // An older entry has neither: on a docket that's had several agents,
    // it's no one's in particular, never the one that leads now.
    let old = try entry(#"{"seq": 1, "kind": "turn", "actor": {"type": "hub", "id": "wheelhouse"}, "data": {}}"#)
    #expect(d.member(for: old) == nil)
    #expect(d.blockOf(old) == nil)
    // Your note is no agent's.
    let mine = try entry(#"{"seq": 2, "kind": "note", "actor": {"type": "person", "id": "jordan"}, "data": {}}"#)
    #expect(d.blockOf(mine) == nil)
}

@Test func readsAnOlderHubsDocketWithNoAgents() throws {
    let d = try docket("""
    {"id": "D-2", "status": "in_progress", "protocol": "agent", "session": "s-1",
     "agent": {"app": "codex", "block": "block:t2h", "rex_session": "wheelhouse", "pane": "D-2", "cwd": "/w"},
     "live": {"block": "block:t2h", "state": "blocked", "answerable": true, "msg": "Bash: ls"}}
    """)
    #expect(!d.hasAgents)
    #expect(d.agents.isEmpty)
    #expect(d.lead == nil)
    // Its one agent stands in for the list, with the docket's live.
    #expect(d.crew.count == 1)
    #expect(d.crew.first?.app == "codex")
    #expect(d.crew.first?.on == true)
    #expect(d.crew.first?.session == "s-1")
    #expect(d.crew.first?.live?.state == .blocked)
    #expect(d.crew.first?.runtime == "Rex")
    #expect(!d.several)
    // One live, about no agent in particular, and no block to send.
    #expect(d.lives.count == 1)
    #expect(d.lives.first?.agent == nil)
    #expect(d.blockFor(d.crew.first) == nil)
    // An older hub refuses a second agent: no start while one is live.
    #expect(!d.canStartAgent)
    #expect(d.talks)
    // One that ended is in Earlier.
    let ended = try docket(#"{"id": "D-3", "status": "todo", "agent": {"app": "claude-code", "block": "b"}, "released": "pane closed"}"#)
    #expect(ended.onAgents.isEmpty)
    #expect(ended.leftAgents.first?.left == "pane closed")
    #expect(ended.canStartAgent)
    // And a docket with no agent at all has none.
    #expect(try docket(#"{"id": "D-4"}"#).crew.isEmpty)
}

@Test func asksOncePerAgentThatNeedsYou() throws {
    let state = HubState(try JSON.parse(Data("""
    {"dockets": [
      {"id": "D-7", "title": "two ask", "status": "in_progress", "lead": "b1",
       "live": {"block": "b1", "state": "blocked", "msg": "Bash: ls", "since": "2026-11-17T10:00:00Z"},
       "agents": [
         {"app": "claude-code", "block": "b1", "pane": "D-7", "on": true, "live": {"block": "b1", "state": "blocked", "msg": "Bash: ls", "since": "2026-11-17T10:00:00Z"}},
         {"app": "codex", "block": "b2", "pane": "D-7-2", "role": "checker", "on": true, "live": {"block": "b2", "state": "blocked", "msg": "Edit: a.rs", "since": "2026-11-17T09:00:00Z"}},
         {"app": "codex", "block": "b3", "pane": "D-7-3", "on": true, "live": {"block": "b3", "state": "working"}}
       ]}
    ], "asks": [{"docket": "D-7", "block": "b2", "what": "blocked"}], "agents": [{"block": "b2", "docket": "D-7", "role": "checker", "state": "blocked"}]}
    """.utf8)))
    let items = Store.inbox(state)
    // One for each asking agent; the lead's is the docket's own.
    #expect(items.map(\.id) == ["D-7", "D-7@b2"])
    #expect(items.map(\.block) == ["b1", "b2"])
    #expect(items.map(\.who) == ["D-7", "checker"])
    #expect(items[1].line == "Edit: a.rs")
    #expect(state.asks.first?.block == "b2")
    #expect(state.agents.first?.role == "checker")
}

@Test func namesTheBlockInAPaneAction() {
    #expect(Store.blockQuery(nil) == "")
    #expect(Store.blockQuery("") == "")
    #expect(Store.blockQuery("b1") == "?block=b1")
    #expect(Store.blockQuery("block:t2 x") == "?block=block%3At2%20x")
}

@Test func namesEachAgentItStartsAndFindsItAgainByName() {
    #expect(startApps.map(appName) == ["Claude Code", "Codex", "Antigravity", "Pi"])
    for a in startApps { #expect(appOfName(appName(a)) == a) }
    #expect(appOfName(nil) == "claude-code")
    #expect(startApp(for: "pi") == "pi")
    #expect(startApp(for: "antigravity") == "agy")
    #expect(startApp(for: "rex") == "claude-code")
    #expect(reviewAgents.map(appName) == ["Claude Code", "Codex", "Antigravity", "Pi"])
}

// ---- the composer (Compose.swift, as web/src/compose.ts) ----

@Test func composerReadsWhatYouType() {
    #expect(Compose.kind("Looks right.") == .note)
    #expect(Compose.kind("@builder run it") == .instruct)
    #expect(Compose.kind("  /ask Which? | a | b") == .ask)
    #expect(Compose.kind("/DECIDE Retries: 5xx") == .decide)
    #expect(Compose.kind("/task write tests") == .task)
    #expect(Compose.kind("/note @all isn't one") == .note)
    // A path, a lone @, and an @ that isn't a name are notes.
    #expect(Compose.kind("/tmp/x is full") == .note)
    #expect(Compose.kind("@ noon") == .note)
    #expect(Compose.kind("@sam's idea") == .note)
    #expect(Compose.kind("/decied 5xx") == .note, "the hub says it's a slip")
    #expect(Compose.button(.task) == "Add an Agent…")
    #expect(Compose.hint(.decide, "D-12").contains("agents on D-12 are told"))
}

@Test func composerCompletesCommandsAndAgents() {
    #expect(Compose.suggestions("/", agents: [], docket: "D-12").map(\.label) == ["/ask", "/decide", "/task", "/note"])
    #expect(Compose.suggestions("/de", agents: [], docket: "D-12").map(\.insert) == ["/decide "])
    #expect(Compose.suggestions("/decide Retries", agents: [], docket: "D-12").isEmpty)
    let agents: [(pane: String, role: String?, app: String)] = [("builder", "Build builder", "claude-code"), ("", "tests", "codex")]
    #expect(Compose.suggestions("@", agents: agents, docket: "D-12").map(\.label) == ["@builder", "@tests", "@all"])
    #expect(Compose.suggestions("@", agents: agents, docket: "D-12")[1].sub == "Codex · tests")
    #expect(Compose.suggestions("@b", agents: agents, docket: "D-12").map(\.insert) == ["@builder "])
    #expect(Compose.suggestions("@", agents: [("D-12", nil, "claude-code")], docket: "D-12").map(\.label) == ["@d-12"])
    #expect(Compose.atName(pane: "", role: nil, app: "claude-code") == "claude")
}

@Test func composerSaysWhatTheHubDid() {
    #expect(Compose.toast(JSON(any: ["did": "note", "seq": 3])) == nil)
    #expect(Compose.toast(JSON(any: ["did": "task", "prompt": "x"])) == nil)
    let q = Compose.toast(JSON(any: ["did": "instructed", "sent": [["to": "builder (Claude Code)", "ok": true, "queued": true]]]))
    #expect(q?.text == "Queued for builder (Claude Code)" && q?.error == false)
    let some = Compose.toast(JSON(any: ["did": "instructed", "sent": [["to": "a", "ok": true], ["to": "b", "ok": false, "error": "the pane closed"]]]))
    #expect(some?.text == "Sent to a; not b (the pane closed)" && some?.error == true)
    #expect(Compose.toast(JSON(any: ["did": "asked", "message": 7, "options": ["Postgres", "SQLite"]]))?.text == "Asked the agents (#7): Postgres / SQLite")
    #expect(Compose.toast(JSON(any: ["did": "answered", "key": "#3", "message": 9, "choice": "Postgres"]))?.text == "Answered #3: Postgres")
    #expect(Compose.toast(JSON(any: ["did": "decided", "key": "=ab", "seq": 4, "told": ["wheelhouse/D-12"]]))?.text == "Decided, and told wheelhouse/D-12")
}

@Test func composerSaysWhatTheHubWouldRefuse() {
    let agents: [(pane: String, role: String?, app: String)] = [("my builder", "Build builder", "claude-code"), ("", "tests", "codex")]
    #expect(Compose.suggestions("@", agents: agents, docket: "D-12").map(\.label) == ["@my-builder", "@tests", "@all"])
    #expect(Compose.warning("/decied 5xx", agents: agents)?.blocked == true)
    #expect(Compose.warning("/decide 5xx", agents: agents) == nil)
    #expect(Compose.warning("/tmp/x is full", agents: agents) == nil)
    #expect(Compose.warning("@my-builder go", agents: agents) == nil)
    #expect(Compose.warning("@builder go", agents: agents) == nil)
    #expect(Compose.warning("@codex go", agents: agents) == nil)
    #expect(Compose.warning("@all go", agents: agents) == nil)
    #expect(Compose.warning("@sam can you look", agents: agents)?.text == "No agent here is @sam: /note keeps it as a note")
    #expect(Compose.warning("@sam can you look", agents: [])?.blocked == true)
    #expect(Compose.warning("@builder", agents: agents) == nil)
}

@Test func namesWhereADiffCommentIs() {
    #expect(commentPlace(JSON(any: ["path": "src/a.rs", "line": 12, "side": "additions"])) == "src/a.rs:12")
    #expect(commentPlace(JSON(any: ["path": "src/a.rs", "line": 12, "end_line": 14, "side": "deletions"])) == "src/a.rs:12–14 (old)")
    #expect(commentPlace(JSON(any: ["path": "a", "line": 3, "end_line": 3, "side": "additions"])) == "a:3")
    #expect(fenceFor("let x = 1") == "```")
    #expect(fenceFor("a ```` b") == "`````")
}

// ---- live settings (SettingsModel.swift, Store.swift) ----

@Test func settingsEventReachesSettingsOnly() {
    #expect(Store.reach(JSON(any: ["type": "settings", "changed": ["build.max_tasks"]])) == .settings)
}

@Test func liveSettingsUpdatesUneditedFieldAndFlagsEditedField() {
    let keys = ["build.repos.acme/api.notes"]
    let changed: Set<String> = ["build.repos.acme/api.notes"]

    // Not editing (draft == nil): no conflict, so the field updates in place.
    #expect(SettingsLive.fieldConflictOnLiveUpdate(keys: keys, changed: changed, draft: nil, serverValue: "Run cargo test.") == nil)

    // Editing a different value: keep the draft and show the conflict notice.
    let conflict = SettingsLive.fieldConflictOnLiveUpdate(keys: keys, changed: changed, draft: "My draft", serverValue: "Run cargo test.")
    #expect(conflict == SettingsLive.FieldConflict(
        key: "build.repos.acme/api.notes",
        now: .string("Run cargo test."),
        label: "Changed elsewhere to \"Run cargo test.\"",
        fullValue: "\"Run cargo test.\"",
    ))

    // Draft already matches the new server value: no conflict.
    #expect(SettingsLive.fieldConflictOnLiveUpdate(keys: keys, changed: changed, draft: "Run cargo test.", serverValue: "Run cargo test.") == nil)
}

@Test func settingsConflictFrom409AndExpectExtraction() {
    let err = HubError(
        message: "conflict",
        status: 409,
        body: JSON(any: ["error": "conflict", "conflicts": [["key": "build.max_tasks", "expected": 2, "now": 5]]]),
    )
    #expect(SettingsLive.conflictFrom409(err) == SettingsLive.FieldConflict(key: "build.max_tasks", now: .number(5), label: "Changed elsewhere to 5", fullValue: "5"))
    #expect(SettingsLive.conflictFrom409(HubError(message: "bad", status: 400)) == nil)

    let schema = JSON(any: [
        "version": 3,
        "settings": [
            ["key": "build.max_tasks", "value": 2],
            ["key": "build.gates", "value": ["plan": "ask", "merge": "auto"]],
        ],
    ])
    let exp1 = SettingsLive.extractExpect(schema: schema, patch: ["build": ["max_tasks": 4]])
    #expect((exp1["build.max_tasks"] as? Double) == 2 || (exp1["build.max_tasks"] as? Int) == 2)
    let exp2 = SettingsLive.extractExpect(schema: schema, patch: ["build": ["gates": ["plan": "auto"]]])
    #expect(exp2["build.gates.plan"] as? String == "ask")
}

@Test func settingsDocChangedOnDiskAnd409Conflict() {
    let changed: Set<String> = ["doc:guide/plan-format.md", "prices"]
    #expect(SettingsLive.docChanged(docId: "guide/plan-format.md", in: changed))
    #expect(!SettingsLive.docChanged(docId: "guide/other.md", in: changed))

    let err = HubError(
        message: "conflict",
        status: 409,
        body: JSON(any: ["error": "conflict", "id": "guide/plan-format.md", "hash": "h123", "text": "# On disk\n"]),
    )
    #expect(SettingsLive.docConflictFrom409(err) == .conflict(hash: "h123", text: "# On disk\n"))
    #expect(SettingsLive.docConflictFrom409(HubError(message: "bad", status: 422)) == nil)
}

@Test func settingsBrokenBannerNamesFileOnceAndDisablesAffectedControls() {
    let jsonBroken = SettingsLive.brokenInfo(from: JSON(any: [
        "file": "settings.json",
        "line": 4,
        "column": 18,
        "error": "settings.json doesn't parse: expected value at line 4 column 18",
    ]))
    #expect(jsonBroken == SettingsLive.BrokenInfo(
        file: "settings.json",
        heading: "settings.json has an error at line 4, column 18",
        detail: "expected value",
        canHistory: true,
    ))

    let noExtra = SettingsLive.brokenInfo(from: JSON(any: [
        "file": "settings.json",
        "line": 4,
        "column": 18,
        "error": "settings.json has an error at line 4, column 18",
    ]))
    #expect(noExtra?.heading == "settings.json has an error at line 4, column 18")
    #expect(noExtra?.detail == nil)

    let luaBroken = SettingsLive.brokenInfo(from: JSON(any: [
        "file": "review.lua",
        "line": 0,
        "column": 0,
        "error": "syntax error near 'end'",
    ]))
    #expect(luaBroken == SettingsLive.BrokenInfo(
        file: "review.lua",
        heading: "review.lua has an error",
        detail: "syntax error near 'end'",
        canHistory: false,
    ))

    let buildBroken = SettingsLive.brokenInfo(from: JSON(any: [
        "file": "build.lua",
        "line": 9,
        "column": 0,
        "error": "unexpected symbol",
    ]))
    #expect(buildBroken == SettingsLive.BrokenInfo(
        file: "build.lua",
        heading: "build.lua has an error at line 9",
        detail: "unexpected symbol",
        canHistory: false,
    ))

    #expect(SettingsLive.brokenInfo(from: .null) == nil)

    // While settings.json is broken, settings controls are disabled; DB toggles stay enabled.
    #expect(SettingsLive.brokenControlReason(broken: jsonBroken, key: "build.gates.plan") == "Fix settings.json first")
    #expect(SettingsLive.brokenControlReason(broken: jsonBroken, key: "prices") == "Fix settings.json first")
    #expect(SettingsLive.brokenControlReason(broken: jsonBroken, key: "review.post") == "Fix settings.json first")
    #expect(SettingsLive.brokenControlReason(broken: jsonBroken, key: "review.paused") == nil)
    #expect(SettingsLive.brokenControlReason(broken: jsonBroken, key: "build.paused") == nil)
    #expect(SettingsLive.brokenControlReason(broken: jsonBroken, key: "review.enabled", source: "db") == nil)

    // While review.lua is broken, review controls are disabled; build, top-level settings, and DB toggles stay enabled.
    #expect(SettingsLive.brokenControlReason(broken: luaBroken, key: "review.post") == "Fix review.lua first")
    #expect(SettingsLive.brokenControlReason(broken: luaBroken, key: "review.checker") == "Fix review.lua first")
    #expect(SettingsLive.brokenControlReason(broken: luaBroken, key: "build.gates.plan") == nil)
    #expect(SettingsLive.brokenControlReason(broken: luaBroken, key: "prices") == nil)
    #expect(SettingsLive.brokenControlReason(broken: luaBroken, key: "review.paused") == nil)

    // While build.lua is broken, build controls are disabled; review, top-level settings, and DB toggles stay enabled.
    #expect(SettingsLive.brokenControlReason(broken: buildBroken, key: "build.gates.plan") == "Fix build.lua first")
    #expect(SettingsLive.brokenControlReason(broken: buildBroken, key: "build.repos.acme/api.base") == "Fix build.lua first")
    #expect(SettingsLive.brokenControlReason(broken: buildBroken, key: "review.post") == nil)
    #expect(SettingsLive.brokenControlReason(broken: buildBroken, key: "build.paused") == nil)
    #expect(SettingsLive.brokenControlReason(broken: nil, key: "build.gates.plan") == nil)
}

@Test func settingsLockedBeforeSchemaLoadsAndPinnedDraftExpectSurvivesRemoteChange() {
    #expect(SettingsLive.controlLockReason(schema: nil, broken: [], key: "build.max_tasks") == "Loading settings…")
    #expect(SettingsLive.controlLockReason(schema: nil, broken: [], key: "review.paused") == nil)

    let key = "build.repos.acme/api.notes"
    let initialSchema = JSON(any: [
        "version": 1,
        "settings": [
            ["key": key, "value": "Run cargo test."],
        ],
    ])
    #expect(SettingsLive.controlLockReason(schema: initialSchema, broken: [], key: key) == nil)

    let captured = SettingsLive.captureExpect(schema: initialSchema, keys: [key], fallback: "Run cargo test.")
    #expect(captured[key] as? String == "Run cargo test.")

    // Remote change updates schema mid-edit.
    let refreshedSchema = JSON(any: [
        "version": 2,
        "settings": [
            ["key": key, "value": "Run just check."],
        ],
    ])
    let expectSent = SettingsLive.extractExpect(
        schema: refreshedSchema,
        patch: ["build": ["repos": ["acme/api": ["notes": "My draft"]]]],
        override: captured,
    )
    #expect(expectSent[key] as? String == "Run cargo test.")

    let conflict = SettingsLive.fieldConflictOnLiveUpdate(keys: [key], changed: [key], draft: "My draft", serverValue: "Run just check.")
    #expect(conflict != nil)
    #expect(!SettingsLive.canSaveDraft(conflict: conflict))
    #expect(SettingsLive.canSaveDraft(conflict: conflict, hasExplicitKeepOverride: true))
}

@Test func savingNotesWithWhitespaceDoesNotTriggerFalseConflict() {
    let keys = ["build.repos.acme/api.notes"]
    // User typed "  hello  ", saved -> hub returns trimmed "hello".
    let ownSave = SettingsLive.reconcileTextDraft(keys: keys, draft: "  hello  ", oldServer: "old", newServer: "hello")
    #expect(ownSave.updateDraftTo == nil)
    #expect(ownSave.conflict == nil)

    // Unedited field updates in place when remote changes.
    let unedited = SettingsLive.reconcileTextDraft(keys: keys, draft: "old", oldServer: "old", newServer: "remote")
    #expect(unedited.updateDraftTo == "remote")
    #expect(unedited.conflict == nil)

    // Genuine remote edit while user has a different draft raises conflict.
    let conflict = SettingsLive.reconcileTextDraft(keys: keys, draft: "mine", oldServer: "old", newServer: "remote")
    #expect(conflict.updateDraftTo == nil)
    #expect(conflict.conflict?.key == "build.repos.acme/api.notes")
    #expect(conflict.conflict?.now == .string("remote"))
}

@Test func macSettingsEventsMergeWithoutDropsAndReconnectChecksDocHash() {
    let events = [
        SettingsEvent(seq: 1, version: 1, changed: ["doc:guide/a.md"], broken: nil, isReconnect: false),
        SettingsEvent(seq: 2, version: 2, changed: ["build.max_tasks"], broken: nil, isReconnect: false),
        SettingsEvent(seq: 3, version: 0, changed: [], broken: nil, isReconnect: true),
    ]
    // Draining after seq 0 sees both changed keys AND the reconnect flag.
    let all = SettingsLive.drainEvents(events, afterSeq: 0)
    #expect(all.lastSeq == 3)
    #expect(all.changed == ["doc:guide/a.md", "build.max_tasks"])
    #expect(all.reconnected == true)

    // Draining after seq 1 still sees seq 2 and 3.
    let tail = SettingsLive.drainEvents(events, afterSeq: 1)
    #expect(tail.lastSeq == 3)
    #expect(tail.changed == ["build.max_tasks"])
    #expect(tail.reconnected == true)

    // Reconnect doc hash check.
    #expect(SettingsLive.reconnectedDocAction(loadedHash: "h1", remoteHash: "h1", dirty: true) == .none)
    #expect(SettingsLive.reconnectedDocAction(loadedHash: "h1", remoteHash: "h2", dirty: false) == .reload)
    #expect(SettingsLive.reconnectedDocAction(loadedHash: "h1", remoteHash: "h2", dirty: true) == .notice)
}

@Test func restoreHistorySendsEmptyBaseForDeletedGuide() {
    let body = SettingsLive.restoreBody(id: "guides/custom.md.20261206T000000Z", base: "")
    #expect(body["id"] as? String == "guides/custom.md.20261206T000000Z")
    #expect(body["base"] as? String == "")
}

@Test func keepMineNeverSendsFileConflictKeyInExpect() {
    let schema = JSON(any: [
        "version": 4,
        "settings": [
            ["key": "build.max_tasks", "value": 3],
        ],
    ])
    let fileErr = HubError(
        message: "conflict",
        status: 409,
        body: JSON(any: ["error": "conflict", "conflicts": [["key": "file:settings.json", "now": "raw"]]]),
    )
    let fileConflict = SettingsLive.conflictFrom409(fileErr)!
    #expect(!SettingsLive.isSchemaExpectKey(schema: schema, key: "file:settings.json"))
    #expect(SettingsLive.keepMineExpect(schema: schema, conflict: fileConflict) == nil)

    let exp = SettingsLive.extractExpect(schema: schema, patch: ["build": ["max_tasks": 5]], override: ["file:settings.json": "ignored"])
    #expect(exp["file:settings.json"] == nil)
    #expect((exp["build.max_tasks"] as? Int) == 3 || (exp["build.max_tasks"] as? Double) == 3)

    let keyErr = HubError(
        message: "conflict",
        status: 409,
        body: JSON(any: ["error": "conflict", "conflicts": [["key": "build.max_tasks", "now": 4]]]),
    )
    let keyConflict = SettingsLive.conflictFrom409(keyErr)!
    let keyOv = SettingsLive.keepMineExpect(schema: schema, conflict: keyConflict)
    #expect((keyOv?["build.max_tasks"] as? Int) == 4 || (keyOv?["build.max_tasks"] as? Double) == 4)
}

@Test func supportedSchemaKindsCoverAllTwentyTwoKinds() {
    let expected: Set<String> = [
        "bool", "int", "float", "choice", "text", "list",
        "agent", "agent_cfg", "path", "duration",
        "post_rule", "effort_rule", "gates", "checks", "prices",
        "doc", "secret", "lua_file", "saved_views",
        "accounts", "aging", "admission",
    ]
    #expect(SettingsLive.supportedSchemaKinds == expected)
    #expect(SettingsLive.supportedSchemaKinds.count == 22)

    for kind in expected {
        let entry = JSON(any: ["key": "test.\(kind)", "type": ["kind": kind]])
        #expect(SettingsLive.canRenderSchemaEntry(entry), "must render \(kind)")
    }
    let listOfPath = JSON(any: ["key": "review.path", "type": ["kind": "list", "item": ["kind": "path"]]])
    #expect(SettingsLive.canRenderSchemaEntry(listOfPath))

    let unknown = JSON(any: ["key": "test.weird", "type": ["kind": "mystery"]])
    #expect(!SettingsLive.canRenderSchemaEntry(unknown))

    let badList = JSON(any: ["key": "test.list", "type": ["kind": "list", "item": ["kind": "mystery"]]])
    #expect(!SettingsLive.canRenderSchemaEntry(badList))
}

@Test func effortRuleValueBuildsDefaultFixedAndBySizeAndRejectsBadTiers() throws {
    let def = SettingsLive.effortRuleValue(mode: "default", fixed: "high", tiers: [], fallback: "high")
    #expect(def.error == nil)
    #expect(def.value == nil)

    let fixed = SettingsLive.effortRuleValue(mode: "fixed", fixed: "xhigh", tiers: [], fallback: "high")
    #expect(fixed.error == nil)
    #expect(fixed.value as? String == "xhigh")

    let badFixed = SettingsLive.effortRuleValue(mode: "fixed", fixed: "extreme", tiers: [], fallback: "high")
    #expect(badFixed.value == nil)
    #expect(badFixed.error != nil)

    // Unsorted tiers are sorted ascending by max_lines and never contain `$fn`.
    let bySize = SettingsLive.effortRuleValue(
        mode: "by_size",
        fixed: "",
        tiers: [(maxLines: "800", level: "high"), (maxLines: "200", level: "medium")],
        fallback: "xhigh",
    )
    #expect(bySize.error == nil)
    let dict = try #require(bySize.value as? [String: Any])
    #expect(dict["$fn"] == nil)
    #expect(dict["default"] as? String == "xhigh")
    let tiers = try #require(dict["by_size"] as? [[String: Any]])
    #expect(tiers.count == 2)
    #expect(tiers[0]["max_lines"] as? Int == 200)
    #expect(tiers[0]["level"] as? String == "medium")
    #expect(tiers[1]["max_lines"] as? Int == 800)
    #expect(tiers[1]["level"] as? String == "high")

    // Invalid tiers rejected.
    #expect(SettingsLive.effortRuleValue(mode: "by_size", fixed: "", tiers: [], fallback: "high").error != nil)
    #expect(SettingsLive.effortRuleValue(mode: "by_size", fixed: "", tiers: [(maxLines: "0", level: "low")], fallback: "high").error != nil)
    #expect(SettingsLive.effortRuleValue(mode: "by_size", fixed: "", tiers: [(maxLines: "abc", level: "low")], fallback: "high").error != nil)
    #expect(SettingsLive.effortRuleValue(mode: "by_size", fixed: "", tiers: [(maxLines: "100", level: "huge")], fallback: "high").error != nil)
    #expect(SettingsLive.effortRuleValue(mode: "by_size", fixed: "", tiers: [(maxLines: "100", level: "low")], fallback: "huge").error != nil)
}

@Test func envLockReasonAndPatchForDottedKeyPreserveDottedRepoSlugs() throws {
    let locked = JSON(any: ["key": "memory.mode", "locked_by": "WH_MEMORY_MODE"])
    #expect(SettingsLive.envLockReason(for: locked) == "Set by WH_MEMORY_MODE")
    let unlocked = JSON(any: ["key": "memory.mode", "locked_by": NSNull()])
    #expect(SettingsLive.envLockReason(for: unlocked) == nil)

    // Dotted repo slug in build.repos.acme/foo.bar.notes
    let p1 = SettingsLive.patchForDottedKey("build.repos.acme/foo.bar.notes", value: "Run tests.")
    let b1 = try #require(p1["build"] as? [String: Any])
    let r1 = try #require(b1["repos"] as? [String: Any])
    let repo1 = try #require(r1["acme/foo.bar"] as? [String: Any])
    #expect(repo1["notes"] as? String == "Run tests.")

    // Dotted repo slug with two-segment suffix (.guides.merge_risk and .effort.review)
    let p2 = SettingsLive.patchForDottedKey("review.repos.acme/foo.bar.guides.merge_risk", value: false)
    let rev2 = try #require(p2["review"] as? [String: Any])
    let repos2 = try #require(rev2["repos"] as? [String: Any])
    let repo2 = try #require(repos2["acme/foo.bar"] as? [String: Any])
    let guides2 = try #require(repo2["guides"] as? [String: Any])
    #expect(guides2["merge_risk"] as? Bool == false)

    let p3 = SettingsLive.patchForDottedKey("review.repos.acme/foo.bar.effort.review", value: "high")
    let rev3 = try #require(p3["review"] as? [String: Any])
    let repos3 = try #require(rev3["repos"] as? [String: Any])
    let repo3 = try #require(repos3["acme/foo.bar"] as? [String: Any])
    let effort3 = try #require(repo3["effort"] as? [String: Any])
    #expect(effort3["review"] as? String == "high")

    let pRev = SettingsLive.patchForDottedKey("review.repos.acme/foo.bar.reviewers", value: ["claude", "agy"])
    let rev4 = try #require(pRev["review"] as? [String: Any])
    let repos4 = try #require(rev4["repos"] as? [String: Any])
    let repo4 = try #require(repos4["acme/foo.bar"] as? [String: Any])
    #expect(repo4["reviewers"] as? [String] == ["claude", "agy"])

    let pChk = SettingsLive.patchForDottedKey("review.repos.acme/foo.bar.checker", value: ["agent": "codex"])
    let rev5 = try #require(pChk["review"] as? [String: Any])
    let repos5 = try #require(rev5["repos"] as? [String: Any])
    let repo5 = try #require(repos5["acme/foo.bar"] as? [String: Any])
    let chk5 = try #require(repo5["checker"] as? [String: Any])
    #expect(chk5["agent"] as? String == "codex")

    let pChkClear = SettingsLive.patchForDottedKey("review.repos.acme/foo.bar.checker", value: nil)
    let rev6 = try #require(pChkClear["review"] as? [String: Any])
    let repos6 = try #require(rev6["repos"] as? [String: Any])
    let repo6 = try #require(repos6["acme/foo.bar"] as? [String: Any])
    #expect(repo6["checker"] is NSNull)

    // Top-level & normal nested keys
    let pTop = SettingsLive.patchForDottedKey("prices", value: "custom")
    #expect(pTop["prices"] as? String == "custom")

    let pNull = SettingsLive.patchForDottedKey("memory.mode", value: nil)
    let mem = try #require(pNull["memory"] as? [String: Any])
    #expect(mem["mode"] is NSNull)
}

@Test func unhandledSchemaEntriesPicksUpSyntheticNewRegistryEntry() {
    let schema = JSON(any: [
        "version": 1,
        "settings": [
            ["key": "memory.mode", "section": "Memory", "access": "edit", "type": ["kind": "choice", "options": ["recall", "off"]], "value": "recall"],
            ["key": "memory.future_flag", "section": "Memory", "access": "edit", "type": ["kind": "bool"], "value": true],
            ["key": "memory.hidden_knob", "section": "Memory", "access": "hidden", "type": ["kind": "bool"], "value": false],
            ["key": "review.repos.*.notes", "section": "Review", "access": "edit", "type": ["kind": "text"]],
            ["key": "review.future_limit", "section": "Review", "access": "edit", "type": ["kind": "int", "min": 1, "max": 9], "value": 3],
        ],
    ])
    let memExtra = SettingsLive.unhandledSchemaEntries(in: schema, section: "Memory", handledKeys: ["memory.mode"])
    #expect(memExtra.map { $0["key"].str } == ["memory.future_flag"])
    #expect(SettingsLive.canRenderSchemaEntry(memExtra[0]))

    let revExtra = SettingsLive.unhandledSchemaEntries(in: schema, section: "Review", handledKeys: [])
    #expect(revExtra.map { $0["key"].str } == ["review.future_limit"])
}

@Test func keepAwakePillNamesWhatTheHubHolds() {
    #expect(SettingsLive.powerPill(JSON(any: ["state": "awake", "holding": true]))! == ("Awake", false))
    #expect(SettingsLive.powerPill(JSON(any: ["state": "battery"]))! == ("On battery", true))
    #expect(SettingsLive.powerPill(JSON(any: ["state": "failed"]))! == ("Not held", true))
    #expect(SettingsLive.powerPill(JSON(any: ["state": "off"]))! == ("Sleeps as usual", false))
    #expect(SettingsLive.powerPill(JSON(any: [:])) == nil, "an older hub says nothing, and the row hides")
}

@Test func setupDisabledReasonsDisableTestHubSetupActionsAndSecrets() {
    let setup = JSON(any: [
        "test_hub": true,
        "via_tailnet": false,
        "tailnet": ["installed": true, "running": true, "published": false, "disabled_reason": "This is a test hub; it doesn't change the tailnet"],
        "hooks": ["installed": false, "disabled_reason": "This is a test hub; it doesn't change your Claude Code hooks"],
        "skill": ["installed": false, "disabled_reason": "This is a test hub; it doesn't change your agent skill"],
        "secrets": [
            "linear": ["configured": false, "source": "none", "disabled_reason": "This is a test hub; it doesn't change the Keychain"],
            "anthropic": ["configured": false, "source": "none", "disabled_reason": "This is a test hub; it doesn't change the Keychain"],
        ],
    ])
    #expect(SettingsLive.setupDisabledReason(in: setup, path: ["tailnet"]) == "This is a test hub; it doesn't change the tailnet")
    #expect(SettingsLive.setupDisabledReason(in: setup, path: ["hooks"]) == "This is a test hub; it doesn't change your Claude Code hooks")
    #expect(SettingsLive.setupDisabledReason(in: setup, path: ["skill"]) == "This is a test hub; it doesn't change your agent skill")

    let linEntry = JSON(any: ["key": "linear.api_key", "type": ["kind": "secret"], "value": ["configured": false, "source": "none"]])
    let antEntry = JSON(any: ["key": "memory.anthropic_key", "type": ["kind": "secret"], "value": ["configured": false, "source": "none"]])
    #expect(SettingsLive.secretDisabledReason(entry: linEntry, setup: setup, secretName: "linear") == "This is a test hub; it doesn't change the Keychain")
    #expect(SettingsLive.secretDisabledReason(entry: antEntry, setup: setup, secretName: "anthropic") == "This is a test hub; it doesn't change the Keychain")

    // Tailnet takes priority over test_hub / env locks, and env lock takes priority when local.
    let tailnetSetup = JSON(any: ["via_tailnet": true, "secrets": ["linear": ["disabled_reason": NSNull()]]])
    #expect(SettingsLive.secretDisabledReason(entry: linEntry, setup: tailnetSetup, secretName: "linear") == "Secrets can only be changed on this Mac, never over the tailnet.")

    let localSetup = JSON(any: ["via_tailnet": false, "secrets": ["linear": ["disabled_reason": NSNull()]]])
    #expect(SettingsLive.secretDisabledReason(entry: linEntry, setup: localSetup, secretName: "linear") == nil)
    #expect(SettingsLive.secretFooterReason(entry: linEntry, setup: localSetup, secretName: "linear") == nil)
    let envLinEntry = JSON(any: [
        "key": "linear.api_key",
        "locked_by": "WH_LINEAR_KEY",
        "type": ["kind": "secret"],
        "value": ["configured": true, "source": "env"],
    ])
    #expect(SettingsLive.secretDisabledReason(entry: envLinEntry, setup: localSetup, secretName: "linear") == "Set by WH_LINEAR_KEY")
    // Header already renders the EnvLockBadge for source == "env", so the footer omits the duplicate lock line.
    #expect(SettingsLive.secretFooterReason(entry: envLinEntry, setup: localSetup, secretName: "linear") == nil)
    // Tailnet and test-hub disable reasons still appear in the footer.
    #expect(SettingsLive.secretFooterReason(entry: envLinEntry, setup: tailnetSetup, secretName: "linear") == "Secrets can only be changed on this Mac, never over the tailnet.")
    #expect(SettingsLive.secretFooterReason(entry: linEntry, setup: setup, secretName: "linear") == "This is a test hub; it doesn't change the Keychain")
}
