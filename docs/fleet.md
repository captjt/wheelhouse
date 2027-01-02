# Fleets

A fleet is your Macs working as one: a control plane and its workers. One
Mac's hub, called the Studio here, is the **control plane**. It keeps the
dockets, decides where each run goes, holds your approvals, and makes every
write to GitHub. Your other Macs **enroll** as its **workers**. Each runs
the agents the Studio places on it, in that Mac's own Rex, and reports on
them.

This page is for whoever keeps a fleet running or works on its code: how
it works, what to run, and what happens when something fails. The user's
guide is on getwheelhouse.dev, under "Fleet"
(`site/src/content/docs/fleet/`), starting at [Your Macs, one
fleet](https://getwheelhouse.dev/fleet/overview/). Its pages have the
step-by-step how-tos, and this page links to them rather than repeat
them. Fleets are experimental.

## The model

| | Control plane and workers |
| --- | --- |
| What crosses between Macs | Runs: the Studio places work on a worker, which reports back. No record is copied |
| Who writes a docket | The Studio, for every docket it numbers. A worker never writes the record |
| Where an agent runs | Any worker, in that Mac's Rex |
| Where you answer it | The Studio's app, for every run on every Mac |
| GitHub writes | The Studio's publisher only |
| Set up with | `wh workers invite`, `wh worker enroll` |

This needs Wheelhouse and Rex on each Mac, on the same build, with
Tailscale signed in as you.

### What lives where

| Where | What it holds and does |
| --- | --- |
| The Studio's hub, the control plane | The dockets and their records. Every run and attempt, in the store's `exec_*` tables. Placement. The change feed the apps read. The effect ledger and the publisher, with the Studio's own `gh` login. Review and Build's intake. Build's checkpoints. Its control key (`exec-control`, in the hub's keyring), which signs every answer to a worker |
| Every hub's embedded worker | Part of `wh serve`. It starts that hub's runs in its Mac's Rex. Its label is the hub's node id (`studio`), or `this-mac` |
| A thin worker (`wh up --worker` / `wh worker serve`) | A lightweight worker-only daemon (LaunchAgent `dev.wheelhouse.worker`) with no local `wheelhouse.db`, no local control plane, and no `:7500` Web UI. It runs the local Rex mirror, `worker/journal.db`, `worker.pid`, remote control-plane links, interactive RPCs, live `config.v1` hot reload, and `/worker/local/v1/*`, `/agent/v1/*`, and `/api/hook` on the Unix socket |
| An enrolled Mac's full hub | Its own dockets and its own control plane, as before. Its worker is linked to the Studio too, with its own journal (`<WH_STATE>/worker/journal.db`) and key (`<WH_STATE>/worker/worker.seed`) |
| Each Mac's Rex | The panes. One worker drives each Rex, so the Studio doesn't follow an enrolled Mac's Rex as a Rex host, and refuses a `--host rex:` start on it |

Every hub is a control plane for its own Mac: a fleet of one. Every agent
Wheelhouse starts is a run (`wh start`, Start an agent in the apps,
Review's and Build's agents), placed on that hub's embedded worker. With
`execution.slots` at 0, the default, nothing queues that didn't before.

Enrolling a Mac links its worker to the Studio. On a thin worker
(`wh up --worker` / `wh worker serve`), or whenever `WH_CONTROL` is set,
`wh` talks directly to the Studio over HTTP/HTTPS (remote-first CLI), so
new dockets and runs go straight to the Studio. On a Mac running a full
hub beside its enrolled worker, the worker takes runs from both control
planes and its journal counts slots and workspace locks across both, so
neither can overbook the Mac. Without `WH_CONTROL`, local `wh` commands on
that full-hub Mac talk to its own hub (for its own `D-` dockets), while
`execution.control` disables local Review and Build intake so new PRs and
issues stay on the Studio.

One kind of start makes no run, and takes the path it always has: a Teams
workspace's shared docket (`ACME-12`). A start, `wh join` or `wh leave` on
one works as it always has; `POST /api/v1/runs` refuses it.

Two kinds of run don't open a pane through a worker: `wh join` records a
run on a pane that's already there (it starts running), and a start on a
Rex host (`--host rex:<label>`) is a run on the hub's embedded worker,
which drives that host's Rex itself, as before.

## The control plane and its workers

### Enrolling a Mac

