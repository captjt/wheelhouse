# Security

Wheelhouse runs on your Mac, as you, next to agents that also run as you.
This page says what it protects, what it doesn't, and what to do about the
gap.

## What it protects

**The app answers only you.**

- On this Mac, it listens on 127.0.0.1 only. A request must name one of
  Wheelhouse's own hosts (loopback, `*.ts.net`, or a hostname/wildcard in
  `hub.allowed_hosts` / `WH_ALLOWED_HOSTS`), which stops DNS rebinding.
  Non-tailnet requests admitted via a non-loopback `hub.allowed_hosts` entry
  must present a verified `whown1_` owner token for every `/api/*` request
  (`GET`/`HEAD` reads and writes alike).
- On your tailnet, `wh web --publish` serves it through `tailscale serve`
  with gzip compression on eligible API JSON and static assets (including
  `.wasm` as `application/wasm`, while skipping `/api/events`,
  `/api/dockets/{id}/terminal/stream` SSE, and signed `/worker/v1/*` and
  `/agent/v1/*` routes). Every request must carry your Tailscale login or a
  valid `Authorization: Bearer whown1_...` owner token; anyone else on the
  tailnet gets a 403. When `hub.require_owner_token`
  (`WH_REQUIRE_OWNER_TOKEN`) is enabled, ALL tailnet `/api/*` and
  non-GET/HEAD requests must carry a valid `whown1_` bearer token (401
  otherwise), ignoring spoofable browser headers (`Sec-Fetch-Site`,
  `X-Wheelhouse`, `Accept`); `tailscale-user-login` remains only for
  non-`/api/` static UI GET/HEAD assets.
- **Owner bearer tokens (`whown1_`):** Minted with `wh auth token create
  [--label NAME] [--save]` (256-bit CSPRNG). Only the SHA-256 hash is kept
  in `exec_owner_tokens` and verified in constant time; `--save` writes
  `~/.config/wheelhouse/owner.token` with mode `0600`. `wh` reads
  `WH_OWNER_TOKEN` or `WH_OWNER_TOKEN_FILE`, and `wh auth token ls|revoke`
  inspects or revokes tokens immediately. Logs redact `whown1_` tokens.
- Writes must carry a header a browser can't send cross-site without a
  preflight, and the hub refuses preflights, so another website can't act
  through your browser.
- No other site can frame the app (`frame-ancestors 'none'`), so it can't
  trick you into clicking Approve or Post.
- The app's content security policy runs only its own scripts
  (`script-src 'self' 'wasm-unsafe-eval'`, permitting Ghostty's local
  WebAssembly module loaded from `'self'` while refusing `'unsafe-eval'`).

