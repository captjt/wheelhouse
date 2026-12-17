# Execution contract fixtures, v1: M3

The shapes M3 fixes: the scheduler's plan and explanation, placement
targets, fairness over several passes, withdrawing an offer (A3w), the change
feed, event-store compaction, admission limits and rotation by invite.
`src/execution/fixtures.rs` (`every_fixture_file_is_decoded_here`) decodes
each file.

| File | What it pins |
| --- | --- |
| `placement.json` | One pass: each candidate's rows (row 0 included), ranks and tie hashes, the offers in order, each wait's live code and text, the fairness state, one run's explanation, a preview, a held docket left out |
| `fairness.json` | Four passes, each with its own demand: a noisy project, a late interactive run, the interactive reserve and aging |
| `targets.json` | Where a new run on a docket can go: auto, three workers, a host pool, the default |
| `withdraw.json` | A3w at 150 s after the last exchange, at the start of a pass: the offer voided and the run placed elsewhere, uncounted with its `queue_seq` kept; the late `Reserved` stored `late`; a pinned run kept; a Stopping run withdrawn `canceled` |
| `feed.json` | A two-page snapshot of every subject not removed, changes ordered by `seq` (an attempt's change with no run revision, and its worker's), a collapsed subject, a member's drain reaching its pool, a removal, an empty long poll, 410 below the floor, above the newest row and by epoch |
| `compaction.json` | Tombstones, a stream's floor, a duplicate resend and a `below_floor` resend |
| `admission.json` | 429 for a submit, a project's cap after normalization, and a register, with their waits; a replay never limited |
| `rotate.json` | A rotation invite, `Enroll.prior` signed by the old key, `Enrolled`, `exec_worker_keys`, the moved command, every live attempt moved, an old-key receipt and a new-key receipt admitted, a replay, the boot resend's answers, the embedded worker's rekey |

Every digest, tie hash and signature here was computed from the rules, not
typed. `placement.json` and `fairness.json` decode through
`src/scheduler/fixtures.rs`: each candidate's `caps` is a full
`Capabilities`, each demand a `Demand`, and run aliases sit in `aliases`. Keys: the laptop's old key is bytes 32 to 63 (as `wire/`), its rotated
key bytes 96 to 127, the Studio's control key 32 bytes of 7. `rotate.json`'s
embedded rekey uses the Studio's embedded worker's old key, bytes 64
to 95, and its new key, bytes 160 to 191. Bytes 64 to 95 are also the
`exec-control` seed, and `api/pen-away.json` signs for the same worker ID with
bytes 0 to 31: each file's story is its own. Test only.

## Notes on the values

Each file's test in `src/execution/fixtures.rs` checks these.

- `feed.json`: `writes_after` is what the change feed's triggers write: the
  attempt's observation change writes mbp's `worker:` row (1344) beside the
  run's, and mbp's drain writes `pool:mac`'s (1347), so the page ends at
  1348. The snapshot serves every worker not removed at its cursor (the
  studio, mbp and mini) in two pages of three. D-12/r2 is an isolated Git
  run placed `auto` (`given.run_spec`), so its attempt may run on mbp: its
  `spec_digest` is that spec's and its project `repo:acme/api` (it was
  digest vector A's, a folder pinned to the studio). mbp's `runtimes` are
  its `RuntimeCap`'s (`server_lifetime`, so `api`), and every `Limits`
  says whole GiB and every capacity 256 MiB steps, as a worker reports
  them.
- `fairness.json`: each pass has its own `demand`, with each run's
  `waited_ms` at that pass; `noisy` and `late` are the runs as they enter
  the queue (`waited_ms` 0).
- `rotate.json`: the embedded rekey's seed ranges are named above.
- `../api/success.json`, `../api/replayed.json` and `../api/canceled.json`:
  their runs show `RunState.project` and `.priority`, as every run
  does from M3.

The feed's replay
(`control::changes::tests::m3_feed_json_replays_through_the_routes`)
compares every object whole, observations' ages aside.

- `feed.json`: mbp's `WorkerView.observation.since` in the changes page
  (1346) is its `last_seen_at`, `10:00:01`, as `control::views::worker_view`
  builds it. It was `10:00:31`, when the sweep marked it, which is its
  attempt's `obs_at` and stays the attempt's `since`.
- A pool's `members` are in worker-ID order, as `feed.json` already lists
  them: `control::views` orders them so now (it ordered them by label).

A principal's `cmd_seq` stays contiguous:

- `withdraw.json`: A3w doesn't void the pending Offer (cmd_seq 17). It's
  rewritten in place as its `ReleaseOffer`, same `cmd_seq` and
  `command_id`, still pending, so the step's outbox has that one row and no
  second one at 18, and the laptop's commands on its return are 17.
  `execution::fixtures::m3_withdraw_takes_back_an_offer_from_a_sleeping_laptop`
  checks the one row; `withdraw_json_replays_a3w` and
  `a3w_keeps_the_command_stream_contiguous` replay it.
