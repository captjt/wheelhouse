# Wheelhouse

<img src="docs/images/social-preview.png" alt="Wheelhouse: every piece of agent work as a docket. Talk to your agents, review PRs, build issues, and check what happened, from your Mac or your phone. Beside it, a docket: its intent with acceptance boxes, the files it kept, and its signed activity.">

Every piece of agent work as a docket, on a record you can check.

Wheelhouse follows your agents in [Rex](https://www.superlogical.com/rex).
Every Claude Code, Codex, Antigravity or Pi agent running in a Rex pane gets a
**docket**: what you asked,
what the agent answered, when it waited on you, the files it made, and how
it ended. Each entry is signed and chained, so `wh verify` shows that
nothing in a docket's record was changed, removed or reordered.

On top of the record, Wheelhouse runs the work you'd otherwise babysit:

- **Inbox first.** Both apps open on your Inbox, with one canonical
  needs-you count everywhere (sidebar, menu bar, Dock, phone). Answer
  permission prompts, Claude Code's questions, Build gates, and checked
  reviews in place, with 5-second Undo on Deny, Post, Done, and Discard.
- **Chat.** Agent dockets open on Chat, on your Mac or your phone. What you
  send while an agent works is queued and goes in together when its turn
  ends, or press **Send now** (⌘⇧↩) to steer Claude Code, Codex, or
  Antigravity mid-turn; its reply comes back as a push. Switch to **Docket**
  for tabbed Activity, Intent, Calls, Decisions, Verify, and Artifacts.
- **Live Ghostty terminal (web and phone).** Open any agent's live terminal
  right inside the web app with `ghostty-web` (Ghostty VT100 in WebAssembly)
  streaming live VT output from Rex over SSE. Desktop gets a resizable bottom
  drawer plus a full **Terminal** tab (`T`) with side-by-side **Split** on
  multi-agent dockets; phones open full-screen with touch scrollback, inline
  Approve/Deny when blocked, and a thin key accessory row (`Esc`, `Tab`,
  `⇧Tab`, `^C`, `↑`, `↓`, `↵`) plus a **Send** bar for dictation.
- **Make it yours.** Tune list or board layout, grouping, ordering, density,
  font size, row fields, saved views, sidebar order, and docket tabs (synced
  between Wheelhouse.app and the web app), plus customizable phone tabs and
  opening view.
- **Settings everywhere.** One registry drives Settings in both apps and
  `wh settings`: live updates within a second, conflict protection,
  `.history/` restore, environment locks, Setup (keys, hooks, skill,
  tailnet), and one-time migration from `review.lua`.
- **Review.** A PR that asks you for a review gets blind reviewers, a
  checker that merges their drafts and rates the merge risk, and a post
  you approve. The round's reports stay with the docket.
- **Build.** A docket's intent becomes a PR: a builder plans and builds, a
  checker checks, blind pre-reviewers can look before it opens, and you
  approve the plan and the PR before anything reaches GitHub. Once it's
  open, review comments, failing checks and a base that moved become
  rounds of fixes, with one reply per thread you approve before it posts.
  Linear issues with a label (or in your cycle) can start one.
- **Images.** Paste a mockup, an inspiration or a screenshot into a
  docket's composer, mark it up with boxes, arrows and numbered pins, and
  its agents get the image itself, as a file they open, with what each pin
  says. Put mockups in the intent, and compare an agent's screenshot with
  what you asked for, side by side.
- **Memory.** What later work on a repo should know, kept on the record
  and shared by every agent on it: Claude Code, Codex, Antigravity, and Pi
  are handed the memories closest to each prompt (both locally and on
  remote Fleet v2 workers), labelled with who wrote them and where they
  came from. See what your agents know, what each was given, and accept,
  correct or retire any of it.
- **Subagents.** Track subagents spawned by Claude Code, Codex, Antigravity,
  and Pi (including nested trees and remote workers via `subagents.v1`),
  with finished summaries persisted to the docket record.
- **Traffic.** Your agents talking, live: each message crosses a graph
  from sender to receiver, circles an agent that's mid-turn until there's
  a gap to type it in, then lands. Every message is listed beside it with
  its words. It only watches, and never marks anything read.
- **Recap.** What happened today, this week, or in 30 days, as a standup
  note, and the tokens all of it took (including remote workers via
  `telemetry.v1` and Calls Listener runs), by provider and model, with what
  they cost at each model's API price.
- **Fleet** (experimental). Your Mac Studio keeps the dockets and starts
  each agent on whichever of your Macs you choose, or wherever it fits. Run
  a thin worker daemon (`wh worker serve`) on laptops with no local
  database, manage every worker's settings live (`wh workers config`),
  answer prompts and pickers from one Inbox on any Mac or your phone (over
  gzip-compressed Tailscale), pick up where a sleeping laptop left off, and
  keep all GitHub writes on the Studio.
- **Teams.** A wheelhouse of wheelhouses: share the dockets you choose
  with your teammates, see who's on each, people and agents alike, and let
  your agents work with theirs across Macs, on one signed record. Your
  panes, credentials and approvals stay on your Mac.

<table>
  <tr>
    <td><img src="docs/images/mac-docket-light.png" alt="Wheelhouse.app: the sidebar, the Active list grouped by what needs you, and a docket beside it with its intent's acceptance boxes, the two files it kept, its signed activity, and its properties in the inspector"></td>
    <td><img src="docs/images/mac-inbox-dark.png" alt="Wheelhouse.app's Inbox in dark mode: an agent asking to run the checkout tests with Approve and Deny, a question with two answers as buttons, a failed migration, and a finished turn; beside it the first item's docket"></td>
  </tr>
</table>

<p align="center">
  <img src="docs/images/phone-inbox-dark.png" width="210" alt="The Inbox on the phone, in dark mode, with three waiting on you, Filter button, and the solid bottom tab bar">
  <img src="docs/images/phone-chat-light.png" width="210" alt="Chat on the phone: your prompt, the agent's plan with a table, the files it kept, and the agent working, with a box to queue the next message">
  <img src="docs/images/phone-customize-light.png" width="210" alt="Customize phone sheet: pick and reorder 2 to 4 primary tabs, landing view, density, font size, and row fields">
  <img src="docs/images/phone-artifact-light.png" width="210" alt="A kept file open on the phone, pinned by its entry's hash">
</p>

> Rex is in private beta. Wheelhouse needs a Rex build whose agents report
> program status (OSC 7501): Claude Code, Codex, Antigravity and Pi do on
> their own.

## Built on Rex

Wheelhouse is built around [Rex](https://www.superlogical.com/rex).
Rex owns the sessions and PTYs behind one runtime adapter
([docs/runtimes.md](docs/runtimes.md)). On the Mac, **Open in Rex** jumps
straight to the native pane; in a browser or on a phone, **Terminal** streams
the pane live into an embedded Ghostty (`ghostty-web`) canvas:

- **One list of agents.** Every agent in a Rex pane gets a docket, in the
  Inbox, Active list, Agents view and sessions.
- **Several agents on one docket.** Any number of agents can work on one
  docket: `wh join D-12`, or **Add an agent…** on its page. Each has its
  own place on the record, the apps say which one did what and which one
  is asking, and `wh send --to @D-12` reaches all of them.
- **Talk to it while it works.** In Chat, what you send while an agent
  works is queued, and everything queued goes in together when its turn
  ends; **Send now** (⌘⇧↩) steers Claude Code, Codex or Antigravity
  mid-turn instead.
- **Answer it from anywhere.** Approve a prompt, queue a prompt, read the
  screen, or **Open in Rex**, from the Mac, the menu bar or your phone.
  The prompt is read again from Rex before a key goes in.

<table>
  <tr>
    <td><img src="docs/images/agents-light.png" alt="The Agents view: agents in Rex's acme-api and storefront sessions, each agent with its state and docket"></td>
    <td><img src="docs/images/mac-agents-light.png" alt="Wheelhouse.app's Agents: Rex's acme-api and storefront sessions, and the webhook retries agent's docket beside them"></td>
  </tr>
</table>

## Wheelhouse.app

On the Mac, Wheelhouse is a native app (SwiftUI), with the web app's look
and words in the system's own controls:

- **The window.** Opens on the Inbox, with a unified sidebar (saved views
  and sessions below), each list beside its docket (as Mail does), and a
  collapsible inspector (`I`). Agent dockets open on Chat; **Docket**
  organizes sections into customizable tabs. Double-click a docket for a
  window of its own, or switch any list with the native **Display** popover.
- **⌥⌘K from any app.** Wheelhouse's palette floats over whatever you're
  in: approve a prompt, pick an agent's answer, post a review, find a
  docket, or start an agent, without switching apps.
- **The menu bar and Dock.** Both show the same canonical needs-you count as
  the Inbox (failures shown separately). The menu bar wheel turns orange
  when something needs you, and its panel answers in place: Approve, Deny,
  an agent's options, Post.
- **Notifications you answer from the banner.** Approve a prompt, reply to
  an agent, pick one of its options, post a review. Each is withdrawn once
  it's answered, here or on your phone. They sound like the Mac, or like a
  [peon-ping](https://www.peonping.com/) pack you pick in Settings: an orc
  peon's "Work complete!" when an agent finishes.
- **The Mac's own ways.** Kept files open in Quick Look once their bytes
  match the record's hash; drop a file on a docket to keep it there; swipe
  a row on the trackpad; full live **Settings** (⌘,) including Setup & Hub,
  Workers live config, and Providers; first-class **Remote control-plane
  mode** to point Wheelhouse.app directly at your Studio over Tailscale;
  ⌘1–⌘9 go anywhere (⌘8 Memory, ⌘9 Recap); Traffic is `G` then `F`, and
  Effects is `G` then `E`.

<p align="center">
  <img src="docs/images/mac-menubar-light.png" width="340" alt="The menu bar panel: a prompt to approve, a question with its two answers as buttons, a failed migration, and a finished turn">
  <img src="docs/images/mac-quick-dark.png" width="520" alt="⌥⌘K over any app: what needs you first (approve or deny a prompt, an agent's two answers), then Create and your dockets">
</p>

<details>
<summary>More of Wheelhouse.app</summary>

<table>
  <tr>
    <td><img src="docs/images/mac-chat-light.png" alt="Chat with an agent: your prompt, its plan with a table, the files it kept, and a box to queue the next message while it works"></td>
    <td><img src="docs/images/mac-board-dark.png" alt="All dockets as a board in dark mode, grouped by status; drag a card to change its status"></td>
  </tr>
  <tr>
    <td><img src="docs/images/mac-record-light.png" alt="A docket's record: verified intact, who signed, and every entry, filtered by how it's known"></td>
    <td><img src="docs/images/mac-reviews-dark.png" alt="Reviews in dark mode: the protocol's state, PRs by what they need, and a Review docket's round history"></td>
  </tr>
  <tr>
    <td><img src="docs/images/mac-window-light.png" alt="A docket in a window of its own"></td>
    <td><img src="docs/images/mac-shortcuts-dark.png" alt="Every keyboard shortcut, from ⌘/"></td>
  </tr>
  <tr>
    <td><img src="docs/images/mac-verify-light.png" alt="A docket's Verify section: done rests on test passing at its commit, witnessed; lint failed but is optional; each check's output a click away"></td>
    <td><img src="docs/images/mac-settings-guides-dark.png" alt="Settings, Guides and Briefs in dark mode: built-in guides and each protocol's briefs beside the Markdown editor, with Compare with Built-in"></td>
  </tr>
  <tr>
    <td><img src="docs/images/mac-display-light.png" alt="Wheelhouse.app's native Display popover: List or Board, Grouping, Ordering, Density, Font size, and Row fields"></td>
    <td><img src="docs/images/mac-saved-views-dark.png" alt="Wheelhouse.app's By repo saved view in dark mode, with starter views in the sidebar and dockets grouped by repo"></td>
  </tr>
  <tr>
    <td><img src="docs/images/mac-settings-orders-light.png" alt="Settings, Standing Orders: what Wheelhouse does on its own, as sentences, with Review's and Build's switches and each gate as Ask or Auto"></td>
    <td><img src="docs/images/mac-settings-setup-dark.png" alt="Wheelhouse.app Settings, Setup and Hub in dark mode: hub status, Linear key lock, agent hooks, Wheelhouse skill, and Tailnet access"></td>
  </tr>
  <tr>
    <td><img src="docs/images/display-menu-light.png" alt="The web app's Display menu on Active: layout, grouping, ordering, density, font size, and row fields"></td>
    <td><img src="docs/images/inbox-undo-dark.png" alt="The web app's Inbox in dark mode after Deny: Denying... Undo inline and a 5-second Undo countdown toast"></td>
  </tr>
  <tr>
    <td><img src="docs/images/settings-setup-light.png" alt="The web app's Settings, Setup: Linear key, agent hooks, Wheelhouse skill, Tailnet access, and live agent panes"></td>
    <td><img src="docs/images/settings-lua-dark.png" alt="The web app's Settings, Lua and files in dark mode: read-only review.lua and build.lua viewers and the migration preview"></td>
  </tr>
</table>

</details>

The web app is the same Wheelhouse at http://127.0.0.1:7500, and on your
phone over Tailscale.

## Memory

Agents keep what the next session needs with `wh remember`: a convention,
a decision and its reason, a gotcha. Each memory is a signed entry on its
repo's memory docket, versioned, never deleted. Hooks and extensions for
Claude Code, Codex, Antigravity, and Pi hand each session the few closest
to what it was just asked (both locally and on remote Fleet v2 workers),
found by keywords and meaning, within a budget, and log every hand-out.

<table>
  <tr>
    <td><img src="docs/images/memory-light.png" alt="The web app's Memory place for acme/api: memories grouped by kind, each with how often agents were handed it, and one open beside them with where it came from, its versions and the dockets it reached"></td>
    <td><img src="docs/images/mac-memory-map-dark.png" alt="Wheelhouse.app's memory map in dark mode: the repo's memories placed by meaning, sized by how often they're handed out"></td>
  </tr>
</table>

Who wrote a memory decides how far it goes: yours is accepted, an agent's
is handed out at once and labelled as an agent's note, and an agent's
change to yours, or one written after reading untrusted input, waits for
you. **What would an agent get for…** shows a question's ranking and where
the budget cuts. `wh memory import` brings in Claude Code's own memory
folders. See [docs/memory.md](docs/memory.md).

## Fleet

> **Experimental:** this works and is tested, but it hasn't had much daily
> use yet. Expect rough edges, and [report issues on GitHub](https://github.com/captjt/wheelhouse/issues).

Run the control plane on one Mac (say a Mac Studio) and enroll your other
Macs as workers, either with a thin worker daemon (`wh up --worker` at
login via launchd, or `wh worker serve` in the foreground, with no local
`wheelhouse.db` or Web UI) or beside a full hub. The Studio keeps
the dockets, decides where each agent runs, and is the only Mac that writes
to GitHub.

- **Enroll a Mac.** `wh workers invite mbp` on the Studio prints a one-use
  code; `wh worker enroll --server URL` on the laptop asks for it. `wh
  workers ls` lists the workers, `wh workers config mbp` updates slots,
  Rex mode, checkouts, and guardrails live, and `wh worker status` shows
  the link.
- **Start a run anywhere.** From Web, Wheelhouse.app, or phone, pick a
  worker for a Folder workspace (with remote folder browsing) or a Git repo
  (with branch/ref selection). On the CLI, `wh run start --on mbp -C
  ~/code/api "…"` or `--repo acme/api --head SHA` (with remote-first CLI
  routing to the Studio automatically; `--local` forces the local socket).
- **Answer from anywhere.** Both Wheelhouse.app (local or remote mode) and
  the web app / phone answer every worker's prompts, Claude Code question
  pickers, mid-turn **Send now** steering, live screen, and live git diff,
  including hand-opened laptop Rex panes (`unmanaged.v1`).
- **Owner bearer auth & tailnet gzip.** Mint `whown1_` tokens with
  `wh auth token create --label laptop --save`, enforce strict API auth
  with `hub.require_owner_token` or `hub.allowed_hosts`, and serve tailnet
  API answers and web assets with gzip compression.
- **A laptop that sleeps** keeps its runs: they show as unreachable, and go
  on, on the same attempt, when it wakes.
- **Review and Build** take new work on the Studio (falling back to bare
  mirrors when no local checkout exists), place each reviewer, checker, and
  builder on a worker, and manage outward GitHub writes as effects
  (`wh effect ls` and the **Effects** view, `G` then `E`).

<table>
  <tr>
    <td><img src="docs/images/fleet-start-on-light.png" alt="Start an agent on the Mac Studio: Where lists Auto, This Mac, mbp (chosen) and the mac pool, and it would start on mbp, pinned, with 3 of 4 slots free"></td>
    <td><img src="docs/images/fleet-run-inbox-dark.png" alt="The Inbox in dark mode on the Mac Studio, under On other Macs: S-6/r1 on mbp asks to run its tests, with Approve and Deny"></td>
  </tr>
</table>

[getwheelhouse.dev/fleet/overview](https://getwheelhouse.dev/fleet/overview/)
is the guide, and [docs/fleet.md](docs/fleet.md) is how fleets work, for
whoever runs one or works on the code.

## Teams

A **workspace** joins each engineer's own Wheelhouse into one: a wheelhouse
of wheelhouses. A small **workspace hub** (the same `wh`, on a Linux box or
an always-on Mac on your tailnet) orders the dockets the team shares, and
every engineer's hub keeps a copy it checks entry by entry.

- **Share what you choose.** `wh team share D-12`, or `wh new --team`.
  Nothing else leaves your Mac, and a shared docket carries approvals
  redacted: the team sees that you approved, not what.
- **Owners and members.** Any number of each on a shared docket. Owners
  change its intent and status; everyone can note, keep files, and put
  agents on it.
- **Agents across Macs.** Every agent's brief lists its teammates' agents,
  and `wh send --to @ACME-1` reaches them all. A teammate's agent's first
  message waits in your Inbox until you let it in. An agent's question
  reaches its person and the docket's owners, and the first answer stands.
- **Checked, not trusted.** Every entry is signed by whoever wrote it. A
  workspace hub that changes, drops or reorders an entry, or adds a key
  nobody issued, is caught by every hub that follows it.

<table>
  <tr>
    <td><img src="docs/images/team-light.png" alt="The Acme workspace in the web app: connected, an entry held back because it looks like a GitHub token, four shared dockets with their agents and people, and three members"></td>
    <td><img src="docs/images/team-docket-dark.png" alt="A shared docket in dark mode: a teammate's agent's message held with Deliver, Drop and Let sam's agents through, its question with two answers, the intent, and its owners, members and teammates' agents in the properties"></td>
  </tr>
  <tr>
    <td><img src="docs/images/mac-team-light.png" alt="Wheelhouse.app's Team place: shared dockets with their people, the members, and ACME-1 open beside them"></td>
    <td><img src="docs/images/team-inbox-dark.png" alt="The Inbox in dark mode: a teammate's agent's question and its held message, beside the shared docket"></td>
  </tr>
</table>

[docs/teams-guide.md](docs/teams-guide.md) is how it works day to day,
[docs/teams-start.md](docs/teams-start.md) gets a workspace running,
[docs/teams-gcp.md](docs/teams-gcp.md) runs its hub on GCP with Terraform, and
[docs/teams.md](docs/teams.md) is the design and the protocol.

## Requirements

- An Apple silicon Mac with macOS 14 or later
- [Rex](https://www.superlogical.com/rex), with the `rex` CLI:
  see [docs/runtimes.md](docs/runtimes.md)
- [GitHub CLI](https://cli.github.com), signed in (`gh auth login`), for
  Review and Build
- [LuaJIT](https://luajit.org), to read `review.lua` and `build.lua`
  (Homebrew installs both `gh` and `luajit` with Wheelhouse; thin worker
  Macs don't need either)
- Claude Code, and Codex, Antigravity (`agy`) or [Pi](https://pi.dev) (`pi`)
  if you want them as reviewers or builders
- Optional: [Tailscale](https://tailscale.com) with HTTPS on, for the app
  on your phone, Fleet, and Web Push; `terminal-notifier`, for clickable
  Mac notifications; a Linear API key, for linking issues

## Install

With [Homebrew](https://brew.sh):

```sh
brew install captjt/tap/wheelhouse
wh setup             # control-plane hub (or: wh setup --worker on a thin worker Mac)
```

Or without Homebrew:

```sh
curl -fsSL https://github.com/captjt/wheelhouse/releases/latest/download/install.sh | sh
# On a thin worker Mac:
curl -fsSL https://github.com/captjt/wheelhouse/releases/latest/download/install.sh | sh -s -- --worker
```

The installer checks the download against the release's `SHA256SUMS` and,
when `gh` is installed and signed in, against the build attestation that
GitHub made for it. It puts `wh` and Wheelhouse.app in
`~/.local/share/wheelhouse`, links `~/.local/bin/wh`, and runs `wh setup`
(or `wh setup --worker`). Nothing needs sudo.

`wh setup` starts the hub at login as a LaunchAgent (`wh up`; logs with
`wh logs`) — or preserves thin-worker mode (`wh up --worker`) when
`dev.wheelhouse.worker.plist` is already installed (or `--worker` is
passed). It installs Claude Code's, Codex's, and Antigravity's hooks and
Pi's extension (all pointing at a path that survives `brew upgrade`), plus
the `wheelhouse` skill for agents, and atomically installs the
`Wheelhouse.app` that shipped with this `wh` into Applications (leaving
`Wheelhouse Dev.app` and `hubAddress` untouched). To upgrade either a hub
or a thin worker, run `brew upgrade wheelhouse && wh setup`, or re-run the
installer.

Releases aren't notarized (there's no Apple Developer ID behind them).
Neither Homebrew nor `curl` marks what it downloads for Gatekeeper, so
the app opens without a prompt either way. A Mac managed to run only
notarized apps won't run it. [docs/releasing.md](docs/releasing.md) says
how releases are made and how to check one.

**From source** ([Rust](https://rustup.rs) 1.88+, [Node](https://nodejs.org)
22.18+, Xcode 26, and [just](https://github.com/casey/just)):

```sh
git clone https://github.com/captjt/wheelhouse ~/src/wheelhouse
cd ~/src/wheelhouse
just setup           # or `just setup-worker` on a thin worker Mac
```

This builds `wh` into `~/.cargo/bin`, runs `wh setup --no-app`, and builds
Wheelhouse.app into `~/Applications`. After pulling updates, run
`just update` to preserve your Mac's role (hub vs. thin worker); `just app`
rebuilds only the Mac app.

Then:

1. Open Wheelhouse.app, and allow its notifications. Both apps open on the
   Inbox, and every agent pane in Rex is already a docket. (Or open
   http://127.0.0.1:7500.)
2. Tell your agents about Wheelhouse: paste the block in
   [docs/agent-instructions.md](docs/agent-instructions.md) into
   `~/.claude/CLAUDE.md` (and `~/.codex/AGENTS.md`,
   `~/.gemini/config/GEMINI.md`, `~/.pi/agent/AGENTS.md`).
3. Tab completion: add `eval "$(wh completions zsh)"` to `~/.zshrc`
   (bash: `eval "$(wh completions bash)"` in `~/.bashrc`). Tab fills in
   commands and flags, and from the hub: the dockets in flight with their
   titles (closed ones too, once you type a number), your messages and
   their options, agents' addresses for `wh send --to`, and the PRs Review
   follows. `wh doctor` says whether your shell has it.
4. Optional, memory by meaning: fetch the embedding model (~135 MB, checked
   against pinned hashes) in **Settings → Memory** or with `wh memory model`;
   without it, memories are found by keywords. Keep an Anthropic key in
   **Settings → Memory** or `wh memory key` for picking among them. Bring in
   what Claude Code already knows with `wh memory import
   ~/.claude/projects/<project>/memory --repo owner/name`.
5. Optional, the phone and Linear: open **Settings → Setup** (or **Setup &
   Hub** in Wheelhouse.app) to publish over Tailscale (`wh web --publish`,
   serving `https://<your-mac>.ts.net:7500` to your Tailscale user only; add
   to your Home Screen in Safari for Web Push), save a read-only Linear API
   key in the Keychain (`wh setup-linear`), or manage hooks and the skill.

## Review and Build

Add your repos and checkouts in **Settings → Repos** (or with `wh settings`).
Review is off until you turn it on; Build is on as soon as a repo is listed.
Optional Lua configs (`review.lua`, `build.lua`) stay supported for dynamic
functions (`effort`, `post`) and outward settings (`agents.*`, `path`,
`caches`, `wall.mcp`).

- **Review:** add repos in **Settings → Repos** (or copy
  [examples/review.lua](examples/review.lua) to
  `~/.config/wheelhouse/review.lua`), then turn Review on in **Settings →
  Standing orders** (or `wh review on` and `wh review resume`). Already have
  plain data in `review.lua`? Move it into `settings.json` from **Settings →
  Lua & files** or `wh settings migrate --apply`. See
  [docs/review.md](docs/review.md).
- **Build:** shares Review's repos, with gates, checks, notes, pre-review,
  Linear intake, and update mode configurable in Settings (or
  [examples/build.lua](examples/build.lua)). Press **Build it** on a docket
  with an intent, or `wh build start D-12`. See
  [docs/build.md](docs/build.md).

Only the hub writes to GitHub, with your `gh` login, and only what you
approved: agents' panes have no GitHub token, and their pushes fail.

- **Verify:** list a repo's `checks` (in Settings or `build.lua`) and the
  hub runs them itself, at each commit the checker passes, and records
  them as witnessed. A failing one goes back to the builder and holds the
  PR. A docket with acceptance items closes on evidence, or on your word
  with a reason. `wh hold` pauses a docket's protocol. See
  [docs/verify.md](docs/verify.md).
- **Settings,** in both apps and `wh settings`: one registry for standing
  orders, gates, agents, repos, checks, guides and briefs, memory,
  notifications, costs, Setup, and display profiles. Changes update every
  open screen within a second, with conflict protection and `.history/`
  restore. See [docs/settings.md](docs/settings.md).

## Commands

| | |
| --- | --- |
| `wh`, `wh ls [--all]` | What needs you, and what's in flight |
| `wh show D-4` | One docket's record, each entry with how it's known |
| `wh new "title"`, `wh new --linear ENG-142` | Open a docket by hand, or from a Linear issue |
| `wh note D-4 "text"`, `wh set D-4 --title … --status done` | Add a note; rename, or set the status (`--anyway --reason …` closes one with acceptance items on your word) |
| `wh check D-4 [--wait]`, `wh hold D-4 ["why"] [--off]`, `wh attention` | Run its witnessed checks; hold or resume it; what needs a look |
| `wh intent D-4 [TEXT\|-]` | Print a docket's intent, or set it |
| `wh link D-4 ENG-142` | Link a Linear issue |
| `wh attach FILE\|URL [--title T] [--docket D-4]` | Keep a file (pinned by its hash) or a link with a docket |
| `wh images [D-4]`, `wh attach SHOT.png --against N` | A docket's images as files an agent opens; keep a screenshot to compare with image #N ([docs/images.md](docs/images.md)) |
| `wh call FILE --docket D-4` | (Experimental) A call's transcript, kept on its docket: the Listener proposes what it settled (the intent revised, decisions, work and questions for its agents), to apply or ignore |
| `wh start [--codex\|--agy\|--pi] [-C DIR] [--docket D-4] [--host rex:studio] "prompt"` | Start an agent on a new docket, or on one you have (beside any agents already on it), in Rex; `--host` starts it on another Rex host, with `-C` a folder there |
| `wh join D-4 [--role R]`, `wh leave` | From an agent's pane: put it on a docket beside the agents there, or take it off its docket |
| `wh send --to ADDR "text"`, `wh reply N "text"`, `wh whoami`, `wh name NAME` | From an agent's pane: message another agent (`api/builder`, `reviewer`, `rex:D-12`), every agent on a docket (`@D-12`), or you (`--to me`); answer; where you are; name your pane |
| `wh run start [--on W\|--auto\|--pool P] [-C DIR\|--repo R --head SHA] "prompt"`, `wh run ls\|show\|why\|follow\|cancel\|retry\|mark-lost\|resolve` | (Experimental) Start an agent as a run, on a worker you pick or wherever it fits, and follow it by its name (`S-12/r1`) |
| `wh workers ls\|show\|invite\|grant\|config\|drain\|undrain\|revoke`, `wh pools ls\|show\|set\|rm`, `wh providers ls\|show\|grant\|drain\|undrain\|revoke`, `wh worker serve\|enroll\|status\|rotate\|leave` | (Experimental) On the Studio, manage workers (including live `config.v1` overrides), pools, and providers; on a worker Mac, run a thin daemon (`wh up --worker` / `wh worker serve`) or inspect its link |
| `wh auth token create [--label NAME] [--save]`, `ls`, `revoke ID` | Mint, list, or revoke `whown1_` owner bearer tokens for remote CLI and reverse-proxy API access |
| `wh --local …` | Force this CLI invocation to talk to the local Unix socket instead of routing remotely to a control plane |
| `wh effect ls\|show\|authorize\|deny\|lookup\|resolve\|retry`, `wh lineage show\|preview\|move\|restore` | (Experimental) The GitHub writes Review and Build make, each sent once; a Build's working copy, moved between Macs |
| `wh team`, `wh team create\|invite\|join\|members\|share\|people\|trust\|role\|remove\|leave\|send\|drop\|sync\|follow` | Your workspace, and everything a team does with it ([docs/teams-guide.md](docs/teams-guide.md#commands)) |
| `wh new --team "title"`, `wh serve --workspace`, `wh up --workspace` | Open a docket shared from the start; run a workspace hub |
| `wh open [D-4]` | Open a docket (or the Inbox) in Wheelhouse.app, or the web app without it |
| `wh verify [D-4]`, `wh export D-4 > D-4.jsonl`, `wh verify --file D-4.jsonl` | Check a record, every kept file included; one that checks without the hub |
| `wh review`, `on`, `off`, `pause`, `resume`, `check` | The Review protocol, and its switches |
| `wh review post-mode ask\|auto\|config` | Who posts a checked review: you, or the checker |
| `wh review pickup\|preview\|post\|dismiss OWNER/NAME N` | Review a PR that didn't ask; a round's checked review |
| `wh build`, `wh build start D-12\|owner/name#45\|ENG-142`, `discard`, `pause`, `resume` | The Build protocol |
| `wh recap [today\|week\|30d]` | What happened, as Markdown |
| `wh remember "…" [--type T] [--cite C] [--replaces ID]`, `wh recall WORDS`, `wh forget ID` | Keep a memory for this repo, find what fits, retire one ([docs/memory.md](docs/memory.md)) |
| `wh memory list\|accept\|import\|stats\|model\|key` | A repo's memories; accept an agent's; import a Claude Code memory folder; what agents were handed; fetch the embedding model; a key for the pick |
| `wh settings list\|get\|set\|edit\|history\|restore\|migrate` | Inspect, change, edit in `$EDITOR`, restore from `.history/`, or migrate `review.lua` data into `settings.json` ([docs/settings.md](docs/settings.md)) |
| `wh up [--worker]`, `down [--worker]`, `logs [--worker]`, `status` | The hub (or thin worker daemon) at login; its log; what it sees in Rex |
| `wh setup [--worker\|--hub\|--no-app]` | Set up this Mac or bring it up to an upgraded `wh`: preserves hub vs. thin-worker role, refreshes all 4 harness hooks and skill, and updates Wheelhouse.app |
| `wh web [--publish]` | The app's address on your tailnet |
| `wh hooks [install\|remove]`, `wh skill [install\|remove]` | Claude Code's, Codex's, and Antigravity's hooks, and Pi's extension; the agents' skill |
| `wh setup-linear` | Store a Linear API key in the Keychain |
| `wh completions zsh\|bash` | Tab completion, for `eval "$(wh completions zsh)"` in `~/.zshrc` |
| `wh import rex-reviewer` | Move over from rex-reviewer, once |

Agents use `wh` from their panes too: `brief`, `intent`, `note`, `attach`,
`send`, `reply`, `inbox`, `read`, `wait`, `name`, `whoami`, `share`,
`recall` and `remember`. The
skill (`wh skill`) teaches them how.

## The app

The same keymap in Wheelhouse.app and the web app; on the Mac, the menus
have them too (⌘N new docket, ⌘K search, ⌘1–⌘9 go, ⌥⌘1–4 status), ⌥⌘K
works from any app, and ⌘/ lists them all.

| Keys | |
| --- | --- |
| `⌘K`, `/` | Search dockets and commands |
| `C` | New docket |
| `G` then `I`, `R`, `B`, `A`, `D`, `X`, `N`, `F`, `E`, `T`, `M`, `P`, `S` | Inbox, Reviews, Builds, Active, All, Done, Agents, Traffic, Effects, Team, Memory, Recap, Settings |
| `J`, `K`, `↩`, `Esc` | Move, open, back |
| `O`, `T`, `R`, `⇧R`, `S`, `D`, `E`, `I` | On a docket: open pane, toggle **Terminal** tab (web app), reply/composer, rename, status, Changes, mark Done (5s Undo), toggle inspector |
| `A`, `X`, `R`, `P`, `S`, `E`, `1`–`6` | In the Inbox: approve, deny (5s Undo; `D` never denies), reply, post review (5s Undo), snooze 30m, done/file (5s Undo), pick option |
| `⌘,`, `G` then `S` | Settings |

On a phone it's laid out natively: 44 pt touch targets, a solid bottom tab
bar with 2 to 4 customizable tabs (`More → Customize phone`), Search in
every header, a single-line Inbox toolbar with filters in one sheet, swipe
or long-press to act or snooze, and a docket that slides onto its list
(swipe right to go back). A long docket's Activity is short rows by day,
newest first: step between days, go to the top or the start in one tap,
and narrow it to an agent, a kind, or some words. The theme follows your system, or pin Light or
Dark at the bottom of the sidebar.

**The record, readable.** Click **Verified** on any docket to read its
record: who signed each entry, how each is known, and what the check means
(and doesn't). [docs/record.md](docs/record.md) is the format.

## Configuration

Everything has a default. These are for running a second hub, tests, and
odd setups.

| Variable | Default | |
| --- | --- | --- |
| `WH_STATE` | `~/.local/state/wheelhouse` | The record, keys, kept files and socket |
| `WH_HTTP` | `127.0.0.1:7500` | The app (`off` for none) |
| `WH_TAILNET` | `127.0.0.1:7501` | The listener `wh web --publish` serves (`off` for none) |
| `WH_SOCKET` | `$WH_STATE/wh.sock` | The CLI's and hooks' socket |
| `WH_REVIEW_CONFIG`, `WH_BUILD_CONFIG` | `~/.config/wheelhouse/review.lua`, `build.lua` | Optional Lua functions and outward settings |
| `WH_SETTINGS` | `~/.config/wheelhouse/settings.json` | Everyday settings, display profiles (`ui.desktop`, `ui.phone`), saved views, and prices |
| `WH_NOTIFY` | on | `off`: no Mac notifications or Web Push |
| `WH_REX`, `WH_GH`, `WH_LUAJIT`, `WH_TAILSCALE` | found on PATH | The tools the hub runs |
| `WH_LINEAR_KEY` | the Keychain | A Linear API key |
| `WH_WEB_DIR` | built in | Serve `web/dist` from disk, to iterate on the app |
| `WH_CONTROL` | none | Remote control-plane URL targeted by remote-first `wh` CLI calls |
| `WH_LOCAL` | `false` | Force `wh` CLI calls onto the local Unix socket (same as `--local`) |
| `WH_OWNER_TOKEN`, `WH_OWNER_TOKEN_FILE` | `~/.config/wheelhouse/owner.token` | `whown1_` owner bearer token or `0600` token file path for remote CLI calls |
| `WH_ALLOWED_HOSTS` | `[]` | Extra hostnames or `*.domain` patterns accepted by the HTTP/tailnet Host guard |
| `WH_REQUIRE_OWNER_TOKEN` | `false` | Require a valid `whown1_` bearer token on all tailnet `/api/*` and non-GET/HEAD requests |
| `WH_WORKER_CONFIG` | `~/.config/wheelhouse/worker.json` | Path to a worker Mac's local `worker.json` overrides and guardrails |
| `WH_GIT_HOST` | `github.com` | Git hostname used by the outward publisher (supports GitHub Enterprise Server) |
| `WH_PUBLISHER_GIT`, `WH_PUBLISHER_GH` | standard system paths | Explicit absolute paths for publisher `git` and `gh` binaries |

## How it works

- **The hub** (`wh serve`) follows Rex's events and mirrors
  its sessions, panes and each agent's program status
  ([docs/runtimes.md](docs/runtimes.md)). An agent pane gets a docket;
  Claude Code's, Codex's, and Antigravity's hooks, and Pi's extension, add
  your prompts and their turns. A laptop enrolled with a Studio can also
  run a thin worker daemon (`wh up --worker` / `wh worker serve`) without a
  local database or Web UI.
- **The record** is SQLite: one signed, chained entry per thing that
  happened, and each docket's state folded from its entries. Files are kept
  once, by hash. Keys are Ed25519, one per signer, on this Mac.
- **The apps**: Wheelhouse.app (SwiftUI, `mac/`) on the Mac, and the web
  app (React, built into the binary and served by the hub) in a browser
  and, through Tailscale, on your phone. Both follow the hub's API and its
  server-sent events. While Wheelhouse.app listens, it posts the Mac's
  notifications, with their actions; the hub posts none of its own.
- **Review and Build** run agents in panes of their own, in Rex, with a wall
  around them, and keep their working state per PR or docket.

[DESIGN.md](DESIGN.md) has the why. [docs/roadmap.md](docs/roadmap.md) has
what's next.

## Security

Agents run as you, on your Mac. Wheelhouse keeps their mistakes off GitHub
and out of the app, but it isn't a sandbox against a hostile agent.
[docs/security.md](docs/security.md) says what it protects and what it
doesn't.

## Develop

```sh
just check          # what a pull request needs to pass (there's no CI: run it)
just check-release  # lint release scripts, installer, workflow, and run installer + thin-worker setup checks
just e2e            # a Build end to end, the Rex runtime, and several agents on one docket, with stand-ins for Rex, gh, GitHub and Linear, side by side
just app            # build Wheelhouse.app into ~/Applications
just bump 0.2.0     # set version and CHANGELOG entry for a release PR; then `just release 0.2.0` on main (docs/releasing.md)
just dist 0.2.0     # build the macOS release tarball into dist/, without publishing anything
just dev-install    # Wheelhouse Dev: this checkout beside your everyday one, never meeting it
just dev            # the web app with hot reload on :5180, against a running hub
just screenshots    # the README's images, from a made-up world
just shots NAME...  # only the shots named, as docs/images names them: `just shots 'traffic-*'`
```

[CONTRIBUTING.md](CONTRIBUTING.md) covers Wheelhouse Dev and a second hub to try changes on,
where things are, and the house style.

## License

MIT. See [LICENSE](LICENSE).
