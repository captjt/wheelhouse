# The fleet: one hub per Mac

Wheelhouse can run a hub on each of your Macs (the MacBook Pro and the
Mac Studio), with no hosted database between them. This page is the
design, and what's built of it: node ids and docket prefixes (phase
2), pairing two hubs, each following the other, read only (phase 3),
memory from either Mac (phase 4), one Inbox and answers across Macs, with
the phone through one of them (phase 5), the pen, which moves the
writing of one docket, its work with it (phase 6), Review and Build's
intake on either Mac, moved by hand (phase 7), and one app on the phone
(phase 8). A third Mac comes later. The user's guide is on
getwheelhouse.dev, under "Fleet" (`site/src/content/docs/fleet/`).

This page is about paired hubs. A fleet's other half, the Studio as a
control plane with other Macs enrolled as its workers, runs and their
placement, and the publisher, has its own design; the guide covers it in
"Add a Mac as a worker" and the pages after it.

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
- A store that was paired (it has peers, in `fleet_peers`) without a node
  id, or with a node id or prefix its node on the fleet log `F-0` doesn't
  have, or with peers but no fleet log.
  Peers aren't a setting: pairing keeps them in the store.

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

A docket is one v1 chain (`docs/record.md`), numbered by its **home**: the
node whose prefix it has, which writes its #1 (`D-12` is the MacBook
Pro's, `S-3` the Studio's). One node writes it at a time: the one holding
its **pen** (see "The pen"), its home until the pen is passed. A **strand**
is the entries of one docket one node wrote; a docket whose pen never
moved has one, its home's. A store takes a peer's entries on a docket only
while the pen is that peer's, and a hub appends only where it holds it.

The store keys each entry (docket, node, seq), and numbers every entry it
stores, its own or a peer's, in a **journal**: its own gapless count, in
the order they were stored. A peer follows this hub by journal number
(`/fleet/v1/changes?after=N`). A number is never given twice, even when an
entry is dropped. Each store's journal has an id (meta `journal_id`), so a
peer can tell a journal that started again from one it knows.

| Column | Meaning |
| --- | --- |
| `node` | The node whose hub wrote the entry (it held the pen). This hub's own is its node id, or `local` on a hub that has none; the first start under a node id moves `local` to it. It says who wrote an entry, never whose the docket is: that's its prefix |
| `pen` | On a `pen` entry, the node it passes the pen to |
| `journal` | This store's number for the entry, set as it's stored (a trigger, `entries_place`) |

An entry's address is still `D-12#4`: the fourth entry of D-12's chain,
whichever Mac wrote it. PR footers (`Docket: D-12 @ 9f2c41ab`), memories' cites and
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

### If the migration fails

The migration checks that every entry was copied and that each docket's
entries were stored in order. If either check fails, the whole
transaction is rolled back, and the store is exactly as it was. The hub
then logs once, plainly, what failed. It notes it beside the store
(`wheelhouse.db.strands-failed`, which `wh doctor` shows) and does not
start. Under the LaunchAgent it stays waiting rather than exiting, so
launchd doesn't start it again every 10 seconds to fail the same way.
`wh down` stops it. A build from before strands runs on the store as it
is: install one, and report what the log says. On a copy of the MacBook
Pro's store with one entry moved out of order, the build before strands
started on it, verified all 626 dockets and appended to one.

### The copy from before strands

`wheelhouse.db.pre-strands` is the whole store as it was before its
strands, about 150 MB on the MacBook Pro, kept once and never updated.
It's only for putting the store back exactly as it was, losing anything
written since. A build from before strands runs on the migrated store
anyway (below), so the copy is safe to delete once this build has run and
`wh verify` passes. `wh doctor` reminds you it's there, with its size and
age.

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
dockets), then install the older build.

