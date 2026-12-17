# Execution contract fixtures, v1

The shapes Fleet v2's M1 and M2 fix: run specs and their digests, owner API
requests and answers, worker wire messages, and the record entries runs
write. `src/execution/fixtures.rs` decodes every file here into its types and
checks every digest and signature.

| File | What it pins |
| --- | --- |
| `digest-vectors.json` | Spec normalization, canonical bytes and digests, and refusals |
| `api/success.json` | A start from request to running: rows, binding, record entries |
| `api/denied.json` | Refusals before any runtime call |
| `api/queued.json` | An accepted run that waits, with its reason |
| `api/stale.json` | A command against an old revision |
| `api/replayed.json` | Request-ID replay and conflict |
| `api/canceled.json` | Cancel in the queue; an embedded cancel ended by the tracker; a remote cancel with a late receipt |
| `api/unknown.json` | A lost create reply, reconciled by the wrapper's status record and registration, without a second start |
| `wire/register-welcome.json` | A reconnect with a new boot and a live attempt |
| `wire/exchange.json` | One attempt from offer to running, each reply's exact bytes and signature, plus the wrapper's local calls |
| `wire/lost-ack.json` | A lost acknowledgment, all four branches |
| `record.json` | Every run milestone's entry shape |
| `api/not-admitted.json` | A consumed activation never admitted: `exec: admitting`, then `NotAdmitted` from Unknown |
| `api/basic.json` | A basic start adopted by its label (A31a), ended with a `control_observed` receipt |
| `api/stalled.json` | A stalled attempt quarantined (A33), its attention item, a pen move's note, and `mark_lost` |
| `api/pen-away.json` | A run ending while its docket's pen is away: `exec_record_outbox` rows and their drain |

Keys are made from fixed test seeds: M1's embedded worker is bytes 0 to 31,
the enrolled laptop (M2) is bytes 32 to 63, the Studio's control key is
32 bytes of 7, and the Mac's own hub's `exec-control` key is bytes 64 to 95.
They sign nothing outside these files. The `api/` files are M1 on one Mac
(`D-` dockets), except `queued.json`; the `wire/` files are M2 on the Studio
(`S-` dockets).

`wire/exchange.json`'s fourth reply (the Activate) says `intent_revision: 4`,
the run's revision at A10 by the count `api/success.json` pins.
`wire/register-welcome.json` carries the reply's `x-wh-control-sig` over the
Welcome's exact bytes, and `wire/lost-ack.json`'s conflict branch
acknowledges the place as stored. `wire/exchange.json`'s local `/activate`
notes that the worker sets `WH_SOCKET`, `WH_RUN`, `WH_BINDING` and
`WH_RUN_TOKEN_FILE` itself, and its values win over the Activate's env. The `wire/`
files are replayed byte for byte through the control plane
(`control::worker_api::fixtures`), and its writer makes them again: `cargo
test write_the_wire_fixtures -- --ignored`.
