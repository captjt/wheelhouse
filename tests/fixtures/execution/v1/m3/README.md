# Execution contract fixtures, v1: M3

The shapes `docs/fleet-v2.md` §17 to §24 fix for M3, as revised in round 2:
the scheduler's plan and explanation, placement targets, fairness over several
passes, withdrawing an offer (A3w), the change feed, event-store compaction,
admission limits and rotation by invite.
Nothing reads them yet: `every_fixture_file_is_decoded_here` walks `""`, `api`
and `wire` only. M3-A adds `"m3"` to it and decodes each file (§29.1).

| File | What it pins |
| --- | --- |
| `placement.json` | One pass: each candidate's rows (row 0 included), ranks and tie hashes, the offers in order, each wait's live code and text, the fairness state, one run's explanation, a preview, a held docket left out (§18) |
| `fairness.json` | Four passes: a noisy project, a late interactive run, the interactive reserve and aging (§18.6) |
| `targets.json` | Where a new run on a docket can go: auto, three workers, a host pool, the default (§18.10) |
| `withdraw.json` | A3w at 150 s after the last exchange, at the start of a pass: the offer voided and the run placed elsewhere, uncounted with its `queue_seq` kept; the late `Reserved` stored `late`; a pinned run kept; a Stopping run withdrawn `canceled` (§18.8, §27.1) |
| `feed.json` | A two-page snapshot, changes ordered by `seq` (an attempt's change with no run revision), a collapsed subject, a removal, an empty long poll, 410 below the floor, above the newest row and by epoch (§21) |
| `compaction.json` | Tombstones, a stream's floor, a duplicate resend and a `below_floor` resend (§21.6) |
| `admission.json` | 429 for a submit, a project's cap after normalization, and a register, with their waits; a replay never limited (§20) |
| `rotate.json` | A rotation invite, `Enroll.prior` signed by the old key, `Enrolled`, `exec_worker_keys`, the moved command, every live attempt moved, an old-key receipt and a new-key receipt admitted, a replay, the boot resend's answers, the embedded worker's rekey (§19.4) |

Every digest, tie hash and signature here was computed from the rules, not
typed. `placement.json` and `fairness.json` decode through
`src/scheduler/fixtures.rs` (§18.2): each candidate's `caps` is a full
`Capabilities`, each demand a `Demand`, and run aliases sit in `aliases`. Keys: the laptop's old key is bytes 32 to 63 (as `wire/`), its rotated
key bytes 96 to 127, the Studio's control key 32 bytes of 7. Test only.

A change to any file here needs a revision of `docs/fleet-v2.md` first.
