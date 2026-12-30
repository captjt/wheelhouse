# Roadmap

Wheelhouse is one hub and one app for agent work in Rex: every agent on a
docket, a signed record of what happened, and two protocols, Review and
Build. It replaces three earlier tools on Rex by the same author:
rex-inbox (follow agents and answer them), rex-reviewer (multi-agent PR
review) and rex-develop (an issue to a PR). A new user doesn't need any of
them. [DESIGN.md](../DESIGN.md) has the full design and its milestones.

`[x]` is built and tested. `[ ]` is planned.

## Built

### The hub and the record

- [x] Every Claude Code, Codex, Antigravity or Pi agent in a Rex pane
      gets a docket. Claude Code's and Antigravity's hooks,
      and Pi's extension (`wh hooks install`), add names from your prompts,
      each turn's summary, and a new docket on `/clear` (Pi's `/new`).
- [x] A signed, hash-chained record per docket: `wh verify`, `wh export`,
      and `wh verify --file` for an export ([record.md](record.md))
- [x] Rex behind one runtime interface: agents message, answer and start
      each other ([runtimes.md](runtimes.md))
- [x] Several agents on one docket: `wh join`,
      `wh leave`, `wh start --docket` beside the others, `wh send --to
      @D-12`; each agent on the record by its pane, and the docket released
      when the last one leaves ([record.md](record.md))
- [x] The hub at login, as a LaunchAgent: `wh up`, `down`, `logs`, `status`
- [x] The app on your tailnet, answering only you (`wh web --publish`)

### Inbox, messages, previews and push

- [x] The app: Inbox, Active, All, Done, Agents, a view per Rex session,
      lists and a board, docket pages, ⌘K, and light and dark themes
- [x] Guarded approve and deny for Claude Code's and Antigravity's
      permission prompts: a key goes in only if the prompt is still the one
      you saw
- [x] Claude Code's and Antigravity's question pickers answered from the
      app, and steering either (or Codex) mid-turn with Send now
- [x] The pane from any device, and messages to an agent between turns
- [x] Messages: `wh send --to me|PANE`, `reply`, `inbox`, `read`, `wait`,
      `name`, `whoami`; options as buttons; each one on the record
- [x] Start an agent on a new docket, from the app or with `wh start`
- [x] Previews: `wh share PORT` puts an app an agent serves on your
      tailnet, answering only you, with a question and buttons
- [x] Notifications on the Mac, and Web Push on the phone
- [x] The agents' skill (`wh skill install`) and the lines for your global
      agent instructions ([agent-instructions.md](agent-instructions.md))

### Dockets as the source of truth

- [x] An intent on every docket: a versioned Markdown spec at the top of
      the page, edited in place. Agents read it with `wh brief` and update
      it with `wh intent`.
- [x] Linear: `wh setup-linear` stores a read-only key. `wh new --linear
      ENG-142` or `wh link D-12 ENG-142` ties an issue to a docket. The
      issue seeds the intent, and its changes and comments come in as
      entries.
- [x] Artifacts: the hub keeps what the work made (each review round's
      reports, checked review and merge risk; each Build's plan and
      checks). Agents keep anything else with `wh attach FILE|URL`. The
      record pins each file by its hash.
- [x] Images for agents ([images.md](images.md)): paste, drop or pick
      images in the composer, caption them, and mark them up (box, arrow,
      pen, text, numbered pins). They go to agents as files they open, with
      `@agent`, `/ask`, `/decide` and `/task`; in the intent as mockups; in
      `wh brief` and `wh images`. `wh attach shot.png --against N` and a
      compare view (side by side, swipe, onion skin). From the phone's share
      sheet (Android, and an iOS Shortcut).
- [x] Decisions in force under the intent, and in `wh brief`: what each
      agent asked, the answer that stands, and who gave it
- [x] The readable record: open it in the app, see who signed each entry,
      and check every kept file against its hash