[Add a Mac as a worker](https://getwheelhouse.dev/fleet/workers/) is the
how-to. In short:

```sh
wh workers invite mbp --projects 'acme/*' --roles agent,reviewer,checker   # on the Studio
wh worker enroll --server https://studio.<tailnet>.ts.net:7500             # on the laptop
```

- **The invite** is a one-use code, `whinv1_<secret>.<fingerprint>`. The
  fingerprint is the Studio's control key's. It's printed once, good for
  15 minutes (`--ttl`, up to a day), and the Studio keeps only its hash
  (`exec_invites`). `wh workers invite` also takes `--slots`, `--pool` and
  `--label`, which become the worker's grant.
- **The code never goes on a command line.** `wh worker enroll` asks for
  it at a prompt that doesn't echo it; `--code -` reads it from stdin.
  Logs never hold it: Wheelhouse redacts `whinv1_`, `whrun1_`, `whown1_` and
  `whsbx1.` tokens.
- **Enrolling** makes the worker's key, then sends the code, the public key,
  the label and what the Mac can do (`POST /worker/v1/enroll`). The Studio
  marks the code used, adds the worker (`exec_workers`, enrollment 1, the
  invite's grant), audits it (`exec_audit`), and answers, signed with its
  control key over the code's hash. The laptop checks that signature
  against the fingerprint in the code before it keeps anything, then pins
  the Studio's ID, key and address in its journal, sets `execution.control`
  to the Studio's address, and registers.
- **What it refuses.** Before sending, a code whose fingerprint is its own
  hub's (so the code isn't spent). After, an answer that names another
  code, or one for a Studio it already pinned with another key, until `wh
  worker leave` for it. A used, expired or unknown code gets 403 and
  nothing more.

Enrolling doesn't depend on node ids or on `rex hosts`. A thin worker
(`wh worker serve`) has no local hub or docket prefix, so enrolling works
with any Studio prefix. If you enroll a Mac running a full hub, give the
Studio its own `fleet.prefix` (such as `S`), because `wh worker enroll`
refuses when both hubs share the same prefix.

**Grants.** A worker's grant says what the Studio may send it: repos
(`--projects`, folders only when empty), roles (`agent` unless set;
`reviewer`, `checker`, `builder`, `helper`), slots (4 unless set), pools
and labels. `wh workers grant NAME` changes only the options given, and
takes effect at the next placement: a narrower grant ends no run. The
worker hears of it on its next exchange, before any command in it. Labels
come only from you; what a worker has (its OS, `git`, `rust`, `xcode`) it
reports itself.

**Pools.** `wh pools set mac --projects 'acme/*'` makes a host pool, and
`wh workers grant mbp --pools mac` puts a worker in it. A pool may narrow
what its runs are for (`--projects`, `--roles`) beyond its members'
grants. `wh pools rm` is refused while a worker, an unused invite or a live
run names the pool. A pool removed and made again under its name is a new
pool.

### Centralized worker configuration (`config.v1`)

Each worker resolves its live settings in strict precedence: system
defaults, then its local `~/.config/wheelhouse/worker.json` (or
`WH_WORKER_CONFIG`, falling back to `settings.json`), then control-plane
overrides pushed over `/worker/v1/exchange`, clamped by local guardrails.
Changes apply live without restarting the worker.

- **Control plane (`wh workers config`, Web & Mac Settings → Workers):**
  `wh workers config mbp` prints desired, local, locked, and effective
  values. Flags (`--slots`, `--min-disk`, `--register-deadline`, `--rex`,
  `--keep-awake`, `--on-battery`, `--report-unmanaged`, `--checkout
  OWNER/NAME=/path`, `--unset-checkout`, `--allowed-folder`, `--path-dir`,
  `--clear KEY`) update the worker live through `PATCH
  /api/v1/workers/{worker}/config` (optimistic locking on `revision`).
- **Local guardrails (`worker.json`):** A Mac can lock specific keys
  (`locked_keys`), enforce a hard slot ceiling (`slots_ceiling`, clamping
  even unlimited `0`), restrict folder workspaces to specific roots
  (`allowed_folders`), and declare its own repo `checkouts` decoupled from
  Review/Build config.
- **Capability probing:** Workers probe real installed agent CLIs (`claude`,
  `codex`, `agy`, `pi`), their real Wheelhouse hook status (including
  Codex `~/.codex/hooks.json`), and developer tools (`git`, `rust`, `node`,
  `python`, `xcode`, `docker`, `gh`, `go`, `swift`) off-lock and report
  them on `Register` and live `ExchangeRequest.capabilities`.

### Remote-first CLI and owner bearer tokens

When `WH_CONTROL` is set, when the local Unix socket is a thin worker
daemon (`wh worker serve`, answering `GET /api/v1/worker/mode` with
`mode: "worker"`), or when no local hub socket is running and
`execution.control` points at a remote control plane, `wh` sends API
requests directly to that control plane over HTTP/HTTPS (requesting and
decoding `gzip` answers automatically). Pass `--local` or set `WH_LOCAL=1`
to force the local Unix socket; local-only paths (`/worker/local/v1/*`,
`/agent/v1/*`, `/api/hook`, `/api/v1/worker/*`, `/api/hub/stop`) always
stay on the local socket.

Remote CLI and non-Tailscale reverse-proxy deployments authenticate with
cryptographic `whown1_` owner tokens:

```sh
wh auth token create --label laptop --save   # mints token and writes ~/.config/wheelhouse/owner.token (0600)
wh auth token ls                             # lists token metadata (never prints raw tokens)
wh auth token revoke <id-or-prefix>          # revokes immediately
```

`wh` reads `WH_OWNER_TOKEN` first, then `WH_OWNER_TOKEN_FILE` (default
`~/.config/wheelhouse/owner.token`). Two Hub settings harden remote access:

- `hub.require_owner_token` (`WH_REQUIRE_OWNER_TOKEN`): requires a valid
  `Authorization: Bearer whown1_...` token on every `/api/*` and
  non-GET/HEAD request on the tailnet listener (spoofable browser headers
  never bypass it; `tailscale-user-login` remains only for static UI
  GET/HEAD assets).
- `hub.allowed_hosts` (`WH_ALLOWED_HOSTS`): accepts extra hostnames or
  `*.domain` patterns alongside loopback and `*.ts.net` on the HTTP and
  tailnet Host guard. Non-tailnet requests matching a non-loopback allowed
  host must carry a verified `whown1_` owner token for all `/api/*` calls
  (reads and writes alike).

On the tailnet listener, eligible API JSON and web assets are compressed
with gzip; `/api/events` (SSE) and signed `/worker/v1/*` and `/agent/v1/*`
routes bypass compression and ETags.

### Unmanaged MacBook Rex panes (`unmanaged.v1`)

Thin workers (`wh worker serve`) report hand-opened local Rex agent panes
in `RuntimeInventory.unmanaged_panes` by default (`report_unmanaged: true`;
full dual-brain hubs default `false` so their local hub avoids duplicate
dockets, overridable via `worker.json` or `wh workers config`). When a
reported pane is active or waiting on a prompt, the Studio opens one
docket, pushes `Command::AdoptPane` (never restarting the pane), projects
its live status and prompts into the Inbox, notifications, and phone push,
and records its hooks through `/api/hook`. Claude Code, Codex, Antigravity,
and Pi hooks in hand-opened Rex panes on a thin worker (adopted or newly
started unmanaged panes) fetch centralized Studio memory synchronously via
`POST /worker/v1/memory/context` using the worker's signed session. Running
`wh join S-12` inside a hand-opened Rex pane on an enrolled worker moves
that pane onto `S-12` via `POST /api/v1/workers/{worker}/adopt`
(owner-gated).

### Drain, revoke, rotate, leave

| To | Run | What happens |
| --- | --- | --- |
| Send it nothing new | `wh workers drain mbp` (`undrain` to undo), on the Studio | It takes no offers; what it runs goes on |
| Remove it for good | `wh workers revoke mbp --reason "…"`, on the Studio | Below |
| Give it a new key | `wh workers invite mbp --rotate` on the Studio, then `wh worker rotate` on the laptop | The laptop writes a fresh ML-DSA-65 key atomically (`0600` tagged `mldsa65:` seed) beside the old (`worker.seed.next`) before it sends anything, and proves it with the old key (supporting both same-algorithm and cross-algorithm `ed25519 -> mldsa65` rotation). The Studio raises its enrollment, retires the old key (`exec_worker_keys` keeps both keys and their `pubkey`s), and moves the worker's unacknowledged commands and live attempts to the new enrollment. Its runs keep going |
| Rotate the Studio's `exec-control` key | `wh control rotate-key`, on the Studio | Rotates `exec-control` to a fresh ML-DSA-65 key, stores a dual-signed `ControlKeyRollover` proof (`wh-control-rotate/v1`, signed by both old and new control keys) in `meta`, and queues `Command::RotateControlKey` for active `crypto.pq.v1` workers. Online workers verify both signatures on `/worker/v1/exchange` and atomically update `control.<id>.key` and `control.<id>.pubkey` in `wj_meta` without dropping live runs. Reconnecting workers verify `Welcome.control_key_rollover` on `/worker/v1/register`. Offline or pre-PQ workers that miss rollover fail closed and recover cleanly via revoke + `wh worker leave` + re-invite + `wh worker enroll` |
| Stop the laptop taking the Studio's work | `wh worker leave`, on the laptop | Refused while the Studio's runs there haven't ended. Clears `execution.control`. The Studio still lists the worker until you revoke it |

**Revoking** stops the worker's key, its session and every run token it
held, at once. Its waiting exchange is answered with a signed `Revoke`, and
its next request gets a final 401. It takes nothing more and stops its link,
keeping its journal for you to look at. On the Studio, its live attempts go
uncertain, and offers it never started end not started. A revoke also
counts as proof that its runs can't write any more, so `wh run mark-lost`
on one frees its slot and workspace lock at once. A revoked Mac comes back
only by enrolling again, with a new invite.

**A copied Mac.** Two machines with one worker key (one restored from the
other's backup) both report it, and both are quarantined: they take
nothing. So are two workers that report the same Rex. Revoke the worker on
the Studio, run `wh worker leave --new-key` on each Mac, then enroll each
with an invite of its own. `--new-key` is refused while another control
plane is still pinned, or while the hub's own runs are live there.

### How a worker connects

A worker connects out to the Studio, over HTTPS on the tailnet, at the
address it enrolled with (`https://studio.<tailnet>.ts.net:7500`, from `wh
web --publish`). The Studio never connects to a worker, and never follows
its Rex. Everything goes over these routes:

| Route | For |
| --- | --- |
| `POST /worker/v1/enroll` | Enrolling, and rotating a key |
| `POST /worker/v1/register` | Each new connection: the worker's full inventory, and the Studio's verdict on each attempt |
| `POST /worker/v1/exchange` | Steady state: a long poll of up to 10 s that brings commands one way and events the other. It's also the heartbeat |
| `GET`, `PUT /worker/v1/blobs/{digest}` | Files a run needs (a bundle, an image) and files it hands back (a receipt, a result, a checkpoint), up to 25 MiB each |
| `POST /worker/v1/tokens/claim` | A run's token for its agent's `wh` |
| `POST /worker/v1/memory/context` | Centralized memory lookup for adopted or hand-opened panes on a host worker |
| `GET /worker/v1/terminal/{stream_id}` | Worker-initiated authenticated WebSocket (`terminal.v1`) bridging a live remote `rex.data.terminal.v1` pane stream to the control plane's browser SSE, plus fast-path PTY input |

**Signed both ways (ML-DSA-65 default, legacy Ed25519 compatible).** Each
request carries the worker's ID and a signature (`x-wh-sig`, up to 8,192
base64 chars) by its signing key (FIPS 204 **ML-DSA-65** for new and
rotated workers; legacy **Ed25519** remains supported permanently) over
the Studio's ID, the worker's ID and enrollment, the method, the path,
the time and the body's SHA-256. Compact 72-character key ids
(`mldsa65:<64 hex>` or `ed25519:<64 hex>`) travel on every wire message,
paired with optional base64 public key fields (`Enroll.pubkey`,
`Enrolled.control_pubkey`, `CapacityReserved.receipt_pubkey`) so legacy
v1 JSON shapes stay wire-compatible. Both algorithms share one 128-bit
fingerprint (`SHA-256(raw_pk)[..16]` hex). The Studio checks the signature
from the headers before it reads the body. A request from a revoked or
replaced key, an old session, more than 5 minutes off the Studio's clock,
or seen before (`fleet_seen`, kept across a restart) is refused. Each
worker has its own rate (100 a second, bursts of 400), so one that floods
gets 429 and no other does. Every answer is signed by the Studio's control
key (`x-wh-control-sig`), and the worker checks it against the key and
fingerprint it pinned before it acts on anything, so a proxy that ends TLS
can't change a command. Workers and control planes advertise `crypto.pq.v1`
in capabilities to enable dual-signed `exec-control` key rollover.

`/worker/v1/*` is outside the tailnet listener's owner check (a worker's
request isn't one of yours from a browser): the signature is its check.

**Registering.** At each new connection the worker sends everything it
holds, and the Studio, in one transaction, starts a new session (older
sessions' requests get 401), notes the worker's Rex (one driver each), and
settles every attempt it has there: **continue** when the worker shows it
live, **inspect** when it can't see it fully, **stop** when it was canceled
meanwhile, **void** for an offer the Studio no longer holds. At most 8
registers run at once; the 9th waits, told how long.

**Nothing lost, nothing twice.** Commands to a worker are numbered per
enrollment and kept (`exec_outbox`) until the worker says it journaled
them; it applies each once, by its ID, and answers a repeat with its first
answer. Events from a worker are numbered per stream (one per attempt), and
journaled on the worker before they're sent, then sent again until the
Studio acknowledges them. The Studio admits each in order, once: the same
event again changes nothing; a gap is held (64 per stream) and asked for;
different bytes under a number already taken stop that stream and
quarantine its attempt (`stream_conflict`). Lanes keep a cancel ahead of
anything else: control commands first, then input, then runs, then
telemetry.

**Versions and build commit skew.** At register the two agree on a protocol
version and its features. A worker without a feature a run needs isn't
offered it (`missing_feature`): Review and Build's roles need the newer
features. Each worker also reports its build `version`, `commit`
(`WH_COMMIT`), and `branch` (`WH_BRANCH`) inside `WorkerConfigReport` (and
locally on `GET /api/v1/worker/status` and `GET /api/v1/worker/mode`).
Commit skew against the control plane surfaces in `wh doctor`
(`worker_version`), `wh workers ls` / `show` / `config`, `wh worker status`,
and Web/Mac **Settings → Workers** (`outdated` badge + copyable update
command). Keep every Mac on the same build with `git pull && just update`.

### Runs and attempts

A **run** is one piece of agent work on a docket, named after it: `S-12/r1`
is S-12's first run. An **attempt** is one try of it on one worker:
`S-12/r1.1`, then `S-12/r1.2` after a retry. Under the names, each has a
32-hex ID; `wh run show` takes the name, the ID, or the ID's first 8
characters. A run's name is given when it's accepted, and kept for good.

| Command | Does |
| --- | --- |
| `wh run start [-C DIR \| --repo R --head SHA] [--on W \| --auto \| --pool P] [--requires X] [--priority P] "prompt"` | Starts one. Prints `S-12/r1 queued (request d799ea38)`. `--preview` says where it would go and starts nothing; `--wait` follows it until its agent runs |
| `wh run ls [--all] [--docket D] [--worker W] [--status queued]` | Live runs, newest first, each queued one with why it waits. On an enrolled laptop, the Studio's runs there are listed apart |
| `wh run show RUN` | The run, each attempt, where it is, what's been seen of it, and what you can do now |
| `wh run why RUN` | Each worker and pool it could go to, eligible or why not, with slots and score; the accounts' permits; its place in the queue |
| `wh run follow RUN` | Each change until it ends |
| `wh run cancel RUN [--keep-pane]` | Cancels it. Its pane closes unless `--keep-pane` |
| `wh run retry RUN [--supersede]` | A new attempt of a run that failed, was lost, never started or was superseded. `--supersede` first ends an uncertain or quarantined attempt |
| `wh run mark-lost RUN --reason "…"` | Ends an uncertain or quarantined run as lost, with no new attempt |
| `wh run resolve RUN --as lost\|canceled --reason "…"` | Ends a quarantined run, once its pane is closed |

**Request IDs.** Every start carries one (`--request-id`, or a new one).
The same ID again answers the same run, never a second one; the same ID
with a different request is refused. A start whose answer was lost on the
way prints its request ID and the command that shows the run. Commands on a
run carry the revision they read, and one that crossed a change is refused
and shows the run as it is now.

`wh run` and `wh workers` exit 0 when done, 2 when refused, 3
when it can't be said how it went (with the request ID), 4 when `follow` or
`--wait` sees it end otherwise than `exited` or `completed`, and 1 on any
other error. `--json` prints the answer, or the error, on stdout.

#### What a user sees

| Run status | Means |
| --- | --- |
| `queued` | Waiting for a worker; `wh run why` says why |
| `placing` | Offered to a worker, which is reserving a slot and preparing its workspace |
| `starting` | Its pane is opening |
| `running`, `waiting` | Its agent runs; `waiting` while it waits on a person (a permission prompt) |
| `suspended` | Its provider's sandbox is paused while idle. It wakes when a person or a command needs it ([Providers and sandboxes](#providers-and-sandboxes)) |
| `finishing`, `stopping` | Its agent ended and its results are being collected; or a cancel is waiting for the pane to close |
| `uncertain` | Wheelhouse can't tell whether its agent still runs |
| `ended` | With an outcome: `exited` (an interactive agent left), `completed` (a role's result arrived), `failed`, `canceled`, `lost`, `not_started`, `superseded` |

A run whose attempt never started for a reason worth retrying is queued
again by itself, up to 3 times.

An attempt's own phase is finer: `offered`, `reserved`, `preparing`,
`starting`, `running`, `waiting`, `suspended`, `finishing`, `stopping`,
`unknown`, `quarantined`, `ended`. Beside it, each attempt shows how well it's seen:
`current` (its worker reported in the last 30 s, seeing the pane fully),
`stale` (it reports, but can't see this pane fully), `unreachable` (its
worker hasn't reported for 30 s), or `unknown` (nothing trustworthy yet,
as after a new boot).

#### How an attempt starts

The Studio **offers** the attempt to a worker, which reserves a slot and
the workspace on its own, then **prepares** the workspace: a folder that
must exist on that Mac and be one it allows, or a Git checkout of its own
at the run's commit. Then it **binds** a pane in its Rex, which runs `wh
__activate`: an inert wrapper, holding no task and no secret. The wrapper
registers with its worker and waits. The Studio **activates** it once; the
Studio writes the agent's claim on its docket before the wrapper runs the
agent, so the agent's first hook finds its docket. A wrapper that doesn't
register within 60 s (`execution.register_deadline`) has its pane closed,
and the attempt ends not started. A pane whose start can't be confirmed
never runs an agent.

Every pane create is journaled on the worker before Rex is asked, with an
idempotency key, so a create whose answer was lost is found by its pane,
never made twice.

#### Stalls and quarantine

Elapsed time never ends an attempt by itself. Every minute the Studio
looks for attempts stuck in `starting` or `stopping` for 10 minutes
(`execution.starting_stall`), or `unknown` for 30 (`execution.unknown_stall`),
and asks their worker to look again. If that settles nothing, the attempt is
**quarantined**: it shows in Attention ("S-7/r1.1 stalled while uncertain:
inspect it, retry it, or mark it lost") and keeps its slot until you act.
A worker that can't be reached hasn't looked, so its attempts wait for it.

A run you mark lost, or supersede while uncertain, keeps its slot, its
account permit and its workspace lock until its pane is shown closed (or
its worker is revoked), so an old agent that may still run never shares a
workspace with a new one.

#### On the record

The hub writes a run's milestones on its docket, as itself, in the same
transaction as the change: `observed` entries with `what: "run"`
(`requested`, `retried`, `cancel-requested`, `ended`, and when it goes
uncertain, is settled, or is quarantined), and the agent's `claim` and
`release` with the run's fields. Offers, placement, capacity, heartbeats,
tokens and grants stay off the record. What rests on a worker's word (an
agent's hooks, a check it ran) carries `reported_by {worker, label}`, and
shows as **said**, never witnessed.

#### The agent's own `wh`

A run's agent uses `wh` as any agent does. On a worker, its `wh` reaches
the worker's own socket, which checks that the caller descends from that
run's agent and forwards to the Studio, signed by the worker, with a token
for that run alone (`whrun1_…`, in a 0600 file; the Studio keeps its hash
in `exec_tokens`). The token supports full `/agent/v1/*` CLI parity for its
own docket and repo (`brief`, `show`, `intent`, `set`, `whoami`, `note`,
`attach`, `images`, `share`, `send`, `reply`, `inbox`, `read`, `wait`,
`recall`, `remember`, `forget`, and `check` reported as said). On session
start and each prompt, Claude Code, Codex, Antigravity, and Pi hooks
synchronously fetch centralized Studio memory via `POST
/agent/v1/memory/context`. The token can't approve, change Settings, or start or cancel a run. It's renewed while the run lives, for 12
hours at a time, and dies with the attempt or the worker's revocation. On a
worker the agent runs as your own user, so these checks keep an agent to
the `wh` it was given; they can't contain a hostile one.

#### Remote telemetry (`telemetry.v1`) and subagents (`subagents.v1`)

- **Usage telemetry (`telemetry.v1`):** Workers scan each managed remote
  attempt's transcripts (including subagents) periodically, on `Stop`, and
  before attempt end, sending compact per-minute `EventBody::UsageReported`
  rows over `Lane::Telemetry`. The Studio stores them in `usage` with
  `worker` attribution so **Recap** (and Calls Listener usage) reflects
  remote Macs and ephemeral sandboxes without scanning local disk for
  remote claims.
- **Subagents (`subagents.v1`):** Workers stream live remote subagent
  snapshots on `Inventory.subagents` and emit durable `EventBody::Subagents`
  summaries on `Stop` and attempt end (chunked under 48 KiB, marked `said`
  with `reported_by`). The Studio merges live and persisted remote
  subagents seamlessly into each docket's **Subagents** view even after a
  worker sleeps or disconnects.

### Placement

| Placement | Goes to |
| --- | --- |
| Auto (`--auto`) | A Git workspace: any worker it fits. A folder stays on the Mac the run is made on |
| This Mac (none given, for a folder) | The Mac the run is made on: a folder is a path on one Mac. From the phone or the web app, that's the Studio |
| A worker (`--on mbp`) | That worker only; the run waits for it while it's away |
| A pool (`--pool mac`) | One of the pool's members. A Git workspace only |
| A provider's pool (`--pool yard:rex-claude`) | A sandbox from that provider ([Providers and sandboxes](#providers-and-sandboxes)). A Git workspace only, sent as a bundle. Never by `--auto` |

A Git workspace (`--repo acme/api --head SHA`) is a checkout made for the
run on whichever worker takes it, from that worker's clone of the repo, or
from a bundle the Studio sends; it's removed once the run ends and its pane
closes. A worker takes one only for a repo its grant names.

Each pass, the dispatcher checks each worker in order: active (not
draining or quarantined), reachable, in the pin or pool, the role and repo
granted, the protocol features, the OS and tools and labels in
`--requires`, the agent app, a Rex it can see fully, the workspace it can
make, free disk (`execution.min_disk`), a free slot, the interactive
reserve, room to prepare (`execution.max_preparing`), and a free account
permit. The first check that fails is that worker's reason. Among the
workers that pass, it prefers one that already holds the run's Build
workspace, then one with a clone of the repo, then the Mac the run was made
on, then the one with the most slots free; a hash of the run and worker
breaks ties.

**Slots.** A worker's slots are the lower of its grant's `--slots` and its
own `execution.slots` (0 means no limit). Every attempt that may still run
holds its slot: queued offers, uncertain and quarantined attempts, and
those on a worker that's asleep. Agents in that Mac's Rex that Wheelhouse
didn't start count against its slots too.

**Accounts.** `execution.accounts` lists accounts whose agents are limited,
such as a Claude subscription:

```json
[{"name": "claude", "apps": ["claude-code"], "workers": ["*"], "max": 6}]
```

Each run on a worker an account covers takes one of its permits, across
Review, Build and your own runs. Lowering `max` ends nothing; new work
waits.

**Fair turns.** Interactive runs (the default) are placed first, then
`normal`, then `background`. A waiting run moves up over time
(`execution.aging`: normal after 10 minutes, background after 30). Within
a class, each project and role takes turns, one run each per round, so a
Review fan-out doesn't starve a Build; a blocked run never holds up its
project's others. Each worker keeps `execution.interactive_reserve` slots
(1) for interactive work. `execution.project_max_active` caps one
project's live runs.

**Why a run waits.**

| It says | Means | You can |
| --- | --- | --- |
| Waiting · pinned to mbp, which isn't reporting | Its worker is asleep or off the network | Wake it, or cancel and start it elsewhere |
| Waiting · no worker has rust | No worker matches its `--requires` | Start it again without that, or grant a worker the label |
| Waiting · no free slot: … | Every worker it may use is full | Wait, or raise `execution.slots` or a worker's `--slots` |
| Waiting · the claude account is at its limit (6 of 6) | An account is full | Wait, or raise its `max` |
| Waiting · other runs took the free slots first this pass | Fair turns | Nothing |
| Waiting · queued at provider (position 2) | Its provider is finding or making a sandbox | Nothing: the offer stays alive while the provider says so |
| Waiting · pool yard:rex-claude is at its limit (4 of 4) | The provider's pool is at its `max` | Wait, or have the provider offer more |
| Waiting · no provider offers pool yard:rex-claude | No provider offers that pool now | Check `wh providers show yard` |

**Offers that go nowhere.** An offer the worker never acknowledges goes
back after 10 s (`execution.offer_unacked_after`). An offer to a worker
that then stops reporting goes back 2 minutes after it was last heard
(`execution.withdraw_after`), as long as nothing was created there and the
run isn't pinned to it. A worker that turned a run down isn't asked again
for 10 minutes (`execution.declined_for`), unless it's the only one that
could take it.

**Too many at once.** New runs are limited per submitter (you, Review,
Build) to 20 a second with bursts of 100, and to 1,000 queued in all and
200 per project (`execution.admission`). Past that, a start gets 429 with
how long to wait; `wh run start` and `wh start` wait and send it again with
the same request ID, for up to 30 s, saying "Wheelhouse is busy: trying
again in 6 s". Cancels, retries, worker commands, reads and a worker's
exchanges are never refused this way.

The rest of the placement settings, with their defaults, are in
[settings.md](settings.md) and the site's [Settings
reference](https://getwheelhouse.dev/reference/settings/#runs-and-workers).

### Restarts, sleep and the network

**The Studio's hub restarts.** Every worker session ends with it. Each
worker's next exchange gets a 401 that isn't final; it backs off (1 s,
doubling to 30 s) and registers again with its full inventory, and the
Studio settles each attempt against it. Offers that were never acknowledged
go back to the queue. Runs on workers keep their one attempt and their
pane. On the Studio's own worker, the tracker finds its panes again as it
always has. The publisher moves any write it was sending to unknown, and
looks for it on GitHub before sending anything again.

**A worker's hub restarts.** The worker gets a new boot ID, voids
reservations from the last boot that never launched, and checks each launch
in its journal against Rex: a pane still running its agent goes on; a
wrapper that's gone or never activated is closed, and its attempt ends not
started; anything it can't see fully stays unknown until it can. Then it
registers with its full inventory. A run mid-turn keeps its attempt, its
pane and its binding. A restart of the Mac's Rex is handled the same way,
without a new boot.

**A Mac sleeps, or loses its network.** [When a Mac
sleeps](https://getwheelhouse.dev/fleet/asleep/) is the user's view.

| When | What happens |
| --- | --- |
| About 30 s after its last exchange | The worker is unreachable, and so are its attempts: still `running`, observed `unreachable`. Its slots and permits stay taken. Nothing is ended for it |
| Meanwhile | No new offer goes to it. A run pinned to it waits; an unstarted offer to it goes back after 2 more minutes. Its prompts stay in the Inbox with when it was last heard, and nothing to press; an answer is refused as unavailable, never queued |
| It wakes | The worker registers (the same boot, if its hub kept running), and each run it still has goes on, on the same attempt, in the same pane. Events it journaled meanwhile are sent then |

A run goes `uncertain` only when the worker, back, can't account for it:
its Rex restarted while it slept and its pane can't be found, say. Then the
stall rules above apply.

**The laptop can't reach the Studio.** On a thin worker (or when
`WH_CONTROL` is set), `wh` fails to connect to the Studio rather than
making a duplicate local docket. Runs already on the laptop keep running,
and spool their events in `worker/journal.db`. On a Mac keeping a full
hub, local commands (without `WH_CONTROL`, or with `--local`) keep working
on its local hub.

**The Studio is off.** There's no stand-in: nothing new starts on any
worker, and no prompt can be answered. Workers keep their agents running
and reconnect when it's back.

### Providers and sandboxes

A **provider** is a service that makes sandboxes on demand, such as
`wh yard serve` in a Kubernetes cluster backed by
[Yard](https://github.com/captjt/yard). Each **sandbox** is a worker of its
own that the provider starts for a docket's runs, pauses while it's idle,
and releases when the docket is done. You enroll the provider once; its
sandboxes never enroll themselves. Yard stays standalone with zero
Wheelhouse dependencies; Wheelhouse integrates solely against Yard's public
HTTP API v0.

#### Enrolling a provider

```sh
wh workers invite yard --provider --pool yard:rex-claude --projects 'acme/*' --roles agent
```

- **The code** goes into the provider's own configuration, never on a
  command line (the stand-in reads it from a file). The provider makes its
  own key and enrolls with it over `POST /worker/v1/enroll`, as a provider,
  and the Studio adds it to `exec_providers`.
- **Its grant** names repos, roles and labels as a worker's does, and its
  pools, each named `<provider>:<template>` under its own name
  (`yard:rex-claude`). A pool under another name is refused.
- **What's refused.** `--rotate` ("Providers don't use rotation invites"),
  a name a live provider already has, and a key a live worker or provider
  already holds. A revoked provider enrolls again under its name with a
  new invite and a new key: it keeps its ID, at the next enrollment. Its
  old key is refused.
- **Two processes as one provider** (two boots taking turns) quarantine it
  until you revoke it.

On the Studio:

| Command | Does |
| --- | --- |
| `wh providers ls` | Every provider: its state, link and pools |
| `wh providers show yard` | One, with its pools, grant and link |
| `wh providers grant yard [--pools …] [--labels …] [--projects …] [--roles …]` | Change what it takes. Each option given replaces its own |
| `wh providers drain yard`, `wh providers undrain yard` | No new runs for it, or runs again. Offers it hasn't filled go back to the queue; its sandboxes go on |
| `wh providers revoke yard --reason "…"` | Revoke it ([below](#credentials-and-revoking)) |

The routes behind them are `GET /api/v1/providers`, `GET
/api/v1/providers/{provider}` and `POST
/api/v1/providers/{provider}/commands` (with `expected_revision` and a
`command_id`, as a worker's). They're the owner's: a request with a run
token gets 403. A sandbox is in `wh workers ls` as a `sandbox` worker,
named `<provider>:<sandbox>`.

#### Pools that are providers

At each register, a provider offers its pools. Each names the pool
(`yard:rex-claude`), its template, what a sandbox from it can do (its OS,
agents, tools and workspace modes), its affinity (`docket`: a docket's runs
go to the same sandbox), and, optionally, a `max` of sandboxes at once. An
offer not under the provider's own name is dropped and logged. `wh pools
ls` lists provider pools beside host pools, and Settings → Pools shows
them, read only: nothing on the Studio changes them, and the change feed
carries them.

A run goes to a provider's pool only when you name it: `wh run start --pool
yard:rex-claude --repo acme/api --head SHA "…"`. `--auto`, a host pool and
`--on` never place a run on a provider or a sandbox. The checks are the
worker's, against the provider and its offer: the provider active and
reporting, the pool in its grant and in its offer, the role and repo, the
offer's capabilities, a Git workspace (a sandbox gets its code as a bundle
from the Studio, never a folder or a clone of its own), the pool's `max`,
room to prepare, account permits, and the workspace lock.

#### A sandbox's life

| Step | From | What happens |
| --- | --- | --- |
| Reserve | Studio | The run's attempt is offered to the provider: `ReserveCapacity`, with the pool and the docket as its affinity key, good for 30 s. The run is `placing` |
| Queued | Provider | `CapacityQueued`, as often as it needs: each renews the offer for 30 s more. The run waits at the `provider` stage: "Waiting · queued at provider (position 2)" |
| Declined | Provider | `CapacityDeclined`: the attempt ends not started, and the run is queued again |
| Reserved | Provider | `CapacityReserved`, naming the sandbox, its worker ID and its receipt key. The Studio checks the worker ID (below), then adds or updates the sandbox's worker: kind `sandbox`, trust `sandbox`, the provider's grant, the receipt key as its key. The attempt is bound to it and takes its slot |
| Registers | Sandbox | The sandbox registers and exchanges as a worker, with a `whsbx1` credential. Until it does, its attempt is judged by its provider's link, for up to `execution.sandbox_start_after` (600 s); then by its own. One that never reports in that time ends not started (`sandbox_start_timeout`), and the retry counts, so a pool whose sandboxes never start ends the run |
| Runs | Sandbox | Prepare, bind, activate, as on a Mac. Its agent's `wh` uses its run token straight to the Studio, and its hooks go there too. Receipts are checked against its receipt key |
| Suspended | Provider | `SandboxSuspended`: its running and waiting attempts go `suspended`. Its slot is freed; the pool's `max` still counts it, and it keeps its permits and workspace. A suspended attempt is never taken back for being quiet |
| Woken | Studio | When a person or a command needs it (an answer, a message, a cancel), the Studio queues `Wake`. The provider says `SandboxResumed`, and the sandbox registers with a new boot: a live pane takes the attempt back to `running` or `waiting` |
| Released | Studio | Once the sandbox has no live attempt: `ReleaseSandbox`, keeping its volume while the docket is open (Review's and Build's stay open between rounds), deleting it once the docket is done or dropped. A sweep also catches dockets closed elsewhere |
| Gone | Provider | `SandboxGone`. With the volume kept, only what's observed changes. With it deleted, the sandbox's worker is retired (its credentials and run tokens refused); an attempt not started yet ends not started, and a live one is settled by proof: not started if it never activated, lost if it did. Never by time |

**One sandbox, one worker.** A sandbox's worker ID is the first 16 bytes
of SHA-256 over `wh-sandbox-worker/v1`, the provider's ID and the
sandbox's name, so a pod replaced under the same name (paused and resumed)
is the same worker, never new capacity. A new receipt key under that name
raises its enrollment, retires the old key, and revokes the old run
tokens. A sandbox that registers before its `CapacityReserved` arrives is
taken only while its provider has an offer waiting for it; otherwise it's
told to register again after.

#### Credentials and revoking

A provider signs each request as a worker does, with `x-wh-provider` and
its own key, and the Studio checks it the same way: the time window,
replay, its own rate, the body's hash, and signed refusals.

A sandbox carries `Authorization: Bearer whsbx1.<payload>.<signature>`,
minted by its provider and signed with the provider's key. The payload
names the control plane, the provider, the sandbox, its worker ID, its
boot, `rk` and `exp`. The Studio takes it when:

- the provider is active or draining, and signed it;
- it's for this control plane, and the worker is the sandbox's derived ID;
- `exp` hasn't passed (with the 5-minute allowance), and is at most 10
  minutes ahead of the Studio's clock. So no credential works for more
  than 15 minutes after the Studio first sees it, whatever the provider's
  clock says;
- `rk`, the receipt key's unified 128-bit fingerprint (`SHA-256(raw_pk)[..16]`
  hex, covering both legacy 32-byte Ed25519 and 1,952-byte ML-DSA-65 public
  keys), matches the sandbox's current key once it has one (`CapacityReserved`
  carries optional `receipt_pubkey` for ML-DSA-65 receipt keys). A retired
  key's credential gets a final 401; an unknown one a temporary 401, so a new
  pod that's ahead of its `CapacityReserved` tries again. ML-DSA-65 provider
  signatures in `whsbx1.<payload>.<signature>` fit under 8 KiB;
- the sandbox isn't gone or revoked.

Logs never hold one: `whsbx1.` tokens are redacted.

| To | Run | What happens |
| --- | --- | --- |
| Stop a provider for good | `wh providers revoke yard --reason "…"` | At once, its key and every credential it minted stop working, its sandboxes' workers are revoked with their run tokens, their live attempts go uncertain, and offers it hasn't filled end not started, their runs queued again. Its pending commands are voided; a `ReleaseSandbox` for each sandbox (its volume deleted) and then `Revoke` go to it in one signed reply to its next exchange, and after that it gets a final 401 |
| Stop one sandbox | `wh workers revoke yard:sbx-1 --reason "…"` | It sticks to that sandbox name whatever receipt key comes later: the provider must use a new name. A reservation onto it is refused, and the run queued again |
| Send a provider nothing new | `wh providers drain yard` | Its unfilled offers go back to the queue. Its sandboxes keep their runs, and their credentials still work |

#### Restarts

- **The Studio's hub restarts.** Every session ends, and the provider and
  its sandboxes register again, as workers do. Commands queued for them
  (`ReserveCapacity`, `Wake`, `ReleaseSandbox`) are kept until
  acknowledged. An offer's renewal and a sandbox's start allowance are held
  in memory, so both count again from the hub's start: a queued offer has
  30 s to be reported queued again, and a reserved sandbox has
  `execution.sandbox_start_after` again to register.
- **The provider goes quiet.** After 30 s, its unfilled offers show
  `unreachable`. After `execution.withdraw_after` more (2 minutes), they go
  back to the queue. An offer it doesn't acknowledge within
  `execution.offer_unacked_after` goes back too. Sandboxes that have
  registered are judged by their own links, as Macs are.
- **The provider restarts.** Its register lists the reservations it still
  holds; an acknowledged offer it no longer holds ends not started
  (`new_boot`), and its run is queued again. Its sandboxes are workers of
  their own and aren't touched.
- **A sandbox's pod is replaced.** It's the same worker. Its new boot
  registers, and its attempts are settled against what it reports, as a
  Mac's are; an attempt its new boot doesn't have (its volume was lost)
  is settled by proof, as above.

#### Kubernetes / Yard fleet pools (`wh yard serve` + `wh worker serve --sandbox`)

Wheelhouse ships a standalone Kubernetes integration designed to drop cleanly
into any cluster running Yard `0.1.0+` (`kind` on a MacBook Pro, GKE, EKS,
k3s, or bare-metal) with identical architecture and security boundaries:

- **Stateless connector (`wh yard serve --config <path>`):**
  - Bridges Wheelhouse's provider protocol (`Principal::Provider`, ML-DSA-65)
    to Yard's public API v0 (`GET /v1/templates`, `PUT/PATCH/DELETE
    /v1/sandboxes`, `POST /v1/sandboxes/{name}/resume`, `GET /v1/events`)
    using a `read,manage` tenant token (never `attach`).
  - Holds a namespace-scoped Kubernetes `coordination.k8s.io/v1` Lease
    (paired with `strategy: Recreate`) before registering so two connector
    boots can never overlap.
  - Runs an in-cluster **TCP TLS-passthrough relay** (`:7500`) that forwards
    sandbox HTTPS/WebSocket bytes to Studio without terminating TLS
    (optionally dialing through a userspace Tailscale sidecar's SOCKS5
    listener on `127.0.0.1:1055`, `TS_USERSPACE=true`, `tag:yard-connector`,
    requiring zero host networking and zero `NET_ADMIN`), plus an in-cluster
    **credential refresh server** (`:7510`, `POST /v1/credential`) that
    verifies ML-DSA-65 receipt-key signatures against Yard's
    `wheelhouse.receipt-key` / `wheelhouse.receipt-pubkey` annotations and
    mints short-lived `whsbx1.` credentials.
- **Linux sandbox worker (`wh worker serve --sandbox`):**
  - Runs in a dedicated `worker` container beside `rex` and Yard's
    `deckhand` inside each gVisor sandbox pod (`YardTemplate` `rex-wh`,
    `tasks: false`, offering `claude-code`, `codex`, and `agy`).
  - Keeps `worker.seed`, `journal.db`, `/run/yard/files/receipt-seed`, and
    `/run/yard/files/bootstrap` strictly inside the `worker` container
    (`/var/lib/wh-worker`, invisible to `rex`).
  - Shares `/run/wh` (`shared_dirs`) with `rex` for the wrapper-only
    `activate.sock` (`0600`, `/worker/local/v1/*` only) and per-attempt
    `whrun1_` run tokens, and unpacks git bundles under `/home/agent/work/wh`
    on the sandbox PVC (pre-accepting workspace trust for Claude Code,
    Codex, and Antigravity for each prepared worktree).
  - Serves Yard's idle probe (`GET http://127.0.0.1:7400/busy`) while
    ignoring `wheelhouse-worker` in `idle.ignore_clients` so `deckhand`
    accurately pauses idle sandboxes and keeps them awake while work or a
    live `wheelhouse-terminal` viewer is active.
  - Agents inside `rex` reach Studio directly over `WH_CONTROL` +
    `WH_CONTROL_RELAY` + `WH_RUN_TOKEN_FILE` (`Bearer whrun1_...`), with
    `WH_SOCKET` unset.
- **Reusable packaging (`deploy/k8s/` and `charts/wheelhouse-yard/`):**
  - `deploy/k8s/Dockerfile.wh` builds all three multi-arch (`amd64` +
    `arm64`) Linux images from one Rust compilation (`wh-yard-connector`,
    `wh-sandbox-worker`, `wh-sandbox-rex` layered on digest-pinned
    `ghcr.io/captjt/yard-base` with pinned Codex CLI, SHA-512-verified
    Antigravity `agy` CLI, `wh`, and `deploy/k8s/wh-yard-entrypoint`).
    Releases publish attested multi-arch images to GHCR alongside the OCI
    Helm chart (`oci://ghcr.io/captjt/charts/wheelhouse-yard`).
  - `charts/wheelhouse-yard/` deploys the connector `Deployment` (+ optional
    Tailscale userspace sidecar), Lease RBAC, state PVC, ClusterIP relay &
    cred `Service`s, and per-pool `YardTemplate` objects into its own
    namespace (`wheelhouse-system`, isolated from Yard's sandbox tenant
    namespace `wheelhouse-yard`).
  - **Per-pool egress profiles (`egressProfile: review | build | custom`):**
    Each pool selects an egress host preset rendered into its
    `YardTemplate` (and advertised as `egress_profile` in `connector.json`):
    - `review` (example pool `rex-review`, `yardTemplate: rex-review-wh`,
      `affinity: none`): locked-down blind-review allowlist containing ONLY
      exact headless model API hosts (`api.anthropic.com`, `api.openai.com`,
      `chatgpt.com`, `cloudcode-pa.googleapis.com`,
      `daily-cloudcode-pa.googleapis.com`,
      `autopush-cloudcode-pa.googleapis.com`,
      `generativelanguage.googleapis.com`), blocking GitHub, package
      registries, login portals, and wildcard `.googleapis.com`.
    - `build` (default on `rex`): model API hosts plus interactive login
      portals, GitHub, and package registries (`npm`, `crates.io`, `pypi`).
    - `custom`: explicit `egressHosts` verbatim (even `[]`), plus optional
      `extraEgressHosts` appended to `review` or `build`.
  - **Zero-secret Yard 0.2 authentication (`egressAuth.inject` — recommended on Yard >= 0.2):**
    Run `deploy/k8s/create-auth-secrets.sh --mode yard-egress --all`
    (optional `--agy-adc <path>`) to create `wh-egress-anthropic`,
    `wh-egress-codex`, and `wh-egress-google` (and optional
    `wh-egress-google-adc`) directly in `yard-system`, wire Yard's
    `egress.auth.*SecretName`, set `egressAuth.inject: [anthropic, codex,
    google]` (or per-pool `egressInject`), and leave `agentAuth.*` empty.
    Yard's authenticating `yard-egress` proxy injects real credentials at
    the cluster egress boundary while `wh-yard-entrypoint` scrubs any stale
    PVC secrets and delegates CA bundle + zero-secret placeholder setup to
    `yard-entrypoint`, so zero real API/OAuth credentials exist inside `rex`.
    Verify live pods with `deploy/k8s/verify-sandbox-security.sh --pod
    <pod> --namespace wheelhouse-yard --profile review`.
  - **Legacy direct-file subscriptions (`agentAuth`, Yard 0.1 compatible):**
    Run `deploy/k8s/create-auth-secrets.sh --all` (`--mode direct`, default)
    against any cluster's `KUBECONFIG` to create `rex`-only subscription
    Secrets in `wheelhouse-system` without touching git or shell history:
    - **Claude Pro / Max (`agentAuth.claudeOauthSecretName: wh-yard-claude-auth`):**
      Uses a 1-year stateless `sk-ant-oat01-…` token from `claude setup-token`
      (key `oauth-token`). `wh-yard-entrypoint` and `wh __activate` export
      `CLAUDE_CODE_OAUTH_TOKEN` inside `rex` (leaving `apiKeyHelper` and
      `ANTHROPIC_API_KEY` unset so Claude Code bills against the subscription
      with zero refresh-token races across parallel sandboxes, and picking up
      live Yard file-slot rotations on the next attempt). Pay-as-you-go
      Anthropic API keys (`sk-ant-api…`) also remain supported via
      `agentAuth.anthropicApiKeySecretName`.
    - **Codex ChatGPT Plus / Pro (`agentAuth.codexAuthSecretName: wh-yard-codex-auth`):**
      `create-auth-secrets.sh --codex` runs a dedicated `codex login --device-auth`
      session for the cluster (never copying your Mac's `~/.codex/auth.json`,
      because OpenAI refresh tokens are single-use). The single-leader
      connector exclusively owns the rotating `refresh_token` on its
      persistent PVC (`/var/lib/wh-yard/codex-auth.state.json`, `0600`),
      proactively refreshes it every ~5 days (safely before Codex's 8-day
      check and ~10-day access-token TTL), keeps rotated state across pod
      restarts (re-seeding automatically if you upload a new Secret), and
      injects a **stripped `auth.json`** (`refresh_token: ""`) into sandboxes
      via Yard's `rex`-only `codex-auth` slot (pushed live to running
      sandboxes via `PUT /v1/sandboxes/{name}/files/codex-auth` and synced
      atomically by `wh-yard-entrypoint` and `wh __activate`). Sandboxes
      never race on or see the cluster's refresh token, enable `[features]
      codex_hooks = true`, install Codex hooks/skill, and allow OpenAI /
      ChatGPT HTTPS egress.
    - **Antigravity / `agy` Google AI Pro / Ultra / Workspace (`agentAuth.agyAuthSecretName: wh-yard-agy-auth`):**
      Seeds Linux `~/.gemini/antigravity-cli/antigravity-oauth-token-unified`
      (and `antigravity-oauth-token-unified-session`, plus legacy
      `antigravity-oauth-token`, `0600`) captured once via headless `agy login
      --no-browser` (or GCP ADC via `agentAuth.agyAdcSecretName`), installs
      `agy` hooks/skill, and allows Antigravity / Google OAuth /
      `.googleapis.com` HTTPS egress.
    - Configure `execution.accounts` in Studio Settings to share subscription
      concurrency caps cleanly across your Macs and every Kubernetes pool.
  - **Local `kind` test bed (e.g. `mbp`):**
    ```sh
    ./deploy/k8s/bootstrap-kind.sh --cni cilium        # kind + Cilium 1.20.6 NetworkPolicy + gVisor + agent-sandbox + Yard + dev images
    KUBECONFIG=.kube/wh-yard-kind.config ./deploy/k8s/create-auth-secrets.sh --mode yard-egress --all
    ```
    Pass `--yard-chart <path-or-oci>` / `--yard-version <ver>` to test local
    Yard 0.2 checkouts or newer OCI releases, then install with
    `deploy/k8s/values-mbp-kind.yaml` and verify isolation with
    `deploy/k8s/verify-sandbox-security.sh`.
  - **Cloud Kubernetes clusters (GKE, EKS, k3s, bare-metal):** Copy
    `deploy/k8s/values-cloud-example.yaml`, set `providerLabel` (e.g.
    `gke-us`), `controlUrl`, `arch`, `storageClass`, and `egressAuth.inject`,
    create Secrets (`create-auth-secrets.sh` falls back to an ephemeral
    RAM-only cluster pod automatically when Docker is not installed locally),
    and install directly from the released OCI chart and multi-arch GHCR
    images:
    ```sh
    helm upgrade --install wheelhouse-yard oci://ghcr.io/captjt/charts/wheelhouse-yard \
      --version X.Y.Z -n wheelhouse-system --create-namespace -f values-<cluster>.yaml
    ```
  - **GKE Standard + GKE Sandbox (gVisor) notes:**
    - Create a GKE Standard cluster with `--enable-dataplane-v2` (eBPF
      `NetworkPolicy` enforcement) and `--cluster-dns=clouddns
      --cluster-dns-scope=cluster`, plus a dedicated `COS_CONTAINERD` gVisor
      node pool (`--sandbox=type=gvisor` on `n2-standard-*` / `n2d-standard-*`,
      not `e2-*`). GKE automatically creates the built-in `gvisor`
      `RuntimeClass` with its `sandbox.gke.io/runtime=gvisor` node selector
      and toleration.
    - Use `storageClass: standard-rwo` (or `premium-rwo`) for both
      `connector.storage` and `pools[0].volume`, and `arch: amd64` (or `arm64`
      on Tau T2A).
    - In Yard's `sandboxes.dns.to`, allow `169.254.20.10/32` (Cloud DNS) plus
      `kube-system` pods labeled `k8s-app: node-local-dns` and
      `k8s-app: kube-dns`. On existing Dataplane V2 clusters using `kube-dns`
      + NodeLocal DNSCache without Cloud DNS, also set
      `yard.egressProxy: http://yard-egress.yard-system.svc.cluster.local.:3128`
      (trailing dot) in `wheelhouse-yard` values so Kubernetes `ndots:5`
      doesn't stall on VPC `.internal` lookups on gVisor nodes (Wheelhouse's
      own `relay_advertise` and `cred_advertise` already use trailing-dot
      FQDNs).

#### Stand-ins, and what isn't built

- **`SimProvider`** (`src/control/sim_provider.rs`) runs in the
  simulator, on its fake clock, against the control plane's real routes.
  It enrolls as a provider, offers pools, mints `whsbx1` credentials, and
  runs sandboxes that prepare from a bundle, run, sign receipts, pause when
  idle and wake on `Wake`. The provider tests and the simulated soak use it.
- **`scripts/fake-yard`** is the same over HTTP, for `scripts/e2e.sh
  providers`: enroll from a code file, queue for a while
  (`--queue-s`), pause idle sandboxes (`--idle-suspend-s`), and faults: a
  deleted volume, going quiet, stale credentials.
- **Not built yet.** Provider-pool `--auto` placement (provider pools are
  opt-in via `--pool <provider>:<template>` or repo Review/Build
  `placement = "pool:..."`), and a provider's merged attempt stream (by
  design: attempt events come from each sandbox; one from a provider is
  refused).

### Answering from anywhere

Both Wheelhouse.app (in local or remote control-plane mode) and the web app
(on any Mac or your phone) show every run's prompts, in the Inbox,
Menu bar, Notifications, Web Push, and Attention, marked with the worker. A
worker reads what each of its panes waits on, and sends it with its
inventory; the Studio keeps it in memory (`control::live`) and shows an
in-place prompt for Claude Code, Antigravity, and Codex permission prompts
and directory trust dialogs (with nothing hidden in the text, deriving
concise single-line summaries from Codex's screen) as well as Claude Code's
interactive question picker. Codex question pickers and Pi interactive
prompts show as "is waiting: answer it in its pane".

**Approve and Deny** go to the binding (`POST
/api/v1/bindings/{binding}/answer`), naming the binding's generation, a
hash of the prompt you saw, and a nonce. The Studio sends the worker an
`Answer` on its input lane. The worker reads the pane again, and presses a
key only if it's the same prompt, the only one waiting, at the same
generation, within the answer's time; it journals the nonce before the key,
so a press goes in once. The answer comes back `confirmed`, `stale` ("It
changed: look again"), `unavailable` (the worker is away: nothing is kept
for later), or `uncertain` ("It may have gone in": look before you answer
again).

**Interactive worker RPCs (`interactive.v1`):** Ephemeral RPCs ride the
worker exchange off-lock without writing to the control-plane outbox,
powering full remote interaction across both apps:

- **Claude Code question picker (`ReadPicker` / `Pick`):**
  `GET /api/v1/bindings/{binding}/picker` and `POST
  /api/v1/bindings/{binding}/pick` (owner-gated) read and answer Claude
  Code multi-option pickers remotely, including custom text answers.
- **Live screen capture (`CaptureScreen`):**
  `GET /api/dockets/{id}/screen` and `GET /api/v1/bindings/{binding}/screen`
  read the remote pane's live terminal output (default `"text"` strips ANSI
  escapes; optional `?format=vt` under `terminal.v1` preserves ANSI VT color
  sequences bounded to 64 KiB).
- **Focus on worker (`FocusPane`):**
  `POST /api/v1/bindings/{binding}/focus` (owner-gated) focuses the pane on
  the worker Mac.
- **Remote folder browse (`BrowseFolders`):**
  `GET /api/v1/workers/{worker}/browse` (owner-gated, Owner-class workers
  only) browses directories on an enrolled worker when starting a Folder
  run from Web or Wheelhouse.app.
- **Live remote git diff (`GitDiff`):** `GET /api/dockets/{id}/diff` fetches
  live committed and uncommitted changes directly from the remote worker's
  worktree (bounded to 512 KiB per reply).

**Interactive remote Ghostty terminal (`terminal.v1`):** Remote Fleet v2
bindings (managed runs and adopted hand-opened panes) on workers that
negotiate `terminal.v1` get the same direct Ghostty terminal experience in
the web and phone app as local panes — direct keyboard typing, `Esc`,
`Ctrl+C`, `Shift+Tab`, arrows, bracketed paste, and the mobile 7-key
accessory bar — while keeping the compose/steer bar toggleable (and
automatic for unreachable or older pre-`terminal.v1` workers):

- **Phase 1 (RPC input, keys, and ANSI VT snapshots over `/worker/v1/exchange`):**
  `POST /api/dockets/{id}/terminal/input` dispatches `RpcRequest::TerminalWrite`
  (capped at 4,096 bytes), writing via `::rex::Terminal::write` in API mode
  or falling back through `translate_vt_input` (`rex send-key` / `paste`) in
  CLI mode. `POST /api/dockets/{id}/keys` dispatches `RpcRequest::SendKeys`
  (same strict allowlist, max 8 keys). `CaptureScreen { format: Some("vt") }`
  preserves ANSI colors without stripping escapes.
- **Phase 2 (worker-initiated live WebSocket stream):** The control plane
  never connects outbound to a worker. When a browser opens
  `GET /api/dockets/{id}/terminal/stream`, the control plane reserves a
  single-use, expiring `stream_id` and dispatches
  `RpcRequest::OpenTerminalStream`. On an API-mode worker, the worker
  acquires a refcounted `session.attach` + `rex.data.terminal.v1` stream
  (opening an ephemeral client when concurrent viewers share one block),
  dials `GET /worker/v1/terminal/{stream_id}` signed with the shared
  `wh-worker-req/v1` (or sandbox `whsbx1.`) request authenticator, and
  streams binary VT chunks (<= 48 KiB per frame), resize, theme, and exit
  frames into the browser's SSE stream (`mode: "live"`). While a live stream
  is open for a binding, `POST /terminal/input` forwards keystrokes directly
  down that WebSocket for sub-10ms round trips, falling back to
  `RpcRequest::TerminalWrite` when no live stream is attached.
- **Graceful fallbacks & limits:** CLI-mode workers refuse
  `OpenTerminalStream` immediately with a typed fallback so the browser
  switches to `mode: "poll"` full-color VT snapshots with zero hang;
  buffering proxies (`wh share`) fall back to HTTP `?format=vt` snapshot
  polling; older workers without `terminal.v1` degrade to read-only + compose
  bar (and answer `422` naming `terminal.v1` on direct input/keys). The
  WebSocket route is exempt from the 40 s `slow_client` request deadline and
  enforces 15 s keepalive pings, 45 s idle timeout, 64 KiB max frame size,
  at most 8 concurrent streams per worker, clean teardown on slow-consumer
  backpressure, and immediate `session.detach` cleanup on viewer close,
  binding end, or worker revocation.
- **Authoritative remote PTY dimensions:** Browser and phone Ghostty viewports
  fit locally and never resize the remote Rex PTY, so viewing a pane from a
  phone never crushes a desktop TUI.

**Claude Code's trust dialog** ("Do you trust the contents of this
project?" on a new folder) is answered the same way. Its keys come from
the screen: Approve moves to "Yes, I trust this folder" and presses Enter,
and Deny presses Escape. A dialog with options Wheelhouse doesn't know
isn't answered from the app.

**Messages and mid-turn steering (`steer`):** Messages to an agent go as a
delivery to its binding, typed in once when the agent is ready for input
(an initial prompt waits up to 90 s). **Send now** (`⌘⇧↩`) sends a durable
`steer` delivery (`mode: "steer"`) while Claude Code, Codex, or Antigravity
is mid-turn, guarded by the same delivery fencing. One whose fate is
uncertain blocks more typing into that pane until you look at the pane and
resolve it, in the docket's Chat. An image attached to a note or message
reaches the agent through `wh images`, on whichever Mac it runs.

### Effects and the publisher

Only the Studio writes to GitHub, and only through its publisher: pushes,
PRs, reviews, review comment replies, issue comments, and reviewer requests.
It uses the Studio's own `gh` login, at a fixed path (probing standard
macOS/Linux locations or honoring absolute `WH_PUBLISHER_GIT` and
`WH_PUBLISHER_GH` overrides, and `WH_GIT_HOST` for GitHub Enterprise Server),
from a bare clone of its own per repo
(`<WH_STATE>/publisher/<owner>/<name>.git`), never a worker's workspace or
a checkout an agent can reach. Every launch takes the GitHub tokens and the
SSH agent out of the agent's environment, and a worker's own `gh` is never
used for fleet work. Nothing in Wheelhouse merges. Review, Build, bundles, checkpoints, lineages, and checks fall back cleanly
to isolated headless bare mirrors under `<WH_STATE>/mirrors/<owner>/<name>.git`
when a control plane has no local working checkout, keeping the publisher's
own `<WH_STATE>/publisher/<owner>/<name>.git` clones completely isolated.

Effect payloads can be previewed before authorizing (`GET
/api/v1/effects/{effect}/payload`), and admitted run result files can be
downloaded directly (`GET /api/v1/runs/{run}/results/{digest}`) from both
apps.

Each write is an **effect**, in the ledger (`exec_effects`) before it's
sent:

| State | Means |
| --- | --- |
| `proposed` | Review or Build made it: the exact bytes it would send, and where |
| `authorized` | You approved it (Post, Open PR, Push and reply), or a standing order in your config did. What's sent is what you approved, byte for byte. One approval authorizes a whole chain (a push, its PR, its reviewers) |
| `sending` | Committed before the request leaves |
| `confirmed` | GitHub answered with what it made |
| `unknown` | GitHub didn't answer, or the publisher restarted mid-send |
| `failed`, `denied`, `invalidated` | GitHub refused it in a way that proves nothing was written; you denied it; or it no longer applies (the PR's head moved, a newer version replaced it) |

**Written once.** Before every send, the publisher looks on GitHub for the
effect, as a lookup would: a push whose branch already has the commit, a
PR for that head, a review or comment carrying the effect's marker. An
unknown effect counts as absent only after 2 minutes, and, for a review or
comment, two reads 60 s apart; then it's sent again, at most 3 times in all,
before you decide. A lookup that fails is never absence. Effects on one
repo go one at a time, oldest first, a child only after its parent is
confirmed. One unknown for 10 minutes is in Attention ("D-40's PR may have
opened: GitHub didn't answer. Look, then resolve it.").

**The hold switch.** `wh settings set execution.publisher hold` (Settings →
Agents) stops every send; lookups go on, so unknown effects can still be
confirmed. `on` sends again. A held docket holds its own effects the same
way.

| Command | Does |
| --- | --- |
| `wh effect ls [--docket D] [--state S]`, `wh effect show EFFECT` | The effects, or one with its last 10 lookups |
| `wh effect authorize EFFECT`, `wh effect deny EFFECT` | Send a proposed one (and its waiting chain), or don't |
| `wh effect lookup EFFECT` | Look for an unknown one on GitHub now |
| `wh effect resolve EFFECT --as confirmed\|failed --reason "…" [--pr N]` | Settle an unknown one on your word |
| `wh effect retry EFFECT` | Make a failed or invalidated one again from how things are now |

**Effects**, in the sidebar of both apps, lists the same.

### Review and Build as runs

Review and Build take in new PRs and issues only on the control plane. On
a hub with `execution.control` set (an enrolled laptop), `wh review on` and
`wh build resume` are refused: "Review and Build take new work on the
Studio (studio): turn them on there". Reviews and Builds a Mac had in
flight when it enrolled finish there, as they started. Those in flight
when a Mac updated to a fleet build finish as they started too, with that
Mac's own `gh`.

Every role is a run, placed like any other, at `normal` priority:

| Role | Workspace | Hands back |
| --- | --- | --- |
| Review's reviewer | Blind: a clone of its own at the round's head | A draft (`review.json`, `report.md`) |
| Review's checker | A fresh checkout at the round's head | The verified review |
| Build's planner and builder | The Build's lineage (below) | The plan; then what it built, with a bundle of its commits |
| Build's checker | A fresh checkout from the builder's bundle | Its verdict |
| Build's pre-review reviewers | Blind | Drafts |

`review.repos.<repo>.placement` and `build.repos.<repo>.placement` (`auto`,
`pool:<name>` or `pin:<label>`), and `.requires`, say where each repo's
roles go. A worker takes a role only when its grant names the repo and the
role (`reviewer` and `checker` for Review, `builder` and `checker` for
Build).

- **Reviewers can't see each other.** Each has its own clone (shared
  objects, no shared worktree list), its own token, and a `wh` that refuses
  to reach another reviewer of the same round: "reviewers in a round don't
  see each other's work". They can be on different Macs.
- **Results.** A role's result is files its agent writes and a marker it
  sets, as before (`READY_TO_POST <head>`). The worker checks the marker
  every 2 s, reads the marker and files twice, 2 s apart, and hands them
  over only when both reads agree, so a half-written file is never a
  result. The Studio admits it (`exec_results`) and wakes the controller. A
  role that ends without its result ends `exited`, `result_missing`, and
  Review says so ("codex ended without a draft: retry it, or check with the
  drafts there are").
- **Posting** is an effect: the verified draft as you previewed it, or as
  the standing order sent it. A head that moved invalidates it.

### Lineages and checkpoints

A Build keeps one writable workspace, its **lineage** (`build:D-40`), on one
worker at a time, from its plan to its last address round, under
`<WH_STATE>/worker/lineages/`. One run writes it at a time. Each time a
builder's turn ends, its worker sends the Studio a **checkpoint**: the
commits as a git bundle, and every changed and untracked file, with a
manifest. The Studio checks it, file by file, before it counts it as
verified (`exec_checkpoints`).

If the lineage's worker is revoked, or unreachable for 30 minutes
(`execution.lineage_auto_move`) while a run waits for it, the lineage moves
to another worker from its last verified checkpoint, on its own, but only
when nothing but ignored files would be left behind. Otherwise it waits
for you. A checkpoint the Studio refuses leaves the lineage `parked`, with
the reason.

| Command | Does |
| --- | --- |
| `wh lineage show build:D-40` | Its home worker, state, last writer and verified checkpoint |
| `wh lineage preview build:D-40` | What a move would restore, and what it would leave out: files over 25 MiB, ignored files, LFS objects, submodules, links out of the folder |
| `wh lineage move build:D-40 [--to mbp] [--accept-loss]` | Move it, after the preview. `--accept-loss` moves it from an older checkpoint when the last never arrived; the record says what was lost |
| `wh lineage restore build:D-40 --from-branch --reason "…"` | Start it again from its branch on GitHub, when there's no checkpoint |

### Checks a worker reports

A repo's witnessed checks ([verify.md](verify.md)) run where the Build's
checkout is. On another Mac, the worker runs them in a scratch worktree at
the head (never in the lineage's own), and the Studio writes each as an
`observed` entry (`what: "check-report"`), marked said. A report never
opens a gate. Once the required reports passed, the Studio runs the checks
again itself, at the same commit, from the lineage's bundle, in a scratch
worktree of its own clone (`<WH_STATE>/checks/<docket>`) and in its walled
runner: those are `check` entries, witnessed, and they gate Build's open and
push. A check that passed on the laptop and failed on the Studio shows
both. A lineage on the Studio's own worker runs them in place, witnessed,
with no repeat. A managed agent's `wh check` is always a report.

### The admin gate

Some routes are yours alone. On every Mac, the hub reads which process
calls it (from the kernel on its socket; from the TCP port's owner on
loopback and the tailnet listener), and refuses with 403 any caller that
descends from one of that Mac's agent panes, on:

- answering prompts, by docket or by binding;
- Settings writes;
- the owner gate: effects, lineages, pools, control-key rotation
  (`/api/v1/control/rotate-key`), worker invites, commands,
  live config, browse, and adoption (`/api/v1/workers/{worker}/{commands,config,browse,adopt}`),
  provider commands (`/api/v1/providers/{provider}/commands`), owner bearer
  tokens (`/api/v1/auth/tokens*`), picking/focusing a remote binding
  (`/api/v1/bindings/{binding}/{pick,focus}`), typing into a run's pane,
  and resolving a delivery;
- hub setup and admin: stopping the hub, Setup, push subscriptions, Teams,
  and worker enrollment (`/api/v1/worker/{enroll,leave,rotate}`): "An agent can't
  change the hub's setup; you do.";
- replies in your name.

`POST /api/v1/runs/{run}/commands` stays open, so an agent can cancel its
own run. The tailnet listener answers only your own Tailscale login, so a
tagged device can enroll as a worker, but a run started from it is
refused. A run's agent on a worker reaches the Studio only through its
token, which has none of these routes. [security.md](security.md) lists
every route and what it says.

### The Rex backend

A worker drives its Rex one of two ways, set by `execution.rex` on each Mac:

| Value | Drives Rex by |
| --- | --- |
| `auto` (the default) | Rex's API (`rex-rs`, API revision 31) when Rex answers on it, and the `rex` command otherwise, or when `WH_REX` is set (the tests' fake Rex). After 3 failed reconnects to the API in a row, it goes back to the command until Rex or the hub restarts |
| `api` | The API only. A failure to connect is the worker's fault, shown by `wh worker status` and `wh doctor` |
| `cli` | The `rex` command, always |

How the API backend behaves:

- **Live backend switching (no restart):** The choice is made on first use, at
  each Rex restart, and whenever `execution.rex` (`settings.json` /
  `worker.json`) or a worker's managed `config.v1` setting changes. Switching
  to `cli` updates `in_use()` and bumps the switch watcher immediately;
  switching to `api` or `auto` re-evaluates off-lock while keeping the
  previous backend reported until the new choice settles, then wakes active
  followers (`follow_on`, `follow_mirror`) and worker links
  (`until_switched_from`) to switch and re-register their `RuntimeCap`
  promptly.
- **Zero CLI subprocesses for local panes:** While API mode is active, both
  the embedded worker and every local hub operation routed through
  `runtime::for_id` / `runtime::Kind::Rex` — `/screen`, `/keys`, `/send`,
  `/steer`, `/approve`, `/picker`, `/open`, `/terminal/input`,
  `/terminal/stream`, pane rename, message delivery, close, and local pane
  creation (using `req.session` fast-path before falling back to
  `session.list`) — run over `RexAdapter`'s `rex-rs` connection without
  spawning `rex` CLI subprocesses. Basic Rex hosts reached with `rex -S` stay
  on the command.
- **Live `rex.data.terminal.v1` Ghostty streams (`session.attach`):** Because
  Rex's `data.connect` requires an explicit `session.attach` (beyond
  `session.attach_all`), `ApiRex` holds a refcounted per-session
  `SessionAttachGuard` on the shared `wheelhouse-worker` connection: the first
  live stream on a session sends `session.attach`, concurrent streams on other
  blocks in that session share the attachment, and closing or dropping the
  last stream sends `session.detach` so idle sessions keep zero Wheelhouse
  clients in `session.list_clients`. Because Rex allows one `data.connect`
  stream per `(client, block, data_ref_id)`, a concurrent second viewer of the
  exact same block (e.g. phone and Mac browser open on one docket) opens a
  dedicated ephemeral `wheelhouse-terminal` client that detaches and closes on
  exit. Stream failures are logged and fall back cleanly to snapshot polling.
- **Local socket hygiene:** Matching CLI `Rex::command()` (which strips
  `REX_SERVER`), `ApiRex` always dials this Mac's default local Rex Unix
  socket (`Endpoint::default_socket()`) rather than inheriting an ambient
  `REX_SERVER` from a parent Rex pane (such as a remote `wss://` URL). Set
  `WH_REX_ENDPOINT` only when explicitly pointing a scratch hub or benchmark
  at a non-default local Rex socket.

`wh worker status` and `wh workers ls` show which backend is in use, and why.

### Storage

| Store | Where | Holds |
| --- | --- | --- |
| The hub's store | `<WH_STATE>/wheelhouse.db` | The record, as always, and on the Studio the control plane's `exec_*` tables |
| The worker's journal | `<WH_STATE>/worker/journal.db` (0600) | One worker's commands applied, reservations, launches, activations, deliveries, results, and events not yet acknowledged, per control plane. Its own file, even for the embedded worker |
| The worker's key | `<WH_STATE>/worker/worker.seed` (0600) | Its ML-DSA-65 key (tagged `mldsa65:<64 hex>`, written atomically) or legacy bare-hex Ed25519 key. Never in the hub's `keys/` |
| The control key | The hub's keyring, `exec-control` | Signs the Studio's answers to workers (ML-DSA-65 by default; legacy Ed25519 supported). Workers pin its key, `control.<id>.pubkey` in `wj_meta`, and 128-bit fingerprint |
| Workspaces | `<WH_STATE>/worker/ws/`, `lineages/`, `bundle-cache/` | Runs' checkouts, Builds' lineages, bundles fetched |
| The publisher | `<WH_STATE>/publisher/` | Its bare clones (0700) |

The `exec_*` tables, by what they do (each is in [Every table,
classed](#every-table-classed)):

- **Workers:** `exec_workers` (each worker, a provider's sandboxes
  included, its grant and state), `exec_worker_keys`, `exec_runtimes`
  (which worker drives each Rex), `exec_invites` (by hash), `exec_pools`
  (host pools), `exec_providers` (each provider, its grant, state and the
  pools it offers), `exec_audit` (your actions on workers, providers, pools
  and invites).
- **Runs:** `exec_requests` and `exec_owner_commands` (for answering a
  replay), `exec_runs`, `exec_attempts`, `exec_bindings`,
  `exec_activations`, `exec_allocations` (slots and permits held),
  `exec_deliveries`, `exec_tokens` (by hash), `exec_canceled_lost`.
- **The link:** `exec_outbox` (commands until acknowledged), `exec_events`
  and `exec_cursors` (every worker event, by stream and number),
  `exec_receipts` (signed receipts; their bytes are blobs the record names).
- **Work that must not be lost:** `exec_effects`, `exec_lineages`,
  `exec_checkpoints`, `exec_results`, and `exec_record_outbox`. The record
  can't rebuild these: back up the whole store.
- **Clients:** `exec_changes`, the change feed.

**The change feed.** The apps and `wh run follow` read
`/api/v1/snapshot` once, then `/api/v1/changes` from its cursor (a long
poll of up to 25 s), for runs, workers, providers, pools (a provider's
included), effects, lineages and docket hints. Each change row is written
by a trigger in the same transaction as what changed. A cursor that's too
old, from another epoch, or past the end gets 410, and the client takes a
fresh snapshot.

**Compaction and retention**, hourly, in batches under the hub lock:

| What | Kept |
| --- | --- |
| The change feed | 7 days (`execution.changes_keep`), and always the newest 100,000 rows. Below that, a floor |
| Worker events | Whole for 7 days after their attempt ended (`execution.events_keep`), then only their digest; dropped after 30 days (`execution.events_drop`), leaving a floor per stream. A resend below the floor is acknowledged and changes nothing |
| An ended run's uploads | A worker may still send an ended run's outputs and checkpoint for 10 minutes (`execution.blob_grace`) |
| Receipts | Never compacted: the record names them |

**Restoring the store.** `wh store restore BACKUP`, with the hub stopped,
checks the backup, keeps the store it replaces beside it
(`wheelhouse.db.before-restore`), starts a new feed epoch, and raises the
control plane's authority. After restoring the whole state folder (Time
Machine, a copy of `WH_STATE`), run `wh store rotate`. The hub also notices
a copied database by itself, from a `store-instance` file beside it. With
the authority raised, every authorized or sending effect goes back to
unknown, and the publisher looks for each on GitHub before it sends
anything.

### Updating a fleet

Both binary releases (Homebrew or `curl`) and source checkouts preserve
each Mac's role (control-plane hub vs. thin worker) across upgrades:

- **From Homebrew** ([docs/releasing.md](releasing.md)):
  ```sh
  brew upgrade wheelhouse && wh setup
  ```
  For a fresh thin-worker install, run `brew install captjt/tap/wheelhouse
  && wh setup --worker` (or `curl -fsSL https://github.com/captjt/wheelhouse/releases/latest/download/install.sh | sh -s -- --worker`).
  On upgrades, `wh setup` auto-detects `dev.wheelhouse.worker.plist` vs.
  `dev.wheelhouse.hub.plist`, restarts the matching LaunchAgent (`wh up
  --worker` on thin workers, `wh up` on hubs) using Homebrew's stable
  `opt/wheelhouse/bin/wh` path (`paths::stable_exe`), refreshes hooks for
  Claude Code, Codex, Antigravity, and Pi plus the skill, and atomically
  updates `Wheelhouse.app` while keeping `Wheelhouse Dev.app` and
  `hubAddress` untouched. If both plists exist, `wh setup` refuses and
  asks you to pass `--worker` or `--hub`.

- **From source:** run one role-preserving command on each Mac after
  pulling new commits:

```sh
git pull && just update
```

`just update` inspects `~/Library/LaunchAgents/dev.wheelhouse.worker.plist`
vs. `dev.wheelhouse.hub.plist` (falling back to probing local
`/api/v1/worker/mode` on the Unix socket) and dispatches safely:

- **Control-plane hub (`dev.wheelhouse.hub.plist`):** runs `just setup`
  (builds the web bundle, installs `wh`, runs `wh setup --hub --no-app`,
  and rebuilds `Wheelhouse.app`).
- **Thin worker (`dev.wheelhouse.worker.plist`):** runs `just setup-worker`
  (`just install-worker` skips `just web`, runs `wh setup --worker --no-app`
  to keep `dev.wheelhouse.worker.plist` intact and refresh hooks/skill, and
  rebuilds `Wheelhouse.app` only if `/Applications/Wheelhouse.app` or
  `~/Applications/Wheelhouse.app` already exists).
- **Ambiguous state:** if both plists exist, `just update` refuses and asks
  you to remove the unintended plist or invoke `just setup-worker` /
  `WH_FORCE_HUB=1 just setup` explicitly.

`just setup` itself refuses to run on an active thin worker so `wh up`
cannot silently delete `dev.wheelhouse.worker.plist` and convert the worker
into a full hub (pass `WH_FORCE_HUB=1 just setup` to convert intentionally).
`mac/build.sh` stamps `WHBuild` (`<branch> <short-sha>`) into
`Wheelhouse.app/Contents/Info.plist` on both release and `--dev` builds.

### Operations and diagnostics

| To see | Run |
| --- | --- |
| Every worker: kind, state, last heard, pools, slots, Rex backend, live runs | `wh workers ls`, `wh workers show mbp` |
| Every provider: state, link, pools and grant | `wh providers ls`, `wh providers show yard` |
| A worker's own view: its links, Rex backend and why, journal, live keep-awake power telemetry, `config_report`, what it holds, its workspaces | `wh worker status` on that Mac (it reads its own journal and local daemon, not the Studio) |
| Role-aware health check (control plane, dual-brain hub, thin worker, or client-only Mac) | `wh doctor` (add `--local` on a thin worker or client-only Mac to skip remote Studio probes) |
| Why a run waits, or went where it did | `wh run why S-12/r1`, `wh run start --preview` |
| A run and its attempts | `wh run show S-12/r1` |
| The pools | `wh pools ls` |
| The effects | `wh effect ls` |
| What needs you | `wh attention` |
| The hub's log | `wh logs`. The control plane's lines start with `runs:`, the workers' link with `workers:` ("workers: mbp hasn't exchanged for 30 s: its 4 live attempt(s) are unreachable"), and providers' with `providers:` |

`wh doctor` is strictly read-only and determines this Mac's role locally
first (via local `GET /api/v1/worker/mode`, falling back to LaunchAgent
plists, `worker/journal.db`, `worker.json`, `wheelhouse.db`, and remote
client config) before contacting any remote URL:

- **Control plane / dual-brain hub:** reads the local hub API directly,
  notes if its worker is also enrolled with another Studio, probes every
  installed local agent CLI (`claude`, `codex`, `agy`, `pi`) for Wheelhouse
  hooks (including Codex `/hooks` trust guidance), checks `gh`, `luajit`,
  tailnet publish, IOKit power, and prints the **Fleet** group from
  `GET /api/v1/doctor`.
- **Thin worker (`dev.wheelhouse.worker`):** checks the local worker
  daemon (`version`, `commit`, `branch`, `pid`, `uptime_secs` from
  `/api/v1/worker/mode` and `/api/v1/worker/status`), `dev.wheelhouse.worker.plist`
  (warning on a competing hub plist; always recommending `wh up --worker`,
  never `wh up`), `worker/journal.db`, enrolled links and key rotation,
  local Rex and per-harness hooks + Codex `/hooks`, `~/.config/wheelhouse/worker.json`
  syntax/schema validation, worker-local `effective.checkouts`,
  `allowed_folders`, `path_dirs`, `locked_keys`/`slots_ceiling`, live
  `/usr/bin/caffeinate` keep-awake telemetry (`WorkerStatus.power`),
  `owner.token` `0600` permissions, `Wheelhouse.app` version match against
  `wh` and `hubAddress` (warning if versions diverge or `hubAddress` is
  unset/loopback), and Studio reachability, `whown1_` auth, commit skew
  (recommending `brew upgrade wheelhouse && wh setup` when installed via
  Homebrew `opt/wheelhouse`), and non-ok fleet summary (skipped under
  `--local`). Control-plane-only checks (`gh`, `luajit`, tailnet publish,
  `wheelhouse.db`, and Studio repo paths) are skipped.
- **Client-only Mac:** skips local daemon and tool checks; verifies
  `owner.token` `0600` permissions, remote control-plane reachability and
  `whown1_` auth, CLI-vs-control-plane commit (recommending
  `brew upgrade wheelhouse && wh setup` on Homebrew installs),
  `Wheelhouse.app` version match and `hubAddress`, and shell completion.

On a control plane, `wh doctor`'s **Fleet** group maps every check from
`GET /api/v1/doctor` with its fix:

| Shown as | Warns when |
| --- | --- |
| control | The hub has no control plane ID, or its own worker isn't enrolled or linked (the fix: restart the hub; `wh logs` says why) |
| workers | A worker unreachable for 10 minutes (bad after a day), one quarantined, one under `execution.min_disk`, one with over 1,000 commands waiting, one whose managed `config.v1` revision has not applied or whose probed agent CLI is missing hooks (`worker_config`), or an online/recent worker on a different build commit than the control plane (`worker_version`) |
| providers | A provider unreachable, quarantined, draining, or failing offers |
| rex | A Rex two workers report; a worker on the command while `auto` should use the API; the API failing under `api` |
| key | This Mac's worker's new key is stuck mid-rotation |
| clocks | A worker refused for its clock in the last hour |
| runs | A quarantined attempt, one uncertain past `execution.unknown_stall`, or a run queued over 10 minutes with no worker that can take it |
| accounts | An account full for 30 minutes with runs waiting on it |
| events | A stream stopped by a conflict, `exec_events` over 1 GB, or resends below a floor |
| feed | A client's cursor passed by the floor, or an object the feed can't build |
| auth | `hub.require_owner_token` enabled with zero active `whown1_` owner tokens (or count of active tokens) |
| repos | A configured Review/Build repo that has neither a local checkout nor a bare mirror on the control plane yet (`control_repos`) |
| invites | Unused invites past their time |
| effects | An effect unknown for over 10 minutes |
| lineages | A lineage parked, or moving for 10 minutes without restoring |
| fleet keys | `exec-control`, an active host worker, or an active provider still uses a legacy Ed25519 key (notes the exact rotation or re-enroll command); OK once all active Fleet keys use ML-DSA-65 |

The bad ones that need you show in the Inbox's Attention too.

### Post-quantum migration runbook (Studio + MacBook Pro)

Existing Fleets running on legacy Ed25519 keys upgrade to ML-DSA-65 with zero
dropped runs in three explicit steps (never rotate live keys while either Mac
is still on an older build):

1. **Upgrade binaries on both Studio and `mbp` first.**
   - Deploy the S-173 build on Studio and `mbp` and restart their daemons.
   - Verify health and current key algorithms before rotating anything:
     ```sh
     wh doctor                      # on Studio: check fleet keys + TLS X25519MLKEM768
     wh keys status                 # on Studio: check local keys + exec-control
     wh workers show mbp            # on Studio: confirms mbp is linked & key algorithm
     wh worker status               # on mbp: shows local worker key & pinned control key
     ```
2. **Rotate local record signing keys (independent of Fleet worker links).**
   - On Studio (and on `mbp` if it runs a full hub):
     ```sh
     wh keys rotate --all
     wh verify
     ```
   - `wh keys rotate` intentionally skips `exec-control` so remote workers
     are never orphaned mid-session.
3. **Upgrade `mbp`'s worker key (`ed25519` → `mldsa65`, zero downtime).**
   - On Studio:
     ```sh
     wh workers invite mbp --rotate
     ```
   - On `mbp` (enter the one-time `whinv1_` code at the prompt):
     ```sh
     wh worker rotate
     ```
   - `mbp` generates an atomic `0600` tagged `mldsa65:` seed in
     `worker.seed.next`, proves continuity with its old Ed25519 key, keeps
     active runs alive, and swaps atomically. Confirm `wh workers show mbp`
     and `wh worker status` both show `key: ML-DSA-65`. Historical receipts
     continue to verify via `exec_worker_keys`.
4. **Upgrade Studio's `exec-control` key (`ed25519` → `mldsa65`, dual-signed rollover).**
   - Ensure `mbp` is running the S-173 build (`crypto.pq.v1` negotiated).
   - On Studio:
     ```sh
     wh control rotate-key
     ```
   - Studio generates a fresh ML-DSA-65 `exec-control` key, signs the
     `wh-control-rotate/v1` rollover proof with both the old Ed25519 and new
     ML-DSA-65 keys, and pushes `Command::RotateControlKey` to online workers.
     `mbp` verifies both signatures and atomically updates `control.<id>.key`
     and `control.<id>.pubkey` in `worker/journal.db` without dropping live
     runs. If `mbp` was asleep or offline during the rotation, it
     automatically verifies `Welcome.control_key_rollover` on its next
     `/worker/v1/register`.
   - Confirm `wh doctor` reports `fleet keys: all active Fleet keys use
     ML-DSA-65` and `wh worker status` on `mbp` reports
     `control key: ML-DSA-65`.
5. **Fallback for an offline or pre-PQ worker that missed rollover.**
   - If a worker stayed offline across a second `exec-control` rotation (or
     never advertised `crypto.pq.v1`), it fails closed on `/worker/v1/register`
     without modifying its pinned key. Recover cleanly:
     ```sh
     wh workers revoke <label> --reason "re-enroll after control key rollover"   # on Studio
     wh worker leave                                                           # on the worker Mac
     wh workers invite <label> --projects '…' --roles …                        # on Studio
     wh worker enroll --server https://studio.<tailnet>.ts.net:7500            # on the worker Mac
     ```
   - For any legacy Ed25519 sandbox provider, revoke it
     (`wh providers revoke <label> --reason "migrate to ML-DSA-65"`),
     re-invite with `--provider`, and re-enroll it with an ML-DSA-65 key.

### Limits and known gaps

- **One control plane, no stand-in.** Nothing moves the control plane to
  another Mac.
- **CLI `--head` vs app branch picker.** In the web app, phone,
  Wheelhouse.app, and `POST /api/v1/runs`, Git runs resolve branch/ref names
  or the repo's default branch automatically via
  `/api/v1/placement/{repos,refs}` (no 40-char SHA needed). On the command
  line, `wh run start --repo OWNER/NAME` still takes `--head <40-char SHA>`.
- **An agent's entries on a worker are labeled after the control plane**:
  an agent running on `mbp` signs as `claude-code@studio`. Which worker ran
  it is in the run and its `claim`.
- **Hardware qualification on live Studio/`mbp` for Antigravity and Codex on
  API mode is pending rollout.** Claude Code has run on the API backend on
  both Macs, and native API operations (including refcounted `session.attach`
  live `rex.data.terminal.v1` streaming, `Terminal::write`, `key_event` parity
  for plain/kitty modes, and live `cli` <-> `api` toggling) are verified
  against a real scratch Rex 1.0.1 server (`--ignored` scratch-Rex suite).
  Live Studio/`mbp` rollout under `execution.rex = "auto"` across Antigravity
  and Codex follows separately.
- **Codex question pickers and Pi prompts stay in-pane.** Claude Code
  permission prompts, trust dialogs, and question pickers, plus Antigravity
  and Codex permission prompts and directory trust dialogs, can be answered
  remotely from either app; Codex question pickers and Pi interactive
  prompts stay in their pane.
- **Shared dockets have no runs.** A Teams workspace's dockets keep their
  own path.
- **Host-worker agents run as you.** A Mac host worker's agents can read
  the worker's key, every run's token file, and the hub's socket. For
  container-isolated agents under gVisor (where `rex` cannot read the
  worker's receipt key, `journal.db`, or `whsbx1.` credential), run on a
  Kubernetes / Yard provider pool (`--pool <provider>:<template>`).
- **Kubernetes release images are built locally for now.** `wh yard serve`,
  `wh worker serve --sandbox`, `deploy/k8s/Dockerfile.wh`, and
  `charts/wheelhouse-yard/` are built and verified end-to-end under gVisor
  on `kind` + Yard `0.1.0`; publishing multi-arch GHCR images in CI
  follows when cloud clusters are rolled out.

## Who a hub is

Each hub has an optional node id and docket prefix. Workers don't require
them, but a letter of its own for the Studio keeps your dockets apart:
`S-12` there, `D-12` on the laptop.

Two settings, in `settings.json` (Settings → Hub):

| Key | Example | Meaning |
| --- | --- | --- |
| `fleet.node` | `studio` | This Mac's node id. 2 to 12 lowercase letters and digits, starting with a letter: `mbp`, `studio`. Never the hostname, and not `local`, `hub`, `me` or another word Wheelhouse uses |
| `fleet.prefix` | `S` | The capital letter this Mac numbers its dockets under: `D` on the MacBook Pro, `S` on the Studio. Unset means `D`. Never `F` (historically reserved for `F-0`) |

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

### On the MacBook Pro

The MacBook Pro keeps `D` (its prefix unset means `D`), and takes the node
id `mbp`:

```sh
wh settings set fleet.node mbp
wh down && wh up
```

Its record is unchanged: every entry already signed stays byte for byte,
keeps verifying, and keeps its `@local` actors. An agent claimed as
`claude-code@local` before the hub took a node id and working on as
`claude-code@mbp` is one agent.
Numbering goes on from the last `D-` docket. PR footers
(`Docket: D-12 @ 9f2c41ab`) and `D-12#4` references keep their meaning.
New entries are `hub@mbp` and `claude-code@mbp`.

Its keys don't change either. A key file's name
(`~/.local/state/wheelhouse/keys/agent-claude-code@local.seed`) is this
Mac's label for its key, never compared with the actor an entry names: the
same key signs `claude-code@local` before and `claude-code@mbp` after, as
it already signs `codex@sam` on a workspace's shared docket. No key is
made, renamed or retired when a hub takes its node id.

### A hub's identity is for life

The ids go inside what entries sign, so a hub won't start, and Settings
won't save a change, when they disagree with what its store already holds:

- `fleet.prefix` without `fleet.node`; or `fleet.node` without
  `fleet.prefix` on a store with no dockets yet (a new Mac's must name it).
- A node id or prefix that isn't one, or a node id that's a handle on this
  hub's Teams workspace roster when it takes it (its agents would read as
  that teammate's). A teammate who joins later with that handle doesn't
  stop the hub: dockets are told apart by their shape everywhere it
  matters (the fold, the apps, who kept an image), so their agents are
  never taken for this Mac's, nor this Mac's for theirs.
- Another node id than the one the store was first run under (it's kept
  in the store's `meta` as `fleet_node`), or none at all once it had one:
  a hub that signed as `hub@mbp` never goes back to `@local`.
- A prefix other than the one it was first run under (`fleet_prefix` in
  `meta`, kept before its first docket), or than its dockets are numbered
  under: a store with
  `D-` dockets won't start as `S`. On a Mac that once ran a hub by mistake,
  set its state folder aside first
  (`mv ~/.local/state/wheelhouse ~/.local/state/wheelhouse.pre-fleet`).

The hub says why in its log (`wh logs`) and exits, naming the setting and
what the store holds: `fleet.prefix is S, but this store's dockets are
numbered under D- (614 dockets)`. A `settings.json` that
doesn't parse is read as no fleet settings on a hub from before the fleet
(no node id, `D-` dockets), and stops any other: one with a node id, or a
new one that can't tell its prefix.

### Docket ids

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

Each docket is one v1 chain (`docs/record.md`), numbered by its home prefix
(`D-12` on the MacBook Pro, `S-3` on the Studio). The store keys `entries`
by `(docket, node, seq)` and assigns each stored entry a gapless `journal`
number via the `entries_place` trigger (with a `journal_id` in `meta`).

| Column | Meaning |
| --- | --- |
| `node` | The node whose hub wrote the entry: this hub's node id, or `local` on a hub that has none (first start under a node id moves `local` to it). Historical records from earlier paired hubs keep each writer's node id |
| `pen` | Historical column kept for earlier paired-hub `pen` entries; live hubs no longer write it |
| `journal` | This store's local order number for the entry, set as it's stored (`entries_place`) |

An entry's address is still `D-12#4`, and a docket's agents are keyed by
node, block, and member in the fold so `@local` agents stay continuous
after a hub takes a node id.

**Strands migration.** When opening an older store from before strands, the
hub saves a one-time backup beside it (`wheelhouse.db.pre-strands`),
rewrites `entries` to `(docket, node, seq)` in one transaction, and refolds
dockets once (keeping every byte, id, and chain head unchanged). If the
migration check fails, the transaction rolls back, the hub writes
`wheelhouse.db.strands-failed` (shown by `wh doctor`), and refuses to
start. Once `wh verify` passes on the migrated store, `wheelhouse.db.pre-strands`
can be deleted.

## Every table, classed

Every table a hub's store has is one of three classes:

- **On the record**: signed entries and the files they name.
- **Derived**: worked out from the record, or from this Mac's own files,
  and rebuilt from them locally.
- **Node-local**: this node's own state by design.

| Table | Class | Fleet rule |
| --- | --- | --- |
| `entries` | On the record | Each docket's signed entry chain (`(docket, node, seq)`). Historical records from earlier paired hubs remain readable and verifiable |
| `blobs` | On the record | Files an entry names, pinned by SHA-256 digest. A staged image no entry names yet stays here |
| `dockets` | Derived | Each docket's state, folded from its entries |
| `memory` | Derived | The memory projection, folded from memory entries |
| `memory_fts` | Derived | The projection's search index |
| `memory_alt` | Derived | Other words a model wrote for a memory, on this Mac |
| `memory_entry` | Derived | Every memory entry held: what the memory fold reads |
| `memory_vecs` | Derived | Embeddings made on this Mac, by the text embedded |
| `memory_log` | Node-local | What this hub handed its agents |
| `meta` | Node-local | This node's settings in the store: node id and prefix, docket count, journal id, memory dockets by repo |
| `keys` | Node-local | This node's own keys by name |
| `messages` | Node-local | Message numbers and delivery. The content is on the record; the entry id is the shared name |
| `prompt_queue` | Node-local | Prompts queued for this node's panes |
| `push_subs` | Node-local | Web Push subscriptions for this hub |
| `review_prs` | Node-local | Review's working state per PR on the control plane |
| `build_tasks` | Node-local | Build's working state per task on the control plane |
| `team_outbox` | Node-local | Entries signed for a Teams workspace, waiting to be ordered |
| `staged_images` | Node-local | Images put up and not sent yet |
| `usage` | Node-local | Token use per transcript (local disk and remote `telemetry.v1` batches) |
| `entries_journal` | Node-local | This store's last journal number |
| `fleet_seen` | Node-local | Workers' and providers' signed requests that wrote here lately: none is taken twice, even across a restart |
| `exec_workers` | Node-local | Workers this control plane enrolled, and their grants: the control plane's own |
| `exec_runtimes` | Node-local | Which worker drives each runtime installation: one driver each |
| `exec_providers` | Node-local | Providers enrolled here, and their pools |
| `exec_invites` | Node-local | One-use enrollment codes, by hash only |
| `exec_runs` | Node-local | Runs and their state: the record keeps their milestones |
| `exec_requests` | Node-local | Each request ID's run and first response, for replay |
| `exec_owner_commands` | Node-local | Each owner command ID's result, for replay |
| `exec_owner_tokens` | Node-local | Cryptographic owner client token SHA-256 hashes |
| `exec_adopted_panes` | Node-local | Hand-opened remote Rex panes adopted onto dockets |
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
| `exec_canceled_lost` | Node-local | Attempts marked lost while their run was canceled: their panes still close |
| `exec_record_outbox` | Node-local | Queued control-plane record entries not yet written to the record. Essential for disaster recovery: they're on no record yet |
| `exec_worker_keys` | Node-local | Every key a worker held, by enrollment: the control plane's own |
| `exec_pools` | Node-local | Host pools the owner defined |
| `exec_changes` | Node-local | Change rows for clients' cursors; rebuilt as a new epoch if lost |
| `exec_effects` | Node-local | Outward effects ledger (propose, authorize, send, confirm or unknown). Essential for disaster recovery: the signed log can't rebuild what was sent |
| `exec_lineages` | Node-local | Each Build's writable workspace lineage, its home worker, generation and verified checkpoint. Essential for recovery |
| `exec_checkpoints` | Node-local | Verified and pending workspace checkpoints per lineage, by manifest digest. Essential for recovery |
| `exec_results` | Node-local | Role results handed back by workers (drafts, verdicts, plans, bundles). Essential for recovery |

The `exec_*` tables are the control plane's ([Storage](#storage) groups
them by what they do): every one is this node's own, and each is essential
to recovery, since the signed record can't rebuild runs in flight, cursors,
pending commands, or activations not yet used. The worker's journal is a
database of its own (`worker/journal.db`) and isn't classed here.

A test checks that every SQLite table in the store is classed here, and a
hub logs any unclassed table it finds at start.
