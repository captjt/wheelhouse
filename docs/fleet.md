# The fleet: one hub per Mac

Wheelhouse can run a hub on each of your Macs (the MacBook Pro and the
Mac Studio), with no hosted database between them. The design and its
phases are in the Claude Doc *Wheelhouse Fleet: specification*, attached
to D-548. This page is what's built so far: **phase 2, node ids and docket
prefixes.** Pairing, replication and one Inbox across Macs come later.

Until a Mac's hub has its own node id and prefix, don't start a hub there:
keep it a Rex host of the other Mac's hub (phase 1). An unpaired hub with
no node id writes `D-1` and `@local`, which clash with the MacBook Pro's.

## Who a hub is

Two settings, in `settings.json` (Settings → Hub):

| Key | Example | Meaning |
| --- | --- | --- |
| `fleet.node` | `studio` | This Mac's node id. 2 to 12 lowercase letters and digits, starting with a letter: `mbp`, `studio`. Never the hostname, and not `local`, `hub`, `me` or another word Wheelhouse uses |
| `fleet.prefix` | `S` | The capital letter this Mac numbers its dockets under: `D` on the MacBook Pro, `S` on the Studio. Unset means `D`. Never `F`: that's the fleet log's (`F-0`, phase 3), and a node numbering `F-1` would make `F-` mean two things |

A new Mac's hub (a store with no dockets yet) names both, so it can't start
as `D-` by leaving its prefix out. Write them before its first start, as
its first docket fixes its prefix for life:

```sh
mkdir -p ~/.config/wheelhouse
printf '{"fleet": {"node": "studio", "prefix": "S"}}\n' > ~/.config/wheelhouse/settings.json
wh up
```