- [x] The composer on a docket's Activity: a note, `@builder` (or `@all`)
      to instruct the agents on it, queued while they work; `/ask` to ask
      them, with options after `|`; `/decide Subject: answer` for a
      decision of yours, which stands under Decisions and is told to the
      agents, or `/decide #12 …` to answer a question; and `/task` to add
      an agent with that prompt (`POST /api/dockets/{id}/compose`,
      `src/compose.rs`). `/` and `@` complete as you type, in both apps.
- [x] Changes: every docket with code shows what it changed, `+N −M` on
      its page and in full on its Changes view (`D`), drawn with Pierre's
      diffs (highlighted, split or unified, a file list, folded context).
      Compare from the base, or any point on the record (a round's head, a
      checked commit), to HEAD, a later point, or what isn't committed. It
      reads a Build's or Review's worktree, or the agent's folder; once the
      worktree goes, the repo's checkout, then the patches kept with checks
      (`GET /api/dockets/{id}/diff`, `src/diffs.rs`)

### Review ([review.md](review.md))

- [x] PRs that request you, in the repos `review.lua` lists, become Review
      dockets, one per PR for its whole life
- [x] Rounds: one to four blind reviewers, a checker that merges and
      checks their findings and rates the merge risk, and later rounds on
      what changed
- [x] Posting from your account, behind the post's refusals, in `ask` or
      `auto` mode
- [x] Effort and guides as Lua policies; the Reviews view and a review
      panel on each Review docket
- [x] Each review links the Linear issues its PR addresses, and writes the
      docket's intent from them
- [x] `wh import rex-reviewer` moves an existing rex-reviewer setup over,
      once

### Build ([build.md](build.md))

- [x] A docket's intent is the spec. Start with `wh build start D-12`, a
      GitHub issue (`acme/api#45`), a Linear issue (`ENG-142`), or Build it
      in the app.
- [x] Readiness, a plan, decisions as messages with buttons, the plan
      gate, build, check with fix rounds, preview, the open gate, and a
      draft PR with the plan block
- [x] The wall: builders and checkers can't push, post, or reach a tracker
- [x] GitHub issues assigned to you with a label start on their own
      (`sources.github.label`)
- [x] The Builds view and a Build panel on each docket
- [x] After the PR opens, address rounds: review threads, review bodies and
      comments that need an answer, failing checks (with the failing part
      of their logs), and a base that moved become a round of fixes, with
      one reply per thread as the `pr-reply` contract writes them, behind a
      **Push and reply** gate. The base merges in (no force-push), or with
      `update = "rebase"` is rebased and pushed with a lease.
- [x] Linear intake (`sources.linear`): an issue assigned to you with the
      label starts a Build on Linear's branch; one in your active cycle is
      offered (**Build it / Not this one**); a skip label leaves it alone
- [x] Pre-review (`prereview`): reviewers review the branch blind before
      the PR opens, posting nothing; blocking findings go back to the
      builder, and what's left is at the open gate
- [x] `scripts/build-e2e.sh`: a Build end to end on a scratch hub, with
      stand-in agents, gh, origin and Linear; `scripts/runtimes-e2e.sh`
      and `scripts/shared-e2e.sh` for the Rex runtime and several
      agents on one docket

### Verify ([verify.md](verify.md))

- [x] Witnessed checks: each repo's `checks`, run by the hub in the
      worktree behind the wall, recorded with the commit, the patch they
      cover and their output; `wh check D-12`
- [x] Checks with teeth: a failing required check goes back to the
      builder, and the PR doesn't open, nor a round push, over one unless
      you approve it (the approval records what failed)
- [x] The checker's verdict as its own entry, marked independent when its
      session and pane aren't the builder's
- [x] The rule for done: acceptance items need evidence (a passing check,
      a merged PR, a completed issue, a posted review), or your word with a
      reason
- [x] Hold (`wh hold`), and the Attention list (`wh attention`, the Inbox)
- [x] A Verify section on each docket, in both apps

### Settings ([settings.md](settings.md))

- [x] Standing orders as sentences, in both apps
- [x] Gates, agents, each repo's notes, checks, plan and review guide,
      changed in the apps and kept in `settings.json` over the Lua,
      checked before they're written
- [x] Guides and briefs: edit, compare with the built-in, reset, and
      write your own; every replaced version kept
