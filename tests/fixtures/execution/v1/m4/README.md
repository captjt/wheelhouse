# Execution contract fixtures, v1: M4

The shapes M4 fixes: the effect ledger, a Build's checkpoint, results
handed back by a role, Review's runs and checks reported then repeated.
`src/execution/fixtures.rs` (`every_fixture_file_is_decoded_here`) decodes
each file.

| File | What it pins |
| --- | --- |
| `effects.json` | Op keys with `v<n>` and their markers; T15's failure after the push and before the PR's answer, with its reviewers as their own effect naming the PR by `ParentRef`; a lost review answer found; a failed lookup, then two absent reads; a restore (E13) that leaves a Proposed row alone; a retry at `MAX_SENDS` (E14); a hook re-driven at boot |
| `checkpoint.json` | A checkpoint with a changed file, a mode change, a deletion, an untracked file and exclusions, packed in one ustar tar whose bytes are given (base64); its tree digest line by line; verification's recomputation; `lineage_seq`; a preview and a move; a restore that matches, and one that doesn't and parks the lineage |
| `results.json` | `ResultReady` and `exec_results` rows, a second version journaled, the checker's inputs, a `finish` ending `completed`, and `result_missing` |
| `review-runs.json` | Two blind reviewers and the fresh checker as `RunRequest`s, with canonical bytes, digests, every input and where it lands, results, features and workspace keys |
| `checks.json` | `RunChecks` with its generation, run in a scratch worktree; `ChecksReported`, `check-report` entries, the control plane's repeat, what `passed_at` reads |

Every digest was computed from the rules. The checkpoint's tar is real bytes in
the checkpoint's format. Git object ids and bundle bytes are stand-ins: no repository
backs them.