On a hub that's running, `wh settings set fleet.node mbp` (or Settings)
saves them; they take effect when it starts again (`wh down && wh up`, or
the LaunchAgent's restart). Saved settings that name another prefix than
the one it runs under hold it from opening any docket until then. Once
the hub has run under a node id, it keeps the node id and prefix in its
store (meta `fleet_node`, `fleet_prefix`) and Settings shows both
read-only.

**Neither set** is a hub as every hub was before the fleet: it numbers
`D-` dockets and signs as `hub@local` and `claude-code@local`. Nothing
changes for it.

**Both set**, the hub numbers its dockets under its prefix (`S-1`, `S-2`)
and names itself by its node in every entry it signs from then on:
`hub@studio`, `claude-code@studio`, `codex@studio`. A bare number is the
hub's own: on the Studio, `wh show 12` is `S-12`, as are `@12` in a message
and `12` in the shell's completion.

## On the MacBook Pro

The MacBook Pro keeps `D` (its prefix unset means `D`), and takes the node
id `mbp`:

```sh
wh settings set fleet.node mbp
wh down && wh up
```

Its record is unchanged: every entry already signed stays byte for byte,
keeps verifying, and keeps its `@local` actors. Until pairing nothing tells
one node from another, so an agent claimed as `claude-code@local` and
working on as `claude-code@mbp` is one agent.
Numbering goes on from the last `D-` docket. PR footers
(`Docket: D-12 @ 9f2c41ab`) and `D-12#4` references keep their meaning.
New entries are `hub@mbp` and `claude-code@mbp`.

Its keys don't change either. A key file's name
(`~/.local/state/wheelhouse/keys/agent-claude-code@local.seed`) is this
Mac's label for its key, never compared with the actor an entry names: the
same key signs `claude-code@local` before and `claude-code@mbp` after, as
it already signs `codex@sam` on a workspace's shared docket. No key is
made, renamed or retired when a hub takes its node id; pairing (phase 3)
binds each key to its node on the fleet log.

## A hub's identity is for life

The ids go inside what entries sign, so a hub won't start, and Settings
won't save a change, when they disagree with what its store already holds:

- `fleet.prefix` without `fleet.node`; or `fleet.node` without
  `fleet.prefix` on a store with no dockets yet (a new Mac's must name it).
- A node id or prefix that isn't one, or a node id that's a handle on this
  hub's Teams workspace roster when it takes it (its agents would read as
  that teammate's). A teammate who joins later with that handle doesn't
  stop the hub (see below).
- Another node id than the one the store was first run under (it's kept
  in the store's `meta` as `fleet_node`), or none at all once it had one:
  a hub that signed as `hub@mbp` never goes back to `@local`.
- A prefix other than the one it was first run under (`fleet_prefix` in
  `meta`, kept before its first docket), or than its dockets are numbered
  under: a store with
  `D-` dockets won't start as `S`. On a Mac that once ran a hub by mistake,
  set its state folder aside first
  (`mv ~/.local/state/wheelhouse ~/.local/state/wheelhouse.pre-fleet`).
- `fleet.peers` (phase 3) without a node id and prefix.

The hub says why in its log (`wh logs`) and exits, naming the setting and
what the store holds: `fleet.prefix is S, but this store's dockets are
numbered under D- (614 dockets)`. A `settings.json` that
doesn't parse is read as no fleet settings on a hub from before the fleet
(no node id, `D-` dockets), and stops any other: one with a node id, or a
new one that can't tell its prefix.

## Docket ids

A docket id is `PREFIX-n` in one spelling: no leading zero, at most nine
digits.

| Id | Whose |
| --- | --- |
| `D-12` | A fleet node's: one capital letter, the MacBook Pro's `D` |
| `S-3` | The Studio's |
| `ACME-12` | A Teams workspace's shared docket ([teams.md](teams.md)): 2 to 10 capitals and digits |
| `ACME-0` | That workspace's member log |

A fleet prefix is one letter and a workspace's at least two, so the shape
alone says which: a shared docket is never taken for one of a hub's own,
and the record's fold never reads a node (`@studio`) as a teammate.
Everything that meant "starts with `D-`" now means "has this hub's
prefix": writing, calls, sharing a docket with the team, Build's
`wh build start S-12`, and which ids the apps link in text.

`GET /api/fleet` says who a hub is: `{"node": "studio", "prefix": "S",
"suffix": "studio"}` (`node` is null and `suffix` is `local` on a hub with
no node id). `/api/state` and `/api/status` carry the same as `fleet`.

## Strands: how the store keeps the record

A docket is its **strands**: a strand is one docket's entries from one node,
today's v1 chain exactly (`docs/record.md`), and only that node's hub
appends to it (Spec: Record). Until two Macs write one docket (phase 6),
every docket has one strand, its home node's: `D-12`'s is the MacBook
Pro's, `S-3`'s the Studio's. A store refuses a second node's entries on a
docket it holds, and a hub never appends to a docket held as a peer's.

The store keys each entry (docket, node, seq), and numbers every entry it
stores, its own or a peer's, in a **journal**: its own gapless count, in
the order they were stored. A peer follows this hub by journal number
(`/fleet/v1/changes?after=N`). A number is never given twice, even when an
entry is dropped. Each store's journal has an id (meta `journal_id`), so a
peer can tell a journal that started again from one it knows.

| Column | Meaning |
| --- | --- |
| `node` | The strand's node: whose hub ordered the entry. This hub's own is its node id, or `local` on a hub that has none; the first start under a node id moves `local` to it |
| `journal` | This store's number for the entry, set as it's stored (a trigger, `entries_place`) |

An entry's address is still `D-12#4`: the fourth entry of D-12's home
strand. PR footers (`Docket: D-12 @ 9f2c41ab`), memories' cites and
`D-12#4` references keep their meaning, byte for byte.

A docket's agents are keyed by node, block and member in the fold: two
Macs' panes with the same block id are two agents, and a hub treats only
its own node's as its own (to track, release, message or approve). The
node is the strand's, so an agent claimed as `@local` before the hub took
its node id is the same agent after.

### The migration

The first start of this build on a store from before strands makes
`entries` again keyed (docket, node, seq), in one transaction: each entry
keeps every byte, its seq, id and chain, goes on this hub's strand, and is
numbered in the order it was stored. Every docket is folded again once
(fold v4). Before it does, the hub keeps a whole copy of the store beside
it, once: `~/.local/state/wheelhouse/wheelhouse.db.pre-strands`. On a copy
of the MacBook Pro's store (31,895 entries, 626 dockets) it took 2.5 s
from start to answering, and `wh verify` gave the same head for every
docket before and after.

### Rolling back

A build from before strands still runs on a migrated store. Its appends
name no node and no journal number; the store gives them this node's
strand and the next number (`entries_place`), so they land where this
build would have put them, and a peer that follows later misses none. It
reads every docket's entries as one chain, which is right while each
docket has one strand. What it doesn't do: follow a peer or serve one
(`/fleet/v1` is new), or verify a peer's dockets (it doesn't know the
fleet's keys; its own still verify). So before rolling back a paired hub,
unpair it (`wh fleet leave --drop`: it forgets its peers and drops their
strands), then install the older build. To go back to the store exactly as
it was, stop the hub and put `wheelhouse.db.pre-strands` in place of
`wheelhouse.db`: anything written since is lost on this Mac.

## Every table, classed

Replicating the record doesn't replicate what a hub keeps beside it. Every
table a hub's store has is one of three (Spec: Agents, controllers and
moving work, "Working state off the record"):

- **On the record**: signed entries and the files they name. The only
  thing that crosses to a peer.
- **Derived**: worked out from the record, or from this Mac's own files,
  and made again from them on each node. Never sent.
- **Node-local**: this node's own by design. Never sent, never taken from a
  peer.

| Table | Class | Fleet rule |
| --- | --- | --- |
| `entries` | On the record | Each docket's strands. Served to a peer under `fleet.serve`; a peer's taken in only after admission |
| `blobs` | On the record | Files an entry names, served only when a served entry names them. A staged image no entry names yet stays here |
| `dockets` | Derived | Each docket's state, folded from its entries on each node |
| `memory` | Derived | The memory projection, folded from memory entries on each node |
| `memory_fts` | Derived | The projection's search index |
| `memory_alt` | Derived | Other words a model wrote for a memory, on this Mac: made again here for a copied one |
| `memory_vec` | Derived | Embeddings made on this Mac: made again here for a copied memory |
| `memory_log` | Node-local | What this hub handed its agents |
| `meta` | Node-local | This node's settings in the store: node id and prefix, docket count, journal id, memory dockets by repo, controllers' switches |
| `keys` | Node-local | This node's own keys by name. The fleet's keys are on F-0's roster |
| `messages` | Node-local | Message numbers and delivery. The content is on the record; the entry id is the shared name |
| `prompt_queue` | Node-local | Prompts queued for this node's panes: they stay with the pane's node |
| `push_subs` | Node-local | Web Push subscriptions: only the phone origin's matter (phase 5) |
| `review_prs` | Node-local | Review's working state per PR: with the controller's node, on the record before controllers move (phase 7) |
| `build_tasks` | Node-local | Build's working state per task: with the controller's node, on the record before controllers move (phase 7) |
| `team_outbox` | Node-local | Entries signed for a Teams workspace, waiting to be ordered |
| `staged_images` | Node-local | Images put up and not sent yet |
| `usage` | Node-local | Token use per transcript on this Mac; a daily roll-up entry makes it add up across Macs (phase 7) |
| `entries_journal` | Node-local | This store's last journal number: its own count, never a peer's |
| `fleet_peers` | Node-local | Each peer and the cursor into its journal: disposable, made again from its inventory |
| `fleet_halted` | Node-local | A peer's strand this hub stopped following (a fork), and why |
| `fleet_writes` | Node-local | Each time this hub would have written to a peer's docket: the count phase 6 is decided on |
| `fleet_servers` | Node-local | Runtime servers and the node each belongs to: a hub touches only its own |

The code holds the same list (`src/fleet/tables.rs`): a test fails on a
table nobody classed, or one this page classes otherwise, and a hub logs
any it finds at start. Only `entries` and `blobs` are ever served, and what
a peer sends goes only into `entries` (and the files those entries name);
the rest is folded here from them.

## What isn't built yet

Pairing (`wh fleet init`, `join`, `add`) and the fleet log `F-0`;
`fleet.peers`; following another Mac's dockets; the `after` field; and
keying a docket's agents by node in the fold (`src/record/fold.rs`,
`join`). Until phase 3, no hub holds another Mac's entries, and `@local`
and `@mbp` are one node, so an agent claimed before the switch stays one
agent after it.

A teammate who joins a Teams workspace later with a handle equal to a
node id is read by docket shape everywhere it matters (the fold, the apps,
who kept an image), so their agents are never taken for this Mac's, nor
this Mac's for theirs.
