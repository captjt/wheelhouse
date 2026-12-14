# Execution contract fixtures, v1: M4

The shapes `docs/fleet-v2.md` §25 to §28 fix for M4, as revised in round 2: the effect ledger, a
Build's checkpoint, results handed back by a role, Review's runs and checks
reported then repeated. Nothing reads them yet. M4-A adds `"m4"` to
`every_fixture_file_is_decoded_here`'s walk and decodes each file (§29.1).

| File | What it pins |
| --- | --- |
| `effects.json` | Op keys with `v<n>` and their markers; T15's failure after the push and before the PR's answer, with its reviewers as their own effect naming the PR by `ParentRef`; a lost review answer found; a failed lookup, then two absent reads; a restore (E13) that leaves a Proposed row alone; a retry at `MAX_SENDS` (E14); a hook re-driven at boot (§25) |
| `checkpoint.json` | A checkpoint with a changed file, a mode change, a deletion, an untracked file and exclusions, packed in one ustar tar whose bytes are given (base64); its tree digest line by line; verification's recomputation; `lineage_seq`; a preview and a move; a restore that matches, and one that doesn't and parks the lineage (§26.5) |
| `results.json` | `ResultReady` and `exec_results` rows, a second version journaled, the checker's inputs, a `finish` ending `completed`, and `result_missing` (§26.6, §27.3) |
| `review-runs.json` | Two blind reviewers and the fresh checker as `RunRequest`s, with canonical bytes, digests, every input and where it lands, results, features and workspace keys (§26.2, §26.3) |
| `checks.json` | `RunChecks` with its generation, run in a scratch worktree; `ChecksReported`, `check-report` entries, the control plane's repeat, what `passed_at` reads (§26.7) |

Every digest was computed from the rules. The checkpoint's tar is real bytes in
§26.5's format. Git object ids and bundle bytes are stand-ins: no repository
backs them.

A change to any file here needs a revision of `docs/fleet-v2.md` first.
