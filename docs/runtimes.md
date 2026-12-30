# Runtime: Rex

Wheelhouse's agents run in terminals, and [Rex](https://www.superlogical.com/rex)
is the terminal multiplexer that holds them. The hub follows Rex on this Mac
and puts every agent pane into the same dockets, inbox, approvals and
messages.

```sh
wh status                    # Rex: following, not connected, or not installed
```

| | Rex |
| --- | --- |
| Runs the panes | the Rex server |
| Shows them | Rex.app |
| A pane | a block (`block:…`) |
| A session | a Rex session |
| A tab | a window |
| An agent's own pane | `REX_BLOCK` |
| Status | OSC 7501 records |
| Typing a prompt | a bracketed paste, then Enter |
| Open in… | `rex focus` and Rex.app |

## Where new agents open

`wh start`, Build and Review open their panes in Rex. Sessions are named
`wheelhouse` for agents you start, `wheelhouse-builds` for Build, and
`wheelhouse-reviews` for Review.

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
where the note says to look: the `wheelhouse` session on the same host,
and the start's name for it on the pane or its tab (Rex names the pane as
`rex run` makes it, and the tab as `rex new` does). A pane Wheelhouse
first followed on a docket of its own, before its name was read or before
the start settled, moves over, and the docket opened for it is dropped, as
it is when Rex answers late. None moves when two panes have that name,
when the docket is closed, or when the pane is
on a docket it was put on or joined.

A folder that isn't there doesn't stop a Rex pane: Rex starts it in the
home folder instead.

## Agents on other hosts

There are two ways to run agents on another machine:

- **Enrolled Fleet v2 workers (recommended):** Run a thin worker daemon
  (`wh worker serve`) or full hub on the remote Mac and enroll it with
  `wh worker enroll` ([fleet.md](fleet.md)). The worker drives its own
  local Rex (switching between Rex API and `cli` live via `config.v1`
  without restarting), proxies full `/agent/v1/*` CLI parity (including
  centralized Claude Code, Codex, Antigravity, and Pi memory hand-outs,
  plus `POST /worker/v1/memory/context` for hand-opened panes), streams
  live subagents (`subagents.v1`), reports transcript usage (`telemetry.v1`),
  answers interactive RPCs (`interactive.v1`), and reports hand-opened Rex
  panes (`unmanaged.v1`, adoptable with `wh join`).
- **Basic Rex hosts (`--host rex:`):** an unenrolled **Rex host** (in
  `rex hosts`). New docket's Agent mode and Start an agent list them beside
  This Mac and enrolled Owner workers, and let you browse that host's
  folders or type a path there. Wheelhouse doesn't add basic hosts; set
  them up in Rex, and they appear.

