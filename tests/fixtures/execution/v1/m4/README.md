# Execution contract fixtures, v1: M4

The shapes `docs/fleet-v2.md` §25 to §28 fix for M4: the effect ledger, a
Build's checkpoint, results handed back by a role, Review's runs and checks
reported then repeated. Nothing reads them yet. M4-A adds `"m4"` to
`every_fixture_file_is_decoded_here`'s walk and decodes each file (§29.1).

| File | What it pins |
| --- | --- |
| `effects.json` | T15's failure after the push and before the PR's answer; a lost review reply; a failed lookup; a restore (E13) (§25) |
| `checkpoint.json` | A checkpoint with a dirty file, a mode change, a deletion and exclusions; its tree digest line by line; a restore that matches and one that doesn't (§26.5) |
| `results.json` | `ResultReady` and `exec_results` rows, a second version, the checker's inputs, `completed` and `result_missing` (§26.6, §27.3) |
| `review-runs.json` | Two blind reviewers and the fresh checker as `RunRequest`s, with canonical bytes, digests, inputs and results (§26.2, §26.3) |
| `checks.json` | `RunChecks`, `ChecksReported`, `check-report` entries, the control plane's repeat, what `passed_at` reads (§26.7) |

Every digest was computed from the rules. Git object ids and bundle bytes are
stand-ins: no repository backs them.

A change to any file here needs a revision of `docs/fleet-v2.md` first.
