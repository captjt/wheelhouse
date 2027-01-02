import Foundation
import Testing
@testable import Wheelhouse

// Docket ids and this hub's own (Fleet.swift, as src/fleet.rs and
// web/test/fleet.test.mts). The tests never set Fleet.prefix: they run
// side by side, and other tests read it.

@Test func docketIdsParseInTheirOneSpelling() {
    #expect(Fleet.parse("D-12")! == ("D", 12))
    #expect(Fleet.parse("ACME-0")! == ("ACME", 0))
    for bad in ["", "D", "D-", "d-12", "D-012", "D-1 ", " D-1", "D-1000000000", "D12", "D-1-2", "ABCDEFGHIJK-1", "../D-1", "Ｄ-1", "D-١"] {
        #expect(Fleet.parse(bad) == nil, "\(bad)")
    }
    #expect(Fleet.isFleet("D-1") && Fleet.isFleet("S-3") && !Fleet.isFleet("ACME-3") && !Fleet.isFleet("D-0") && !Fleet.isFleet("F-0"))
}

@Test func aHubsOwnAreItsPrefixsAlone() {
    #expect(Fleet.isOwn("S-3", prefix: "S") && !Fleet.isOwn("D-3", prefix: "S") && !Fleet.isOwn("SAM-3", prefix: "S") && !Fleet.isOwn("s-3", prefix: "S"))
    let letters = "ABCDEFGHIJKLMNOPQRSTUVWXYZ".map(String.init)
    for p in letters {
        for n in [1, 9, 10, 595, 999_999_999] {
            let id = "\(p)-\(n)"
            #expect(Fleet.isOwn(id, prefix: p), "\(id)")
            #expect(letters.filter { $0 != p }.allSatisfy { !Fleet.isOwn(id, prefix: $0) }, "\(id)")
        }
    }
    #expect(Fleet.prefix(of: JSON(any: ["node": "studio", "prefix": "S"])) == "S")
    for odd: Any in ["ACME", "s", "", "D-", 3, NSNull()] {
        #expect(Fleet.prefix(of: JSON(any: ["prefix": odd])) == nil)
    }
    #expect(Fleet.prefix(of: JSON(any: [String: Any]())) == nil, "an older hub says nothing")
}

@Test func onAFleetDocketTheWriterIsAMacNeverATeammate() {
    let e = { (type: String, id: String) in Entry(j: JSON(any: ["seq": 1, "kind": "note", "actor": ["type": type, "id": id]])) }
    #expect(e("agent", "claude-code@studio").mate(on: "S-3") == nil)
    #expect(e("hub", "hub@mbp").mate(on: "D-12") == nil)
    #expect(e("agent", "codex@sam").mate(on: "ACME-3") == "sam")
}

@Test func theFleetLogsPrefixIsNoHubs() {
    #expect(Fleet.isPrefix("D") && Fleet.isPrefix("S") && !Fleet.isPrefix("F") && !Fleet.isPrefix("ACME"))
}

// An agent that left with no reason just left (the hub writes "left").
@Test func anAgentThatLeftWithNoReasonJustLeft() {
    #expect(Fleet.leftWords("left") == "left")
    #expect(Fleet.leftWords(nil) == "left")
    #expect(Fleet.leftWords(" going on on the Mac Studio ") == "left: going on on the Mac Studio")
}

@Test func aPermissionPromptWithNoWordsSaysSoPlainly() {
    let ask = { (extra: [String: Any]) in Live(j: JSON(any: ["block": "b", "state": "blocked", "kind": "permission", "app": "claude-code"].merging(extra) { $1 })) }
    #expect(ask(["host": "studio"]).wordlessAsk() == "studio's agent asks permission; it didn't say for what")
    #expect(ask(["msg": "  "]).wordlessAsk() == "Claude Code asks permission; it didn't say for what")
    #expect(ask(["msg": "Bash: ls"]).wordlessAsk() == nil)
    #expect(ask(["kind": "question"]).wordlessAsk() == nil)
}

@Test func aPenEntrySaysWhoMovedThePenWhereAndWhatWentWithIt() {
    let said = { (o: Any) in penSaid(JSON(any: o)) }
    let give = said(["to": "studio", "request": ["by": "you", "on": "mbp", "how": "give"], "work": ["branch": "feat/pen", "snapshot": true]])
    #expect(!give.hub && give.text == "handed the pen to studio, with its work on feat/pen and changes not committed")
    #expect(said(["to": "studio", "request": ["how": "ask"], "work": ["branch": "wh/D-6", "snapshot": false]]).text == "asked for the pen on studio, with its work on wh/D-6")
    #expect(said(["to": "mbp", "request": ["how": "give"]]).text == "handed the pen to mbp")
    let home = said(["to": "mbp", "request": ["by": "fleet log", "how": "reclaim", "revoked": "studio", "log": 4]])
    #expect(home.hub && home.text == "brought the pen home to mbp: the fleet log revoked studio")
    // A peer's bytes: anything out of shape reads as missing.
    for bad: Any in [NSNull(), 7, "pen", [Any](), ["to": 3, "request": "give", "work": ["branch": ["x": 1], "snapshot": "yes"]] as [String: Any], ["to": ""] as [String: Any]] {
        let s = said(bad)
        #expect(!s.hub && s.text.hasPrefix("handed the pen to another Mac"))
    }
    #expect(said(["to": "s", "work": ["branch": 5, "snapshot": "true"]]).text == "handed the pen to s, with its work on its branch")
}