**An approval answers only the prompt you saw.** Before a key goes in,
the hub reads the prompt from Rex again, and sends nothing if it
changed, has no time to tell it from a later one, or isn't the only
prompt waiting in that pane (a subagent's included). Antigravity's and
Codex's keys depend on the prompt, so their screen is read too, and
nothing is sent unless it shows a prompt Wheelhouse positively verifies:
for Antigravity, a numbered tool prompt (`1..=N`, `2 <= N <= 9`) whose `1.`
is a one-time `"Yes"` (never persistent or always-allow), whose options
each have plain text and verified `approve`/`always_allow`/`deny`/`always_deny`
kinds, and that includes a plain `"No"` row (plain Approve presses `1`,
plain Deny presses the plain `"No"` option's digit so file edits where `agy`
disables `Esc` still deny cleanly, and selecting an explicit option such as
`2` or `3` re-verifies the exact option number, decision kind, and full label
against the live screen before pressing its digit and records `option` and
`option_label` on the docket's signed `approval` entry), or trusting a folder
with the cursor on `"Yes"`; for Codex, either an approval overlay ending in
`Press enter to confirm or esc to cancel` with a known approval header,
consecutive numbered options `1..=N` with one cursor, a strictly one-time
allow on `1.` (never persistent, session, `don't ask again`, or full
access) and a final `"No,"` row, or its directory trust dialog (`Folder
access` / `Trust this folder?`) with `1. Trust and continue` and a known
decline row. Because Codex omits prompt words in OSC 7501, both local
projection and remote workers derive a concise single-line plain summary
from the verified screen and re-derive it live from `capture(60)` before
pressing any key; non-approval overlays (`Enable full access?`, `Hooks need
review`, `request_user_input`), startup non-approval records
(`startup/hooks`, `startup/update`), drifted screens, and any unrecognized
overlay fail closed. One answer goes into
a pane at a time, so approving from two screens at once can't send a
second key to the next prompt. A prompt whose text has characters that
don't show (bidirectional overrides, zero-width or control characters)
is never answered from Wheelhouse: what you'd approve isn't what you'd
read. Where a prompt is shown cut short (a banner, a menu, the palette, an
Inbox row), Approve is offered only for one short line; anything longer
opens where it's shown whole. The Mac's banner buttons work only on an
unlocked Mac.

**An agent never acts as you on local listeners.** On the hub's Unix socket,
the kernel says which process is calling. On the loopback HTTP listener
(`127.0.0.1`) and the tailnet listener (`127.0.0.1:7501` behind `tailscale
serve`), the hub maps the connection's TCP port to its owning process (`lsof`
on macOS, `/proc/net/tcp` on Linux). Any process running under one of this
Mac's agent panes is classified as an agent and refused with 403 on owner
routes:

- **Permission prompts:** any approve, deny or pick, or answer by binding
  ("An agent can't answer a permission prompt; you do.").
- **Settings:** any Settings write (`/api/settings*`, `/api/build/settings`,
  `/api/review/settings`) ("An agent can't change Settings; you do.").
- **Owner gate:** outward GitHub effects (`/api/v1/effects/{effect}/commands`),
  workspace lineages (`/api/v1/lineages/{lineage}/commands`), host pools
  (`PUT` and `DELETE /api/v1/pools/{name}`), control-plane key rotation
  (`POST /api/v1/control/rotate-key`), worker invites, commands,
  live config, remote folder browse, and pane adoption
  (`POST /api/v1/workers/invites`,
  `POST /api/v1/workers/{worker}/commands`,
  `PATCH /api/v1/workers/{worker}/config`,
  `GET /api/v1/workers/{worker}/browse`,
  `POST /api/v1/workers/{worker}/adopt`), provider commands
  (`POST /api/v1/providers/{provider}/commands`), owner token management
  (`/api/v1/auth/tokens*`), picking or focusing a remote binding
  (`POST /api/v1/bindings/{binding}/{pick,focus}`), typing into a remote
  agent's pane (`POST /api/v1/bindings/{binding}/deliveries`),
  delivery resolution (`POST /api/v1/bindings/{binding}/deliveries/{delivery}/resolve`),
  and Review retry (`POST /api/review/retry`) ("An agent can't do this; it's
  yours to do …"). `POST /api/v1/runs/{run}/commands` stays
  open so agents can cancel their own runs, and `POST /api/review/post` checks
  the caller's verified pane so a PR's checker can still post under `post =
  "auto"` while other agents are refused.
- **Hub setup and admin:** stopping the hub (`POST /api/hub/stop`), rotating
  local signing keys (`POST /api/keys/rotate`), Setup writes
  (`POST /api/setup/*`: `secret`, `hooks`, `skill`, `memory/model`, `tailnet`,
  `push/unsubscribe`), push subscription management (`POST /api/push/subscribe`,
  `POST /api/push/unsubscribe`), importing review config (`POST /api/import/rex-reviewer`),
  Team writes (`POST /api/team/*`: `create`, `invite`,
  `join`, `share`, `new`, `role`, `remove`, `outbox/{n}`, `sync`,
  `dockets/{id}/{follow,people,trust}`), and worker
  enrollment (`POST /api/v1/worker/{enroll,leave,rotate}`) ("An agent can't
  change the hub's setup; you do."). Workflow actions stay open to agents:
  `POST /api/build/start`, `POST /api/build/discard`, `POST /api/review/pickup`,
  `POST /api/review/check`, `POST /api/review/dismiss`, and
  `POST /api/dockets/{id}/set`.
- **Interactive terminal routes:** sending keys, writing raw PTY bytes, or
  streaming live terminal output (`POST /api/dockets/{id}/keys`,
  `POST /api/dockets/{id}/terminal/input`,
  `GET /api/dockets/{id}/terminal/stream`, and their
  `/api/v1/bindings/{binding}/*` equivalents) are guarded directly by
  `peer::guarded` (`Guarded::Terminal`) and `peer::needs_caller_classification`
  ("An agent can't stream or type into another terminal; you do."). On the
  Unix socket, a missing or exited peer fails closed with 403; on loopback
  and tailnet listeners, any caller descending from an agent pane is refused
  with 403.
- **Owner replies and decisions:** replying to a message addressed to `me`
  (`POST /api/messages/{n}/reply`), deciding in the composer (`POST /api/dockets/{id}/compose`
  with `/decide`), and applying a call proposal (`POST /api/dockets/{id}/proposals/{n}`)
  ("An agent can't answer for you; you do.").
- **Agent attribution on messages, notes, intent, artifacts, share, memory, send and compose:**
  on `POST /api/messages`, `POST /api/messages/{n}/reply`, `POST /api/dockets/{id}/note`,
  `POST /api/dockets/{id}/intent`, `POST /api/dockets/{id}/artifacts`,
  `POST /api/share`, `POST /api/share/stop`, `POST /api/memory`,
  `POST /api/memory/forget`, and composer notes or `/ask`, a
  caller classified as an agent is always attributed to its verified pane, never
  `me` or `source: "person"` (or refused with 403 if it has no live agent pane).
  Owner-only typing, terminal streaming and raw key input, task prompts, and
  memory acceptance or conflict resolution
  (`GET /api/dockets/{id}/terminal/stream`,
  `POST /api/dockets/{id}/terminal/input`,
  `POST /api/dockets/{id}/keys`, `POST /api/dockets/{id}/send`,
  `POST /api/memory/accept`, `POST /api/memory/keep`, composer `@agent`
  and `/task`) are refused with 403 for agents. `terminal/input` caps each
  write at 4,096 bytes, refuses disconnected panes and older workers without
  `terminal.v1`, and routes remote `terminal.v1` bindings over the control
  plane's authenticated worker channel (worker-initiated WebSocket fast path
  or signed `/worker/v1/exchange` RPC — the control plane never connects
  outbound to a worker); `/keys` enforces a strict allowlist rejecting
  control characters and more than 8 keys per request. Worker-initiated
  terminal WebSockets (`GET /worker/v1/terminal/{stream_id}`) reuse the exact
  shared `worker_api` request authenticator (`wh-worker-req/v1` signed
  headers or `whsbx1.` sandbox bearer token), verify single-use expiring
  `stream_id` ownership per worker, cap frames at 64 KiB and concurrent
  streams at 8 per worker, close cleanly on idle or slow-consumer
  backpressure, and tear down immediately when a worker is revoked. On
  `POST /api/messages/{n}/done`, an agent may close only messages addressed
  to it or sent by it, and never asks addressed to `me`.

That covers an agent's own `wh`, `curl` and the tools it starts, including a
local agent that tries to forge `tailscale-user-login` against the tailnet
listener. On the Unix socket, an unknown or already-exited peer process fails
closed. On loopback and the tailnet listener, if the port-to-process lookup
fails, the request is allowed and logged once so browsers and the Mac app are
never locked out. On the tailnet, `tailscaled` is not an agent process, so
remote requests pass through and the `tailscale-user-login` header is what
grants owner.

**What agents and PRs write can't run in the app.** Agent turns, messages,
PR descriptions, review drafts and Linear text are Markdown. Wheelhouse
renders them to HTML, sanitizes it (DOMPurify), and inserts the result as
DOM nodes, never as an HTML string parsed again. Files an agent keeps (an
HTML page, an SVG) open in a sandboxed frame with no access to the app's
origin. When opened directly, they're served with a sandbox CSP and
`nosniff`.

**An image you share is checked by its bytes.** The hub takes a PNG, JPEG,
GIF or WebP only when its header says so (never SVG, whatever its name),
refuses one claiming more than 100 megapixels before anything decodes it,
and keeps at most 15 MB. It writes images out for agents only under its own
state folder, by hash, with a cleaned name, readable by you alone. A
caption or pin note is one line with no control characters. Staging an
image is a write like any other: it needs the app's header, so another site
can't post one. A hub writes out only an image an entry pins, so a
teammate's entry can't have it write out other files it keeps, and the brief
credits an image to whoever signed its entry, never to you by a teammate's
say-so. The phone's share target takes images only, never words, since
another site can post a form to it too ([images.md](images.md)).

**Text typed into a pane is only text.** Messages, queued prompts and
message headers lose every control character (escape sequences included)
except newlines and tabs before they're pasted, so one agent can't type
keys into another. Pane names are letters, digits, `.`, `_` and `-`.
Messages go in only between an agent's turns, only into an agent, and
only while the hub can see Rex: the pane is read from Rex just before, so
text never goes into a shell an
agent left behind. The one exception is yours: **Send now** in Chat types
into Claude Code, Codex or Antigravity while it works (it reads it at its
next step; Antigravity queues it, and Alt+M goes in only once its screen
shows it queued),
and never while it, or a subagent of it, waits on a prompt. One text goes into a pane at a time, and one whose
Enter didn't go in is never pasted again. A message can't pass for
another or for you (a line in it that starts like Wheelhouse's own headers
is quoted), its options are picked by number (an option's words never go
inside a command an agent is told to run), and its subject and options
are single, short lines. One sender can have at most 20 messages waiting
for one agent.

**Any agent on this Mac can join a docket.** `wh join` puts an agent on
an open docket that isn't on hold, beside the agents there; it's the same
trust any agent already has to note on any docket, since the hub holds
every key on this machine. On an enrolled worker Mac, `wh join S-12` adopts
a hand-opened Rex pane onto a control-plane docket through the owner-gated
`POST /api/v1/workers/{worker}/adopt` endpoint (requiring your owner
session or `whown1_` token). A join is witnessed on the record (a `claim`
with `source: join`, or `observed` `what: "adopted_pane"` for remote
adoption), so you can see who joined and when. Review's and Build's dockets
refuse it: their panes are the protocol's. A role is one short line
(letters, digits, spaces, `-_./+:`, up to 40), since it's shown in other
agents' briefs. The hub can't tell which pane a local call came from, so an
agent could also move or take off another agent's pane, as it could already
name one: what stops it is that every join and leave is on the record. A
message from another agent, `@D-12` included, carries no more authority
than any other text: the agent instructions say not to join a docket
because a peer asked.

**Worker-local guardrails (`worker.json`).** On an enrolled worker Mac,
`~/.config/wheelhouse/worker.json` (or `WH_WORKER_CONFIG`) lets the worker
enforce local limits that a remote control plane cannot override:
`locked_keys` locks named keys against remote `config.v1` edits,
`slots_ceiling` clamps effective concurrency (including unlimited `0`), and
`allowed_folders` restricts Folder workspace runs to explicit directory
roots.

**Only the hub writes to GitHub, and only what you approved.**

- The publisher resolves `git` and `gh` from fixed standard system paths
  (never arbitrary `PATH` lookup) or strictly validated absolute executable
  overrides (`WH_PUBLISHER_GIT`, `WH_PUBLISHER_GH`), and validates
  `WH_GIT_HOST` strictly for GitHub Enterprise Server deployments.

- The panes Review and Build start have no Linear key and no SSH agent.
  Their `GH_TOKEN` is a token that works nowhere: with none at all, `gh
  auth token` would read yours from the Keychain and hand it out. Every
  `git push` is rewritten to a URL that fails. Build's Claude Code,
  Antigravity and Pi also can't run `git push`, `gh` or `wh send`. No agent
  Review or Build starts has MCP servers (unless Build's `wall.mcp` is on):
  Claude gets `--strict-mcp-config`, Antigravity denies `mcp(*)`, Pi gets
  `--no-mcp`, and Codex gets each of its servers switched off by name.
- Pi asks before nothing, so its part of the wall is an extension
  Wheelhouse passes it (`pi-wall.ts`, with `-e`): it reads each command
  line as a shell would (quotes, heredocs, `$( )`, `bash -c`, wrappers like
  `timeout`, git's own options) and refuses the denied commands, and Pi's
  codemode. Pi won't start with an extension it can't load, so a missing
  wall stops the pane. Its panes load no other extension
  (`--no-extensions`), none of a PR's own `.pi/` (`--no-approve`), and keep
  their sessions where Wheelhouse reads them (`--session-dir`, which a
  PR's `sessionDir` can't move). An agent can still reach a denied command
  a way no reading of the line shows (a script it writes, then runs), as it
  can past Claude Code's: the rest of the wall is what stops it.
- Witnessed checks run the repo's own code, so they get the same wall and
  only the hub's plain environment (home, user, shell, locale, PATH),
  never what a hub started by hand inherited from your terminal.
- The hub posts a review only if its draft is byte for byte the one you
  saw, and opens a PR only if its title and description are the ones you
  were asked about. It pushes only the exact commit the checker checked and
  you approved.
- The hub's own git commands, which run with your credentials in repos
  agents can write to, never run hooks, an fsmonitor, the repo's
  `core.sshCommand` (they use your global one, or plain `ssh`: a second
  account's key belongs in a `Host` alias in `~/.ssh/config`), or its
  external diff and textconv programs. They
  never skip TLS checks. A branch name from Linear is used only if it's a
  safe ref.
- `wh review post` without a digest posts only the draft its last preview
  showed; a PR opens with exactly the title and description checked
  against what you approved.
- The hub never writes, reads or deletes through a symbolic link in an
  agent's `.tmp` folder.

**The record can't be changed quietly (post-quantum ML-DSA-65 default).**
Each entry is signed in a DSSE envelope by you, Wheelhouse, or an agent, each
with its own key. All cryptographic operations live in `src/crypto/` backed by
`aws-lc-rs`:

- **Asymmetric signing (Record, Fleet v2, and Teams):** Fresh hubs,
  workers, providers, and Teams workspaces generate NIST FIPS 204
  **ML-DSA-65** (Category 3) signing keys (`mldsa65:<64 hex>` compact
  `keyid`, 1,952-byte public key, 3,309-byte signature) by default across
  docket entries, memory entries, `record/v2` exports, Fleet v2
  `exec-control`/`worker.seed`/provider/`whsbx1.`/receipts, and Teams
  `ACME-0`/`whi1.` invites and `/team/v1` signed HTTP auth (`x-wh-key` +
  `x-wh-sig` bounded under 5 KiB). Public keys are persisted alongside
  key ids in SQLite (`keys.pubkey`, `exec_workers.pubkey`,
  `exec_worker_keys.pubkey`, `exec_providers.pubkey`), worker `wj_meta`
  (`control.<id>.pubkey`), and optional wire/`ACME-0` fields (`pubkey`,
  `control_pubkey`, `receipt_pubkey`, `pub`). Both algorithms share a single
  128-bit fingerprint (`SHA-256(raw_pk)[..16]` hex). Legacy `ed25519:`
  bare-hex `.seed` files, enrolled Ed25519 workers/providers, historical
  Ed25519 dockets, `F-0` logs, receipts, `ACME-0` rosters, `whi1.` codes,
  and `record/v1` exports remain permanently readable and verifiable
  without silent mutation.
- **Key rotation & dual-signed `exec-control` rollover:**
  - `wh keys status` inspects local keys and `wh keys rotate` (owner-gated)
    upgrades local record keys while keeping historical keys in SQLite for
    verification (skipping `exec-control` so workers are not orphaned).
  - `wh workers invite <label> --rotate` + `wh worker rotate` upgrades an
    enrolled worker from legacy Ed25519 to ML-DSA-65 (or ML-DSA-65 to
    ML-DSA-65) live without dropping active runs, proving continuity with
    the old key and recording both generations in `exec_worker_keys`.
  - `wh control rotate-key` (`POST /api/v1/control/rotate-key`,
    owner-gated) upgrades `exec-control` to ML-DSA-65 using a dual-signed
    `ControlKeyRollover` proof (`wh-control-rotate/v1` signed by both old
    and new keys, stored in `meta` so the retiring private key need not
    stay on disk). Workers negotiating `crypto.pq.v1` verify BOTH
    signatures plus the response signature under the new key before
    atomically updating `control.<id>.key` and `control.<id>.pubkey` in
    `wj_meta` (over `/worker/v1/exchange` for online workers or
    `Welcome.control_key_rollover` on `/worker/v1/register` for
    reconnecting workers). Forged or missing rollovers fail closed without
    altering the pin, and offline workers that miss a rollover recover
    cleanly via `wh workers revoke` + `wh worker leave` + re-enroll.
  - Teams members upgrade their own member key from Ed25519 to ML-DSA-65
    via an `ACME-0` `key` entry with `use: "member"`, retiring the old
    member key at `entry.at` while preserving historical `as_of`
    verification.
  - See the step-by-step live Studio + MacBook Pro migration runbook in
    [fleet.md](fleet.md#post-quantum-migration-runbook-studio--macbook-pro).
- **Key hygiene & PRF:** `.seed` files and workspace setup codes (`whs1.`,
  256-bit) are written atomically via `0600` temp file + `rename` with
  zeroizing seed buffers in memory. All CSPRNG calls use
  `aws_lc_rs::rand::SystemRandom`, and all secret comparisons use
  `aws_lc_rs::constant_time::verify_slices_are_equal`. Managed run tokens
  (`whrun1_`) derive deterministically via HKDF-SHA-256 + HMAC-SHA-256 from
  the worker's 32-byte seed rather than asymmetric signing, keeping tokens
  stable across worker restarts even under hedged FIPS 204 signing.
- **Transport security:** Outbound HTTPS clients explicitly install the
  `rustls` `aws_lc_rs` provider preferring hybrid post-quantum
  **X25519MLKEM768** (FIPS 203) key exchange for TLS 1.3 (visible in
  `wh doctor`), protecting against harvest-now-decrypt-later adversaries.
  Control-plane replies to `/worker/v1/memory/context` and worker-signed
  `/agent/v1/memory/context` verify `x-wh-control-sig` against the pinned
  control key before injecting memory context.
- **External classical boundary (Web Push):** Browser push notifications
  (`src/push.rs`) implement W3C Push API / RFC 8291 (`aes128gcm` with P-256
  ECDH) and RFC 8292 (ES256 VAPID), which external browser push services
  mandate. Push payloads carry only short alert summaries and never secrets,
  keys, or full records.

Entries are chained by SHA-256 hash, and kept files are pinned by their hash.
`wh verify` (or **Verified** on a docket) shows that nothing was changed,
removed, added in between or reordered. [record.md](record.md) has the format.

**Your state is yours.** `~/.local/state/wheelhouse` is readable only by
you (0700). The keys and the database are 0600, and the socket is too.

**Test hubs never touch your real setup.** Any hub running with a non-default
`WH_STATE` refuses outward Setup reads and writes unless pointed at stand-ins:
Tailscale needs `WH_TAILSCALE`, hooks and skill need `HOME` or
`CLAUDE_CONFIG_DIR` not pointing at your real home, and secrets need
`WH_TEST_KEYCHAIN_DIR`. Without stand-ins, Setup endpoints return `409` and the
apps show those actions disabled with the reason.

## What it doesn't protect

**Agents run as you, so a determined agent can do what you can.** The wall
around Review's and Build's agents stops mistakes. It doesn't stop an agent
that's trying, for example one following instructions planted in a PR it
reviews. Running as you, an agent can:

- read your files, including `~/.config/gh` and Keychain items the
  `security` tool can read without asking;
- undo the environment the wall sets up, and push with your credentials;
- call the hub's API on 127.0.0.1 or its socket, the way the app and `wh`
  do. The process-tree check stops an agent's direct tools from acting as you
  on the socket, 127.0.0.1, or the tailnet listener, and stops a classified
  agent from passing as `me` by omitting `block` on the classified routes
  (messages, notes, intent, artifacts, share, memory, compose, send,
  Review post, and closing messages), but gaps remain:
  - an agent process not traced to a pane (a detached daemon, or a `launchd` job);
  - on the tailnet, the `tailscale-user-login` header is what grants owner, so
    a worker Mac or remote caller with that login passes as the owner;
  - on loopback and the tailnet listener, a failed port-to-process lookup logs
    once and lets the request through;
  - an agent running a command in a fresh pane through `rex`.
  When a Settings write does get through (docs/settings.md), Settings
  still refuses what reaches outside the wall: agents'
  programs and args, any extra argument to an agent but a model (`--model
  X` or `-m X`), `PATH`, `caches`, `extra_caches`, `wall.mcp`, Lua
  functions, and writing or restoring `review.lua` or `build.lua` over the
  API. Nothing the API is sent is run by LuaJIT. The one exception is the
  migration you confirm (`POST /api/settings/migrate`): it puts one fixed
  line, `-- moved to settings.json on <date>`, at the top of `review.lua`,
  with nothing from the caller in it. Settings also keeps what each save
  replaces in `~/.config/wheelhouse/.history`, but it can't tell such a
  call from yours.

Two narrow gaps remain in what the hub itself does. Rex can't check
a prompt and send a key in one step, so between the hub's last read and
its key (a few milliseconds) a prompt answered in the pane could be
replaced by the next one. And messages waiting for a pane are delivered to
whichever agent is next in it, even a new session.

Claude Code asks before running commands unless you've allowed them, and
that's the real line of defense today. Wheelhouse makes the honest mistakes
harmless; it can't make a hostile agent harmless.

## What to do about it

- **Review PRs from people you trust.** Review picks up the PRs that
  request you, in the repos you list. For repos open to outside
  contributors, keep `post = "ask"`, and read what the checker drafted
  before you press Post. A reviewer works in the PR's own files, so the
  agent config a PR carries is in effect there: Antigravity is told to
  trust each worktree Wheelhouse starts it in (or it would stop to ask),
  so a PR's `.agents/hooks.json` runs in an agy reviewer, as its tests do.
- **Keep agents' permissions tight.** Don't run review or build agents
  with `--dangerously-skip-permissions`, or with blanket allow rules for
  `curl`, `security` or `git push`.
- **For untrusted code, isolate the agents:** Claude Code's sandbox with
  network limits, or a separate macOS user with its own Rex. Real isolation
  between agents and the hub is on the [roadmap](roadmap.md).

## Reporting a problem

Open a private security advisory on the repository, or message the
maintainer directly. Please don't open a public issue for a vulnerability.
