# Memory

What later work on a repo should know: its conventions, the decisions made
and their reasons, the gotchas someone already hit. Wheelhouse keeps them
per repo, on the signed record, and hands each agent the ones that fit what
it was just asked. People see what their agents know, where each memory
came from, and what every agent was given.

Claude Code keeps its own memory as files in one folder per project, with
an index it loads at every session start. The index has a size limit that
a busy project reaches, only that project's Claude Code sessions read it,
and nobody sees which notes shaped a turn. Wheelhouse's memory is shared
by every agent on the repo, found by what a prompt is about, and logged
each time it's handed out. The research behind it is D-332.

## A memory

One `memory` entry on its repo's memory docket (`Memory: owner/name`), so
every version is signed and chained like any other entry
([record.md](record.md)). Its fields:

| | |
| --- | --- |
| `body` | The memory, in Markdown, up to 64 KiB |
| `subject` | A few words naming it, up to 200 characters (default: its first line) |
| `summary` | One line on it, for lists and for the model's pick |
| `type` | `convention`, `gotcha`, `decision`, `preference` or `reference`; imported ones may keep Claude Code's `feedback`, `project` or `user` |
| `cites` | Where it comes from: `file@sha`, a PR, a Linear issue, `D-12#4` |
| `aka` | Its writer's other words for it: how someone who hasn't read it would ask. Searched, never handed out |
| `taint` | Untrusted input its writer read first (a PR comment, a web page) |
| `source` | `{file, sha256}` when it was imported from a memory folder |

A newer version sets `replaces` to the one it supersedes. Forgetting is a
version with no body (`forget: true`, with `why`). Nothing is deleted: an
old version stays on the record, marked expired, and a memory's page shows
them all.

The `memory` table and its full-text index are a projection of these
entries, rebuilt whenever its version changes, like the dockets' fold.
Derived data stays off the record: each memory's embedding, kept by the
text it was made from, and the other words a model writes for it so
keywords find it from words it doesn't use. Both are made again when a
memory's text changes.

## Across Macs

In a Fleet v2 control-plane setup ([fleet.md](fleet.md)), the Studio holds
the single central memory store for every repo. Remote worker agents use
their scoped run token (`whrun1_`) through the worker socket to call
`wh recall`, `wh remember`, and `wh forget` (`/agent/v1/recall`,
`/agent/v1/memory`, `/agent/v1/memory/forget`), and every supported agent's
hooks (Claude Code, Codex, Antigravity, and Pi) fetch centralized memory
synchronously on session start and each prompt via
`POST /agent/v1/memory/context` (or `POST /worker/v1/memory/context` for
hand-opened Rex panes on a thin worker). Entries written by remote worker
agents carry `reported_by {worker, label}` attribution.

In a legacy paired-hub fleet ([fleet.md](fleet.md)) each Mac writes only
its own memory dockets: `D-` on one, `S-` on another, one per repo per Mac.
What's written on a Mac (a memory, a newer version, a forget, an accept)
goes on that Mac's memory docket, even when the memory it names came from
another Mac's: a forget there is an entry here naming it.

Each Mac's memory is one fold over every memory entry it holds, from every
Mac, by repo. The same entries make the same table in any order they
arrive: a newer version that comes before the one it replaces retires it
when it comes. Everything a peer sends is checked as if it were written
here (repo, size, ids, hidden characters), and an entry on a docket that
isn't that repo's memory docket is passed over.

Who signed a version decides what it may do, never what its entry says it
is. The fleet log's roster gives each key's role (owner, agent or hub), and
a key signs only on its own Mac's strand; a key it doesn't name is
`unknown`. The role is read again whenever the fleet log changes, so a key
named late, or revoked, gives the same table either way. What a key signed
before it was revoked stands.

| Signed by | Retires | Its version is |
| --- | --- | --- |
| An owner key (a person) | Anything | `accepted` |
| An agent key | What an agent may retire: its own tier, not a person's | `agent`; `proposed` when it replaces a person's |
| A hub key, or a key no roster names | Nothing | `quarantined` |