@Test func remotePromptAskRecognizesCodexAndClaudeTrustDialogs() {
    let mk = { (record: String, words: String?) in
        RemotePromptAsk(
            docket: "S-171",
            run: "run-1",
            alias: "codex",
            binding: "bind-1",
            generation: 1,
            worker: "mbp",
            prompt: RunLive.Prompt(record: record, updatedAt: "2026-12-29T16:47:47Z", kind: "permission", words: words, digest: "sha256:abc"),
            at: "2026-12-29T16:47:47Z"
        )
    }
    #expect(mk("startup/trust", "Trust this folder? /tmp/work").isTrustDialog)
    #expect(mk("startup/trust", nil).isTrustDialog)
    #expect(mk("", "Trust this folder? /tmp/work").isTrustDialog)
    #expect(mk("", "Folder access: /tmp/work").isTrustDialog)
    #expect(mk("perm-1", "Do you trust the files in this folder?").isTrustDialog)
    #expect(mk("", "Do you trust the contents of this project?").isTrustDialog)
    #expect(!mk("", "Run command: touch /tmp/work/touched.txt").isTrustDialog)
}

@Test func promptOptionsParsePropagateAndKeyRemoteTapsPerOption() {
    let rawOptions: [[String: Any]] = [
        ["n": 1, "label": "Yes, run command", "kind": "approve"],
        ["n": 2, "label": "Yes, and always allow in this conversation for commands that start with 'echo hi'", "kind": "always_allow"],
        ["n": 3, "label": "Yes, and always allow for commands that start with 'echo hi' (Persist to settings.json)", "kind": "always_allow"],
        ["n": 4, "label": "No, cancel", "kind": "deny"],
    ]
    let parsed = PromptOption.parseList(JSON(any: rawOptions))
    #expect(parsed.count == 4)
    #expect(PromptOption.hasMultiOptions(parsed))
    #expect(!PromptOption.hasMultiOptions([parsed[0], parsed[3]]))
    #expect(parsed[1].isApprove && !parsed[3].isApprove)

    let live = Live.fromRemoteLive(JSON(any: [
        "block": "block:1",
        "binding": "bind-1",
        "run": "run-1",
        "alias": "agy",
        "worker": "mbp",
        "generation": 2,
        "app": "agy",
        "state": "blocked",
        "prompt": [
            "record": "",
            "updated_at": "2026-12-30T20:00:00Z",
            "kind": "permission",
            "words": "Approve Bash: echo hi",
            "digest": "sha256:abc",
            "options": rawOptions,
        ],
    ]))!
    #expect(live.options == parsed)

    let ask = Ask(j: JSON(any: [
        "docket": "D-9",
        "what": "blocked",
        "kind": "permission",
        "msg": "Approve Bash: echo hi",
        "app": "agy",
        "remote": true,
        "binding": "bind-1",
        "run": "run-1",
        "alias": "agy",
        "generation": 2,
        "worker": "mbp",
        "updated_at": "2026-12-30T20:00:00Z",
        "prompt_digest": "sha256:abc",
        "options": rawOptions,
    ]))
    let rp = RemotePromptAsk.fromAsk(ask)!
    #expect(rp.prompt.options == parsed)

    let concern = Concern(j: JSON(any: [
        "kind": "prompt",
        "docket": "D-9",
        "title": "Run echo",
        "run": "run-1",
        "alias": "agy",
        "binding": "bind-1",
        "generation": 2,
        "worker": "mbp",
        "actions": ["approve", "deny"],
        "prompt": [
            "record": "",
            "updated_at": "2026-12-30T20:00:00Z",
            "kind": "permission",
            "words": "Approve Bash: echo hi",
            "digest": "sha256:abc",
            "options": rawOptions,
        ],
    ]))
    #expect(concern.promptAsk?.prompt.options == parsed)

    let confirmed = RemoteAnswered.parse(
        status: 200,
        data: Data(#"{"result":"confirmed","cleared":true}"#.utf8),
        ask: rp,
        choice: .approve,
        option: parsed[1]
    )
    #expect(confirmed.headline == "Approved (\(parsed[1].label))")

    let counter = LockBox(0)
    var taps = PromptTaps(makeNonce: {
        let n = counter.next()
        return "nonce-\(n)"
    })
    let n1 = taps.tap(rp, choice: .approve, option: parsed[1])
    #expect(n1 == "nonce-1")
    taps.done()
    #expect(taps.again(rp, choice: .approve, option: parsed[1]) == "nonce-1")
    taps.done()
    #expect(taps.again(rp, choice: .approve, option: parsed[2]) == nil)
    #expect(taps.tap(rp, choice: .approve, option: parsed[2]) == "nonce-2")
}

private final class LockBox: @unchecked Sendable {
    private let lock = NSLock()
    private var value: Int
    init(_ value: Int) { self.value = value }
    func next() -> Int {
        lock.lock()
        defer { lock.unlock() }
        value += 1
        return value
    }
}

