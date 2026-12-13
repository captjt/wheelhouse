# Execution contract fixtures, v1: M3

The shapes `docs/fleet-v2.md` §17 to §24 fix for M3: the scheduler's plan and
explanation, fairness over several passes, withdrawing an offer (A3w), the
change feed, event-store compaction, admission limits and rotation by invite.
Nothing reads them yet: `every_fixture_file_is_decoded_here` walks `""`, `api`
and `wire` only. M3-A adds `"m3"` to it and decodes each file (§29.1).

| File | What it pins |
| --- | --- |
| `placement.json` | One pass: each candidate's rows, ranks and tie hashes, the offers in order, each wait's code and text, the fairness state, one run's explanation (§18) |
| `fairness.json` | Four passes: a noisy project, a late interactive run, the interactive reserve and aging (§18.6) |
| `withdraw.json` | A3w: an offer to a laptop that goes quiet, withdrawn and placed elsewhere; the late `Reserved` refused; a pinned run kept (§18.8, §27.1) |
| `feed.json` | A two-page snapshot, a collapsed changes page, a removal, an empty long poll, 410 by floor and by epoch (§21) |
| `compaction.json` | Tombstones, a stream's floor, a duplicate resend and a stale-epoch resend (§21.6) |
| `admission.json` | 429 for a submit and a register, with their waits; a replay never limited (§20) |
| `rotate.json` | A rotation invite, `Enroll.prior` signed by the old key, `Enrolled`, the worker row before and after (§19.4) |

Every digest, tie hash and signature here was computed from the rules, not
typed. Keys: the laptop's old key is bytes 32 to 63 (as `wire/`), its rotated
key bytes 96 to 127, the Studio's control key 32 bytes of 7. Test only.

A change to any file here needs a revision of `docs/fleet-v2.md` first.