| | Rex host |
| --- | --- |
| Opens with | `rex -S studio run` |
| Its pane | its Rex block, on that server |
| Followed by | a follower of its own, beside the local one |
| Folders from | `list_dir`, through a terminal there |
| Ready when | its follower is connected |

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
curl -s 'http://127.0.0.1:7500/api/hosts/browse?host=rex:studio&path=~/git'
```

## Addresses

Agents in Rex message each other, reply, and are messaged by you; each
message goes into the receiving pane as a bracketed paste between its
turns.

An address is `session/pane`, a bare pane name, or a pane id:

| Address | Names |
| --- | --- |
| `api/builder` | the pane `builder` in the session `api` |
| `reviewer` | the pane `reviewer`, in your own session first |
| `rex:wheelhouse/D-12`, `rex:D-12` | optional `rex:` prefix for the same pane |
| `block:01a2…` | that pane, by its id |

A bare pane name present in more than one session (and not in your own)
is never a guess: the hub refuses it and names each match.

`@D-12` is every agent on docket D-12 but the sender: one entry on D-12's
record, one message to each.

## Several agents on one docket

A docket's agents are keyed by their pane's id, so one docket can hold
any number of Rex panes at once (docs/record.md, `claim` and `release`).
An agent joins with `wh join D-12` or `wh start --docket D-12`, and
leaves with `wh leave` or when its pane closes; the docket is released
when its last agent leaves. Approving a prompt, Open in Rex, the screen
and sending all take the agent's pane, and without one act on the
docket's lead: the agent that needs you most.

## The interface

`src/runtime/` is the only part of the hub that talks to the `rex` CLI, and
`src/worker/rex.rs` (`RexAdapter`) wraps the native `rex-rs` API alongside the
CLI fallback. When a worker is installed, `runtime::for_id` and
`runtime::Kind::Rex::get` route local panes through `RexAdapter` (so API mode
runs with zero `rex` CLI subprocesses for local panes), while basic `rex -S`
remote hosts (`host_of(id).is_some()` or explicit `on: Some(host)`) always
stay on `Runtime::Rex` (the CLI).

`src/runtime/rex.rs` and `src/worker/rex.rs` implement the runtime verbs
behind `runtime::Runtime`:

| Verb | What it does | Rex API (`rex-rs`, rev 31) | Rex CLI fallback (`rex -S` or `cli` mode) |
| --- | --- | --- | --- |
| identify | the pane a process runs in | `REX_BLOCK` | `REX_BLOCK` |
| observe | keep the mirror current, and reconcile the dockets | `session.attach_all` (`event_scope: "all"`), `session.list`, `program_status` | `rex events --all --json`, `session.list`, `program_status` |
| submit / steer | type text and press Enter (serialized per pane by `Typing`) | `block.event` paste + `block.event` key `enter` (and `alt+m` for Antigravity) | `rex api call block.event` paste, `rex send-key enter` |
| keys | press keys by Wheelhouse's names (`enter`, `escape`, `shift+tab`, `ctrl+…`, `alt+m`, `0`–`9`, `y`, `n`) | `block.event` key press + release (full parity with `server::validate_terminal_keys` and kitty modes) | `rex send-key` |
| capture | the pane's last lines (plain text or ANSI VT with `format=vt`) | `Terminal::format` (`format: "text"` or `"vt"`, `max_bytes` + `blob_read` pagination) | `rex capture [--format=vt] --trim` |
| stream / write | live VT byte stream and raw PTY input for the web app's Ghostty terminal (local and remote `terminal.v1` bindings, keeping Rex PTY dimensions authoritative) | refcounted `session.attach` + `rex.data.terminal.v1` (`Terminal::stream`), `Terminal::write`; concurrent viewers of the same block open a dedicated ephemeral client; remote workers bridge `LiveTerminalStream` over worker-initiated authenticated WebSocket `GET /worker/v1/terminal/{stream_id}` with fast-path input forwarding; `session.detach` runs on close/drop | `capture --format=vt` ANSI snapshot polling (550 ms, woken promptly after writes) / `translate_vt_input` -> `send-key` / `paste` (and `TerminalWrite` / `SendKeys` RPCs on remote CLI workers) |
| records | the status records, read now | `com.superlogical.terminal.program_status` | `rex block call program_status` |
| open | a pane in a tab, or beside another | `session.new_window` / `session.new_split` (`req.session` fast-path) or `session.create` | `rex new`, `rex run` |
| close, rename, focus | | `block.close`, `session.set_block_label`, `session.focus_block` + `client.perform` `session.select` | `block close`, `block rename`, `focus` |

Both the API backend and the CLI backend target this Mac's default local Rex
socket rather than inheriting an ambient `REX_SERVER` from a parent Rex pane
(`Rex::command()` strips `REX_SERVER`; `ApiRex` uses `Endpoint::default_socket()`
unless `WH_REX_ENDPOINT` is explicitly set for a scratch server or benchmark).
Live changes to `execution.rex` (via `settings.json`, `worker.json`, or
`config.v1`) immediately wake the active local follower (`follow_on` /
`follow_mirror`) and worker links to switch backends without restarting.

The mirror (`src/mirror.rs`) holds Rex's sessions, panes and status,
updated by its follower, with a link state (connected, its error,
installed). If Rex isn't installed, it isn't an error: the hub looks for
it again every minute.

Each server, session and pane in the mirror also says how much of it the
last read covered: `complete`, `partial` or `failed`. A Rex session whose
view fails keeps its panes as last read, and a pane whose status fails
keeps its records; both are marked stale (`live.stale`, and the link's
error says why) and read again, waiting longer each time, up to 30 s. A
failed read never shows an agent gone. An agent's docket is released only
after it's been shown gone for the whole grace (six seconds): its pane
closed, or a read in full of its pane, its session or its server's session
list found no agent there. While Rex isn't followed, or a read that would
say failed, the grace holds.

Rex pane ids live in the `block` field of the record, the store and the
apps' JSON. Historical docket records written with older `herdr:*` block
ids still verify cleanly with `wh verify` (docs/record.md). `Live` keeps
`runtime` (`"rex"`) for the apps, and `/api/state` lists `runtimes`.

### Adding a runtime

1. An adapter in `src/runtime/<name>.rs`: its CLI wrapper, its follower
   (a snapshot into `Mirror::replace`, then events), and the verbs above.
2. A `Kind` and a `Runtime` variant in `src/runtime/mod.rs`, its id check
   in `of()`, and its pane variable in `pane_from_env()`.
3. A stand-in like `scripts/fake-rex` for `scripts/build-e2e.sh`, and a
   `WH_…` override to wall the real one off in tests and Wheelhouse Dev.

## Tests

- `cargo test` covers the Rex mirror, pane tracking, multi-agent dockets,
  `MockRex` (`session.attach` enforcement, `rex.data.terminal.v1` chunks,
  refcounted attach/detach, concurrent multi-viewer streams), live
  `execution.rex` backend switching, `key_event` parity with
  `validate_terminal_keys`, `local_endpoint` socket hygiene, local hub API
  routing, and `terminal.v1` remote Ghostty terminals (`control::terminal::tests`
  covering Phase 1 RPC input/keys/VT snapshots, Phase 2 worker-initiated
  WebSocket streaming + fast-path input + concurrent viewers + slow-consumer
  backpressure + auth/ownership + revoke cleanup, CLI fallback, and older-worker
  degradation).
- `REX_SCRATCH_SERVER=unix://… WH_REX=… cargo test --bin wh -- scratch_rex --ignored --test-threads=1`
  runs real-Rex scratch-server integration tests covering `Terminal::stream()`,
  `Terminal::write()`, refcounted `session.attach`/`session.detach`, byte-exact
  plain/kitty key parity, long-scrollback `blob_read`, follower parity, and
  live `cli` <-> `api` backend switching without touching your daily Rex server.
- `just e2e` runs the Build end to end in Rex (`scripts/fake-rex`), the
  Rex runtime suite (`scripts/runtimes-e2e.sh`), agents on a Rex host
  (`scripts/hosts-e2e.sh`), and several agents on one docket
  (`scripts/shared-e2e.sh`).
- `WH_REX` moves the hub's `rex` binary (and pins `execution.rex = "auto"` to
  the CLI stand-in). The e2e suites, the screenshots and Wheelhouse Dev set it
  so none of them reaches your own Rex. `WH_REX_ENDPOINT` overrides the API
  backend's local Rex socket for scratch-server harnesses and benchmarks.
