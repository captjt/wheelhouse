# Agent instructions

Agents learn about Wheelhouse from two places: a few lines in your global
agent instructions, and the `wheelhouse` skill they load when they need the
details.

1. Paste the block below into each of these files (create any one if
   it's missing):
   - `~/.claude/CLAUDE.md`, for Claude Code
   - `~/.codex/AGENTS.md`, for Codex
   - `~/.gemini/config/GEMINI.md`, for Antigravity
   - `~/.pi/agent/AGENTS.md`, for Pi
2. Install the skill the block points to:

   ```sh
   wh skill install
   ```

   With a shared `~/.agents/skills` folder, it writes the skill there and
   links it into `~/.claude/skills`, `~/.codex/skills` and
   `~/.gemini/config/skills`; Pi reads `~/.agents/skills` itself. Without
   one, it goes in `~/.claude/skills/wheelhouse`, linked into
   `~/.pi/agent/skills` when Pi is installed; make `~/.agents/skills`
   first to give Codex and Antigravity the skill too. `wh skill show`
   prints the skill, and `wh skill remove` takes it out.

The lines apply only inside a Rex pane or a Herdr terminal (`REX_SESSION`
or `HC_TERMINAL_ID` is set), so an agent started anywhere else ignores them.

## The block

```markdown
## Wheelhouse

In a Rex pane or a Herdr terminal (REX_SESSION or HC_TERMINAL_ID is set),
you're on a Wheelhouse docket, and `wh` reaches the user and other agents.
Load the wheelhouse skill for how.

- Start with `wh brief`: your docket's intent, its Linear issue, and what
  was said lately. Follow the intent; when the goal or scope really
  changes, update it (`wh intent D-N - < intent.md`).
- You need a decision and the user may be away, or they should know
  something later: `wh send --to me`, with your recommendation first as an
  `--option`, and what you'll do meanwhile.
- You've built something running locally for the user to see or approve:
  `wh share PORT`, never a localhost link (they may be on their phone).
- You made something the user should be able to open later (a report, a
  page, a design, a screenshot): `wh attach FILE|URL --title "…"`, so it
  stays with the docket after `.tmp/` or a scratch folder is gone.
- A prompt or message names image paths, or your brief lists Images:
  open each one before you work from it (they show what it should look
  like). Screenshot what you built and `wh attach shot.png --against N`.
- Your brief lists other agents on the docket: you share the work. Split
  it with them; `wh send --to @D-N` reaches all of them.
- A "[wheelhouse] Message #N" arrives: answer it with `wh reply N`, only
  with substance.
- Memory lives in Wheelhouse, shared by every agent on the repo. Before
  you rely on an assumption about how the repo works, `wh recall "a few
  words"`. When you learn something later sessions need (a convention, a
  decision and its reason, a gotcha), keep it with `wh remember "…"`, not
  in your tool's own memory; correct one with `--replaces ID`. Never put
  a secret in a memory.
- You finish a task: end with a short summary of what changed, how it was
  checked, and what's left. It goes on the docket's record as the turn.
```
