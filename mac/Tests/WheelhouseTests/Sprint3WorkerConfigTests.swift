import Foundation
import Testing
@testable import Wheelhouse

private func jsonData(_ any: Any) throws -> Data {
    try JSONSerialization.data(withJSONObject: any)
}

private final class Sprint3MockTransport: RunFeedTransport, @unchecked Sendable {
    struct Call: Sendable {
        let method: String
        let path: String
        let body: Data?
    }

    private let lock = NSLock()
    private var getHandlers: [(String) throws -> HubClient.RawResponse] = []
    private var postHandlers: [(String, Data) throws -> HubClient.RawResponse] = []
    private var patchHandlers: [(String, Data) throws -> HubClient.RawResponse] = []
    private(set) var calls: [Call] = []

    func enqueueGet(_ status: Int, body: Any) throws {
        let data = try jsonData(body)
        lock.withLock {
            getHandlers.append { _ in HubClient.RawResponse(status: status, data: data, etag: nil) }
        }
    }

    func enqueuePost(_ status: Int, body: Any) throws {
        let data = try jsonData(body)
        lock.withLock {
            postHandlers.append { _, _ in HubClient.RawResponse(status: status, data: data, etag: nil) }
        }
    }

    func enqueuePatch(_ status: Int, body: Any) throws {
        let data = try jsonData(body)
        lock.withLock {
            patchHandlers.append { _, _ in HubClient.RawResponse(status: status, data: data, etag: nil) }
        }
    }

    func get(_ path: String, longPoll _: Bool) async throws -> HubClient.RawResponse {
        let handler: (String) throws -> HubClient.RawResponse = lock.withLock {
            calls.append(Call(method: "GET", path: path, body: nil))
            precondition(!getHandlers.isEmpty, "unexpected GET \(path)")
            return getHandlers.removeFirst()
        }
        return try handler(path)
    }

    func post(_ path: String, body: [String: Any], timeout _: TimeInterval) async throws -> HubClient.RawResponse {
        let data = try HubClient.encodeJSONBody(body)
        let handler: (String, Data) throws -> HubClient.RawResponse = lock.withLock {
            calls.append(Call(method: "POST", path: path, body: data))
            precondition(!postHandlers.isEmpty, "unexpected POST \(path)")
            return postHandlers.removeFirst()
        }
        return try handler(path, data)
    }

    func patch(_ path: String, body: [String: Any], timeout _: TimeInterval) async throws -> HubClient.RawResponse {
        let data = try HubClient.encodeJSONBody(body)
        let handler: (String, Data) throws -> HubClient.RawResponse = lock.withLock {
            calls.append(Call(method: "PATCH", path: path, body: data))
            precondition(!patchHandlers.isEmpty, "unexpected PATCH \(path)")
            return patchHandlers.removeFirst()
        }
        return try handler(path, data)
    }

    func recordedCalls() -> [Call] {
        lock.withLock { calls }
    }
}

private func sampleConfigPayload(revision: Int = 3, applied: Int = 3, slotsDesired: Any? = 6) -> [String: Any] {
    var desired: [String: Any] = [
        "revision": revision,
        "checkouts": ["acme/api": "/Users/jordan/git/acme/api"],
        "path_dirs": ["/blocked/by/lock"],
    ]
    if let slotsDesired {
        desired["slots"] = slotsDesired
    }
    return [
        "worker": "w-mbp",
        "label": "mbp",
        "revision": revision,
        "desired": desired,
        "report": [
            "applied_revision": applied,
            "local": [
                "revision": 0,
                "min_disk_mb": 512,
                "checkouts": ["acme/web": "/Users/jordan/git/acme/web"],
                "path_dirs": ["/opt/homebrew/bin"],
            ],
            "effective": [
                "revision": applied,
                "slots": 4,
                "min_disk_mb": 512,
                "register_deadline_s": 60,
                "rex": "auto",
                "power_keep_awake": true,
                "power_on_battery": false,
                "checkouts": [
                    "acme/api": "/Users/jordan/git/acme/api",
                    "acme/web": "/Users/jordan/git/acme/web",
                ],
                "path_dirs": ["/opt/homebrew/bin"],
            ],
            "locked_keys": ["path_dirs"],
            "slots_ceiling": 4,
            "version": "0.9.0-test",
            "rex_backend": "api",
            "rex_reason": "unix socket",
        ],
        "effective": [
            "revision": revision,
            "slots": 4,
            "min_disk_mb": 512,
            "register_deadline_s": 60,
            "rex": "auto",
            "power_keep_awake": true,
            "power_on_battery": false,
            "checkouts": [
                "acme/api": "/Users/jordan/git/acme/api",
                "acme/web": "/Users/jordan/git/acme/web",
            ],
            "path_dirs": ["/opt/homebrew/bin"],
        ],
        "locked_keys": ["path_dirs"],
    ]
}

