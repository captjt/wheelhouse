# Settings

Settings, in the web app and in Wheelhouse.app, shows what Wheelhouse does
on its own, as sentences, and lets you change it: gates, agents, each
repo's notes and checks, and the guides and briefs agents are given.

## Standing orders

The first thing Settings shows: each rule that starts work without you,
and how that work runs.

- *When a PR in acme/api requests you, Review it with Claude Code and
  Codex, check with Claude Code, and post it if it approves and its merge
  risk is low, or else ask you.*
- *In acme/docs, a checked review posts itself.*
- *When an ENG issue assigned to you is labeled `agent`, build it with
  Claude Code, check with Codex, and ask you at plan and open.*
- *Before a PR in acme/api opens or a round pushes, run `test` and `lint`
  at that commit myself, and hold it until `test` passes.*

They're worked out from the config, so they always say what will happen.

## What you can change

| Where | What |
| --- | --- |
| Runtimes | Whether Rex is installed and followed ([runtimes.md](runtimes.md)) |
| Gates | Each of Build's gates: ask, or go ahead (`start`, `start_cycle`, `plan`, `preview`, `open`, `address`, `push`) |
| Agents | Build's builder, checker and pre-reviewers; fix rounds; Review's reviewers and checker |
| Repos | Notes for agents (the repo's rules), the base branch, how much of the plan goes on the PR, witnessed checks ([verify.md](verify.md)), and the repo's review guide |
| Guides & briefs | The Markdown each agent is given: edit, compare with the built-in, reset, or write a guide of your own |
| Review | Who posts a checked review: Ask, Auto, or Auto when… (a rule, [review.md](review.md#who-posts)), for every repo and for each one; and pausing |
| Prices | What a model's tokens cost in Recap (`"prices"` in settings.json, below) |

## Standing decisions

A decision you answered on one docket can stand for its repo: **Make
standing** on the decision (or `POST /api/dockets/D-6/standing {key}`)
adds it to the repo's notes, under "Standing decisions", with where it was
decided:

```
- How many retries? 3: To match the API docs. (Decided on D-6, November 18.)
```

The notes go into every later brief in that repo, the builder's,
checker's and reviewers' alike, and Settings → Repos shows and edits them.
The docket keeps a `standing` entry saying you made it so.

## Where it's kept

Values go in `~/.config/wheelhouse/settings.json` (`$WH_SETTINGS`),
shaped like the Lua configs and laid over them as they're read:

```json
{
  "build": {
    "gates": { "open": "auto" },
    "repos": { "acme/api": { "notes": "Run just check before you commit.", "checks": { "test": "cargo test" } } }
  },
  "review": {
    "repos": { "acme/api": { "guides": { "review": "~/.config/wheelhouse/guides/api-review.md" } } }
  }
}
```

A value here wins over `build.lua` or `review.lua`; removing it (Settings'
**Use build.lua's**, or `null` through the API) brings back the file's.
Review's posting rule (`post`, and each repo's) is replaced whole, not key
by key, and setting it ends a `wh review post-mode` override. A function
in `review.lua` stays a function until you set something here.
A check `build.lua` lists can be turned off here too: Settings writes it
as `false`.
Every change is checked by the same code that reads the Lua, so one that
wouldn't load is refused with the reason, and nothing is written.

Lua keeps what's code or reaches outside: effort functions, agents'
programs and arguments, PATH, caches and the wall. Settings won't change
those; edit the Lua.

Guides and briefs are files: a built-in one is replaced by a file of the
same name under `~/.config/wheelhouse/` (`guides/`, `briefs/build/`,
`briefs/review/`). Reset sets yours aside. A guide of your own can't be
removed while a config still names it. Briefs use `{{VARIABLES}}` the hub
fills in; a broken one changes what every agent is told, so compare
before you save.

Whatever a save replaces, settings.json or a guide or brief, is kept in
`~/.config/wheelhouse/.history/`, stamped with the time.

## Changed anywhere, shown everywhere

Settings is live. Change something in the web app, in Wheelhouse.app, with
`wh settings`, or by editing settings.json, review.lua, build.lua or a guide
by hand, and every open Settings page shows it within a second. The hub
watches `~/.config/wheelhouse/` and sends a `settings` event when a file
there changes.

Two edits can't silently overwrite each other:

- Each change says what it expected each setting to be. If it changed
  meanwhile, nothing is saved, and Settings says *Changed elsewhere to X*,
  with **Keep mine** and **Use theirs**.
- A guide, a brief or a whole file is saved against the version you opened.
  If the file changed on disk since, Settings says *This file changed on
  disk.* and saves nothing until you choose.
- A file edited by hand that doesn't parse is never overwritten. Settings
  shows what's wrong, with its line and column, and the controls that would
  write to that file stay off until it's fixed.

### From the terminal

```sh
wh settings list [--section Review]     # each setting, its value, and where it comes from
wh settings get review.max_rounds
wh settings set review.max_rounds 4     # refused if it changed since it was read
wh settings edit                        # settings.json in $EDITOR, saved through the same checks
wh settings edit guide/pr-style.md
wh settings history [settings.json]     # backups in .history/, each with its base=HASH
wh settings restore ID --base HASH
wh settings migrate [--apply]           # preview or apply the one-time review.lua move
```

`set`, `edit`, and `restore` exit 1 when a setting or file changed meanwhile,
and 2 when the value is refused or the file doesn't parse. A refused `edit`
keeps your edits in a file and says where.

## Prices

Recap costs each model's tokens at its API price, per million tokens:
`input`, `cache_read` (input read from the cache), `cache_write` (input
written to it), `cache_write_1h` (input written to Anthropic's 1-hour
cache) and `output`, in US dollars. Prices for Anthropic's,
OpenAI's and Google's models are built in (`src/pricing.rs` says where
each comes from). `prices` in settings.json sets one the hub doesn't
have, or changes one it does, keyed by the provider as the usage names
it (`anthropic`, `openai`, `google`, `openrouter`, `ollama`…, in any
case) and the model's name as Recap shows it:

```json
{
  "prices": {
    "anthropic": { "Opus 5.5": { "cache_write_1h": 8 } },
    "ollama": { "Llama 4": { "input": 0, "cache_read": 0, "cache_write": 0, "output": 0 } }
  }
}
```

A field set over a built-in price changes only that field; a model with
no built-in price needs `input`, `cache_read`, `cache_write` and
`output`, and its `cache_write_1h` is its `cache_write` unless set. Each
is a number from 0 to 10,000; a change to `prices` that isn't is refused
with the reason. A settings.json edited by hand with a bad price never
stops Recap, or a change to anything else in Settings: that price isn't
used, and Recap says why (the first 20 reasons), while the rest still
count.

Claude Code's transcripts say how many of a call's cache writes went to
Anthropic's 5-minute cache (1.25× input) and how many to its 1-hour
cache (2× input), and each is costed at its own price. The other tools'
writes are at their provider's default: OpenAI's 30-minute cache, and
Google's, which charges a write as input. Minutes the hub kept before it
knew the split are read again from the transcripts once, after an
update; those whose transcripts are already gone count as 5-minute
writes.

A model with no price is never costed at nothing: Recap lists it as
unpriced, with its tokens, beside the cost. The cost is what the tokens
would cost through each provider's API; on a subscription it isn't your
bill. It doesn't count fast mode, US-only inference, the dearer prices
for long prompts (Haiku 5.5's over 100K tokens, OpenAI's over 272K), or
Gemini's cache storage.

## In the API

- `GET /api/settings`: the standing orders, the config in force, what's
  set here (`set`), errors, and every guide and brief.
- `POST /api/settings` with a patch: `{"build": {"gates": {"open":
  "auto"}}}`, or `{"prices": {"anthropic": {"Opus 5.5": {"cache_write_1h":
  8}}}}`.
- `expect` in the same patch, `{"expect": {"review.max_rounds": 3}}`,
  saves only if each named setting still has that value; otherwise it's a
  409 with what each is now. `GET /api/settings/schema` lists every
  setting with its value, where it comes from, and the `version`, plus
  `broken`, the files that don't parse.
- `GET /api/settings/doc?id=guide/pr-style.md`, `POST /api/settings/doc
  {id, text, base}`, `POST /api/settings/doc/reset {id, base}`. `base` is
  the SHA-256 of the text you opened (empty when there was none); a file
  that changed since is a 409. Reset requires it.
- `GET /api/settings/history`, and `POST /api/settings/history/restore
  {id, base}`, with the `target_hash` the listing gave.

Settings changes go through the same API as everything else, so they share
its trust boundary (docs/security.md).

## Every setting

<!-- BEGIN GENERATED REGISTRY -->
<!-- Generated from src/settings/registry.rs by `wh settings doc --write`. Do not edit between markers. -->

### Agents

| Key | Type | Default | Env | Notes |
| --- | --- | --- | --- | --- |
| `execution.register_deadline` | seconds (10..600) | `60` | none | How long a run's new pane has for its wrapper to start and register with this Mac's worker, in seconds. Past it, the worker closes the pane and that try of the run ends not started. |
| `execution.starting_stall` | seconds (60..3600) | `600` | none | How long a run's try may stay starting with no progress, in seconds. Past it, Wheelhouse checks it once more, and if that can't settle it, quarantines it for you to retry, resolve or mark lost. It's read as at least the wrapper register deadline plus 60 s, so a wrapper still inside its deadline is never quarantined. (restart required) |
| `execution.unknown_stall` | seconds (60..86400) | `1800` | none | How long a run's try may stay uncertain (it may be running, and nothing says so), in seconds. Past it, Wheelhouse checks it once more, and if that can't settle it, quarantines it for you to retry, resolve or mark lost. (restart required) |
| `execution.rex` | `cli` \| `auto` \| `api` | `"auto"` | none | How this Mac drives its own Rex: the worker's creates and reads, and the hub's follower of the local Rex. auto (the default) uses Rex's own API when Rex answers on it, and the rex command otherwise or when WH_REX is set. api uses the API, with no fallback. cli runs the rex command for each. |
| `execution.slots` | integer (0..10000) | `0` | none | How many runs this Mac's worker takes at once. 0, the default, is no limit. Set it to have Wheelhouse queue work fairly across projects. |
| `execution.accounts` | list of accounts (`name`, `apps`, `workers`, `max`) | `[]` | none | Accounts whose agents are limited, such as a Claude subscription: each a name, the apps it covers, the workers (labels, or *) and how many agents at once. A run that would go over waits. |
| `execution.auto_pools` | list of text | `[]` | none | Provider pools (<provider>:<pool>) that --auto placement may use. Empty by default so macOS/Xcode runs never spill onto Linux sandboxes unless explicitly opted in. |
| `execution.interactive_reserve` | integer (0..64) | `1` | none | How many of each worker's slots other work leaves free for interactive runs. A worker with no slot limit keeps none. |
| `execution.max_preparing` | integer (1..256) | `4` | none | How many runs a worker with a slot limit prepares at once, so a burst never takes every worker's preparation. |
| `execution.max_offers_per_pass` | integer (1..10000) | `64` | none | The most runs one pass of the dispatcher offers to workers. |
| `execution.aging` | aging map (`normal`, `background`: a duration) | `{"normal": "10m", "background": "30m"}` | none | How long a normal run waits before it counts as interactive, and a background run before it counts as normal (and interactive after both). Durations such as 10m or 2h. |
| `execution.project_max_active` | integer (1..100000) | none | none | The most runs one project has live at once. Unset, the default, is no limit. |
| `execution.min_disk` | integer (0..1048576) | `2048` | none | A worker that reports less free disk than this, in MB, takes no new run. One that reports none passes. |
| `execution.withdraw_after` | seconds (30..3600) | `120` | none | How long past the 30 s a worker may go quiet before Wheelhouse takes back a run it offered and never started there, in seconds. |
| `execution.offer_unacked_after` | seconds (1..300) | `10` | none | How long a pending Offer waits on a worker that has not exchanged since it was queued before Wheelhouse takes it back, in seconds. |
| `execution.sandbox_start_after` | seconds (60..3600) | `600` | none | How long a run in a new sandbox is judged by its provider's link, from when the provider reserves the sandbox until the sandbox registers itself, in seconds. |
| `execution.declined_for` | seconds (60..86400) | `600` | none | How long a run isn't offered again to a worker that turned it down or couldn't prepare it, in seconds. |
| `execution.admission` | limit map (`submit_per_s`, `submit_burst`, `queued_max`, `queued_per_project`; 0 is off) | `{"submit_per_s": 20, "submit_burst": 100, "queued_max": 1000, "queued_per_project": 200}` | none | How many new runs each submitter may send per second and in a burst, and how many may wait, in all and per project. 0 turns a limit off. Past one, a new run is told to try again shortly. |
| `execution.events_keep` | seconds (3600..31536000) | `604800` | none | How long a worker's events keep their bytes once their run's attempt ended, in seconds. After it, only what proves them is kept. |
| `execution.events_drop` | seconds (3600..31536000) | `2592000` | none | How long a worker's events are kept at all once their run's attempt ended, in seconds. Never less than the time they keep their bytes. |
| `execution.changes_keep` | seconds (3600..31536000) | `604800` | none | How long the apps' change feed keeps each change, in seconds; the newest 100,000 always stay. An app away longer reads everything again. |
| `execution.control` | text | none | none | The Studio control plane URL (https://studio.<tailnet>.ts.net:7500) this Mac's worker is enrolled with. On a Mac running a full hub, setting it disables local Review and Build intake so fleet work stays on the Studio. When this Mac runs the thin worker daemon (wh worker serve) or has no local hub socket running, wh uses it as the default control-plane URL (overridden by WH_CONTROL or --local / WH_LOCAL). wh worker enroll sets it, and wh worker leave clears it. |
| `execution.publisher` | `on` \| `hold` | `"on"` | none | Whether the control plane's publisher sends authorized GitHub effects (on) or holds them while lookups keep running (hold). |
| `execution.blob_grace` | seconds (60..86400) | `600` | none | How long a worker may still upload an ended attempt's outputs and checkpoint blobs, in seconds. |
| `execution.lineage_auto_move` | seconds (300..86400) | `1800` | none | How long a lineage's home worker must be unreachable while a run waits before the dispatcher moves it automatically (when every exclusion is ignored), in seconds. |
| `build.builder` | agent (`claude`, `codex`, `agy`, `pi`) | `"claude"` | none | Plans the work, builds it, and addresses review comments. |
| `build.checker` | agent (`claude`, `codex`, `agy`, `pi`) | `"claude"` | none | Judges the branch against the intent and the plan in a fresh session. |
| `build.prereview.reviewers` | list of agent (`claude`, `codex`, `agy`, `pi`) | `[]` | none | Blind reviewers that read the branch before the PR opens. |
| `build.effort.build` | effort rule (level or `{by_size, default}`) | none | none | Effort level or PR-size rule used by the builder. |
| `build.effort.check` | effort rule (level or `{by_size, default}`) | none | none | Effort level or PR-size rule used by the Build checker. |
| `build.agents.*` | agent config (`program`, `args`, `extra_args`) | none | none | Custom program, args, or extra args for a Build agent. (read-only: Reaches outside the wall: edit build.lua yourself) |
| `review.reviewers` | list of agent (`claude`, `codex`, `agy`, `pi`) | `["claude"]` | none | Blind reviewers that inspect each pull request in their own worktrees. |
| `review.checker` | agent (`claude`, `codex`, `agy`, `pi`) | `"claude"` | none | Merges reviewer drafts into one review, checks each finding, and rates merge risk. |
| `review.effort.review` | effort rule (level or `{by_size, default}`) | none | none | Effort level or PR-size rule used by blind reviewers. |
| `review.effort.check` | effort rule (level or `{by_size, default}`) | none | none | Effort level or PR-size rule used by the Review checker. |
| `review.agents.*` | agent config (`program`, `args`, `extra_args`) | none | none | Custom program, args, or extra args for a Review agent. (read-only: Reaches outside the wall: edit review.lua yourself) |

### Costs

| Key | Type | Default | Env | Notes |
| --- | --- | --- | --- | --- |
| `execution.docket_cost_warn_usd` | number (0.001..100000.000) | none | none | Soft spend warning threshold per docket in USD. Records a warning note once reached; unset disables. |
| `execution.docket_cost_cap_usd` | number (0.001..100000.000) | none | none | Hard spend cap per docket in USD. Holds the docket and refuses new runs once reached unless overridden per docket; unset disables. |
| `execution.docket_max_sandboxes` | integer (1..10000) | none | none | Maximum sandbox runs permitted on one docket before refusing further sandbox placement; unset disables. |
| `prices` | model price map (USD / 1M tokens) | none | none | Custom token prices in dollars per million tokens for Recap. |

### Build

| Key | Type | Default | Env | Notes |
| --- | --- | --- | --- | --- |
| `build.paused` | boolean | `false` | none | Stops Build from picking up new issues while active Builds keep running. |
| `build.gates` | gate map (`ask` or `auto`) | `{"start":"auto","start_cycle":"ask","plan":"ask","preview":"ask","open":"ask","address":"ask","push":"ask"}` | none | Whether Build asks you or goes ahead on its own at each checkpoint. |
| `build.prereview.loops` | integer (0..5) | `1` | none | How many times pre-reviewers may send the branch back before the PR opens. |
| `build.fix_loops` | integer (0..10) | `2` | none | How often the checker or a failing check sends work back before asking you. |
| `build.max_decisions` | integer (1..20) | `3` | none | Maximum open decisions a Build plan may ask you at once. |
| `build.max_tasks` | integer (1..10) | `2` | none | How many Builds run at the same time before others wait their turn. |
| `build.poll_seconds` | seconds (30..3600) | `180` | `WH_BUILD_POLL_SECONDS` | How often Build polls GitHub and Linear for labeled or cycle issues, in seconds. |
| `build.update` | `merge` \| `rebase` | `"merge"` | none | How a round catches up with its base branch: merge or rebase. |
| `build.branch_prefix` | text | `"wh/"` | none | Prefix added to branches Build creates. |
| `build.wall.mcp` | boolean | `false` | none | Lets configured MCP servers run inside Build builder and checker panes. (read-only: Reaches outside the wall: edit build.lua yourself) |
| `build.pr.draft` | boolean | `true` | none | Opens new Build pull requests as drafts for you to mark ready. |
| `build.pr.reviewers` | list of text | `[]` | none | GitHub logins requested as reviewers when a Build PR opens. |
| `build.path` | list of folder path | none | none | Folders placed first on Build agents' PATH (defaults to Review's PATH). (read-only: Reaches outside the wall: edit build.lua yourself) |
| `build.caches` | list of folder path | none | none | Writable cache folders for Build agents (defaults to Review's caches). (read-only: Reaches outside the wall: edit build.lua yourself) |
| `build.sources.github.label` | text | none | none | GitHub issue label that starts a Build on an issue assigned to you. |
| `build.sources.linear.teams.*` | text | none | none | Maps a Linear team key to the repo its issues build into. |
| `build.sources.linear.label` | text | none | none | Linear issue label that starts a Build on an issue assigned to you. |
| `build.sources.linear.cycle` | boolean | `false` | none | Offers or starts a Build when a Linear issue assigned to you enters your active cycle. |
| `build.sources.linear.skip_label` | text | none | none | Linear label that keeps an issue out of active cycle Build intake. |
| `build.repos.*.checkout` | folder path | none | none | Local git checkout Build creates worktrees from for this repo. |
| `build.repos.*.notes` | multiline text | `""` | none | Repo rules included in every Build agent brief. |
| `build.repos.*.base` | text | none | none | Branch Builds fork from and target, instead of the repo default. |
| `build.repos.*.plan` | `full` \| `summary` \| `off` | none | none | How much of the plan goes into the pull request description. |
| `build.repos.*.checks` | witnessed check map | `{}` | none | Commands the hub runs itself at each commit before opening a PR or pushing a round. |
| `build.repos.*.placement` | text | `"auto"` | none | Where Build places this repo's roles: auto, pool:<name>, or pin:<label>. |
| `build.repos.*.auto_pools` | list of text | none | none | Per-repo override of provider pools (<provider>:<pool>) opted into --auto placement for Build roles (unset inherits execution.auto_pools). |
| `build.repos.*.prereview_placement` | text | none | none | Override placement for Build pre-reviewers in this repo: auto, pool:<name>, or pin:<label> (defaults to build.repos.<repo>.placement). |
| `build.repos.*.builder_placement` | text | none | none | Override placement for Build builders in this repo: auto, pool:<name>, or pin:<label> (defaults to build.repos.<repo>.placement). |
| `build.repos.*.checker_placement` | text | none | none | Override placement for Build checkers in this repo: auto, pool:<name>, or pin:<label> (defaults to build.repos.<repo>.placement). |
| `build.repos.*.requires` | list of text | `[]` | none | Tools, labels or platform tags workers need for this repo's Build roles, such as xcode or os:macos. |

### Guides

| Key | Type | Default | Env | Notes |
| --- | --- | --- | --- | --- |
| `build.guides.plan` | file path | none | none | Path or inline text appended to the Build plan brief. |
| `build.guides.build` | file path | none | none | Path or inline text appended to the Build implementation brief. |
| `build.guides.check` | file path | none | none | Path or inline text appended to the Build checker brief. |
| `build.guides.plan_format` | file path | none | none | Path or text replacing the built-in plan format guide. |
| `build.guides.pr_style` | file path | none | none | Path or text replacing the built-in PR style guide. |
| `review.guides.review` | file path | none | none | Global review guide slot: path, inline text, or false to disable. |
| `review.guides.style` | file path | none | none | Global review style slot: path, inline text, bundled, or false to disable. |
| `review.guides.merge_risk` | file path | none | none | Global merge-risk slot: path, inline text, bundled, or false to disable. |
| `review.guides.check` | file path | none | none | Global checker guide slot: path, inline text, or false to disable. |
| `review.repos.*.guides.review` | file path | none | none | Per-repo review guide slot: path, inline text, or false to disable. |
| `review.repos.*.guides.style` | file path | none | none | Per-repo review style slot: path, inline text, bundled, or false to disable. |
| `review.repos.*.guides.merge_risk` | file path | none | none | Per-repo merge-risk slot: path, inline text, bundled, or false to disable. |
| `review.repos.*.guides.check` | file path | none | none | Per-repo checker guide slot: path, inline text, or false to disable. |
| `docs.guides` | Markdown document | built-in | none | Built-in and custom Markdown guides under guides/. |
| `docs.briefs.build` | Markdown document | built-in | none | Prompt briefs given to Build agents under briefs/build/. |
| `docs.briefs.review` | Markdown document | built-in | none | Prompt briefs given to Review agents under briefs/review/. |

### Review

| Key | Type | Default | Env | Notes |
| --- | --- | --- | --- | --- |
| `review.enabled` | boolean | `false` | none | Turns the Review protocol on or off for configured repos. |
| `review.paused` | boolean | `true` | none | Stops Review from starting new rounds while active rounds finish. |
| `review.post_override` | `config` \| `ask` \| `auto` | `"config"` | none | Overrides the posting rule until you change it here or set the rule again. |
| `review.max_rounds` | integer (1..10) | `3` | none | How many review rounds run at the same time before others wait. |
| `review.poll_seconds` | seconds (30..3600) | `180` | none | How often Review checks GitHub for pull requests requesting you, in seconds. |
| `review.settle_seconds` | seconds (0..3600) | `120` | `WH_REVIEW_SETTLE` | How long a mid-round push waits for the branch head to hold still, in seconds. |
| `review.post` | posting rule (`ask`, `auto`, or `{auto: {...}}`) | `"ask"` | none | Whether a checked review asks you before posting, posts on its own, or checks conditions. |
| `review.on_push` | `by_size` \| `checker` \| `reviewers` | `"by_size"` | none | Who follows a push mid-round: by size (<40 lines to checker), checker, or reviewers. |
| `review.path` | list of folder path | `[]` | none | Folders placed first on Review (and default Build) agents' PATH. (read-only: Reaches outside the wall: edit review.lua yourself) |
| `review.caches` | list of folder path | none | none | Replaces the 12 built-in writable package cache folders for Review agents. (read-only: Reaches outside the wall: edit review.lua yourself) |
| `review.extra_caches` | list of folder path | `[]` | none | Additional writable cache folders appended to the built-in package caches. (read-only: Reaches outside the wall: edit review.lua yourself) |
| `review.repos.*.checkout` | folder path | none | none | Local git checkout Review creates worktrees from for this repo. |
| `review.repos.*.notes` | multiline text | `""` | none | Repo notes included in every reviewer brief. |
| `review.repos.*.reviewers` | list of agent (`claude`, `codex`, `agy`, `pi`) | none | none | Per-repo blind reviewers that override the global reviewers list. |
| `review.repos.*.checker` | agent (`claude`, `codex`, `agy`, `pi`) | none | none | Per-repo review checker that overrides the global review checker. |
| `review.repos.*.post` | posting rule (`ask`, `auto`, or `{auto: {...}}`) | none | none | Per-repo posting rule that overrides the global review posting rule. |
| `review.repos.*.on_push` | `by_size` \| `checker` \| `reviewers` | none | none | Per-repo policy for who follows a mid-round push. |
| `review.repos.*.effort.review` | effort rule (level or `{by_size, default}`) | none | none | Per-repo effort level or PR-size rule for blind reviewers. |
| `review.repos.*.effort.check` | effort rule (level or `{by_size, default}`) | none | none | Per-repo effort level or PR-size rule for the Review checker. |
| `review.repos.*.placement` | text | `"auto"` | none | Where Review places this repo's roles: auto, pool:<name>, or pin:<label>. |
| `review.repos.*.auto_pools` | list of text | none | none | Per-repo override of provider pools (<provider>:<pool>) opted into --auto placement for Review roles (unset inherits execution.auto_pools). |
| `review.repos.*.reviewer_placement` | text | none | none | Override placement for Review blind reviewers in this repo: auto, pool:<name>, or pin:<label> (defaults to review.repos.<repo>.placement). |
| `review.repos.*.checker_placement` | text | none | none | Override placement for Review checkers in this repo: auto, pool:<name>, or pin:<label> (defaults to review.repos.<repo>.placement). |
| `review.repos.*.requires` | list of text | `[]` | none | Tools, labels or platform tags workers need for this repo's Review roles, such as xcode or os:macos. |

### Lua

| Key | Type | Default | Env | Notes |
| --- | --- | --- | --- | --- |
| `lua.review` | Lua file | optional | none | Custom Lua config for Review functions and outward settings (read-only over the API). (read-only: Reaches outside the wall: edit review.lua yourself) |
| `lua.build` | Lua file | optional | none | Custom Lua config for Build functions and outward settings (read-only over the API). (read-only: Reaches outside the wall: edit build.lua yourself) |

### Memory

| Key | Type | Default | Env | Notes |
| --- | --- | --- | --- | --- |
| `memory.mode` | `recall` \| `index` \| `digest` \| `off` | `"recall"` | `WH_MEMORY_MODE` | How memories reach new sessions: recall (pointer), index, digest, or off. |
| `memory.auto` | boolean | `true` | `WH_MEMORY_AUTO` | Hands matching memories automatically when you submit a prompt. |
| `memory.auto_budget` | integer (500..9500) | `2000` | `WH_MEMORY_AUTO_BUDGET` | Maximum characters handed to a single prompt automatically. |
| `memory.index_budget` | integer (500..9500) | `6000` | `WH_MEMORY_INDEX_BUDGET` | Maximum characters handed at session start in index mode. |
| `memory.digest_budget` | integer (500..9500) | `6000` | `WH_MEMORY_DIGEST_BUDGET` | Maximum characters handed at session start in digest mode. |
| `memory.llm` | `auto` \| `api` \| `claude` \| `off` | `"auto"` | `WH_MEMORY_LLM` | Model used to pick memories and write alternate terms: auto, api, claude, or off. |
| `memory.embed` | boolean | `true` | `WH_MEMORY_EMBED` | Use the local bge-small-en-v1.5 model to rank memories by meaning. |
| `memory.floor` | number (0.000..1.000) | `0.635` | `WH_MEMORY_FLOOR` | Minimum cosine similarity (0 to 1) before a memory matches a prompt. |
| `memory.pick_ms` | integer (300..3500) | `2500` | `WH_MEMORY_PICK_MS` | Maximum time the memory picker model gets before falling back to the shortlist. |
| `memory.anthropic_key` | write-only secret (Keychain) | not set | `WH_ANTHROPIC_KEY` | Kept in your login Keychain for memory picking; never shown again. |

### Notifications

| Key | Type | Default | Env | Notes |
| --- | --- | --- | --- | --- |
| `notify.enabled` | boolean | `true` | `WH_NOTIFY` | Mac notifications and phone web push. |

### Setup

| Key | Type | Default | Env | Notes |
| --- | --- | --- | --- | --- |
| `power.keep_awake` | boolean | `false` | `WH_KEEP_AWAKE` | While the hub runs, the Mac doesn't sleep when it's idle or locked, so agents keep working and your phone can reach the hub. The display still turns off. Closing the lid still sleeps a Mac with no external display. |
| `power.on_battery` | boolean | `false` | none | Keep the Mac awake on battery too. Off, it sleeps as usual on battery and stays awake again once it's on power. |
| `linear.enabled` | boolean | `true` | `WH_LINEAR_OFF` | Follow linked Linear issues and pick up labeled or cycle issues for Build. |
| `linear.api_key` | write-only secret (Keychain) | not set | `WH_LINEAR_KEY` | Kept in your login Keychain; never shown again. |

### Display

| Key | Type | Default | Env | Notes |
| --- | --- | --- | --- | --- |
| `ui.desktop.density` | `compact` \| `default` \| `comfortable` | `"default"` | none | Row height and spacing for Web desktop and Mac. |
| `ui.desktop.font_size` | `small` \| `default` \| `large` | `"default"` | none | Base text scale for Web desktop and Mac. |
| `ui.desktop.landing` | `inbox` \| `active` \| `reviews` \| `builds` \| `agents` | `"inbox"` | none | Default view on launch for Web desktop and Mac. |
| `ui.desktop.list_layout` | `list` \| `board` | `"list"` | none | Default layout for docket lists (list or board). |
| `ui.desktop.group_by` | `attention` \| `status` \| `session` \| `repo` \| `none` | `"attention"` | none | Default grouping for docket lists on Web desktop and Mac. |
| `ui.desktop.order_by` | `updated` \| `created` \| `priority` \| `title` | `"updated"` | none | Default ordering within docket groups on Web desktop and Mac. |
| `ui.desktop.row_fields` | list of text | `["id","status","session","agent","turns","age","note"]` | none | Visible fields in desktop docket rows (id, status, session, agent, turns, age, repo, path, note). |
| `ui.desktop.sidebar_order` | list of text | `["inbox","reviews","builds","active","all","done","agents","traffic","effects","team","memory","recap"]` | none | Order of primary navigation items in the desktop sidebar. |
| `ui.desktop.sidebar_hidden` | list of text | `[]` | none | Primary navigation item IDs hidden from the desktop sidebar. |
| `ui.desktop.pinned_views` | list of text | `["waiting-on-me","building","reviewing","stalled","by-repo"]` | none | Saved view IDs pinned in the desktop sidebar. |
| `ui.desktop.pinned_sessions` | list of text | `[]` | none | Session names pinned to the top of Sessions in the sidebar. |
| `ui.desktop.hidden_sessions` | list of text | `[]` | none | Session names hidden from Sessions in the sidebar. |
| `ui.desktop.docket_tabs` | list of text | `["activity","intent","calls","decisions","verify","artifacts"]` | none | Order of tabs on the Docket view. |
| `ui.desktop.docket_hidden_tabs` | list of text | `[]` | none | Docket tab IDs hidden from the Docket tab bar. |
| `ui.desktop.inspector_open` | boolean | `true` | none | Whether the desktop and Mac docket inspector panel is open. |
| `ui.phone.density` | `compact` \| `default` \| `comfortable` | `"default"` | none | Row spacing on phone while keeping interactive touch targets at least 44pt. |
| `ui.phone.font_size` | `small` \| `default` \| `large` | `"default"` | none | Base text scale on phone. |
| `ui.phone.landing` | `inbox` \| `active` \| `reviews` \| `builds` \| `agents` | `"inbox"` | none | Default view on launch on phone. |
| `ui.phone.group_by` | `attention` \| `status` \| `session` \| `repo` \| `none` | `"attention"` | none | Default grouping for docket lists on phone. |
| `ui.phone.order_by` | `updated` \| `created` \| `priority` \| `title` | `"updated"` | none | Default ordering within docket groups on phone. |
| `ui.phone.row_fields` | list of text | `["id","status","session","agent","age","note"]` | none | Visible fields in phone docket rows. |
| `ui.phone.tabs` | list of text | `["inbox","active","reviews","builds"]` | none | 2 to 4 primary phone tabs (inbox, active, reviews, builds, agents, traffic, effects, memory, recap); More is always last. |
| `ui.views` | list of saved views | `[]` | none | Custom filtered docket views synced across desktop, Mac, and phone. |

### Hub

| Key | Type | Default | Env | Notes |
| --- | --- | --- | --- | --- |
| `fleet.node` | text | none | none | This Mac's name in the fleet, in every entry it signs (hub@studio, claude-code@studio): 2 to 12 lowercase letters and digits, as mbp or studio, never the hostname. On a new Mac, write it with Docket prefix in settings.json before the hub's first start (docs/fleet.md). It's for life: once the hub has run under it, it can't change. Unset, the hub writes @local. (restart required) |
| `fleet.prefix` | text | none | none | The capital letter this Mac numbers its dockets under: D on the MacBook Pro (D-12), S on the Studio (S-3); never F (historically reserved for F-0). Unset means D; a new Mac's hub names it, with Node id, before its first start. Saved while the hub runs under another, it opens no docket until it starts again. It's for life: a hub won't start under another letter than its first (docs/fleet.md). (restart required) |
| `hub.allowed_hosts` | list of text | `[]` | `WH_ALLOWED_HOSTS` | Extra hostnames or *.domain patterns (for example wh.example.com or *.internal.net) accepted by the HTTP and tailnet Host guard alongside loopback and *.ts.net. |
| `hub.require_owner_token` | boolean | `false` | `WH_REQUIRE_OWNER_TOKEN` | When enabled, non-browser API and CLI requests on the tailnet listener must present a valid Authorization: Bearer whown1_... token created by wh auth token create instead of relying on tailscale-user-login alone. |
| `hub.http` | text | `"127.0.0.1:7500"` | `WH_HTTP` | Loopback listen address for the web app and API. (read-only) (restart required) |
| `hub.slow_lock_ms` | text | `"250"` | `WH_SLOW_LOCK_MS` | Holds of (and waits for) the hub's lock this many milliseconds or longer are logged with where they were taken. Lower it to measure a test hub. (read-only) (restart required) |
| `hub.tailnet` | text | `"127.0.0.1:7501"` | `WH_TAILNET` | Loopback listener behind tailscale serve (or "off"). (read-only) (restart required) |
| `hub.socket` | file path | `"~/.local/state/wheelhouse/hub.sock"` | `WH_SOCKET` | Local socket used by the wh CLI. (read-only) (restart required) |
| `hub.state` | folder path | `"~/.local/state/wheelhouse"` | `WH_STATE` | Database, logs, transcripts, and local embedding models. (read-only) (restart required) |
| `hub.config` | folder path | `"~/.config/wheelhouse"` | `WH_CONFIG` | settings.json, Lua files, guides, briefs, and .history. (read-only) (restart required) |
| `hub.settings` | file path | `"~/.config/wheelhouse/settings.json"` | `WH_SETTINGS` | Path to settings.json. (read-only) (restart required) |
| `hub.review_config` | file path | `"~/.config/wheelhouse/review.lua"` | `WH_REVIEW_CONFIG` | Path to review.lua. (read-only) (restart required) |
| `hub.build_config` | file path | `"~/.config/wheelhouse/build.lua"` | `WH_BUILD_CONFIG` | Path to build.lua. (read-only) (restart required) |
| `hub.review_data` | folder path | none | `WH_REVIEW_DATA` | Override folder for Review worktrees and round drafts. (read-only) (restart required) |
| `hub.build_data` | folder path | none | `WH_BUILD_DATA` | Override folder for Build worktrees and check logs. (read-only) (restart required) |
| `hub.push_sink` | text | none | `WH_PUSH_SINK` | For tests only: an absolute path where each push is written as a line of JSON, and no push service is ever contacted; pushes go on with notifications off. Read from the environment only. Leave unset. (read-only) (restart required) |
| `hub.fault` | text | none | `WH_FAULT` | For tests only: a build made with the faults feature aborts the hub at this named point, as a crash would. NAME@N aborts the N-th time it gets there. Any other build has no fault points and ignores it. (read-only) (restart required) |
| `hub.review_session` | text | `"review"` | `WH_REVIEW_SESSION` | Rex session name where Review opens panes. (read-only) (restart required) |
| `hub.build_session` | text | `"build"` | `WH_BUILD_SESSION` | Rex session name where Build opens panes. (read-only) (restart required) |
| `hub.owner` | text | none | `WH_OWNER` | Overrides the Tailscale login allowed over the tailnet. (read-only) (restart required) |
| `hub.workspace_http` | text | none | `WH_WORKSPACE_HTTP` | Listen address when running a shared team workspace hub. (read-only) (restart required) |
| `hub.rex` | file path | `"rex"` | `WH_REX` | Program path used for the Rex runtime. (read-only) (restart required) |
| `hub.rex_endpoint` | text | none | `WH_REX_ENDPOINT` | Explicit local Rex API endpoint (such as unix:///tmp/rex.sock) for scratch servers and benchmarks; when unset, Rex API mode dials this Mac's default local Rex socket rather than inheriting ambient REX_SERVER. (read-only) (restart required) |
| `hub.gh` | file path | `"gh"` | `WH_GH` | Program path used for GitHub API calls. (read-only) (restart required) |
| `hub.hook_any_agent` | boolean | `false` | `WH_HOOK_ANY_AGENT` | Set in a pane, its hooks reach the hub even from an agent that isn't the pane's own (one its agent runs as a tool). For tests that play an agent from a script. (read-only) |
| `hub.claude` | file path | `"claude"` | `WH_CLAUDE` | Program path used for local Claude Code calls. (read-only) (restart required) |
| `hub.luajit` | file path | `"luajit"` | `WH_LUAJIT` | Program path used to evaluate review.lua and build.lua. (read-only) (restart required) |
| `hub.tailscale` | file path | `"tailscale"` | `WH_TAILSCALE` | Program path used for tailscale status and serve. (read-only) (restart required) |
| `hub.web_dir` | folder path | none | `WH_WEB_DIR` | Directory served for the web UI instead of the embedded bundle. (read-only) (restart required) |
| `hub.control` | text | none | `WH_CONTROL` | Control-plane URL targeted by the wh CLI (overrides execution.control unless --local or WH_LOCAL is set). (read-only) |
| `hub.control_relay` | text | none | `WH_CONTROL_RELAY` | Optional host:port of an in-cluster TCP TLS-passthrough relay to reach WH_CONTROL while verifying the control plane's own TLS certificate end to end. (read-only) |
| `hub.sandbox_bootstrap` | file path | `"/run/yard/files/bootstrap"` | `WH_SANDBOX_BOOTSTRAP` | Path to the JSON bootstrap file read by `wh worker serve --sandbox` inside a Kubernetes sandbox pod. (read-only) (restart required) |
| `hub.yard_config` | file path | none | `WH_YARD_CONFIG` | Path to the JSON configuration file read by `wh yard serve`. (read-only) (restart required) |
| `hub.local` | boolean | `false` | `WH_LOCAL` | Forces the wh CLI to talk to the local Unix socket instead of a remote control plane (same as --local). (read-only) |
| `hub.worker_config` | file path | `"~/.config/wheelhouse/worker.json"` | `WH_WORKER_CONFIG` | Path to this Mac's local worker.json configuration file. (read-only) |
| `hub.git_host` | text | `"github.com"` | `WH_GIT_HOST` | Git hostname used by the outward publisher for push remotes and GitHub Enterprise Server (default github.com). (read-only) (restart required) |
| `hub.publisher_git` | file path | none | `WH_PUBLISHER_GIT` | Explicit absolute path to the git executable used by the outward publisher (skips standard path probing). (read-only) (restart required) |
| `hub.publisher_gh` | file path | none | `WH_PUBLISHER_GH` | Explicit absolute path to the GitHub CLI (gh) executable used by the outward publisher (skips standard path probing). (read-only) (restart required) |

<!-- END GENERATED REGISTRY -->
