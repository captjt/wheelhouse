# Execution contract fixtures, v1

The shapes `docs/fleet-v2.md` freezes for Fleet v2's M1 and M2: run specs and
their digests, owner API requests and answers, worker wire messages, and the
record entries runs write. Nothing reads them yet. The first M1 package
(`src/execution/`) decodes every file here into its types and checks every
digest and signature.

| File | What it pins |
| --- | --- |
| `digest-vectors.json` | Spec normalization, canonical bytes and digests, and refusals (§3.2) |
| `api/success.json` | A start from request to running: rows, binding, record entries |
| `api/denied.json` | Refusals before any runtime call (T01) |
| `api/queued.json` | An accepted run that waits, with its reason |
| `api/stale.json` | A command against an old revision |
| `api/replayed.json` | Request-ID replay and conflict (T04) |
| `api/canceled.json` | Cancel in the queue; an embedded cancel ended by the tracker (B1); a remote cancel with a late receipt (§4.4) |
| `api/unknown.json` | A lost create reply, reconciled by the wrapper's status record and registration, without a second start (T03) |
| `wire/register-welcome.json` | A reconnect with a new boot and a live attempt |
| `wire/exchange.json` | One attempt from offer to running, each reply's exact bytes and signature, plus the wrapper's local calls |
| `wire/lost-ack.json` | WH-FLEET §6's lost acknowledgment, all four branches |
| `record.json` | Every run milestone's entry shape (§6) |
| `api/not-admitted.json` | A consumed activation never admitted: `exec: admitting`, then `NotAdmitted` from Unknown (V3) |
| `api/basic.json` | A basic start adopted by its label (A31a), ended with a `control_observed` receipt |
| `api/stalled.json` | A stalled attempt quarantined (A33), its attention item, a pen move's note, and `mark_lost` |
| `api/pen-away.json` | A run ending while its docket's pen is away: `exec_record_outbox` rows and their drain |

Keys are made from fixed test seeds: M1's embedded worker is bytes 0 to 31,
the enrolled laptop (M2) is bytes 32 to 63, the Studio's control key is
32 bytes of 7, and the Mac's own hub's `exec-control` key is bytes 64 to 95.
They sign nothing outside these files. The `api/` files are M1 on one Mac
(`D-` dockets), except `queued.json`; the `wire/` files are M2 on the Studio
(`S-` dockets).

A change to any file here needs a revision of `docs/fleet-v2.md` first.

`wire/exchange.json`'s fourth reply (the Activate) says `intent_revision: 4`,
the run's revision at A10 by the count `api/success.json` pins; it was 3, and
was made again with its signature (M2-A r1, lead). `wire/register-welcome.json`
carries the reply's `x-wh-control-sig` over the Welcome's exact bytes (V14a),
and `wire/lost-ack.json`'s conflict branch acknowledges the place as stored
(M2-A r1, lead). `wire/exchange.json`'s local `/activate` notes that the
worker sets `WH_SOCKET`, `WH_RUN`, `WH_BINDING` and `WH_RUN_TOKEN_FILE`
itself, and its values win over the Activate's env (M2-C, lead). The `wire/`
files are replayed byte for byte through the control plane
(`control::worker_api::fixtures`), and its writer makes them again: `cargo
test write_the_wire_fixtures -- --ignored`.