@Suite("Sprint 3 Worker Configuration & Enrollment")
struct Sprint3WorkerConfigTests {
    @Test("WorkerConfigView decoding, source provenance, sync status, and draft validation")
    func configModelAndDraft() throws {
        let data = try jsonData(sampleConfigPayload(revision: 3, applied: 2))
        let view = try JSONDecoder().decode(WorkerConfigView.self, from: data)

        #expect(view.worker == "w-mbp")
        #expect(view.revision == 3)
        #expect(view.report?.slotsCeiling == 4)
        #expect(view.report?.version == "0.9.0-test")
        #expect(view.report?.rexBackend == "api")
        #expect(view.report?.rexReason == "unix socket")

        // Precedence: locked > controlPlane > workerLocal > default
        #expect(view.source(for: .pathDirs) == .locked)
        #expect(view.source(for: .slots) == .controlPlane)
        #expect(view.source(for: .checkouts) == .controlPlane)
        #expect(view.source(for: .minDiskMb) == .workerLocal)
        #expect(view.source(for: .registerDeadlineS) == .default)

        // Sync badge when applied_revision < desired.revision
        #expect(!view.syncStatus.synced)
        #expect(view.syncStatus.label == "Pending sync…")
        #expect(view.syncStatus.detail?.contains("applied rev 2") == true)

        // Draft diffing & validation
        var draft = WorkerConfigDraft.from(view)
        #expect(draft.buildPatch(against: view).patch.isEmpty)

        draft.slots = "8"
        draft.reportUnmanaged = false
        draft.pathDirs = [WorkerStringRow(value: "/ignored/locked")]
        let validBuilt = draft.buildPatch(against: view)
        #expect(validBuilt.problem == nil)
        #expect(validBuilt.patch["slots"] as? Int == 8)
        #expect(validBuilt.patch["report_unmanaged"] as? Bool == false)
        #expect(validBuilt.patch["path_dirs"] == nil)

        draft.registerDeadlineS = "5"
        #expect(draft.buildPatch(against: view).problem?.contains("10 and 600") == true)

        draft.registerDeadlineS = "60"
        draft.checkouts = [WorkerCheckoutEntry(repo: "bad*slug", path: "/tmp/a")]
        #expect(draft.buildPatch(against: view).problem?.contains("owner/name") == true)
    }

