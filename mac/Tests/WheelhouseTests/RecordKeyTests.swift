import Foundation
import Testing
@testable import Wheelhouse

@Test func recordSheetKeyHelpersHandleMlDsa65AndLegacyEd25519() {
    #expect(RecordSheet.shortKeyId("mldsa65:abcdef0123456789") == "abcdef01")
    #expect(RecordSheet.shortKeyId("ed25519:9876543210fedcba") == "98765432")
    #expect(RecordSheet.keyAlgorithmLabel("mldsa65:abcdef01") == "ML-DSA-65")
    #expect(RecordSheet.keyAlgorithmLabel("mldsa65") == "ML-DSA-65")
    #expect(RecordSheet.keyAlgorithmLabel("ed25519:98765432") == "Ed25519 (legacy)")
    #expect(RecordSheet.keyAlgorithmLabel("ed25519") == "Ed25519 (legacy)")
    #expect(RecordSheet.keyAlgorithmLabel(nil) == "unknown")
    #expect(RecordSheet.isLegacyKeyAlgorithm("ed25519") == true)
    #expect(RecordSheet.isLegacyKeyAlgorithm("ed25519:98765432") == true)
    #expect(RecordSheet.isLegacyKeyAlgorithm("mldsa65") == false)
    #expect(RecordSheet.isLegacyKeyAlgorithm("mldsa65:abcdef01") == false)
    #expect(RecordSheet.isLegacyKeyAlgorithm(nil) == false)
}

@Test func workerAndStatusModelsDecodeOptionalKeyAlgorithm() throws {
    let workerJSON = """
    {
      "worker": "0123456789abcdef0123456789abcdef",
      "label": "mbp",
      "kind": "host",
      "state": "active",
      "enrollment": 2,
      "revision": 3,
      "observation": {"quality": "current", "age_ms": 10},
      "charged": 0,
      "grant": {"revision": 1, "max_slots": 4, "roles": ["agent"], "projects": [], "pools": [], "labels": [], "trust": "owner"},
      "attempts": [],
      "key_algorithm": "mldsa65"
    }
    """
    let worker = try JSONDecoder().decode(WorkerView.self, from: Data(workerJSON.utf8))
    #expect(worker.keyAlgorithm == "mldsa65")

    let statusJSON = """
    {
      "worker": "0123456789abcdef0123456789abcdef",
      "key": "mldsa65:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
      "key_algorithm": "mldsa65",
      "boot": "0123456789abcdef0123456789abcdef",
      "backend": "socket",
      "links": [{
        "control": "fedcba9876543210fedcba9876543210",
        "endpoint": "https://studio.tailnet.ts.net",
        "label": "mbp",
        "worker": "0123456789abcdef0123456789abcdef",
        "enrollment": 2,
        "state": "linked",
        "connection": 1,
        "unacked_events": 0,
        "outbox_full": false,
        "draining": false,
        "key_algorithm": "ed25519"
      }],
      "live": 0
    }
    """
    let status = try JSONDecoder().decode(LocalWorkerStatus.self, from: Data(statusJSON.utf8))
    #expect(status.keyAlgorithm == "mldsa65")
    #expect(status.links.first?.keyAlgorithm == "ed25519")
}
