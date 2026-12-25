# Runtimes: Rex and Herdr

Wheelhouse's agents run in terminals, and a **runtime** is the terminal
multiplexer that holds them: [Rex](https://www.superlogical.com/rex) or
[Herdr](https://herdr.dev) ([herdr-core](https://herdr.dev/core/)'s `hc`, with the
[Herdr app](https://herdr.dev) and its [phone app](https://herdr.dev/mobile/)). The hub follows every runtime
that's on this Mac at once, so an agent in a Herdr terminal and one in a
Rex pane sit side by side in the same dockets, inbox, approvals and
messages. One setting says where the agents Wheelhouse starts itself open.

```sh
wh status                    # each runtime: following, not connected, or not installed
```

| | Rex | Herdr |
| --- | --- | --- |
| Runs the panes | the Rex server | [herdr-core](https://herdr.dev/core/) (`hc` 0.1.20 or later; [source](https://github.com/herdrdev/herdr-core)) |
| Shows them | Rex.app | the [Herdr app](https://herdr.dev) ([download](https://herdr.dev/download/)), and the [phone app](https://herdr.dev/mobile/) |
| A pane | a block (`block:…`) | a terminal (`herdr:t2h`) |
| A session | a Rex session | a space (the `herdr.space` label) |
| A tab | a window | a tab (the `herdr.tab` label) |
| An agent's own pane | `REX_BLOCK` | `HC_TERMINAL_ID` |
| Status | OSC 7501 records | the same records, kept by herdr-core |
| Typing a prompt | a bracketed paste, then Enter | `hc send`, which waits out a draft |
| Open in… | `rex focus` and Rex.app | `herdr-app do agent.focus` |

> **Herdr subagents after a restart or resync:** herdr-core's snapshots and `hc get` carry only each terminal's own status record; a subagent's arrives only as a `status` event. So when the hub starts, or resyncs after a `missed` event, it treats each terminal's subagents as unknown and won't send Approve, Deny or an answer into it until an `hc get` refresh a moment later. A subagent prompt already waiting behind the agent's own at that moment isn't seen until its next `status` event: check the pane before approving a prompt that has been waiting since before a restart.

## Where new agents open

`wh start`, Build and Review open their panes on one runtime: Rex, or
Herdr when Rex isn't installed. With both installed, pick Herdr in Settings
(Runtimes), or set it yourself:

```json
// ~/.config/wheelhouse/settings.json
{ "runtime": "herdr" }
```

`WH_RUNTIME=herdr` overrides both, for a test hub. The sessions keep their
names on either runtime (`wheelhouse`, `wheelhouse-builds`,
`wheelhouse-reviews`); in Herdr each is a space, and each docket, task or
PR a tab in it. A terminal Wheelhouse opens carries its names as labels
(`wh.session`, `wh.tab`, `wh.pane`), so the hub finds it by name whatever
the Herdr app calls its space and tab, and the app places it in that space
whenever it runs.

Switching takes effect for the next pane. A Build or a Review already
running keeps its panes where they are: every pane is driven by its own
runtime, whatever the setting says now. A pane opened beside one in the
other runtime gets a tab of its own.

In Rex, opening a pane has three outcomes. Once Rex gives the new pane's
ids it's started, and its name follows: a new session's first pane is
renamed after it opens, off the start's way, and a rename that fails is
tried again a moment later, never failing the start. When Rex refuses
before making anything, nothing was started, and a docket made for that
start is dropped, saying why. That's read from Rex's own error line and
exit status: its usage (exit 2), no server reached (exit 4), no such
session (exit 3), or a server error code that means it made nothing
(`bad_request`, `not_found`, `conflict` and the like). Any other failure
after Rex took the call (a timeout, a reply that doesn't read, a
connection that drops, `timeout` or `internal`) may have opened the pane
with its task: the docket stays open with a note saying so and where to
look, and nothing is opened again. A start runs to its end whatever its
caller does: `wh start` and the apps wait long enough to hear how it
went, and one that gave up still finds it on the docket.

When the pane of such a start turns up, it joins that docket, claimed as
the start would have claimed it, with its first prompt (an agent on
another host has no hook to say it) and a note that it did. It's known by
where the note says to look: the `wheelhouse` session in the same runtime
on the same host, and the start's name for it on the pane or its tab (Rex
names the pane as `rex run` makes it, and the tab as `rex new` does). A
pane Wheelhouse first followed on a docket of its own, before its name was
read or before the start settled, moves over, and the docket opened for it
is dropped, as it is when Rex answers late. None moves when two panes have
that name, when the docket is closed or written on another Mac, or when
the pane is on a docket it was put on or joined.

A folder that isn't there doesn't stop a Rex pane: Rex starts it in the
home folder instead.

## Agents on other hosts

There are two ways to run agents on another machine:

- **Enrolled Fleet v2 workers (recommended for Rex):** Run a thin worker
  daemon (`wh worker serve`) or full hub on the remote Mac and enroll it
  with `wh worker enroll` ([fleet.md](fleet.md)). The worker drives its
  own local Rex (switching between Rex API and `cli` live via `config.v1`
  without restarting), proxies full `/agent/v1/*` CLI parity (including
  centralized Claude Code and Codex memory hand-outs), streams live
  subagents (`subagents.v1`), reports transcript usage (`telemetry.v1`),
  answers interactive RPCs (`interactive.v1`), and reports hand-opened Rex
  panes (`unmanaged.v1`, adoptable with `wh join`).
- **Basic hosts (`--host rex:` / `--host herdr:`):** A **Herdr machine**
  (added with `hc machine add`) or an unenrolled **Rex host** (in
  `rex hosts`). New docket's Agent mode and Start an agent list them beside
  This Mac and enrolled Owner workers, and let you browse that host's
  folders or type a path there. Wheelhouse doesn't add basic hosts; set
  them up in Rex or Herdr, and they appear.

| | Herdr machine | Rex host |
| --- | --- | --- |
| Opens with | `hc run --on dgx` | `rex -S studio run` |
| Its pane | `herdr:dgx/t7` | its Rex block, on that server |
| Followed by | the Herdr follower (herdr-core streams every machine's terminals) | a follower of its own, beside the local one |
| Folders from | `hc exec --on dgx`, the path an argument | `list_dir`, through a terminal there |
| Ready when | herdr-core says it's connected | its follower is connected |

The hub follows each Rex host's server as it follows the local one, and
keeps which server every session and pane is on, so a message, a key or
an approval goes to the agent's own server. Each follower replaces only
its own server's part of the mirror. An agent on a host is that host's
from the record as soon as the hub starts, so a hub that comes back
before the host answers never takes it for a pane that closed. A host
taken out of `rex hosts` is stopped being followed within a minute. The
list is read every minute; when reading it fails, the hub says so once
(and again only if the error changes) and reads it again a second later,
then twice as long each time, up to the minute.

An agent on another machine runs through that machine's own login shell
(`$SHELL -i -l`), so it gets that machine's PATH, not this Mac's. Its
hooks and `wh` are that machine's affair: without them there, the docket
still follows its status and you still approve, message and read it from
Wheelhouse, but the agent can't run `wh` itself. So the hub, wherever
the start comes from (the apps, the phone, `wh start --host`), writes for
it:

- **Its first prompt** is the task, then the docket's brief: the intent,
  the other agents, decisions in force, checks, the repo's notes and what
  was said lately, held to 16 KB, saying where it's cut. The apps' "Read
  wh brief D-12, then …" becomes the task alone; images are named and
  described, never given as paths on this Mac. The record keeps your
  prompt as you wrote it.
- **Messages** end by asking it to answer in its pane, which Wheelhouse
  follows, instead of `wh reply`; options are answered by number or
  words, and a long message is cut, saying so, instead of pointing at
  `wh read`.

Started with no task, it gets the brief and is told to wait for yours.
It can't answer a question on its thread (`wh reply`), so a question
asked of it (`/ask`, or `wh send --wait` from another agent) stays
waiting in Decisions, and its answer is in its pane.
Agents on this Mac get exactly what they always have. A start on a Rex
host the hub doesn't reach now is refused at once; one that fails as the
pane opens drops the docket it made, with the reason on its record.

```sh
curl -s http://127.0.0.1:7500/api/hosts                       # every host, and whether it's ready
curl -s 'http://127.0.0.1:7500/api/hosts/browse?host=herdr:dgx&path=~/git'
```

## Agents across runtimes

Agents in Rex and in Herdr work together as if they shared one
multiplexer: they message each other, reply, and are messaged by you, and
a message always goes in through the receiving pane's own runtime (a
paste in Rex, `hc send` in Herdr), between its turns.

An address is `session/pane`, a bare pane name, or a pane id:

| Address | Names |
| --- | --- |
| `api/builder` | the pane `builder` in the session `api`, in whichever runtime has it |
| `reviewer` | the pane `reviewer`, in your own session first |
| `herdr:wheelhouse/D-12`, `rex:D-12` | the same, in that runtime only |
| `block:01a2…`, `herdr:t2h` | that pane, by its id |
| `web/t7` | an unnamed Herdr terminal, by its address |

When a session's name is in both runtimes (each has a `wheelhouse`), its
panes' addresses name their runtime (`rex:wheelhouse/D-12`,
`herdr:wheelhouse/D-12`), in `wh whoami`, in a message's "from", and in
tab completion. A name that's in both and not in your own session is
never a guess: the hub refuses it and names each one.

`@D-12` is every agent on docket D-12 but the sender, in whichever
runtime each is: one entry on D-12's record, one message to each.

## Several agents on one docket

A docket's agents are keyed by their pane's id, so one docket can hold
agents in Rex and in Herdr at once (docs/record.md, `claim` and
`release`). An agent joins with `wh join D-12` or `wh start --docket
D-12`, and leaves with `wh leave` or when its pane closes; the docket is
released when its last agent leaves. Approving a prompt, Open in Rex or
Herdr, the screen and sending all take the agent's pane, and without one
act on the docket's lead: the agent that needs you most.

## Agents in Herdr

An agent you start yourself in a Herdr terminal gets a docket, as in Rex,
once it reports its status. `wh` and the hooks find their pane from
`HC_TERMINAL_ID`, so `wh brief`, `wh send` and the rest work the same, and
the [agent instructions](agent-instructions.md) apply when either variable
is set.

- herdr-core starts programs in its own environment. Wheelhouse gives
  each agent it starts your shell's PATH, as it does in Rex.
- An agent too old to report its status never counts as ready: check
  which Claude Code or Codex is first on that PATH. `wh hooks install`
  installs hooks for all four agents (Claude Code, Codex, Antigravity, and
  Pi).
- Approvals work as in Rex: the hub reads the prompt from herdr-core
  again (`hc get`) and sends a key only if it's the one you saw.
- `wh doctor` checks each runtime that's installed; the one new agents
  open in must be followed.

## The interface

`src/runtime/` is the only part of the hub that reaches a multiplexer.
Each runtime is an adapter with the same verbs, and `runtime::Runtime`
dispatches to it by the pane's id:

| Verb | What it does | Rex | Herdr |
| --- | --- | --- | --- |
| identify | the pane a process runs in; the runtime of an id | `REX_BLOCK` | `HC_TERMINAL_ID`; ids start `herdr:` |
| observe | keep its part of the mirror current, and reconcile the dockets | `rex events`, `session.list`, `program_status` | `hc events`, `hc get` |
| submit | type text and press Enter | `block.event` paste, `send-key enter` | `hc send` |
| keys | press keys by Wheelhouse's names (`enter`, `escape`, `1`) | `rex send-key` | `hc keys` |
| capture | the pane's last lines | `rex capture` | `hc read` |
| records | the status records, read now | `program_status` | `hc get` |
| open | a pane in a tab, or beside another | `rex new`, `rex run` | `hc run --label …` |
| close, rename, focus | | `block close`, `block rename`, `focus` | `hc kill`/`rm`, `hc label`, `herdr-app` |

The mirror (`src/mirror.rs`) holds every runtime's part, each replaced
only by its own follower, with a link per runtime (connected, its error,
installed). A runtime that isn't installed isn't an error: it's looked for
again every minute.

Each server, session and pane in the mirror also says how much of it the
last read covered: `complete`, `partial` or `failed`. A Rex session whose
view fails keeps its panes as last read, and a pane whose status fails
keeps its records; both are marked stale (`live.stale`, and the link's
error says why) and read again, waiting longer each time, up to 30 s. A
failed read never shows an agent gone. An agent's docket is released only
after it's been shown gone for the whole grace (six seconds): its pane
closed, or a read in full of its pane, its session or its server's session
list found no agent there. While its runtime isn't followed, or a read
that would say failed, the grace holds.

Pane ids carry their runtime: Rex's are its own, and every other runtime's
start with its name. So the record, the store and the apps' JSON keep one
`block` field for any runtime, and history written before Herdr reads the
same. `Live` adds `runtime` for the apps, and `/api/state` lists
`runtimes`.

### Adding a runtime

1. An adapter in `src/runtime/<name>.rs`: its CLI wrapper, its follower
   (a snapshot into `Mirror::replace`, then events), and the verbs above.
2. A `Kind` and a `Runtime` variant in `src/runtime/mod.rs`, its id prefix
   in `of()`, and its pane variable in `pane_from_env()`.
3. A stand-in like `scripts/fake-hc` for `scripts/build-e2e.sh`, and a
   `WH_…` override to wall the real one off in tests and Wheelhouse Dev.

## Tests

- `cargo test` covers the Herdr mirror (terminals as sessions, tabs and
  panes), replacing one runtime's part without touching another's, and
  agents tracked side by side.
- `just e2e` runs the Build end to end twice: once in Rex
  (`scripts/fake-rex`), once in Herdr (`scripts/fake-hc`); then both
  together (`scripts/runtimes-e2e.sh`), agents on a Rex host and a Herdr
  machine (`scripts/hosts-e2e.sh`), and several agents across both on one
  docket (`scripts/shared-e2e.sh`).
- `WH_HC` and `WH_HERDR_APP` move the hub's `hc` and `herdr-app`, as
  `WH_REX` moves `rex`. The e2e, the screenshots and Wheelhouse Dev set
  them, so none of them reaches your own Herdr.
