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
| `fairness.json` | Four passes, each with its own demand: a noisy project, a late interactive run, the interactive reserve and aging (§18.6) |
| `targets.json` | Where a new run on a docket can go: auto, three workers, a host pool, the default (§18.10) |
| `withdraw.json` | A3w at 150 s after the last exchange, at the start of a pass: the offer voided and the run placed elsewhere, uncounted with its `queue_seq` kept; the late `Reserved` stored `late`; a pinned run kept; a Stopping run withdrawn `canceled` (§18.8, §27.1) |
| `feed.json` | A two-page snapshot of every subject not removed, changes ordered by `seq` (an attempt's change with no run revision, and its worker's), a collapsed subject, a member's drain reaching its pool, a removal, an empty long poll, 410 below the floor, above the newest row and by epoch (§21) |
| `compaction.json` | Tombstones, a stream's floor, a duplicate resend and a `below_floor` resend (§21.6) |
| `admission.json` | 429 for a submit, a project's cap after normalization, and a register, with their waits; a replay never limited (§20) |
| `rotate.json` | A rotation invite, `Enroll.prior` signed by the old key, `Enrolled`, `exec_worker_keys`, the moved command, every live attempt moved, an old-key receipt and a new-key receipt admitted, a replay, the boot resend's answers, the embedded worker's rekey (§19.4) |

Every digest, tie hash and signature here was computed from the rules, not
typed. `placement.json` and `fairness.json` decode through
`src/scheduler/fixtures.rs` (§18.2): each candidate's `caps` is a full
`Capabilities`, each demand a `Demand`, and run aliases sit in `aliases`. Keys: the laptop's old key is bytes 32 to 63 (as `wire/`), its rotated
key bytes 96 to 127, the Studio's control key 32 bytes of 7. `rotate.json`'s
embedded rekey (r2-N1) uses the Studio's embedded worker's old key, bytes 64
to 95, and its new key, bytes 160 to 191. Bytes 64 to 95 are also §14.1's
`exec-control` seed, and `api/pen-away.json` signs for the same worker ID with
bytes 0 to 31: each file's story is its own. Test only.

A change to any file here needs a revision of `docs/fleet-v2.md` first.

## Changes in M3-A's review round 1

The lead authorized these (`spec/review-m3-a-r1.md`); each file's test in
`src/execution/fixtures.rs` checks what changed.

- `feed.json`: `writes_after` is what M3-A's triggers write (§21.7): the
  attempt's observation change writes mbp's `worker:` row (1344) beside the
  run's, and mbp's drain writes `pool:mac`'s (1347), so the page ends at
  1348. The snapshot serves every worker not removed at its cursor (the
  studio, mbp and mini) in two pages of three. D-12/r2 is an isolated Git
  run placed `auto` (`given.run_spec`), so its attempt may run on mbp: its
  `spec_digest` is that spec's and its project `repo:acme/api` (it was
  digest vector A's, a folder pinned to the studio). mbp's `runtimes` are
  its `RuntimeCap`'s (`server_lifetime`, so `api`), and every `Limits`
  says whole GiB and every capacity 256 MiB steps, as a worker reports
  them from M3-A r1.
- `fairness.json`: each pass has its own `demand`, with each run's
  `waited_ms` at that pass; `noisy` and `late` are the runs as they enter
  the queue (`waited_ms` 0).
- `rotate.json`: the embedded rekey's seed ranges are named above.
- `../api/success.json`, `../api/replayed.json` and `../api/canceled.json`:
  their runs show `RunState.project` and `.priority` (§28.2), as every run
  does from M3.

## Changes in M3-D's review round 1

The lead decided these (`spec/review-m3-d-r1.md`); M3-D's replay
(`control::changes::tests::m3_feed_json_replays_through_the_routes`)
compares every object whole, observations' ages aside.

- `feed.json`: mbp's `WorkerView.observation.since` in the changes page
  (1346) is its `last_seen_at`, `10:00:01`, as `control::views::worker_view`
  builds it. It was `10:00:31`, when the sweep marked it, which is its
  attempt's `obs_at` and stays the attempt's `since`.
- A pool's `members` are in worker-ID order, as `feed.json` already lists
  them: `control::views` orders them so now (it ordered them by label).

## Changes in M3-B's review round 1

The lead's decision V16 (`spec/review-m3-b-r1.md`, B1): a principal's
`cmd_seq` stays contiguous.

- `withdraw.json`: A3w no longer voids the pending Offer (cmd_seq 17). It's
  rewritten in place as its `ReleaseOffer`, same `cmd_seq` and
  `command_id`, still pending, so the step's outbox has that one row and no
  second one at 18, and the laptop's commands on its return are 17. M3-A's
  `execution::fixtures::m3_withdraw_takes_back_an_offer_from_a_sleeping_laptop`
  checks the one row; M3-B's `withdraw_json_replays_a3w` and
  `a3w_keeps_the_command_stream_contiguous` replay it.