- [x] Standing decisions: a decision made standing joins its repo's notes,
      so every later brief there, reviewers' too, carries it
- [x] Reviews come home: each person's review and comment on a Build's PR
      lands on its docket as a checkable entry
- [x] `wh doctor`: what's set up, what isn't, and the fix for each

### Recap and the phone

- [x] Recap: today, this week or 30 days. Reviews and their verdicts, PRs
      merged, waiting or closed, the agents' work, and your decisions; Copy
      as Markdown, and `wh recap`.
- [x] Recap's tokens: across all the work (agents, Builds, reviews), by
      provider and model, per day, and the dockets that took the most, from
      the agents' own Claude Code, Codex, Antigravity and Pi transcripts
- [x] Tokens kept after the tools prune their transcripts (Claude Code's
      go after 30 days): a snapshot keeps each transcript's calls, a
      minute and a model at a time, in the hub's store (everything on disk
      the first time, then about daily, by each transcript's own id so a
      moved one counts once), and Recap counts from what it keeps with
      what was written since read over it
- [x] Cost: tokens at each model's price. Recap and `wh recap` show what
      the tokens cost at API prices, beside them: in all, by provider,
      model, kind of work, day and docket, and against the period before.
      Prices are built in from Anthropic's, OpenAI's and Google's lists
      (Claude Code's writes to the 5-minute and 1-hour caches each at
      their own price, other tools' at their default) and can be set or
      changed in settings.json (`prices`); a model with no price is listed
      with its tokens as unpriced, never costed at nothing
- [x] The phone app, from the Home Screen: a tab bar, swipe back, rows that
      swipe, sheets, and pull to refresh
- [x] Chat: an agent's docket as a conversation, with a box to send the
      next thing (queued while it works) and its reply pushed to the phone

### Wheelhouse.app

- [x] A native Mac app (SwiftUI, `mac/`): the sidebar, lists beside their
      dockets, the inspector, Chat, the record, Reviews, Builds, Recap and
      ⌘K, in the web app's look and words
- [x] Dockets in windows of their own; kept files in Quick Look, checked
      against their hash first; a file dropped on a docket is kept with it
- [x] A docket's Changes in a window of its own (⇧⌘D, or its `+N −M`
      chip): the hub's own diff page in a web view, the app's only one
- [x] The menu bar: the wheel, orange with a count, and a panel to answer
      what needs you in place
- [x] Notifications with their answers on the banner: Approve and Deny, a
      reply to an agent, an agent's options, Post; withdrawn once answered
      anywhere. The hub posts none while the app does.
- [x] Notification sounds from peon-ping's packs, picked, heard and
      installed in Settings › Notifications, each file checked against the
      hash the registry pins
- [x] Releases a teammate can install without building them: a tag
      builds and publishes them (`just release`), through a Homebrew
      formula or the `curl` installer, then `wh setup` (or
      `wh setup --worker` on a thin worker); attested, not notarized
      ([releasing.md](releasing.md))
- [ ] Notarized builds (an Apple Developer ID), for Macs that run only
      notarized apps

### Teams ([teams.md](teams.md))

- [x] A workspace hub (`wh serve --workspace`): no runtime, Keychain or
      launchctl, so it runs on Linux too; it orders the member log and
      shared dockets and checks every entry before it does
- [x] The member log: a workspace made with a setup code, invites bound
      to the joiner's key by the invite's secret, keys members issue,
      roles, removals, and always an admin (`wh team create`, `invite`,
      `join`, `members`, `role`, `remove`, `leave`)
- [x] Shared dockets: `wh team share D-12` (its history goes with it) and
      `wh new --team`, numbered `ACME-n`; owners and members, any number
      of each; owners change the intent and status
- [x] Each member's hub follows the workspace, writes through an outbox
      (offline too), redacts approvals and blocked prompts at writing,
      and holds an entry that looks like a secret
- [x] Checked on every hub: a changed entry, a fork, or a key no member
      issued stops it following, says so in Attention and `wh verify`
