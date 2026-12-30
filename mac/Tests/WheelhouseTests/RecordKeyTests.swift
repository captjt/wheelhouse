import Testing
@testable import Wheelhouse

@Test func recordSheetKeyHelpersHandleMlDsa65AndLegacyEd25519() {
    #expect(RecordSheet.shortKeyId("mldsa65:abcdef0123456789") == "abcdef01")
    #expect(RecordSheet.shortKeyId("ed25519:9876543210fedcba") == "98765432")
    #expect(RecordSheet.keyAlgorithmLabel("mldsa65:abcdef01") == "ML-DSA-65")
    #expect(RecordSheet.keyAlgorithmLabel("ed25519:98765432") == "Ed25519 (legacy)")
    #expect(RecordSheet.keyAlgorithmLabel(nil) == "unknown")
}