Once a pen has moved, an older build reads that docket's chain as the
home's alone. On a Mac that only read the docket meanwhile, it starts and
refuses writes on it, and its `wh verify` reports the docket as failing (an
entry where it expects one of its own, signed by a key it doesn't know). On
a Mac that wrote another Mac's docket under its pen, it doesn't start: it
counts that docket as one of its own, numbered under the other prefix, and
says so, writing nothing. Nothing is lost either way, and upgrading again
folds each docket as before. To go back to the store exactly as
it was, stop the hub and put `wheelhouse.db.pre-strands` in place of
`wheelhouse.db`: anything written since is lost on this Mac.

## Pairing

Two hubs, each with its node id and prefix, become a fleet in three
steps. Nothing is shared between them before the last, and you check
the other Mac's identity yourself, on its screen.

1. **`wh fleet init`**, once, on the Mac that holds the fleet's root key
   (the MacBook Pro). It makes the root key
   (`~/.local/state/wheelhouse/fleet/root.seed`, 0600) and the fleet log
   `F-0`: the fleet's id and name, this Mac as a node, and its keys. `F-0`
   is ordered on that Mac's strand, and every entry on it after the first
   is signed by the root key.
2. **`wh fleet backup-root FILE`**, on the same Mac, before any Mac is
   added (`wh fleet add` refuses until it's done). It seals the root key
   under a passphrase of 12 characters or more (scrypt, then
   XChaCha20-Poly1305) into FILE. Keep FILE off both Macs. Restore it once
   on the other Mac with `wh fleet restore-root FILE --check`: it says
   whether it opens and which key it is, and writes nothing. Without
   `--check`, it puts the key back only on the Mac that orders `F-0`
   (one whose `root.seed` was lost), and refuses on any other: see
   "Losing the Mac that holds the root".
3. **`wh fleet join --url https://<this Mac>.<tailnet>.ts.net`** on the new
   Mac prints a pairing code and six words: the fingerprint of its node id,
   prefix and keys. **`wh fleet add studio --prefix S --url
   https://<root Mac>.<tailnet>.ts.net`** on the root's Mac asks for the
   code, fetches the new Mac's keys with it, and asks you to type the six
   words *as the other Mac's screen shows them*. The root's Mac never
   shows them, nor gives them to anything that asks its API: a person reads
   them off the joining Mac. When they match, it writes
   the new node and its keys to `F-0` and hands the new Mac the log.

The code is `whpair1.<secret>.<url>`. Every pairing call, and its answer,
carries an HMAC of its path and body under the secret, so neither Mac
trusts what came back without it. The code is good for 30 minutes, for one
add, and for 20 wrong tries; it lives only in the joining hub's memory, so
it's gone if that hub restarts. A prefix or node id already on `F-0`, a
code that's wrong, spent or out of date, or six words that don't match
are refused, and nothing is written.

The peers' addresses are kept in the store (`fleet_peers`), not in
settings. Each hub answers peers on `/fleet/v1` through the tailnet
listener (`wh web --publish`), which answers only the Mac's own Tailscale
user: **both Macs must be logged in to Tailscale as the same user.** Until
the hub knows that user it answers 503 ("doesn't know its owner yet"): a hub
that starts before Tailscale (a reboot, a power cut) asks `tailscale status`
every 10 seconds, each ask cut off after 10, so it answers within about 20
seconds of Tailscale coming up, without a restart. Once known, it's read
again every 2 minutes.

## What each Mac serves

`fleet.serve` (Settings → Hub) says which of this Mac's dockets its peers
copy. Unset, it's `memory:*`: every repo's memory, and nothing else.
Empty (`[]`), only `F-0` goes. Everything (`*`), or a repo's review
dockets, go only when you name them.

| Pattern | Serves |
| --- | --- |
| `*` | Every docket this Mac numbers (its prefix's: never a Teams workspace's it keeps a copy of) |
| `memory:*` | Every repo's memory docket |
| `memory:owner/name` | One repo's memory docket |
| `owner/name`, `owner/*` | That repo's memory docket, its review dockets, and its agents' dockets (by the repo of the agent's folder on this Mac) |

A work repo's review dockets go only once you name them: an employer may
say where its code and its review text may live, and a pattern names
exactly what leaves this Mac. `memory:*` covers a work repo's memory too;
where a policy says otherwise, name the repos instead
(`memory:you/side-project`).

An agent's docket names no repo on the record. `owner/name` serves it
by the repos of the folders its agents worked in on this Mac: every
folder, of every agent it had, on it now or not, each folder's repo
served. Each folder's git remote is read off the hub's lock, and read
again every 10 minutes, so a remote that moves (`git remote set-url`, a
clone of another owner's repo in its place, a folder that becomes a
repo) moves what's served. Each docket's folders and each folder's repo
are kept in the store, so a hub that starts again serves the same at
once. Until every folder's repo is known, nothing of the docket goes:
not its entries, its asks, its Inbox items or its pushes. A folder that
isn't a git repo, a repo with no `owner/name` remote, or a folder on
another machine (a Rex host's) is served only by `*`. An agent that
joins from a work repo's folder, or an agent that moves there, stops
the docket being served from that moment, and it stays so after the
agent leaves or moves back: what it did there is on the docket. `wh
fleet repos --mine OWNER` lists this Mac's open dockets by repo, yours
apart from the rest, and which are served now, to choose from. A Mac serves only its own strand, never what it
holds of a peer's, and only the files a served entry names. A change to
`fleet.serve` takes effect at once; a peer asks for what it hasn't got
from its inventory.

## Following

Each hub runs one loop per peer:

- **`hello`**: the peer's fleet id and node id are checked against `F-0`,
  its clock is compared (and the difference kept), and its build: a
  different fold or memory version is shown in Attention; a different
  protocol stops following until both run the same build.
- **`changes`**: a long poll (25 s) for what the peer has written after
  this hub's cursor into its journal, in pages of up to 8 MB.
- Each page is checked before anything is written: shapes and sizes, then
  every entry's signature, off the store's lock, against the keys `F-0`
  says that node had at the entry's time, with the role its signer had
  (an owner key signs as a person, a hub key as the hub, an agent key as
  that agent; claims, turns, releases and checks are the hub's). An entry
  must be on the strand of the node whose prefix its docket has, signed by
  that node's key, under that node's name (`hub@studio`). Then the page
  goes in as one transaction, and the cursor moves.

Requests between hubs are signed by the sender's hub key over the fleet
id, the receiving node, the method, the path and query, the time and the
body's hash. A request more than 5 minutes off the receiver's clock, a
replay of one seen, or one signed by a key that isn't another node's live
hub key on `F-0` is refused. A clock that far off is said in Attention,
with how far, on both Macs; nothing is lost, and following catches up
once it's right.

What goes wrong, and what the hub does:

| Case | What happens |
| --- | --- |
| An entry it holds already, the same bytes | Dropped |
| A gap: the next entry isn't the next of that strand | That strand is fetched again from what it holds (`/fleet/v1/strands`) |
| A gap in `F-0` | Nothing of that page goes in until `F-0` is whole |
| A fork: another entry where one is held | That strand stops, shown in Attention (`fleet_halted`), and nothing more of it goes in, from that page either; the rest is followed. `wh fleet follow DOCKET NODE` follows it again, from what it holds |
| A fork in `F-0`, or the peer's `F-0` went back | `F-0` is never stopped or skipped: every pass with that peer fails, said in Attention, and nothing more is taken from it until it's put right (see "The fleet log forked") |
| A lost cursor: past the peer's head, or a new journal (its store made again) | Repaired from the peer's inventory: each strand from its head here |
| A store with nothing of the peer's | A cold seed, page by page through `changes` |
| An entry out of shape: over 256 KB, on no docket of the peer's, a chain that isn't hex | That strand stops, said in Attention; the rest of the page goes in |
| Signed by a key `F-0` doesn't name yet (a new app's agent key on a Mac that doesn't hold the root) | That strand waits, said in Attention. Once `wh fleet add` again on the root's Mac names the key, it's followed on from what's held, by itself |
| Signed by a key, or a node, `F-0` has revoked | Nothing more of it is taken in, whatever time the entry says (it's the signer's word). What was taken in before stands, and verifies |

The cursor is disposable: `fleet_peers` can be emptied and the next pass
repairs from the inventory. `wh fleet` shows each peer: whether it's
reached, its clock, its cursor, what taking its entries in has cost, and
the strands stopped. `wh fleet sync` asks every peer now.

On a re-signed copy of the MacBook Pro's record (31,895 entries, 42 MB),
two hubs on one Mac seeded it cold in 3.8 s from `wh fleet add` to every
head matching: 1.3 s checking signatures and hashes, 0.7 s writing,
fsync and folding included; `wh verify` on the copy took 2.1 s. The target
is 3 minutes.

## Read only

A hub never writes to a docket whose pen another Mac holds: another Mac's
docket, unless its pen was passed here, or one of its own whose pen is
there. Every way in that would (a set, a status, a claim, a check, a call,
a build) is refused with the Mac named, and counted (`fleet_writes`).
What looks for a docket to write to (a PR's review, a Linear issue's, a
call's proposals) looks only at this Mac's own. Where that skips a write
another Mac's docket would have had, it's counted too, as `skipped`: a
PR's review that's on the other Mac's docket (Review opens one here),
an issue opened again from Linear whose docket is there, and each change
to a Linear issue the other Mac's docket follows (read by the poll, once
a change; nothing is written). A call's proposals and memory dockets
aren't counted: neither names a write the other Mac's docket missed.
Nor does a hub write an
entry over 256 KB anywhere, as its peer wouldn't take it: a long text goes
as an attached file.

Two things reach the other Mac instead, live:

- **A note** on a peer's docket goes to that Mac's hub, which writes it.
- **A message** to a pane on the other Mac (`studio/<pane>`) or to a
  docket's agents there (`@S-3`) goes to that hub to deliver.

A peer may write only those two: a note on a docket this Mac serves it,
and a message to the agents on one of those dockets, or to a pane by name
that's on one, never to you (`me`) or further. A pane that isn't there,
or isn't on a served docket, answers as an unserved docket does, so a peer
can't learn this Mac's pane names. The receiving hub writes either as
itself (a `hub` entry), never with its owner key: who wrote it on the
other Mac (you, or an agent and its app) is that Mac's word, kept in the
entry's data (`by`) and said in its text ("from an agent (claude-code) on
studio").

A message from the other Mac is from that Mac here (`studio/<pane>`), so
a reply to it (`wh reply N`) goes back to it, live: to the pane that sent
the message, or to you if you did. Each Mac numbers messages its own way;
what both name is the entry the receiving hub wrote of it, which it says
when it takes the message. The Mac that sent one keeps which of its panes
sent it, by that entry, for 30 days (`fleet_sent`). A reply from the
other Mac must name one of those entries, and goes only to that pane,
while it's still an agent's on the docket it sent it from, served to
that Mac, or to you. A pane that's another docket's agent now never
gets it.
Anything else is refused, the same way as an entry that doesn't exist,
so a peer can only answer what it was sent: at most 5 replies by one
message, and at most 20 messages, replies and lines typed in a minute
from one Mac into this Mac's panes. A message or reply with anything in
it that doesn't show is refused. The first pane kept for an entry stays
its pane: a peer naming that entry again moves nothing. A reply to you
lands in your Inbox from that Mac (its address names it, as
`mbp/agent`), on no docket of this Mac's: read it here, and answer it
on that Mac. A reply to it from here is refused, saying so. The reply is
written on both records: by the hub that delivers it, and by the one it
was sent from, once the other took it. While the other Mac is asleep, a
reply fails at once, like any message, and nothing is written on either.
One the other Mac took and then didn't answer may be there: it's written
here as perhaps delivered (status `maybe`), so it never vanishes from
both, and you look on the other Mac before sending it again.

A file an entry names goes to a peer only with a docket it's served, and
only when one of that docket's entries names it among its files
(`blobs`): a digest written in a note's text sends nothing. Each such request is
remembered in the store for its window (`fleet_seen`), so a replay is
refused even after a restart.

When that Mac's hub isn't reached, you're told it's asleep and nothing is
written; that's counted too. `wh verify` on each Mac checks the other's
dockets against `F-0`'s keys, and `F-0` itself against the root key.

## Whose panes

A Mac in the fleet runs its own hub, so its panes are its own. Each hub
keeps where its Rex is reached and its own host names (its tailnet name,
`<LocalHostName>.local`) in `fleet_servers`, and says them in `hello`.
Where its Rex is reached comes from Rex's `server.status`: its listeners'
hosts and its tailnet node (`tailscale.dns_name` and the HTTPS URL's
host), which is what the other Mac's `rex hosts` reaches it by. A
peer then:

- lets go at once of a Rex host reached at one of them, even one still in
  `rex hosts` from phase 1, and doesn't list it to start agents on;
- leaves Herdr machines reached at those names out of what it follows, so
  it never hooks, approves or pastes into their terminals.

So a docket of the other Mac's has no panes here. Its hub tells this one
what its agents are doing (see "Answering from the other Mac"), and only
it acts on them. This Mac shows the docket and its record, read only, and
a note on it goes to that Mac live.

A hub learns its own names a moment after it joins, and again when its Rex
or tailnet name changes, so a `hello` can name fewer than it has: its
`presence` says a mark of the names it has now (`servers_v`), and a peer
whose `hello` from it says another asks `hello` again, at most once a
minute.

`fleet_servers` is kept, so a hub that starts again stays off them before
it hears from its peer. A name a hub has as its own is never taken from it
by a peer's word. A peer can only make this hub keep off a server, never
act on one.

## Answering from the other Mac

Each hub tells its peers what the agents on the dockets it serves them are
doing (`/fleet/v1/agents`): the prompt one waits on, a failure, a turn
finished. The peer asks as a long poll, which answers as soon as that
changes. The other Mac shows them with those dockets: in its Inbox, on the
docket, as a Mac notification and a push to your phone, while rex-inbox
runs too (it sees only this Mac's). At most 5 from one Mac in 30 seconds,
with a budget of their own, so they never crowd out this Mac's; one held
back is said when there's room, while it still waits. Each prompt is said
once, even across a moment the other Mac couldn't be reached. Each is
checked as it comes in: only that Mac's own dockets that this one holds.
Its words are shown as text only; a prompt with anything hidden in it, or
over 64 KB (shown cut), isn't answered from here. While the Mac that runs
them is asleep, they aren't shown.

A memory docket is never one of them, even when it's served (the default
serves every repo's): serving memory serves its record, not an agent that
joined it.

Approving, denying, picking a question's answer, reading the pane and
typing into its agent stay with the hub of the Mac that runs it. From the
other Mac they're sent to that hub live (`/fleet/v1/answer`), and only
when it takes them: `fleet.answer` (Settings → Hub) names the Macs that
may, and it's empty unless you set it. Until then the other Mac refuses
them and says how ("S-4 is studio's: its agents run there … To answer them
here too, add mbp to fleet.answer in studio's settings"), and shows its
prompts without Approve or Deny.

The hub that runs the agent checks an answer as it checks one from its own
app, and more:

- **From a Mac it names**, signed by that Mac's hub key, and taken once:
  the same request again is refused, after a restart too (`fleet_seen`).
- **Once per press, and only for 30 seconds.** Every answer that acts
  (approve, deny, a question's answer, a message typed in) carries a
  nonce and when it expires. The app makes the nonce for each press; the
  hub makes one when an app doesn't. A nonce this hub has taken from that
  Mac in the last day is refused, whatever came of it then, after a
  restart too, whatever expiry it carries the second time.
  So the same press, sent again or replayed, goes in once at most. A new
  press is a new answer: after "can't say whether it went in", look at
  the pane before pressing again. An approve, a pick or a reply is
  refused anyway once its prompt, question or message was answered; only
  a message typed in could go in twice. The answer expires at most 30
  seconds after its hub sent it, and never more than 30 seconds after the
  hub that takes it got it, by that hub's clock; it's checked again right
  before a key goes in. A sender whose clock is more than 30 seconds
  ahead is refused too, since its answer would stay good longer: late
  means late on the clock of the Mac that runs the agent.
- **An approval names the prompt, not its words.** Approve and deny go to
  `/fleet/v1/approve` as `{ask: {docket, block, record, generation},
  prompt_sha256, answer, nonce, expires}`: the generation is the
  prompt's report time, and `prompt_sha256` the hash of the words you
  were shown. This hub reads the prompt from the pane and goes on only if
  its words hash to that, at that generation. What goes on the record is
  the prompt as read there. A Mac on an older build that still sends
  approvals to `/fleet/v1/answer` is refused, naming the Mac to update,
  and `hello` says the live plane's version (`live`), so a mismatch shows
  as a banner in Attention before anyone presses anything.
- **A prompt with no words is told by its record.** Many of Claude Code's
  permission reports say nothing of what they ask (the hub's own hooks
  hear nothing of the prompt either). Such a prompt is answered from the
  other Mac only when it has a record id: `prompt_sha256` is then the hash
  of that record id and generation, marked as wordless, and this hub goes
  on only if the prompt in the pane is still wordless at that record and
  generation. The apps say so plainly ("studio's agent asks permission;
  it didn't say for what"), and the approval entry records `wordless`.
  One with no record id, or shown cut short, or with anything hidden in
  it, shows "Answer it on studio" in place of Approve and Deny.
  Wheelhouse answers only Claude Code's and Antigravity's prompts at
  all; Codex's and Pi's are answered in their pane on either Mac.
- **On a docket of its own that it serves** that Mac, never a memory
  docket. Any other docket, or one that doesn't exist, gets the same answer. The pane is one that
  docket tracks now: never one an agent left open (a shell where it ran).
  Both are checked again right before a key goes in.
- **The prompt you saw**: the same one, still waiting, the only one in
  the pane, read from its runtime now, with nothing in its text that
  doesn't show. A question's answer, likewise, against the screen now; a
  question with anything hidden in it isn't answered from the other Mac,
  and what its hub says back keeps only each action's own fields, as text.
  One answer per pane at a time.
- **A message isn't queued**: an agent at work is said to be busy, as it
  would be on its own Mac. Its text can't hide characters either, and
  can't start with `!`, `/` or `#` (see "No commands from the other Mac").
- **The screen goes as text only**: every escape sequence (colors, cursor
  moves, titles, links) and control character taken out, and characters
  that change how text shows, and only its last 64 KB. The Mac that shows
  it does the same again, so nothing in a pane's bytes reaches its app as
  anything but text.

It writes each answer on the docket's record itself (a `hub` entry), never
with its owner key, naming the Mac it came from and who sent it there
(`from: fleet`, `node`, `sent_by`). `sent_by` is the sending hub's
unverified claim: `person`, an `agent` with its app, or `unknown` when it
says neither. Today that hub always says `person`: an answer comes through
its API, which the apps call and which can't tell an agent from you, just
as a local approve through the API is recorded. It isn't proof that a
person pressed anything. An approval's or a question's answer's `by` is
that claim too, not this Mac's owner, and an agent's brief says it came
from that Mac.

A message typed into an agent names the Mac it came from as well: the
hub writes its sending when it's typed, or as perhaps not gone in when
typing it failed after the text may have gone in. It also keeps the
message in its store (`fleet_typed`) for 6 hours, by time alone: no turn,
session, restart or docket change lets it go sooner. Every prompt the
agent reports is written, and any doubt goes to the other Mac, never to
you:

- A prompt in its words, the first time: written by the hub as delivered
  from that Mac (`from: fleet`, `delivered`), pointing at the note of its
  sending (`sent`). So a delivered message is on the record twice, each
  entry saying what it is. When the agent reports it before its sending
  is written, the delivery comes first, with nothing to point at. One
  whose sending wasn't written at all is still the other Mac's.
- The same words again within the 6 hours, or a prompt holding its lines
  (joined with another by the harness): written by the hub marked
  `from: unsure`, since it may be the other Mac's or yours. Never dropped.
- The cost: your own words identical to such a message within the 6
  hours are labelled `unsure`, or, if the agent never took the message
  (a steer it dropped, one that never went in), written as its delivery.
  Either way the record says it's from, or may be from, the other Mac.
- The store failing doesn't fail a prompt or a turn's end: it's logged,
  and the prompt is written as it would be with no other Mac.

The Mac that sends an answer never queues it. When the other hub isn't
reached, you're told it's asleep and that nothing was sent. When it took
the request and then didn't answer in time, failed on its side, broke
off, or says a key may have gone in before something failed, you're told
it can't be said whether it went in, so look before you answer again.
What the other hub refused comes back in its words ("studio: The prompt
changed since you saw it…"). Each answer that acts is counted in `fleet_writes` (`via: answer`)
with what became of it. A read (a question's options, the screen) isn't.

Only those go across. Starting an agent on the other Mac, focusing its
pane, or taking back a message queued there is done in that Mac's app.

## The pen

One Mac writes a docket at a time: the one holding its **pen**. It's its
home's until passed, and passing it is a person's act, from either Mac.
The Mac passing it writes a `pen` entry on the docket, signed by its hub,
naming the Mac it goes to and who asked where (`{to, request: {by, on,
how}}`); from that entry on, only that Mac's entries are taken in on it,
by every store (a trigger, `entries_pen`), and `wh verify` checks each
entry was written by the Mac holding the pen at its place.

```sh
wh pen give D-12            # to the other Mac
wh pen ask D-12             # from the Mac holding it: it comes here now
wh pen work D-12            # where its work is on this Mac; --retry takes it in now
```

In the apps, a docket whose pen is the other Mac's shows "on Mac Studio's
pen · Ask for it", and what would write it (status, title, intent, links)
is greyed. **Hand to Mac Studio** is in the Mac app's Docket menu and in
the inspector of both apps (a chip on a phone). Each Mac goes by the name
it gives itself in its `hello` (its computer name, as pushes say it), or
its node id when it gives none; `/api/state` serves them as `fleet.names`
in every answer, and the apps use them wherever they name a Mac: the pen,
the Inbox's Mac chip, "Mac Studio asleep", "answer it on Mac Studio".

Both Macs must be awake: the giving Mac asks the other first whether it's
there, holds the docket and passes pens, and nothing is written when it
doesn't answer ("didn't move. Try again when it's awake"). A pen isn't
passed:

- while an agent on this Mac works the docket: it's named, and the apps
  ask before giving it anyway (`--force`); the agent is told, and what it
  writes on the docket after is counted, not kept. Asked for from the other
  Mac, it's refused then, naming the agents: only a person at this Mac
  gives it from under one;
- while an agent is starting on the docket here (`wh start`, or Start in
  the apps), from the checks that let it start until its pane is on the
  record: given from here, or asked for from the other Mac, it's refused,
  saying so. Given anyway (`--force`), the start is said on the docket's
  record before the pen goes; its pane, once open, keeps a docket of its
  own here (one this Mac writes), what it writes on the docket is counted,
  not kept, and the start says so. The refusal's answer counts the starts
  (`starting`), beside the agents at work (`agents`).
  An agent starts only on a docket this Mac writes: on a copy, the start is
  refused before Rex is asked for anything;
- on a memory docket (each Mac writes its own), or a docket not served to
  the other Mac (`fleet.serve`);
- to a Mac whose build doesn't pass pens;
- while the work its pen brought here isn't here yet (below);
- in a fleet of more than two live Macs: each Mac serves what it wrote, and
  a docket's home follows the Mac holding its pen, so a third Mac would be
  left with a gap. A pen passes between two Macs.

  That holds for pens passed from now on, not for those passed before. A
  Mac added later (after a revoked one, say) gets a docket whose pen once
  moved without what the other Mac wrote under it, since nothing passes
  that on: it holds the docket up to the pen, and stops there, saying
  "D-12 was written on studio under its pen from #7, and only studio
  serves what it wrote there". The rest of the fleet goes on.

What the agents on this Mac did on a docket while its pen was away and
couldn't be kept (leaving it, say) is written when the pen comes back.

### The work goes with it

When the docket's agents worked in a git repo on this Mac, its work goes
with the pen: commits not pushed, and changes not committed (as a snapshot
commit, made with a temporary index, so this Mac's index and worktree are
left as they are). It's one `git bundle` of the docket's branch less what's
on the remotes, at most 64 MB, written under the hub's state folder. The
`pen` entry names it by sha256 and size, with its branch, head and tip.

The other Mac fetches it over the signed fleet API, checks its hash,
verifies it in a bare scratch repo, and takes only the one ref the entry
names into its own clone of the same repo (`owner/name`, as `wh fleet
repos` knows it). No hooks or config come across, no git command runs on a
path or ref the other Mac chose, and an existing branch is never
overwritten: the work lands in a new worktree beside the clone
(`<clone>-D-12`) on `wh/D-12` (or `wh/D-12-2`, and so on).

This Mac's worktree is kept as it was, and noted as handed off (`wh pen
work`). When the pen comes back, its work goes into that same worktree,
brought up to the other Mac's, if the worktree is exactly as it was handed
off (same branch, same head, nothing changed since); otherwise it lands in
a new one, and the old one is left alone.

Work that can't be taken in (no clone of the repo on this Mac, the other
Mac asleep) is tried again at each start and each follow pass, after 1
minute, then 2, 4 and on to every 30; the docket gets one note on the first
failure and one when it's in. Meanwhile its pen goes nowhere from here,
given or asked for: what's here is older, and bundling it would undo what
the other Mac handed over. `wh pen give --without-work` gives it without
any, leaving the work on the other Mac.

### A Mac lost with a pen

`wh fleet revoke NODE --reason "…"`, on the Mac holding the root key,
revokes a lost Mac on the fleet log; each docket of this Mac's whose pen it
held comes back here (a `pen` entry with `how: reclaim`, written by this
Mac's hub), and nothing more the lost Mac signed is taken in.

## Presence

Each hub asks each peer `/fleet/v1/presence` every 10 seconds: whether
it's awake (it answered), its build, and how many of its agents on the
dockets it serves this Mac wait on you (a count; which they are comes
with `/fleet/v1/agents`, served alike). Any answer a peer gives, to that
or to anything else, counts as hearing from it. A peer not heard from for
30 seconds shows as asleep or away, with when it was last heard, in the
apps (`presence` in `/api/state`) and in `wh fleet`.

While it's asleep, what it last said of its agents stays on its dockets
and in the Inbox, greyed, as waiting on it (`away`), with nothing to press.
That's at most what it said last, never more, and for 12 hours: a Mac
off for the weekend leaves nothing greyed by Saturday morning. When it
answers again, what it says replaces what was held: an ask answered on
that Mac meanwhile is gone, and one still waiting is shown again without
a notification or a push (each ask is said once, by its prompt's time).

Presence never moves work, asks or controllers (those move by hand: see
"Controllers on either Mac", which reads what each Mac says it runs from
presence), and never refuses a call by itself: an answer, a note or a
message to a peer is always tried, and a peer that doesn't connect within 3 seconds is
taken as asleep. Presence only words the failure ("studio is asleep, or
off the network (last heard 4 min ago): nothing was sent"). A peer that
took the request and then didn't answer, or broke off, is never said to
be asleep: it can't be told whether what was sent went in, and you're told
that, so you look before sending it again.

## One Inbox

Presence also carries what else waits on you in the peer's Inbox: its
agents' open messages to you, its reviews that need you, and its builds
that stopped for you, only on the
dockets it serves this Mac (never a memory docket's). A docket it doesn't
serve sends nothing: not a review's title, not a message's words. With
the default `fleet.serve` (memory only), nothing crosses; serving
`captjt/*` sends the personal repos' items and nothing from any other
repo. The receiving hub takes each item only on that peer's own dockets,
as text (anything hidden or a control character dropped), at most 50 of
each kind, a message cut at 8 KB (and marked, to read whole on its Mac),
cut by the Mac that sends it too. An answer heard but too big or out of
shape clears what was held of that Mac, rather than keep it as if still so.

The apps list them beside this Mac's, each with its Mac's name. Agents on
a peer's dockets carry the name too.

- A peer's message to you is answered from here (`POST /api/fleet/reply`),
  through `/fleet/v1/answer` with action `reply`: good for 30 seconds,
  taken once, and only by a hub that takes this Mac's answers
  (`fleet.answer`). The owning hub writes the answer as from you through
  this Mac, naming it, and delivers it to the agent as yours. The first
  answer wins, on either Mac; a second is refused as answered already.
  Not on a docket it serves this Mac, it answers as for nothing there.
  Wheelhouse's own asks (a Build's "Build it?", a plan to approve) never
  go to the other Mac: they're answered on the Mac that asks. Where that
  Mac doesn't take this one's answers, its messages show here with
  nothing to press, saying so.
- A peer's review is read only here: answer it on its Mac. So is a build
  that stopped there, listed in Attention as "Build on studio: …".
  What Attention says from a peer's record (held, failing, closed on your
  word) comes from the dockets this Mac holds, with the Mac's name.
- While the peer is asleep, its items stay, greyed, as waiting on it,
  with nothing to press.

## One Recap

Each Mac's Recap (`/api/recap`, `wh recap`, the apps) is one recap of
your work on both Macs. Each Mac counts only the dockets it's the home of
(its prefix), from its own store and its own agents' transcripts, and asks
each peer for its part, live, over `GET /fleet/v1/recap?since=…&until=…`
(signed, as every fleet route). The window is the asking app's, in its
time zone, and at most 93 days.

- **Whose work.** A docket's turns, decisions and whether it's done are
  counted by its home, from all it holds of the docket, whichever Mac
  wrote them. Its tokens are counted where the transcripts are: by the
  Mac whose agents worked it, from its own record of them (its strand).
  A docket worked under a pen on the Studio has its turns on the MacBook
  Pro's line (its home) and its tokens on the Studio's. Nothing is
  counted twice: a copy of a peer's docket held here is never counted
  here. Turns written on the Studio and not followed home yet are counted
  once they are; with the Studio asleep, the MacBook Pro's totals still
  hold the turns it has of its own dockets.
- **What crosses.** Totals cross for everything: counts, per-day series,
  tokens and cost by provider, model and kind of work. Named items (a PR's
  title and link, a docket's title and summary, a decision's text, the
  dockets that took the most) cross only for the dockets the answering
  Mac's `fleet.serve` shares with the asker, decided on the answering
  side. The rest are counted ("… and 12 more on Mac Studio, not shared")
  and their tokens are one line, "Other work on Mac Studio".
- **By Mac.** With more than one Mac's part in, the apps and the Markdown
  break the totals down by Mac (names from `fleet.names`): tokens, cost,
  reviews and work.
- **A Mac missing is said.** A peer asleep, not answering within 10
  seconds, running a build without the route, refusing, busy, or sending a
  part this Mac can't read is named ("Mac Studio's part isn't included:
  asleep since 9:12"), and the totals then say they're this Mac's only.
  The recap never fails for it.
- **Bounded on both sides.** The asker sends its request beside its own
  part and waits at most 3 seconds more for the peer once its own is done
  ("its part isn't ready yet: it comes with the next refresh"). The
  answering hub makes its part in a task of its own that finishes even if
  the asker hangs up, two at a time at most, and keeps it for 2 minutes,
  keyed by the asker, the window and what it serves the asker then, so a
  docket unshared a minute ago never comes back named. A part is at most
  4 MB, and every field of it is checked: counts and dollars bounded,
  series the window's length, text one line with nothing hidden, links
  https only, docket ids well formed. One that fails a check is dropped
  whole and said as unreadable. The answering Mac cuts its part to fit
  first: each list its newest 2,000 (what's cut stays in the totals, with
  no line of its own), and halved until it's within 4 MB.

## Your phone through one Mac

Each Mac's hub pushes to the phones subscribed to it. With
`fleet.phone_origin` set to one Mac (`studio`) on both, the phone needs
only that Mac's app: the Studio is the phone's origin.

- **Each Mac says where its pushes go**, in its `hello`, and says
  again at once when that changes. Until a Mac says it pushes through
  the origin, the origin pushes that Mac's asks itself, as when it's
  unset, and takes no push from it (that would be twice). So setting
  one Mac first, or only one, loses nothing: the phone hears each ask
  as it did before.
- **A Mac sends it what it serves it.** A push about one of the MacBook
  Pro's dockets that it serves the Studio goes to the Studio's
  `/fleet/v1/push`, signed, as `{docket, kind, title, body}`. The Studio
  takes it only about a docket that's the MacBook Pro's and held there,
  as text only, cut to 120 and 1000 characters, at most 5 in 30
  seconds. It makes where the push opens (`/#/d/D-12`) and how it's
  grouped (`mbp:D-12`) itself, and names the Mac with its own name
  (its computer name, from `hello`, cut to 40 characters; the node id
  when it says none). It pushes only while its notifications are on;
  otherwise it refuses.
- **Otherwise from the Mac itself.** When the Studio is asleep,
  refuses, or says no phone of its took it (none subscribed there, or
  every push service refused it), the MacBook Pro pushes it to its own
  phones, as before. When the Studio took it and didn't answer, or says
  a push service may have it (asked, with no answer), it doesn't: a push
  twice is worse than one late. A docket it doesn't serve
  the Studio (a work repo's) is pushed only from the MacBook Pro.
  Once both run phase 8 (below), neither falls back: the phone has only
  the Studio's app, and a docket the Studio isn't served goes sealed.
- **Each push from one Mac.** A Mac doesn't push about another Mac's
  dockets: that Mac pushes them itself, through the origin.
- **A Mac gone quiet.** When a Mac the origin heard from goes quiet for
  60 seconds (longer than the 30 the apps wait, so a blip doesn't push)
  with asks waiting, the origin pushes once: "MacBook Pro asleep with 2
  asks waiting". Again only after it's heard from and quiet again; never
  as the hub starts. The quiet counts only while the origin itself was
  awake: a Studio waking from its own sleep doesn't take the MacBook Pro
  for asleep.
- Each push sent through the origin is counted in `wh fleet`'s writes
  (`push`: sent, asleep, refused, unknown, and `here` when it went from
  this Mac instead). Settings → Notifications says where pushes go.
- Unset `fleet.phone_origin` on both (`wh settings set
  fleet.phone_origin null`) and each Mac pushes its own again. Nothing
  else changes: no subscription is added, moved or removed.

For tests only, `WH_PUSH_SINK` (an absolute path, read from the
environment, never from settings) writes each push there as a line of
JSON and contacts no push service; with it set, pushes go on under
`WH_NOTIFY=off`, while Mac notifications stay off.

## One app on the phone

Phase 8: the phone keeps one Wheelhouse app, the phone origin's (the
Studio's). That one app shows and answers every Mac's dockets, and
every push comes through it. When the Studio is off, the app doesn't
load: there's no copy kept offline and no other Mac to fall back to.

- **Each hub names its app's address** in its `hello`: `web`, its
  tailnet name on port 7500 (`https://studio-rex.tail0.ts.net:7500`),
  and `relay: 1` when it passes sealed pushes on. It's said again at
  once when it changes, like `phone_origin`.
- **The app calls each Mac at its own address** for that Mac's
  dockets: the list, a docket's page and record, `/api/events`, and
  answers (approve, deny, send, notes, picks, a message's reply). The
  MacBook Pro's hub answers a browser at another address only when that
  address is the exact `web` of its phone origin (`fleet.phone_origin`),
  a member whose node isn't revoked, on this Mac's own tailnet (never a
  name on another), and only through the tailnet listener, past its
  owner check: no wildcard, no `null`, no credentials, and only `GET`,
  `HEAD`, `POST` and the preflight. Each answer names that one origin
  (`Access-Control-Allow-Origin`, with `Vary: Origin`). Writes still
  need the `x-wheelhouse` header, which a plain form can't send, and the
  tailnet's owner check runs on every call, preflight included. The
  Studio, as the origin, answers no other Mac's app.
- **That app answers as this Mac's own does.** `fleet.answer` is about
  another *hub* answering this Mac's agents for you (phase 5); the
  phone's app at the origin's address calls this Mac's hub itself, as
  you, so `fleet.answer` doesn't gate it. Setting `fleet.phone_origin`
  to a Mac is trusting that Mac's app with this one's dockets.
- **Only a docket's reads and answers.** One table in
  `src/fleet/web.rs` (`CROSS`) lists every path another Mac's app may
  call, and the app keeps a copy it routes by (`web/src/hubs.ts`); a
  test keeps the two equal. Settings, the pen, Linear, calls, proposals,
  running a docket's checks, PR comments, files and the record's export
  answer only the Mac's own app. A message with images to another Mac's
  agent is refused in the app, saying so, and its intent takes no pasted
  image: images are kept by the hub the app came from. On a docket the
  origin holds no copy of, its file links and export lead nowhere yet:
  open them in that Mac's own app. A test fails when the app calls a docket or message path that's
  in neither list. A revoked or removed member is refused from its
  next call; a browser may keep a preflight it already has for up to 10
  minutes, but every call it makes is checked again.
- **The app's `connect-src`**, on the origin, names each other Mac's
  address it reads (one that says it pushes through the origin), exactly;
  on any other Mac it's `'self'` only, as before. Nothing else in the
  policy changes.
- **One docket, once.** The Studio holds copies of what the MacBook Pro
  serves it; the app shows each docket from the Mac that wrote it while
  that Mac answers, and its asks and agents only from there. What another
  Mac's hub says is checked: only its own dockets (its prefix) or one
  whose pen the Studio says it holds, each in the shape the app shows.
- **Only that app reads the others**: loaded from the origin's `web`
  (`/api/state`'s `fleet.phone_app`). The same hub's app on loopback, or
  another Mac's app, shows its own hub only, as before.
- **A Mac that's away** is named at the top of the Inbox and the lists,
  as Recap names it: "MacBook Pro asleep since 9:12: 4 dockets not
  shown". The dockets it serves the Studio still show, from the
  Studio's copy; the rest are a count from its last `/fleet/v1/presence`
  (`unserved`). A Mac on an older build ("runs an older build of
  Wheelhouse") or one that won't answer the app ("isn't answering this
  app": a new build that hasn't its tailnet name yet, too) is named the
  same way.

### Sealed pushes

For a docket the MacBook Pro doesn't serve the Studio, the Studio must
not see its words, and the MacBook Pro has no push key of the Studio's.
So the MacBook Pro seals each push for each phone (RFC 8291, as a push
service would get it) and the Studio passes the sealed bytes on:

1. The MacBook Pro asks the Studio's `/fleet/v1/phones` (signed) for
   its phones: an id for each (the first 16 bytes of a hash of its
   address) and its public keys. Never the address itself.
2. It seals the push (title, body, where it opens) for each phone, and
   posts them to `/fleet/v1/push/sealed`. The Studio checks each is one
   aes128gcm record of at most 4096 bytes, signs the call to the push
   service with its own key, and sends it.
3. The Studio refuses it unless it's the phone origin and the MacBook
   Pro said it pushes through it, while its notifications are off, and
   past 5 in 30 seconds. A phone the Studio no longer has comes back
   as `stale`: the MacBook Pro asks for the phones once more and seals
   for the new ones, once (counted in its window too).
4. Over 5 in 30 seconds, or refused for that, the MacBook Pro holds what
   it would have sent and, when the window opens, sends one: "MacBook
   Pro: 3 asks waiting" ("notifications" when not all were asks).
   Refused as not ready yet (409: the Studio hasn't heard it pushes
   through it, after a restart, say), it's held the same way, for up to
   3 windows, then dropped, said in the log and counted. Nothing is
   dropped silently. A push about a docket it serves the Studio that the
   Studio refuses as it is (too many, not ready, its copy not in yet)
   goes sealed instead, the same way. When a held one goes, a phone the
   first try reached may get it twice, once as itself and once in the
   combined push (its count includes it).

The MacBook Pro seals only once the Studio says both that it relays
(`relay: 1`) and that it's the phone origin: set on the MacBook Pro
first, its pushes go as before until then.

The MacBook Pro never pushes to its own subscriptions while the Studio
relays. Settings → Notifications on the MacBook Pro says they're unused;
nothing removes them for you.

### Moving the phone to one app

1. Set `fleet.phone_origin` to `studio` on both Macs (above), and run
   this build on both.
2. On the phone, open the Studio's app and turn on notifications there.
3. Remove the MacBook Pro's app from the phone.
4. On the MacBook Pro, Settings → Notifications: unsubscribe the
   phones listed there.

For tests only, `WH_FLEET_WEB` (read from the environment) stands in for
a hub's `web`: a loopback address (`http://127.0.0.1:7600`), which a hub
then also takes from another member. Never set it on a real Mac.

## Leaving

`wh fleet leave` stops following every peer. What this Mac holds of
theirs stays, read only, and their panes stay theirs. `wh fleet leave
--drop` also takes their dockets out of this store, whole (what this Mac
wrote on one under its pen goes with it), and their servers; it keeps
`F-0` and this Mac's own dockets whole (what a peer wrote on one under its
pen too), and builds memory again from what's left; `wh verify` then
passes on what it keeps. It's refused while a pen is away, either way: a
docket of this Mac's written on the other now (left, it would stay read
only here), or one of the other Mac's written here (`--drop` would take
what this Mac wrote on it with it). It names each, with what brings it
back (`wh pen ask`, `wh pen give`); a Mac gone for good is revoked first,
on the Mac holding the root, which brings its pens home. Stop the other
Mac's hub before this one follows its panes again as a Rex host.

## Pairing the MacBook Pro and the Studio

The run on the two real Macs, once both have a build with forwarded
answers. Until you pair them, the Studio stays a Rex host of the MacBook
Pro's hub, as it is today.

1. **Both Macs on the same Tailscale user**: `tailscale status` on each
   shows the same login. On each, `wh web --publish` and note its address
   (`https://<mac>.<tailnet>.ts.net`).
2. **The MacBook Pro**: `wh settings get fleet.node` says `mbp`. Then
   `wh fleet init --name "My Macs" --node mbp --prefix D`.
3. **Back up the root**: `wh fleet backup-root /Volumes/<USB>/wh-root.sealed`
   with a passphrase you'll keep in your password manager. Keep the file
   off both Macs.
4. **The drill, on the Studio**: copy the file over, then
   `wh fleet restore-root /path/to/wh-root.sealed --check`. It must say it
   opens, with the same key id as `wh fleet` shows on the MacBook Pro.
   Delete the copy from the Studio.
5. **The Studio's hub**, fresh, as in "Who a hub is" above: `fleet.node`
   `studio` and `fleet.prefix` `S` in its `settings.json` before its first
   start. The MacBook Pro may still follow the Studio as a Rex host
   meanwhile: pairing ends that.
6. **Join**: on the Studio, `wh fleet join --url https://<studio>.<tailnet>.ts.net`.
   Leave its screen up.
7. **Add**: on the MacBook Pro, `wh fleet add studio --prefix S --url
   https://<mbp>.<tailnet>.ts.net`, paste the code, and type the six words
   from the Studio's screen.
8. **What to serve**: unset, each Mac serves `memory:*`, every repo's
   memory and nothing else. Add `owner/name` for a repo whose review
   dockets and agents' dockets should go, only where that's allowed, or
   `*` for all of this Mac's dockets. With the default, none of the
   Studio's agent dockets are served, so the MacBook Pro sees none of its
   agents and has nothing to answer. For the Studio's agents to show and be
   answered from the MacBook Pro, the Studio serves their repos: `wh fleet
   repos --mine OWNER` lists them, and `wh settings set fleet.serve
   '["OWNER/*","memory:*"]'` on the Studio serves every agent's docket
   worked in a folder of one of your repos (by the folder's remote, as
   "What each Mac serves" says). A folder that isn't a git repo with an
   `owner/name` remote is served only by `*`.
   **What `*` gives the MacBook Pro**: a copy of every docket the Studio
   numbers (`S-`): agents' prompts and turns, notes, decisions, intents,
   attached files, review dockets and what reviewers wrote, all of every
   repo the Studio works in, kept on the MacBook Pro's disk, and the live
   state of its agents. Not its workspaces' (`ACME-`) dockets, its
   settings, or its keys. Set it only where every repo the Studio works on
   may be kept on the MacBook Pro.
9. **Answers from the MacBook Pro**: on the Studio, `wh settings set
   fleet.answer '["mbp"]'`. Its log says "fleet: mbp may answer this
   Mac's prompts". From then on, the MacBook Pro's hub may approve, deny
   and answer the Studio's agents' prompts, read their screens, and type
   into them, on the dockets the Studio serves it: give it to a Mac you'd
   let sit at the Studio. `fleet.answer '[]'` takes it back at once, and
   so do settings that can't be read, till they can.
10. **Check** on both: `wh fleet` shows the other reached, no skew, no
    strands stopped; the same docket shows the same head on both
    (`wh verify` prints them); a note on an `S-` docket from the MacBook Pro
    lands on the Studio; the MacBook Pro's log says it stopped following
    Rex on the Studio, and the Studio is gone from where it starts agents.
11. **Check an answer**: start an agent on the Studio, on a served
    docket, and have it ask for a permission. It shows in the MacBook
    Pro's Inbox, and a notification comes with Approve. Approve it there:
    the Studio's log says "fleet: mbp answered a prompt on S-…", and the
    docket's record has the approval, written by the Studio's hub with
    `node: mbp`.
12. **To undo**: `wh fleet leave --drop` on each, then `wh verify`. See
    "Rolling back" for an older build.

**Prompts change with pairing.** Before it, the MacBook Pro follows the
Studio's Rex, so you approve the Studio's agents from the MacBook Pro's app
as if they were its own. Once paired, the MacBook Pro lets go of the
Studio's Rex, and the Studio's hub answers for its agents. With steps 8
and 9, they show on the MacBook Pro (and your phone) as before, and an
answer from there goes to the Studio's hub, which presses the keys. While
the Studio is asleep they don't show, and an answer is refused as asleep.
Without step 9, the MacBook Pro shows them but refuses to answer, and you
answer in the Studio's own app, at its address from step 1.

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
| `entries` | On the record | Each docket's one chain, written by the node holding its pen. Served to a peer under `fleet.serve` (and what this hub wrote under another's pen, back to its home); a peer's taken in only after admission, and only while the pen is the peer's |
| `blobs` | On the record | Files an entry names, served only when a served entry names them. A staged image no entry names yet stays here |
| `dockets` | Derived | Each docket's state, folded from its entries on each node |
| `memory` | Derived | The memory projection, folded from memory entries on each node |
| `memory_fts` | Derived | The projection's search index |
| `memory_alt` | Derived | Other words a model wrote for a memory, on this Mac: made again here for a copied one |
| `memory_entry` | Derived | Every memory entry held, from every node: what the memory fold reads |
| `memory_vecs` | Derived | Embeddings made on this Mac, by the text embedded: made here for a copied memory |
| `memory_log` | Node-local | What this hub handed its agents |
| `meta` | Node-local | This node's settings in the store: node id and prefix, docket count, journal id, memory dockets by repo, controllers' switches and when each was turned on |
| `keys` | Node-local | This node's own keys by name. The fleet's keys are on F-0's roster |
| `messages` | Node-local | Message numbers and delivery. The content is on the record; the entry id is the shared name |
| `prompt_queue` | Node-local | Prompts queued for this node's panes: they stay with the pane's node |
| `push_subs` | Node-local | Web Push subscriptions: only the phone origin's matter (phase 5) |
| `review_prs` | Node-local | Review's working state per PR: with the controller's node. When Review moves, the open PRs' rows go to the other Mac in a signed hand-over (never their history), not on the record |
| `build_tasks` | Node-local | Build's working state per task: with its docket's node, never moved. When Build's intake moves, only the keys it handled go |
| `team_outbox` | Node-local | Entries signed for a Teams workspace, waiting to be ordered |
| `staged_images` | Node-local | Images put up and not sent yet |
| `usage` | Node-local | Token use per transcript on this Mac: its own part of the recap across Macs ("One Recap") |
| `entries_journal` | Node-local | This store's last journal number: its own count, never a peer's |
| `fleet_peers` | Node-local | Each peer and the cursor into its journal: disposable, made again from its inventory |
| `fleet_halted` | Node-local | A peer's strand this hub stopped following (a fork), and why |
| `fleet_work` | Node-local | Each docket's worktree handed over with its pen, given or taken here: kept, never deleted by the hub |
| `fleet_writes` | Node-local | Each time this hub would have written to a peer's docket, or sent an answer to one's agent: the count phase 6 is decided on |
| `fleet_servers` | Node-local | Runtime servers and the node each belongs to: a hub touches only its own |
| `fleet_files` | Node-local | Which docket's entries name each file: made again from the entries, so a file goes only with a served docket |
| `fleet_seen` | Node-local | Peers' and workers' requests that wrote here lately: none is taken twice, even across a restart |
| `fleet_nodes` | Derived | The fleet log's nodes as the pen's rule in the database reads them: each one's prefix, and whether it's revoked. Made again from `F-0` |
| `fleet_sent` | Node-local | Messages this Mac sent another for one of its panes or you, for 30 days: a reply reaches only who sent one |
| `fleet_typed` | Node-local | Messages another Mac typed into a pane in the last 6 hours: a prompt in their words is never written as yours |
| `exec_workers` | Node-local | Workers this control plane enrolled, and their grants: the control plane's own |
| `exec_runtimes` | Node-local | Which worker drives each runtime installation: one driver each |
| `exec_providers` | Node-local | Providers enrolled here, and their pools |
| `exec_invites` | Node-local | One-use enrollment codes, by hash only |
| `exec_runs` | Node-local | Runs and their state: the record keeps their milestones |
| `exec_requests` | Node-local | Each request ID's run and first response, for replay |
| `exec_owner_commands` | Node-local | Each owner command ID's result, for replay |
| `exec_attempts` | Node-local | Each run's attempts, placement and phase |
| `exec_bindings` | Node-local | Each attempt's runtime target and generation |
| `exec_activations` | Node-local | One-time activations issued, and their fate |
| `exec_allocations` | Node-local | Slots and permits held per attempt |
| `exec_outbox` | Node-local | Commands to each worker or provider, until acknowledged |
| `exec_events` | Node-local | Every worker event taken or refused, by stream and sequence |
| `exec_cursors` | Node-local | The committed cursor per worker stream |
| `exec_receipts` | Node-local | Terminal receipts per attempt; their bytes are blobs the record names |
| `exec_deliveries` | Node-local | Input sent to bindings, and how it went |
| `exec_tokens` | Node-local | Run-scoped `wh` credentials, by hash only |
| `exec_audit` | Node-local | Owner actions on workers, providers and invites |
| `exec_canceled_lost` | Node-local | Attempts marked lost while their run was canceled: their panes still close (R5-1) |
| `exec_record_outbox` | Node-local | Run entries waiting for their docket's pen to come back (V2). Essential for disaster recovery: they're on no record yet |
| `exec_worker_keys` | Node-local | Every key a worker held, by enrollment: the control plane's own |
| `exec_pools` | Node-local | Host pools the owner defined |
| `exec_changes` | Node-local | Change rows for clients' cursors; rebuilt as a new epoch if lost |
| `exec_effects` | Node-local | Outward effects ledger (propose, authorize, send, confirm or unknown). Essential for disaster recovery: the signed log can't rebuild what was sent |
| `exec_lineages` | Node-local | Each Build's writable workspace lineage, its home worker, generation and verified checkpoint. Essential for recovery |
| `exec_checkpoints` | Node-local | Verified and pending workspace checkpoints per lineage, by manifest digest. Essential for recovery |
| `exec_results` | Node-local | Role results handed back by workers (drafts, verdicts, plans, bundles). Essential for recovery |

The `exec_*` tables are the fleet's control plane ([its contract](fleet-v2.md)
§5.2, §5.6): every one is this node's own, never sent to a peer and never
taken from one, and each is still essential to recovery, since the signed
record can't rebuild runs in flight, cursors, pending commands or
activations not yet used. The worker's journal is a database of its own
(`worker/journal.db`) and isn't classed here.

The code holds the same list (`src/fleet/tables.rs`): a test fails on a
table nobody classed, or one this page classes otherwise, and a hub logs
any it finds at start. Only `entries` and `blobs` are ever served, and what
a peer sends goes only into `entries` (and the files those entries name);
the rest is folded here from them.

## The fleet log forked

`F-0` is ordered on one Mac (the first node, the orderer), and every other
Mac takes it from there. If the orderer's `F-0` and the one a Mac holds
ever differ (another entry where one is held, or fewer entries than were
taken: say the orderer's store was put back from an older copy), that Mac
stops taking anything from the orderer and says so in Attention, on every
pass, until it's put right. Nothing is skipped quietly: a revocation on
the log is never missed while other entries keep coming. To put it right,
put back the orderer's store with its whole `F-0` (the other Mac holds a
copy: `wh verify` shows its head), or, if the two must part, `wh fleet
leave --drop` on both and pair again.

## Losing the Mac that holds the root

The root key's backup puts the key back on the Mac that orders `F-0`, the
MacBook Pro, when only its key file was lost. It can't make another Mac
the fleet's root: only the orderer's hub writes `F-0`, and the orderer
can't change yet, so `wh fleet restore-root` without `--check` refuses on
any other Mac, and a hub that finds the key there doesn't use it.

If the MacBook Pro itself is lost, the Studio goes on alone: it keeps its
own dockets and its copy of the MacBook Pro's, read only, and `wh verify`
checks them. Nothing more can be done to the fleet: no Mac added, none
removed, and the Studio's store, which holds `F-0`, can't start another
fleet (`wh fleet init` refuses). A docket of the Studio's whose pen was on
the MacBook Pro stays read only: only a revocation brings a pen home, and
only the root writes one. One of the MacBook Pro's whose pen is on the
Studio stays written there. Either way `wh fleet leave` is refused, so the
Studio stays in the fleet, alone. A new MacBook Pro starts a fleet of its
own. Moving the orderer to another Mac, so the backup carries the fleet
on, is for a later phase.

## Memory on either Mac

Each Mac writes its own memory dockets and recalls every Mac's: a memory
written on the Studio (on `S-`) is handed out on the MacBook Pro as soon as
it's followed, labelled with the Mac and the kind of key that signed it.
Forgetting, accepting or correcting another Mac's memory is an entry on
this Mac's memory docket that names it, so nothing here writes the other
Mac's dockets. Each Mac folds every memory entry it holds into one table,
the same whatever order they came in; the key's role on the fleet log, not
what the entry says, decides what a version may retire. Two versions
written apart are both handed out, and shown in the Inbox on each Mac,
until you keep one. [memory.md](memory.md), "Across Macs", has the rules.

Recall stays on each Mac: its own table, its own embeddings, made in the
background for a memory copied from the other Mac.

Rolling back: an older binary sees a newer memory version, builds its own
table again from the same entries, makes its embeddings again in the
background, and leaves this version's tables (`memory_entry`,
`memory_vecs`) alone, saying they aren't classed. Coming forward again
builds this table again and keeps the embeddings it had.

## Controllers on either Mac

Two of a hub's loops act outward for you, and must run on one Mac only:

- **Review**: on with `wh review on` (`review.enabled`). It finds PRs that
  ask for your review, runs rounds and posts.
- **Build's intake**: Build unpaused (`wh build resume`) on a Mac whose
  `build.lua` gives it an intake: a GitHub label (`sources.github.label`,
  for Build's repos) or Linear teams (`sources.linear`). That's the "Linear
  poll" too: Build's Linear intake moves with it. Build's repos alone (as
  it takes them from Review's config) take nothing in, so a Mac without an
  intake resumes its own Builds without asking the other. In a fleet, the
  intake runs only once it's turned on on that Mac (`wh build resume`, kept
  as `controller.build.since`): a `build.lua` that gains a label or teams,
  with Build unpaused, doesn't start it, and `wh build` says so ("Build
  intake isn't on here yet"). A hub outside a fleet is as before.

Not controllers: the Recap is each Mac's own, made when you ask, with the
other Mac's part asked live ("One Recap"); Linear following keeps its
cursor on each docket's record and follows only this Mac's own dockets;
the usage snapshot is each Mac's own. None of those move. Daily usage
roll-ups on the record aren't needed for the same reason: each Mac's
Recap part counts its own usage.

**One Mac at a time.** Each is on in one Mac's own settings; nothing
moves it by itself, before a Mac sleeps or after.

- Each hub says in `hello` and `presence` which it has on, and since when
  it was turned on (`controller.review.since`, `controller.build.since` in
  its `meta`, by its own clock). An older build says nothing: off.
- Turning one on asks the other Mac first, live, and is refused while it
  has it on: "Review is on at mbp (since 14:02 UTC): turn it off there
  first (wh review off), then turn it on here". The same from Settings and
  the apps. A Mac that can't be asked (it answered something unreadable,
  or took the request and didn't answer) refuses it too.
- If both ever have it on (a turn-on with `--peer-away`, or a race), the
  later turn-on runs and the
  other yields: each step of Review's loop, and of Build's, first checks.
  A Mac not heard from in 30 s is asked live before the step; one that
  doesn't connect is asleep, and this Mac runs. While it can't tell (an
  answer it can't read), it holds that step. A Mac that yielded stays off
  (`controller.*.yielded` in its `meta`), even once the other turns it
  off: it would run without the hand-over. Turning it on there again
  (`wh review on`, `wh build resume`) asks the other Mac and takes the
  hand-over, as any turn-on does; turning it off clears it. Said in
  Attention, in `wh review` and `wh build` (`held`), and in the log once:
  "Review is on here and on studio, turned on there later (14:02 UTC):
  studio runs it, and it stays off here until you turn it on here again
  (wh review on)". The same time, or none on either (from before this
  was kept), goes to the lower node id. While Review is held or yielded,
  nothing of it steps, its rounds in flight included; while Build's
  intake is, its Builds go on, as they're each docket's own.

**Its working state comes with it**, in a signed, one-time hand-over from
the Mac that had it (`GET /fleet/v1/controllers/{review|build}`), not on
the record. Turning one on reads it; nothing is taken unless all of it
reads.

- Review: the rows of the PRs still open (queued, posted, or no longer
  asking) for the repos this Mac's config names: round, heads, when it
  was asked and posted, trigger, verdict, and its docket's id. Never its
  history, title, text or paths: the Recap counts rounds from each Mac's
  own history, so nothing is counted twice. A PR new here takes the row
  and opens its docket at its next round, which says "Continues the
  review on D-41 (mbp): rounds 1 to 3 there."; one this Mac had takes the
  row when it's newer (a later round, or asked or posted later), and its
  docket says the same. The Mac it left says on its dockets "Review moved
  to studio: its next round is there." A round posted there isn't
  posted again here: its row says posted, and GitHub no longer asks for
  your review until the author asks again, which starts the next round.
- Build: the issue keys its intake already handled for the repos and
  Linear teams this Mac takes in, so nothing is offered or started twice.
- Refused while the other Mac has it on, has a round in flight, has
  Builds queued or Linear offers waiting for you, or runs an older build:
  each said, with what to do there.
- Refused while the other Mac reviews (or takes in) what this one
  wouldn't: "not reviewed at studio: acme/web (3 open PRs). Add them to
  studio's review config, or those PRs stop being reviewed: turn it on
  with --drop-repos to let them go". For Build, the label's repos and the
  Linear teams. `--drop-repos` (CLI only) turns it on anyway, saying what
  was let go.
- Bounds: 5,000 rows or keys, 4 MiB, every field checked (a repo is
  `owner/name`, a head 40 or 64 hex digits, a time RFC 3339, a docket a
  fleet docket id). Past 5,000, nothing is handed over and the turn-on is
  refused, saying how many; never the first 5,000 with the rest dropped.
- A hand-over that fails partway (a store write) leaves the switch off and
  the other Mac untold; the rows already written are taken again, the
  same, by the next turn-on.

`wh fleet controllers` (`GET /api/fleet/controllers`) says, for each,
where it's on and since when, whether it holds here, what's in flight
here, each other Mac awake or not, and whether moving it here is safe now
or why not: what's in flight there, and what this Mac wouldn't cover,
named even while it's still on there.

### Moving them, by hand

Between rounds, with both Macs awake and on the same build. Here from the
MacBook Pro to the Studio; back is the same the other way. The MacBook
Pro's `fleet.serve` doesn't change.

1. On the Studio: give it what it needs to run them from its own clones
   and its own GitHub sign-in: `gh auth login`, a clone of each repo,
   `review.lua` naming each repo the MacBook Pro reviews (with the
   Studio's checkout paths), and `build.lua` with the same label and
   Linear teams. Then `wh fleet controllers`: it names any repo or team
   the Studio wouldn't cover.
2. On the MacBook Pro: `wh review pause` (no new round starts), then let
   the rounds in flight post, or dismiss them (`wh review` lists them).
   Then `wh review off`. For Build: answer any Linear offers, start or
   discard queued Builds, then `wh build pause`.
3. On the Studio: `wh fleet controllers` says "safe to move here now".
   `wh review on` (it says what it took: "Took mbp's working state: 12
   PRs."), then `wh review resume`; `wh build resume`.
4. Check: `wh fleet controllers` on either Mac shows them on the Studio,
   and nothing held.

**A Mac that's gone** (lost, or off for good): `wh review on --peer-away`
(or `wh build resume --peer-away`) on the other, CLI only. It runs there
without the hand-over: it starts from what GitHub says. A PR whose review
the gone Mac posted no longer asks for it, so it isn't reviewed again
until its author asks; one it was mid-round on still asks, and gets a
round here, its rounds counted from 1 on this Mac's docket. If that Mac
comes back with it on, it stays off there, as this turn-on is later; turn
it off there to clear it.

**Rolling back** a Mac to a build before this: it says nothing of
controllers, so the other takes it as off, and a move from it is refused
("it runs an older Wheelhouse"). Keep a controller on only one of them
then. The `controller.*.since` keys stay in `meta`, unread; coming
forward again reads them.

## Limits

- **Controllers move by hand, and their state isn't on the record.** The
  hand-over is a node-to-node copy at the moment of the move, and nothing
  of it is written to the record: if the Mac that had Review is lost, the
  other starts from GitHub (`--peer-away`). A Build stays with its docket
  and its Mac: the pen doesn't carry `build_tasks`, so a Build in progress
  finishes where it started; only the intake moves.
- **The hand-over isn't `fleet.serve`'s.** It's asked only by a Mac
  turning the controller on, signed, and carries rows only for the repos
  that Mac reviews itself. But to name what it wouldn't cover, it tells
  that Mac every repo this one reviews (or takes Builds in for), with a
  count of open PRs, whatever `fleet.serve` says: the two Macs are yours.
- **Two Macs that can't reach each other** each take the other as asleep.
  With a controller on one Mac only, nothing changes. Turned on at both
  through a partition (`--peer-away`), both run until they hear each
  other again; then the later turn-on runs. Two turn-ons at the same
  moment, each asking the other before either is on, can both go through:
  both run until the next presence (10 s), then the earlier yields. A
  round it started meanwhile stays `reviewing` there until dismissed. `since` is each Mac's own
  clock; their clocks are within the 5 minutes signatures allow.
- **Two Macs.** Each serves only its own strand, never what it holds of
  another's: there's no relaying. A third Mac would have to pair with each
  of the others and follow each directly, and isn't built for.
- **Revoking.** A node is revoked with `wh fleet revoke NODE --reason
  "…"`, on the Mac holding the root key (phase 6, for a lost Mac's pens:
  see "The pen"). There's no command to revoke one key yet. The rule is
  strict: once a key or a node is revoked, nothing more it signed is taken
  in, even entries it signed before and a peer hadn't followed yet (an
  entry's time is its signer's word). Rotating a key without losing those
  is for a key revoke command to decide.
- **A revoked key's time is its own word.** What a key signed before its
  revocation stands, and "before" is the entry's own `at`, which the key
  signs. A stolen key can write an entry dated before its revocation; a
  Mac that already holds the revocation refuses it (nothing more of a
  revoked key is taken in), but a Mac whose fleet log lags behind the
  strands takes it, and memory then counts it as the key's. The better
  rule, for when keys are revoked by command: a revocation names each
  strand's head at the time it's written, and only what's at or before
  that head stands.
- **Whose servers.** A peer's word can make this hub keep off a server
  (its Rex, its Herdr machines), never act on one, and never take one this
  hub has as its own. A peer could name a third machine's; that only
  hides its panes here.
- **The root stays on its Mac.** The fleet log is written only by the Mac
  that made the fleet; the root key's backup can't move that to another
  (see "Losing the Mac that holds the root").
- **Answers go one hop, live.** Approve, deny, a question's answer, the
  screen and a message go from the other Mac only to the hub that runs
  the agent, while it's awake, and only when its `fleet.answer` names that
  Mac (see "Answering from the other Mac"). Nothing is queued for when it
  wakes. Who sent an answer is the sending Mac's word: its hub signs the
  request, and the apps on it answer as you.
- **No commands from the other Mac.** A message it sends can't start with
  what an agent acts on instead of reading:

  | Starts with | Claude Code | Codex | Antigravity | Pi |
  | --- | --- | --- | --- | --- |
  | `!` | a shell command | a shell command | a shell command | a shell command |
  | `/` | its commands (`/clear`, `/compact`) | its commands | its commands | its commands |
  | `#` | a line for its memory | | | |

  `@` only names a file for the agent to read, which it could anyway, and
  is let through. Nor can it start as one of this Mac's own messages to
  its agents (`[wheelhouse]`, `[rex-inbox]`). Sending a command from the
  other Mac would be a feature of its own, with an explicit list of the
  commands allowed.
- **A Teams docket in the Recap.** A docket shared with a Teams
  workspace (`ACME-12`) has no fleet home, so each Mac that holds it counts
  it whole, as before the fleet: with both Macs in one workspace, its
  turns, decisions and whether it's done are counted on both, twice in the
  totals. Its tokens aren't: each Mac reads only its own transcripts.
  Recap across Macs is built for the personal fleet; Teams dockets in it
  are for later.
- **Agents' dockets by their folders.** `owner/name` serves an agent's
  docket by the repos of the folders its agents worked in on this Mac;
  one worked in a folder that isn't a git repo with an `owner/name`
  remote, or on another machine, goes only with `*` (see "What each Mac
  serves").

## What isn't built yet

Controllers moving by themselves (they move by hand: see "Controllers on
either Mac"); a third Mac; relaying (a Mac serves only what it wrote);
taking a node or key out with `purge` (refused for now; `revoke` works); and the `after` field.

A teammate who joins a Teams workspace later with a handle equal to a
node id is read by docket shape everywhere it matters (the fold, the apps,
who kept an image), so their agents are never taken for this Mac's, nor
this Mac's for theirs.