    @Test("RunBook fetchWorkerConfig and patchWorkerConfig handle success, NSNull reset, 409 stale reload, and 422")
    @MainActor
    func runBookConfigPatchFlows() async throws {
        let transport = Sprint3MockTransport()
        try transport.enqueueGet(200, body: sampleConfigPayload(revision: 3, applied: 3))
        try transport.enqueuePatch(200, body: sampleConfigPayload(revision: 4, applied: 3, slotsDesired: nil))
        try transport.enqueuePatch(409, body: [
            "error": ["code": "stale_revision", "message": "Config changed.", "revision": 4],
        ])
        try transport.enqueueGet(200, body: sampleConfigPayload(revision: 4, applied: 4, slotsDesired: nil))
        try transport.enqueuePatch(422, body: [
            "error": ["code": "invalid_spec", "message": "rex must be auto, api, or cli."],
        ])

        let book = RunBook(transport: transport)
        let fetched = await book.fetchWorkerConfig("w-mbp")
        guard case let .success(view) = fetched else {
            Issue.record("expected success fetching worker config")
            return
        }
        #expect(view.syncStatus.synced)
        #expect(view.syncStatus.label == "Applied rev 3")

        // Resetting a key sends NSNull() via PATCH.
        let cleared = await book.patchWorkerConfig(
            worker: "w-mbp",
            expectedRevision: 3,
            patch: ["slots": NSNull()],
            commandId: "0123456789abcdef0123456789abcdef"
        )
        guard case let .done(updated) = cleared else {
            Issue.record("expected .done from patchWorkerConfig")
            return
        }
        #expect(updated.revision == 4)
        #expect(updated.source(for: .slots) == .default)

        // 409 stale_revision triggers an automatic fresh GET.
        let stale = await book.patchWorkerConfig(worker: "w-mbp", expectedRevision: 1, patch: ["slots": 2])
        guard case let .stale(_, fresh) = stale else {
            Issue.record("expected .stale outcome on 409")
            return
        }
        #expect(fresh?.revision == 4)
        #expect(fresh?.syncStatus.label == "Applied rev 4")

        // 422 invalid_spec returns .refused.
        let refused = await book.patchWorkerConfig(worker: "w-mbp", expectedRevision: 4, patch: ["rex": "tmux"])
        guard case let .refused(code, _) = refused else {
            Issue.record("expected .refused on 422")
            return
        }
        #expect(code == "invalid_spec")

        let calls = transport.recordedCalls()
        #expect(calls.map { "\($0.method) \($0.path)" } == [
            "GET /api/v1/workers/w-mbp/config",
            "PATCH /api/v1/workers/w-mbp/config",
            "PATCH /api/v1/workers/w-mbp/config",
            "GET /api/v1/workers/w-mbp/config",
            "PATCH /api/v1/workers/w-mbp/config",
        ])
    }

    @Test("RunBook local worker status, enroll, and leave routes")
    @MainActor
    func localWorkerEnrollAndLeave() async throws {
        let transport = Sprint3MockTransport()
        try transport.enqueueGet(200, body: [
            "worker": "w-local",
            "key": "ed25519:abc",
            "boot": "b1",
            "backend": "api: socket",
            "rex": [
                "instance": "host-mbp",
                "boot": "rex-1",
                "backend": "api",
                "why": "unix socket",
                "setting": "auto",
            ],
            "links": [
                [
                    "control": "c-studio",
                    "endpoint": "https://studio.tailnet.ts.net",
                    "label": "mbp",
                    "worker": "w-remote",
                    "enrollment": 2,
                    "state": "linked",
                    "connection": 4,
                    "unacked_events": 0,
                    "outbox_full": false,
                    "draining": false,
                ],
            ],
            "live": 1,
        ])
        try transport.enqueuePost(200, body: [
            "pin": [
                "control": "c-studio",
                "endpoint": "https://studio.tailnet.ts.net",
                "label": "mbp",
                "worker": "w-remote",
                "enrollment": 3,
            ],
            "control_set": true,
        ])
        try transport.enqueuePost(200, body: [
            "left": [
                "control": "c-studio",
                "endpoint": "https://studio.tailnet.ts.net",
                "label": "mbp",
                "worker": "w-remote",
                "enrollment": 3,
            ],
            "key": "ed25519:newkey",
        ])

        let book = RunBook(transport: transport)
        let statusRes = await book.fetchLocalWorkerStatus()
        guard case let .success(status) = statusRes else {
            Issue.record("expected LocalWorkerStatus")
            return
        }
        #expect(status.links.count == 1)
        #expect(status.links[0].label == "mbp")
        #expect(status.links[0].tone == .working)

        let enrollRes = await book.enrollThisWorker(server: "https://studio.tailnet.ts.net", code: "wh_inv_test", name: "mbp")
        guard case let .success(enrolled) = enrollRes else {
            Issue.record("expected EnrollWorkerResponse")
            return
        }
        #expect(enrolled.pin.enrollment == 3)
        #expect(enrolled.controlSet)

        let leaveRes = await book.leaveControlPlane(control: "c-studio", newKey: true)
        guard case let .success(left) = leaveRes else {
            Issue.record("expected LeaveWorkerResponse")
            return
        }
        #expect(left.left?.control == "c-studio")
        #expect(left.key == "ed25519:newkey")

        let calls = transport.recordedCalls()
        #expect(calls.map { "\($0.method) \($0.path)" } == [
            "GET /api/v1/worker/status",
            "POST /api/v1/worker/enroll",
            "POST /api/v1/worker/leave",
        ])
    }

    @Test("WorkerConfigReport commit/branch decoding, versionDisplay, and WorkerView buildSkew")
    func workerCommitSkewAndBuildDisplay() throws {
        func makeWorker(id: String, label: String, kind: String, report: [String: Any]?) throws -> WorkerView {
            var obj: [String: Any] = [
                "worker": id,
                "label": label,
                "kind": kind,
                "state": "active",
                "enrollment": 1,
                "revision": 1,
                "observation": ["quality": "current", "age_ms": 0],
                "charged": 0,
                "grant": [
                    "revision": 1,
                    "projects": [],
                    "roles": ["agent"],
                    "pools": [],
                    "max_slots": 4,
                    "trust": "owner",
                    "labels": [],
                ],
                "pools": [],
                "runtimes": [],
                "attempts": [],
            ]
            if let report {
                obj["config_report"] = report
            }
            return try JSONDecoder().decode(WorkerView.self, from: try jsonData(obj))
        }

        let studio = try makeWorker(
            id: "w-studio",
            label: "studio",
            kind: "embedded",
            report: ["applied_revision": 0, "version": "0.1.0", "commit": "f231cc413a", "branch": "main"]
        )
        let mbpSkew = try makeWorker(
            id: "w-mbp",
            label: "mbp",
            kind: "host",
            report: ["applied_revision": 0, "version": "0.1.0", "commit": "b1c7cf6999", "branch": "main"]
        )
        let mbpPrefixMatch = try makeWorker(
            id: "w-air",
            label: "air",
            kind: "host",
            report: ["applied_revision": 0, "version": "0.1.0", "commit": "f231cc4"]
        )
        let mbpLegacy = try makeWorker(
            id: "w-mini",
            label: "mini",
            kind: "host",
            report: ["applied_revision": 0, "version": "0.1.0"]
        )
        let mbpUnknown = try makeWorker(
            id: "w-dev",
            label: "dev",
            kind: "host",
            report: ["applied_revision": 0, "version": "0.1.0", "commit": "unknown", "branch": "unknown"]
        )
        let mbpNoReport = try makeWorker(id: "w-fresh", label: "fresh", kind: "host", report: nil)

        #expect(studio.configReport?.commit == "f231cc413a")
        #expect(studio.configReport?.branch == "main")
        #expect(studio.configReport?.shortCommit == "f231cc4")
        #expect(studio.configReport?.versionDisplay == "0.1.0 (f231cc4) · main")
        #expect(mbpPrefixMatch.configReport?.versionDisplay == "0.1.0 (f231cc4)")
        #expect(mbpLegacy.configReport?.versionDisplay == "0.1.0")
        #expect(mbpUnknown.configReport?.versionDisplay == "0.1.0")

        let controlCommit = [mbpSkew, studio].controlPlaneCommit
        #expect(controlCommit == "f231cc413a")
        #expect(studio.buildSkew(against: controlCommit) == .current)
        #expect(mbpPrefixMatch.buildSkew(against: controlCommit) == .current)
        #expect(mbpUnknown.buildSkew(against: controlCommit) == .unknown)
        #expect(mbpNoReport.buildSkew(against: controlCommit) == .unknown)

        let skew = mbpSkew.buildSkew(against: controlCommit)
        #expect(skew == .skewed(workerCommit: "b1c7cf6999", controlCommit: "f231cc413a"))
        #expect(skew.isOutdated)

        let legacy = mbpLegacy.buildSkew(against: controlCommit)
        #expect(legacy == .legacy(controlCommit: "f231cc413a"))
        #expect(legacy.isOutdated)
        #expect(WorkerBuildSkew.updateCommand == "git pull && just update")

        // LocalWorkerStatus decodes optional version/commit/branch fields cleanly.
        let statusData = try jsonData([
            "worker": "w-local",
            "key": "ed25519:abc",
            "boot": "b1",
            "version": "0.1.0",
            "commit": "f231cc413a",
            "branch": "main",
            "backend": "api: socket",
            "links": [],
            "live": 0,
        ])
        let localStatus = try JSONDecoder().decode(LocalWorkerStatus.self, from: statusData)
        #expect(localStatus.version == "0.1.0")
        #expect(localStatus.commit == "f231cc413a")
        #expect(localStatus.branch == "main")
    }
}