- [x] Agents across Macs: teammates' agents in `wh brief`, `wh send --to
      @ACME-n` reaching them, held for their person until let in (or
      trusted), and marked a peer's in the pane; an agent's question to
      its own person and the owners, the first answer standing
- [x] `scripts/team-e2e.sh`: a workspace hub and two members' hubs
      through all of it
- [ ] The Team view in both apps, and the docket page's people
- [ ] The workspace hub packaged for Linux (systemd, a container) and
      `wh up --workspace` on a Mac
- [ ] A live test with other engineers on a real repo

### Memory ([memory.md](memory.md))

- [x] Signed `memory` entries per repo, versioned and forgotten on the
      record, with a projection rebuilt from it: `wh remember`, `recall`,
      `forget`, `memory list`, `accept`, `stats`
- [x] Trust by who wrote it: a person's accepted, an agent's handed out at
      once and labelled, an agent's change to a person's or a tainted one
      held for a person; secrets refused
- [x] Found in two steps: keywords and meaning (bge-small, in the hub,
      fetched by `wh memory model`) fused, then a small model's pick or the
      closest above a floor
- [x] Handed to Claude Code by its hooks: a pointer at session start, the
      closest to each prompt within a budget, every hand-out logged
- [x] `wh memory import` for Claude Code memory folders, again later for
      what changed
- [x] Memory in both apps: the list, a memory's page, the map by meaning,
      what an agent would get for a question, and each docket's
- [ ] Memory shared with a team's workspace
- [x] Hand-outs for Codex, Antigravity and Pi

## Next

### Build after the PR opens

- [ ] Build run live on more real repos

### Review

- [ ] Codex, Antigravity and Pi reviewers and checkers tested in live rounds.
      The config supports them, but they haven't run a live Wheelhouse
      round yet.
- [ ] Drafts and round status on the docket's record, rather than in the
      worktree's `.tmp/`

### Isolation

- [ ] Agents isolated from the hub and your credentials: Review's and
      Build's agents in Claude Code's sandbox (or a separate macOS user),
      and owner-only API calls that need a secret agents can't read. Today
      the wall stops mistakes, not a hostile agent (docs/security.md).

### Calls

- [x] Phase 1: a call's transcript in, proposals out. Calls happen in a
      docket's life: `wh call FILE --docket D-4` or Add a call keeps the
      transcript on that docket (or a docket of its own, for a call about
      none); the Listener (Claude Code headless, with no tools, MCP servers,
      settings or hooks) reads it against the docket in full and the other
      open dockets, and proposes the intent revised (applied as a new
      version, refused if the intent moved since), decisions, instructions
      and questions for its agents, and separate tasks, each quoting the
      call (checked against the transcript); Apply, Edit or Ignore each,
      through the composer's own paths (`src/calls.rs`)
- [ ] Phase 2: the call's audio captured on the Mac, and transcribed there
- [ ] Phase 3: listening live, steering agents while the call goes on

### Changes

- [x] Comments on a diff's lines: the `+` in the gutter of a docket's
      Changes (or a dragged range) opens a box under the line; the comment
      is a note on the record with the file, side, lines, commits and the
      code it's on, shown under its lines on that version and listed apart
      on others, and the agents on the docket are told
      (`POST /api/dockets/{id}/comments`, `src/comments.rs`)
- [ ] Unchanged context expanded in place, from the file at each side
- [ ] Comparing two dockets' work: two agents who tried the same issue

### Elsewhere

- [x] Codex's permission prompts and directory trust dialogs answered from
      the app (local and remote Fleet v2 workers), as Claude Code's and
      Antigravity's are
- [ ] Remote Rex hosts (`rex -S`)
- [ ] More runtimes behind the same interface (tmux, Zellij)
- [ ] Whether every agent session needs a docket: a one-off question
      could join a shared docket, or stay unfiled in the Agents view

## Later

- **Verify, further:** per-session signing keys, so a verdict's
  independence rests on its key
- **Your own protocols:** standing orders and protocols you write
  (milestone 5)
- **Teams, further:** handoff, shared standing decisions, Build and
  Review across the team, a team Recap, and cosigned checkpoints
  ([teams.md](teams.md); D-187's phases 2 and 3).
