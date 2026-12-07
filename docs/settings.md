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
| Runtimes | Where new agents open: Rex or Herdr (`"runtime"` in settings.json; `WH_RUNTIME` overrides it), and whether each runtime is followed ([runtimes.md](runtimes.md)) |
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
```

`set` and `edit` exit 1 when a setting changed meanwhile, and 2 when the
value is refused. A refused `edit` keeps your edits in a file and says
where.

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
