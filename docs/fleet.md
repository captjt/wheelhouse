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
