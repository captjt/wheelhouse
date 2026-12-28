import Foundation
import Testing
@testable import Wheelhouse

// Where an agent starts, as the Mac app picks it: the same rules as the web
// app's (web/src/hosts.ts) and the hub's (src/hosts.rs), with what a host
// sends treated as untrusted.

private func json(_ s: String) throws -> JSON { try JSON.parse(Data(s.utf8)) }

@Test func aHostIsTakenOnlyAsTheHubWouldTakeIt() throws {
    for ok in ["local", "rex:studio", "rex:studio-2.lan", "rex:a_b"] { #expect(Where.hostOk(ok), "\(ok)") }
    for bad in ["", "studio", "rex:", "rex:-S", "rex:a b", "rex:a/b", "rex:$(x)", "tmux:x", "herdr:dgx", "herdr:a_b", "rex:\u{202E}oiduts", "rex:é", "rex:" + String(repeating: "a", count: 65)] {
        #expect(!Where.hostOk(bad), "\(bad)")
    }
    let hosts = try json("""
    [{"id": "local", "kind": "local", "name": "This Mac", "title": "This Mac", "state": "connected", "ready": true},
     {"id": "rex:studio", "kind": "rex", "name": "studio", "title": "studio", "state": "connected", "ready": true},
     {"id": "rex:dgx", "kind": "rex", "name": "dgx", "title": "dgx (dgx.lan)", "ready": false, "note": "not\\nreached\\u202e"},
     {"id": "herdr:dgx", "kind": "herdr", "name": "dgx", "title": "dgx", "ready": true},
     {"id": "rex:-rf", "kind": "rex", "name": "-rf", "ready": true},
     {"id": "rex:x", "kind": "tmux", "name": "x", "ready": true},
     {"id": "rex", "kind": "rex", "name": "Rex", "ready": false, "note": "rex isn't answering"}]
    """).array.compactMap(HostInfo.init)
    #expect(hosts.map(\.id) == ["local", "rex:studio", "rex:dgx"], "unsupported kinds, a flag and a runtime's error row are left out")
    #expect(hosts[2].note == "not reached", "one line, nothing hidden")
    #expect(!hosts[2].ready)
}

@Test func theHostPickedFallsBackToThisMacWhenItIsntReady() {
    let hosts = [HostInfo.local, HostInfo(id: "rex:studio", kind: "rex", name: "studio", title: "studio", ready: true, note: nil), HostInfo(id: "rex:dgx", kind: "rex", name: "dgx", title: "dgx", ready: false, note: "away")]
    #expect(Where.pick("rex:studio", from: hosts) == "rex:studio")
    #expect(Where.pick("rex:dgx", from: hosts) == "local", "not ready")
    #expect(Where.pick("rex:gone", from: hosts) == "local", "not listed")
    #expect(Where.pick("rex:studio", from: []) == "local", "the hub didn't answer")
    #expect(HostInfo.pending("rex:studio").ready == false && HostInfo.pending("rex:studio").label == "studio")
}

@Test func aListingFromAHostKeepsOnlyRealFolderNames() throws {
    let l = try #require(FolderListing(json("""
    {"host": "rex:studio", "abs": "/Users/jt/git", "path": "~/git", "parent": "~", "home": "/Users/jt", "more": false,
     "dirs": [{"name": "app", "path": "~/git/app", "repo": true},
              {"name": "..", "path": "~", "repo": false},
              {"name": "a/b", "path": "~/git/a/b", "repo": false},
              {"name": "cod\\u202egnp.exe", "path": "~/git/cod\\u202egnp.exe", "repo": false},
              {"name": "line\\nbreak", "path": "~/git/line\\nbreak", "repo": false},
              {"name": "rel", "path": "git/rel", "repo": false},
              {"name": "👨‍💻", "path": "~/git/👨‍💻", "repo": false},
              {"name": "notes", "path": "~/git/notes"}]}
    """)))
    #expect(l.path == "~/git")
    #expect(l.dirs.map(\.name) == ["app", "👨‍💻", "notes"])
    #expect(l.dirs[0].repo && !l.dirs[2].repo)
    #expect(FolderListing(try json(#"{"path": "relative", "dirs": []}"#)) == nil)
    #expect(FolderListing(try json(#"{"path": "/a\nb", "dirs": []}"#)) == nil)
    #expect(FolderListing(try json(#"{"error": "no folder ~/nope"}"#)) == nil)
    // More than it shows: said.
    let many = (0 ..< 450).map { #"{"name": "d\#($0)", "path": "/d\#($0)"}"# }.joined(separator: ",")
    let big = try #require(FolderListing(json(#"{"path": "/", "dirs": [\#(many)]}"#)))
    #expect(big.dirs.count == Where.maxDirs && big.more)
}

@Test func aFolderIsBrowsedAndCrumbedAsTheWebAppDoes() {
    #expect(Where.crumbs("~/git/app").map(\.path) == ["~", "~/git", "~/git/app"])
    #expect(Where.crumbs("~/git/app/").map(\.label) == ["~", "git", "app"])
    #expect(Where.crumbs("/srv/app").map(\.path) == ["/", "/srv", "/srv/app"])
    #expect(Where.crumbs("/").map(\.path) == ["/"])
    #expect(Where.crumbs("").map(\.path) == ["/"])
    #expect(Where.crumbs("~").map(\.path) == ["~"])
    let p = Where.browsePath(host: "rex:studio", path: "~/a b+c&host=local")
    #expect(p == "/api/hosts/browse?host=rex:studio&path=~/a%20b%2Bc%26host%3Dlocal", "the path stays one value: \(p)")
    let dirs = ["exp-10", "Exp-2", "notes", "exp-1"].map { FolderListing.Dir(name: $0, path: "/\($0)", repo: false) }
    #expect(Where.filter(dirs, "").map(\.name) == ["exp-1", "Exp-2", "exp-10", "notes"])
    #expect(Where.filter(dirs, " EXP ").map(\.name) == ["exp-1", "Exp-2", "exp-10"])
    for ok in ["~", "~/git", "/srv"] { #expect(Where.folderOk(ok)) }
    for bad in ["", "git", "./x", "-rf", "~root", "a\0b"] { #expect(!Where.folderOk(bad), "\(bad)") }
}

@Test func recentFoldersAreKeptPerHostNewestFirst() throws {
    var r: [String: [String]] = [:]
    for f in ["~/a", "~/b", "~/a", "  ", "~/c"] { r = Where.remember(r, host: "rex:studio", folder: f) }
    #expect(r["rex:studio"] == ["~/c", "~/a", "~/b"])
    for i in 0 ..< 10 { r = Where.remember(r, host: "local", folder: "~/\(i)") }
    #expect(r["local"]?.count == Where.recentMax && r["local"]?.first == "~/9")
    // In a defaults domain of its own: never the app's.
    let name = "wheelhouse.tests.where.\(UUID().uuidString)"
    let d = try #require(UserDefaults(suiteName: name))
    defer { d.removePersistentDomain(forName: name) }
    #expect(Where.lastHost(d) == "local")
    Where.remember(host: "rex:studio", folder: "~/git/app", d)
    #expect(Where.lastHost(d) == "rex:studio" && Where.recent("rex:studio", d) == ["~/git/app"])
    d.set("rex:-rf", forKey: Where.hostKey)
    #expect(Where.lastHost(d) == "local", "a host that isn't one is never sent")
    d.set(["local": ["~/ok", "relative", "/abs"]], forKey: Where.foldersKey)
    #expect(Where.recent("local", d) == ["~/ok", "/abs"])
}

@Test func aDocketsAgentFolderIsTakenOnItsOwnHost() {
    #expect(Where.folder(ofAgent: "studio:/Users/jt/git/app", host: "rex:studio") == "/Users/jt/git/app")
    #expect(Where.folder(ofAgent: "/srv/app", host: "rex:dgx") == "/srv/app")
    #expect(Where.folder(ofAgent: nil, host: "rex:studio") == "")
    #expect(Where.folder(ofAgent: NSHomeDirectory() + "/git", host: "local") == "~/git")
    #expect(Where.folder(ofAgent: NSHomeDirectory() + "/git", host: nil) == "~/git")
    #expect(Where.elsewhereWords(.local) == nil)
    #expect(Where.elsewhereWords(HostInfo(id: "rex:studio", kind: "rex", name: "studio", title: "studio", ready: true, note: nil))?.contains("no wh") == true)
    #expect(Where.elsewhereWords(HostInfo(id: "worker:w_studio", kind: "worker", name: "studio", title: "studio", ready: true, note: nil)) == nil)
}

@Test func gitRefWithoutShaAndEnrolledOwnerWorkerFolderPlacement() throws {
    // Worker hosts are valid host IDs alongside local/rex
    #expect(Where.hostOk("worker:w-studio"))
    #expect(Where.hostOk("worker:mbp_1.lan"))
    #expect(!Where.hostOk("worker:"))
    #expect(!Where.hostOk("worker:-bad"))

    // Enrolled Owner worker in folder mode emits pin placement and preserves priority & requires
    var folderState = PlacementState()
    folderState.workspace = .folder
    folderState.host = "worker:w-studio"
    folderState.cwd = "/Users/jordan/git/app"
    folderState.priority = .normal
    folderState.requires = "tool:cargo, label:fast"
    #expect(folderState.problem == nil)
    let folderSpec = try #require(folderState.buildRawRunSpec(docket: "S-141", app: "claude-code", prompt: "Ship it"))
    let folderPlacement = try #require(folderSpec["placement"] as? [String: Any])
    #expect(folderPlacement["mode"] as? String == "pin")
    #expect(folderPlacement["worker"] as? String == "w-studio")
    #expect(folderPlacement["requires"] as? [String] == ["tool:cargo", "label:fast"])
    #expect(folderSpec["priority"] as? String == "normal")

    // Git mode accepts repo + default branch (empty gitRef & head) and repo + explicit gitRef without 40-char SHA
    var gitState = PlacementState()
    gitState.workspace = .git
    gitState.repo = "acme/api"
    gitState.head = ""
    gitState.gitRef = ""
    #expect(gitState.problem == nil)
    let defaultBranchSpec = try #require(gitState.buildRawRunSpec(docket: nil, app: "codex"))
    let defaultWs = try #require(defaultBranchSpec["workspace"] as? [String: Any])
    #expect(defaultWs["kind"] as? String == "git")
    #expect(defaultWs["repo"] as? String == "acme/api")
    #expect(defaultWs["mode"] as? String == "isolated")
    #expect(defaultWs["head"] == nil)
    #expect(defaultWs["ref"] == nil)

    gitState.gitRef = "feat/fleet-v2"
    #expect(gitState.problem == nil)
    let refSpec = try #require(gitState.buildRawRunSpec(docket: "S-141", app: "claude-code"))
    let refWs = try #require(refSpec["workspace"] as? [String: Any])
    #expect(refWs["ref"] as? String == "feat/fleet-v2")
    #expect(refWs["head"] == nil)

    // Invalid ref is rejected; valid explicit SHA overrides gitRef
    gitState.gitRef = "bad..ref"
    #expect(gitState.problem != nil)
    gitState.head = String(repeating: "a", count: 40)
    #expect(gitState.problem == nil)
    let shaSpec = try #require(gitState.buildRawRunSpec(docket: "S-141", app: "claude-code"))
    let shaWs = try #require(shaSpec["workspace"] as? [String: Any])
    #expect(shaWs["head"] as? String == String(repeating: "a", count: 40))
    #expect(shaWs["ref"] == nil)
}