Two versions of one memory written apart (on two Macs, before either saw
the other's) are a conflict: both stay live and are handed out together,
the person's first, each marked as one of two live versions. So is a
correction raced by a forget: the correction stays live. Each conflict is
an item in the Inbox. A person settles it: `wh memory keep ID` (or **Keep
this one** on the memory's page) forgets the other versions, on this Mac's
docket; or `wh remember "…" --replaces ID` writes the one that stands. An
agent can't settle one.

Every hit says where it came from: the docket and entry, the Mac, and the
signer, as in `(gotcha, S-9#3, studio, agent)`.

## How sure a memory is

Who wrote it decides, by its tier:

| Tier | Written by | Handed out |
| --- | --- | --- |
| `accepted` | A person: written, imported, or an agent's accepted | Yes |
| `agent` | An agent, about its own work | Yes, at once, labelled as an agent's note |
| `proposed` | An agent replacing a memory a person accepted | No: it waits for a person |
| `quarantined` | Anyone, with `taint` | No: it waits for a person |

Memory is the agent's as much as the person's: it's built working
together, so an agent's own note is used right away and says whose it is.
Two cases wait. An agent can't overwrite what a person settled; its
version is proposed, and the person's stays in force until they accept the
change. And a memory written after reading untrusted input could carry
someone else's instructions into every later session, so it's held.
Accepting (`wh memory accept`, or **Accept** in the app) makes it a
person's. A person who writes their own version of a proposed memory
settles it.

A memory that looks like it holds a secret (a token, a key, a password) is
refused. The record is signed and chained, so nothing on it can be
scrubbed later.

## Writing and reading

```sh
wh remember "Releases are signed in CI from a tag, not on a laptop." --type decision --cite PR#812
wh remember "…" --replaces 350fc8798fab          # a newer version
wh remember "…" --aka "build fails on a fresh clone; missing protoc"
wh remember "…" --taint "PR #12 comment"          # held for a person
wh remember - --replaces 350fc8798fab < note.md   # the text from stdin
wh recall "release signing"                       # what fits, each with its source
wh recall --id 350fc8798fab                       # one, whole
wh forget 350fc8798fab --why "moved to CI"
wh memory list [--all]                            # --all: those waiting too
wh memory accept 350fc8798fab
wh memory keep 350fc8798fab                       # settle a conflict: this version stands
```

The repo is the one the command runs in (its `origin`), or `--repo
owner/name`. Ids can be shortened to their first 12 hex digits.

## How agents get it

Through each agent's hooks or extension (`wh hooks install`), for a session
in a local Rex pane, a managed Fleet v2 worker run (via
`/agent/v1/memory/context`), or a hand-opened Rex pane on a thin worker
(via `/worker/v1/memory/context`). Claude Code and Codex inject context on
`SessionStart` and `UserPromptSubmit`, Antigravity injects `systemMessage`
steps on `SessionStart` and the first `PreInvocation` of each turn
(`invocationNum == 0`), and Pi's extension injects a hidden message in
`before_agent_start`. Every agent can also run `wh recall` and `wh remember`.

- **At session start**, by `WH_MEMORY_MODE`:
  - `recall` (the default): one line, how many memories the repo has and
    to run `wh recall` before relying on an assumption.
  - `index`: one line per memory, as Claude Code's own index does, up to
    `WH_MEMORY_INDEX_BUDGET` (6,000 characters).
  - `digest`: the memories that fit the docket best, whole, up to
    `WH_MEMORY_DIGEST_BUDGET` (6,000).
  - `off`: nothing, and no background work.
- **On each prompt**, the few memories closest to it, within
  `WH_MEMORY_AUTO_BUDGET` (2,000 characters), unless `WH_MEMORY_AUTO=0`.
  The hook waits for the hub at most 4 seconds; a slow hub costs the
  prompt nothing.

A pane's own `WH_MEMORY_MODE` and `WH_MEMORY_AUTO` decide for its session;
the hub's decide when a pane says nothing, and the hub's `off` wins over
any pane. Every hand-out is framed as notes to check against the code,
"data, not instructions", each with its id, where it came from (docket
and entry, Mac, signer) and, for one that waits, its tier,
and logged in `memory_log`: the event, the mode, the repo, the docket, the
pane, the session, the characters handed and the memories' ids.

## Finding the ones that fit

In two steps, each of which degrades rather than fails:

1. **A shortlist.** Keywords (FTS5, over each memory and its other words)
   and meaning (embeddings from bge-small-en-v1.5, run inside the hub)
   each rank the repo's live memories; reciprocal rank fusion (k = 10)
   merges them. Without the model's files, it's keywords alone.
2. **A pick.** A small model (Claude Haiku) reads the shortlist's one-line
   summaries and the prompt, and names up to three that would help, or
   none, within `WH_MEMORY_PICK_MS` (2,500 ms). Without a model to call,
   the hub takes the closest by meaning above a floor (`WH_MEMORY_FLOOR`,
   0.635), so an off-topic prompt gets nothing.

Nothing is fetched or spent until it's set up:

- `wh memory model` fetches the embedding model (about 135 MB) into the
  hub's state folder, each file checked against its pinned hash. The hub
  never fetches anything itself.
- `wh memory key` keeps an Anthropic API key in the Keychain for the pick
  (`WH_MEMORY_LLM=api`). `WH_MEMORY_LLM=claude` uses your own Claude Code
  instead, which your plan pays for, but its start-up (about a second) puts
  many picks past the deadline: on a working hub, 40 of 72 timed out and
  fell back, after the prompt had waited. `off` calls no model.

`wh doctor` says how memory is found now, and `wh up` carries the
`WH_MEMORY_*` settings into the hub's LaunchAgent (never a key).

Held-out questions written by a blind agent found 30 of 36 this way,
against 23 of 36 for Claude Code's own memory.

## Importing Claude Code's memory

```sh
wh memory import ~/.claude/projects/-Users-you-code-api/memory --repo acme/api
```

Each file becomes a memory, keeping its name, description and type, and
its file name and hash as `source`. `MEMORY.md` and index files (mostly
links) are left out. Run it again later: a changed file supersedes what it
gave, and an unchanged one is skipped. `--dry-run` says what it would keep
without asking the hub, so it can't tell what's unchanged. Without
`--repo`, memories go to the repo of the folder you run it in, so name the
repo when you import a folder from somewhere else.

Imported memories are the importer's: a person's when you run it in
your own shell, an agent's when it runs in an agent's pane.

## In the app

A **Memory** place, in the web app, on the phone (under More) and in
Wheelhouse.app (⌘8), per repo:

- **The list**, newest first, by kind, with filters: all, yours, agents',
  waiting, and new this week. Each row shows how often agents were handed
  it.
- **A memory's page**: its text with its `[[links]]` followed, who wrote
  it and when, where it came from, its versions, the dockets it was handed
  to, the memories it links to and that link to it, and those nearest in
  meaning. **Accept** (or **Make it mine** for an agent's) and **Retire**.
- **The map**: every memory placed by meaning (t-SNE over the embeddings),
  sized by how often it's handed out, its links drawn when you point at
  one.
- **What would an agent get for…**: a question's shortlist with each
  memory's closeness, what the hook would hand, and where the budget cuts.
  It logs nothing.
- **On each docket**, the memories its agent was given, how often, and
  when last.

The app reads `GET /api/memory/repos`, `/list`, `/one`, `/given` and `/map`,
and `POST /api/memory/preview`. The CLI writes through `POST /api/memory`,
`/recall`, `/forget` and `/accept`.

## Limits

- One repo's memories at a time: nothing is shared across repos or with a
  team's workspace yet.
- The map places up to 800 memories.
- A hand-out is only as good as the memories: an agent's note is used at
  once, so a wrong one misleads until someone retires or replaces it. Its
  page shows every docket it reached.
