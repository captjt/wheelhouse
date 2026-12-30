# The record, v1 / v2

Status: v2 (ML-DSA-65 default, permanent v1 Ed25519 backward compatibility).
This is the part of Wheelhouse that's costly to change once anything is
written, so formats change only with an explicit version bump while keeping
all historical v1 records permanently verifiable.

A docket is its entries, in order. An entry is never changed or removed. A
correction is a new entry that names the one it replaces. Everything else
(a docket's title, status, agents, what it waits on) is worked out from the
entries, and can be rebuilt from them at any time.

## An entry

A JSON object, as UTF-8:

| Field | Required | Meaning |
| --- | --- | --- |
| `v` | yes | `1` |
| `docket` | yes | The docket's id, such as `D-12` |
| `kind` | yes | What the entry is: see "Kinds" |
| `at` | yes | When the writer wrote it: RFC 3339, UTC, to the millisecond |
| `actor` | yes | Who wrote it: see "Actors" |
| `body` | no | Text for people: a note, a title, an agent's last message |
| `data` | no | An object whose fields depend on `kind` |
| `blobs` | no | Files the entry names, each as `sha256:<hex>` |
| `replaces` | no | The id of an entry this one corrects or supersedes (a `memory`'s newer version) |

Readers keep fields they don't know and ignore them, so a newer writer's
entries still read.

### Actors

`actor` is an object with `type` and `id`, and may carry more:

| `type` | `id` | More |
| --- | --- | --- |
| `person` | The person's handle | |
| `agent` | `<app>@<node>`, such as `claude-code@studio`, or `claude-code@local` on a hub with no node id | `block` (its Rex pane id; see [runtimes.md](runtimes.md)), `session` (the agent's own session id) |
| `hub` | `hub@<node>`, or `hub@local` | |

The hub fills `actor` in from where a request came from. A caller never
names itself.

On a workspace's shared docket ([teams.md](teams.md)), actors are qualified
by member instead of by host: a person is their handle (`sam`), Sam's hub
is `hub@sam`, and Sam's agents are `codex@sam`. A hub's own dockets keep
its node: `@local` on a hub with no node id, `@studio` once `fleet.node` is
set ([fleet.md](fleet.md)). Entries written before a hub took its node id
keep `@local`; an agent claimed as `@local` before a hub took its node id
and continuing as `@mbp` after is one agent.

Docket ids are `PREFIX-n`. One capital letter is a fleet node's prefix:
`D-12` is the MacBook Pro's, `S-3` the Studio's. Two to ten capitals and
digits are a workspace's (`ACME-12`). The shape alone says which, so a
shared docket is never taken for one of a hub's own.

## The envelope

Each entry is signed in a [DSSE](https://github.com/secure-systems-lab/dsse)
envelope:

```json
{"payloadType":"application/vnd.wheelhouse.entry+json",
 "payload":"<the entry's bytes, base64>",
 "signatures":[{"keyid":"mldsa65:<64 lowercase hex>","sig":"<signature, base64>"}]}
```

- **The signature** is NIST FIPS 204 **ML-DSA-65** (3,309-byte signature,
  default for all new keys) or legacy **Ed25519** (64-byte signature,
  permanently verifiable for historical entries and unrotated keys), over
  DSSE's pre-authentication encoding:
  `"DSSEv1" SP len(type) SP type SP len(payload) SP payload`, where each
  `len` is a byte count in ASCII decimal and SP is one space.
- **Exact bytes.** The writer serializes the entry once and signs those
  bytes. The hub serializes the envelope once, compactly, and stores those
  bytes. Nothing is ever re-serialized before it's hashed or checked, so
  there are no canonical-JSON rules.
- **Base64** is standard base64 with padding.
- **One signature** per envelope: the actor's. A countersign is its own entry.

## Ids, order, and the chain

- **An entry's id** is `sha256` of its envelope's bytes, written
  `sha256:<hex>`.
- **Order.** The hub gives each entry a `seq` within its docket, from 1,
  with no gaps.
- **The chain.** `chain(1) = sha256(Z ‖ id(1))` and
  `chain(n) = sha256(chain(n-1) ‖ id(n))`, where `Z` is 32 zero bytes and
  `‖` joins the raw 32-byte digests. The chain sits outside what the actor
  signs, because actors sign before the hub orders.
- **The head** is the last entry's chain value. Its first eight hex
  characters name the docket's exact state, as in a PR footer:
  `Docket: D-12 @ 9f2c41ab`.

## Keys

Pure **ML-DSA-65** (NIST FIPS 204, Category 3, backed by `aws-lc-rs`) for all
newly created local keys, with permanent dual-verification for legacy
**Ed25519** keys:

- **Compact `keyid` format (72 ASCII chars for both algorithms):**
  - `mldsa65:<64 lowercase hex>`, where the hex is
    `SHA-256("wh-keyid/v1\nmldsa65\n" ‖ raw_1952b_pubkey)`. The 1,952-byte
    raw public key is stored once in SQLite `keys.pubkey` (standard base64)
    and carried in `record/v2` export headers, avoiding 4 KB public-key
    repetition in every DSSE entry. Every verifier asserts
    `PublicKey::keyid() == keyid` before trusting any public key bytes.
  - `ed25519:<64 lowercase hex>` (legacy): the 32-byte raw public key is
    embedded inline (`keys.pubkey` is `NULL`).
- **On-disk `.seed` files (`0600`, written atomically via temp file + rename):**
  - New ML-DSA-65 keys write `mldsa65:<64 hex>\n` (32-byte FIPS 204 seed `ξ`).
  - Existing bare `<64 hex>\n` files load strictly as legacy `Ed25519` and
    are never mutated silently on startup.
- **Inspecting and rotating local keys:**
  - `wh keys status` lists active local keys with their algorithm
    (`mldsa65` vs `ed25519 (legacy)`), compact `keyid`, and creation time.
  - `wh keys rotate [--all | owner | hub | agents]` (owner-gated; excludes
    `exec-control` until Fleet v2 control-key rollover) generates fresh
    ML-DSA-65 keys atomically while preserving all historical `ed25519:`
    rows in SQLite `keys` so `wh verify` keeps passing across mixed-algorithm
    dockets.

The hub holds every local key on its machine:

| Key | Signs |
| --- | --- |
| `owner` | What you say: notes, titles, prompts you give an agent |
| `hub` | What the hub saw: an agent opening, a turn ending, a pane closing |
| `agent-<app>@<host>` | What an agent says through `wh` |

## Marks

Every entry shows how it's known, worked out from its actor and kind:

| Mark | When |
| --- | --- |
| **witnessed** | The hub wrote it: it saw this happen. |
| **checkable** | A `link` or an `observed` read from a source anyone can read again (later). |
| **said** | A person or an agent wrote it, or it rests on another Mac's worker's report (`reported_by`, whatever its actor). True if you trust them. |

## Kinds

These are the kinds the hub folds into a docket's state, and the ones
Verify adds. The protocols write others (`question`, `decision`,
`approval`, `link`, `intent`), each described with its protocol.

| Kind | Writer | `data` |
| --- | --- | --- |
| `open` | any | `protocol` (`agent` or `none`), `title_source` (`pane`, `prompt`, `person`), and for an agent `agent`: `{app, host, block, rex_session, pane, cwd}` (`rex_session` is the Rex session's name) |
| `claim` | hub | An agent is on the docket, or claims it again: `agent` as in `open` (its `block` is the agent's key), `session`, `source` (`startup`, `resume`, `clear`, `compact`, `fork`, `wheelhouse` when Wheelhouse started it, `join` for `wh join`), and `role` and `round` when a protocol or `wh join --role` gives one. A docket has any number of agents, one per pane |
| `note` | person, agent, hub | `via`: `prompt` (you typed it to the agent), `message` (another agent's message, delivered), or absent (a note on the docket) |
| `turn` | hub | An agent's turn ended. `body` is its last message, when its hook sent one. `state` is what the agent reported after the turn (`done`, `idle`), `block` the agent's pane |
| `observed` | hub | Something the hub saw in Rex or accepted from a worker: `what` (`blocked`, `error`, `run`, `adopted_pane`, `check-report`), `kind`, `record`, `block`. Worker-reported `check-report` entries carry `reported_by {worker, label}` and are marked `said` |
| `set` | person, hub | Any of `title`, `title_source`, `status`, `hold`. Done on your word, without evidence: `on: "word"` and `reason` (docs/verify.md). `hold` is the reason it's held, or `null` to resume |
| `release` | hub | One agent left the docket: `block` (its pane) and `reason`. An older `release` with no `block` means every agent left |
| `check` | hub | A witnessed check (docs/verify.md): `name`, `command`, `required`, `repo`, `head` (the commit it ran at), `base`, `dirty`, `patch` (`sha256:` of the diff it covered), `exit` (null when it timed out), `ok`, `ms`, `output` (`sha256:` of its output), `run`, `why`. `blobs` names the output and the patch. `evidence::view` shows both witnessed `check` entries and worker-reported `observed` (`what: "check-report"`, marked `said`) entries without letting a reported check overwrite a witnessed check or satisfy the done rule |
| `verdict` | agent | A checker's judgment of a Build: `role`, `n`, `verdict`, `findings`, `head`, `round`, `independent` (its session and pane differ from the builder's), and the builder's `session` and `block` |
| `standing` | person | A decision made standing for a repo: `repo`, `key`, `question`, `answer`; `body` is the rule as it went into the repo's notes |
| `memory` | person, agent, hub | Something later work on a repo should know (`crate::memory`). `body` is the memory; `data`: `repo` (`owner/name`), `subject`, `summary`, `type` (`convention`, `gotcha`, `decision`, `preference`, `reference`, or Claude Code's `feedback`, `project`, `user`), `cites` (where it comes from: `file@sha`, a PR, a Linear issue, `D-12#4`), `taint` (untrusted input its writer read first), `source` (`{file, sha256}` when imported from a memory folder). `aka`: its writer's other words for it (how someone who hasn't read it would ask), searched but never handed out. Words a model writes for it, and its embedding, are derived and kept off the record. A newer version sets `replaces` to the one it supersedes; `forget: true` with no `body` retires one, with `why`; `accepts` when a person accepts an agent's. Who wrote it sets how far it goes: a person's is accepted; an agent's own is handed out at once, labelled as an agent's; an agent's that replaces an accepted one names it in `proposes` and waits for a person, as does one with `taint` (quarantined). Kept on the repo's memory docket (`Memory: owner/name`) |
| `pen` | hub | Historical compatibility (no longer written by live hubs): recorded when a docket's write pen passed to node `to` under the removed paired-hub model, with `request` (`by`, `on`, `how`) and optional `work` bundle metadata. Historical `pen` entries still fold and verify cleanly |
| `artifact` | hub, agent, person | Something the work made, kept with the docket. `body` is its title. A file: `name`, `media_type`, `size`, `digest` (`sha256:<hex>`, also in `blobs`). A link: `url`, `provider` (`claude`). Also `source` (`review`, `build`, `agent`, `turn`, `you`), `group` (`Round 3`, `Plan`), and per source `round`, `role`, `reviewer` |
| `subagents` | hub | Finished subagents (`done` or `stopped`) captured for an agent turn or pane exit. Unfolded (never alters `DocketState`). `body` is a short count (`1 subagent finished`, `3 subagents finished`). `data`: `app`, `label`, `round`, `session`, `cwd`, `began_at`, `block`, `host`, `subagents` (compact finished subagent objects with clipped words), and `reported_by {worker, label}` when reported by a remote worker (marking the entry `said`). Capped under 48 KiB per entry and split into chunks if a single turn exceeds the budget |

Status is one of `todo`, `in_progress`, `done`, `dropped`.

### On a workspace

A workspace ([teams.md](teams.md)) has two more kinds of record, both in
this format and checked the same way, ordered by the workspace hub:

- **The member log** (`ACME-0`): `workspace`, `invite`, `join`, `key`,
  `role` and `remove`. Every hub folds it to the roster and checks each
  entry against its rules; teams.md has the table.
- **Shared dockets** (`ACME-1`, `ACME-2`, …): the kinds above, plus:

| Kind | Writer | `data` |
| --- | --- | --- |
| `share` | person | Always entry 1. `owners` (the sharer alone), `title`, `status`, `protocol`, `intent` (its body). When a local docket was shared: `local` (`D-12`), and its `head` and `entries`; the history stays on the sharer's hub |
| `people` | person | Who's on the docket: `handle`, `role` (`owner` or `member`), `action: "remove"` to take them off; or `answer` (`owners` or `members`) for who answers its agents' questions |
| `trust` | person | `teammate`: whose agents' messages go into the writer's panes without asking (`on: false` to ask again); `private_prompts`: whether the writer's prompts on it are kept back |

On a shared docket, a message (`note` or `question` with `message`) can
carry `team_to`: `[{member, block, pane}]`, the teammates' agents it's
for; an answer carries `answers`: the id of the entry it answers, the
same on every hub. An approval, a blocked prompt, and (for someone keeping
them private) a prompt carry no text: `data.private` is the `sha256:` of
the full text, kept only on the writer's hub.

A local docket that was shared gets a `set` with `shared_as`
(`ACME-31`), and its record here ends there.

## Files

An entry's `blobs` names files by `sha256:<hex>` of their exact bytes. The
hub keeps each file once, in its store's `blobs` table, under that hex. The
signature covers the digest, so the record pins the bytes: a changed file
no longer matches, and a lost one is missing. A file is at most 25 MB.

## Rebuilding a docket

Applying entries in order, from nothing:

- `open` sets the title (its `body`), the protocol, the status
  (`in_progress` for an agent, otherwise `todo`), and the first agent.
- `set` changes what it names. Done with `on: word` notes the reason it
  closed on; `hold` holds or resumes.
- `check` is that check's latest result.
- `claim` adds its agent, by pane, or updates the one on that pane
  (its session; its role, when the claim gives one). An agent that had
  left is on again.
- `note` with `via: prompt` counts a prompt and is the last prompt.
- `turn` counts a turn and is the last turn.
- `release` marks its pane's agent as left, or every agent when it names
  no pane. The docket is released when no agent is left on it.
- On a shared docket, an agent is its member's (`hub@sam` claimed it) and
  is told apart by member and pane together: a `claim` or `release` from
  Sam's hub never touches Jordan's agents.
- `share` sets the title, status, protocol, intent and owners; `people`
  adds, moves or removes someone (a member joining a docket they're on
  already changes nothing).
- Of the agents on it, the docket's `agent` (and `session`) is the one
  most recently active: its last claim, or the last entry that names its
  pane (`data.block`, or an agent actor's `block`). With none on it, the
  last to be active. A record with one agent folds as it always did.
- `pen` (historical compatibility) sets who wrote the docket from that entry
  on: `to`, who passed it, at which entry, and when.
- Every entry moves `updated_at` and the head.

The hub keeps each docket's folded state as a copy, for speed. Each copy
says which fold made it. When the fold changes (a release of the hub that
reads more from the same entries), the hub folds those dockets again at
start, and so it does for any copy an older build saved. A docket whose
entries don't read keeps its copy, is named in the log, and doesn't stop
the hub: `wh verify` says what's wrong.

## Checking a docket

`wh verify` checks, for every entry in order:

1. `seq` runs 1, 2, 3, … with no gaps.
2. The id is the sha256 of the stored envelope bytes.
3. The chain value follows from the one before.
4. The envelope's `payloadType` is the entry type above, and its one
   signature checks against a known key.
5. The payload is an entry for this docket.
6. Every file an entry names is kept, and (in the full check: `wh verify`,
   the app's record view) its bytes hash to the digest.
7. For historical records written under the removed paired-hub model
   (`F-0` roster, `pen` entries, or multi-prefix `D-`/`S-` strands), each
   entry was signed by a key of the node holding the docket's pen at its
   place, and each `pen` passes it to a node named on `F-0`.

A changed byte fails 2 (or 4, if the id was recomputed). A removed or
reordered entry fails 1 or 3. A changed or lost file fails 6.

What a passing check means: since each entry was written, nothing in it has
changed, nothing was removed, added in between or reordered, each was signed
by the key it names, and each file is as it was. It doesn't mean an entry is
true: its mark says how it's known. Historical docket records carrying older
`herdr:*` block ids, `F-0` fleet logs, `pen` entries, and multi-prefix
`D-`/`S-` records still fold and verify cleanly with `wh verify`, even
though the live Herdr runtime and paired-hub sync have been removed.

## Export

`wh export D-12` writes JSON lines that check without the hub:

- When every exported key is legacy `ed25519:`, the header emits
  `"wheelhouse": "record/v1"`:

```
{"wheelhouse":"record/v1","docket":"D-12","keys":[{"keyid":"ed25519:…","name":"owner"}]}
{"seq":1,"id":"sha256:…","chain":"…","envelope":"<the envelope's exact bytes, as a JSON string>"}
```

- When any exported key is `mldsa65:` (pure ML-DSA-65 or mixed
  Ed25519+ML-DSA-65 after rotation), the header emits `"wheelhouse": "record/v2"`
  and includes `"alg": "mldsa65"` and `"pub": "<1,952-byte pubkey, base64>"`
  on each ML-DSA-65 key entry:

```
{"wheelhouse":"record/v2","docket":"D-12","keys":[{"keyid":"mldsa65:…","name":"owner","alg":"mldsa65","pub":"<base64>"}]}
{"seq":1,"id":"sha256:…","chain":"…","envelope":"<the envelope's exact bytes, as a JSON string>"}
```

`wh verify --file D-12.jsonl` accepts both `record/v1` and `record/v2`
exports offline, checks `PublicKey::keyid() == keyid` for every header key
before trusting it, and verifies every entry's id, chain, and signature.
