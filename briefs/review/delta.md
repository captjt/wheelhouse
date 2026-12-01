# Round {{ROUND}} of {{REPO}} PR #{{PR}}, continued: the head moved

You were reviewing {{MOVED_FROM}} in this round. The author pushed since,
and the PR's head is {{HEAD}} now. The new commits change the PR's own diff,
so they need your review too. If you're partway through, finish the step
you're on first; don't start your review over.

1. Move your worktree to the new head, if Wheelhouse hasn't: when
   `git rev-parse HEAD` isn't {{HEAD}}, run
   `git checkout --detach {{HEAD}}`. Your `.tmp/` files stay. If git refuses
   because of changes you made to tracked files, discard them
   (`git checkout -- .`) and run it again.
2. Read what's new:
   - the commits: `{{CONTEXT}}/push-{{MOVED_FROM_SHORT}}-commits.txt`
   - their diff: `{{CONTEXT}}/push-{{MOVED_FROM_SHORT}}.diff`
     ({{MOVED_FROM_SHORT}}..{{HEAD_SHORT}}; if it's missing,
     `git diff {{MOVED_FROM}} {{HEAD}}`). If the author merged `{{BASE}}`
     along the way, this diff has its changes too: review only what touches
     this PR.
   - `{{CONTEXT}}/` is refreshed for {{HEAD_SHORT}}, so `pr.diff`, `ci.json`,
     and the comment files are current.
3. Review the new commits and the code they touch, at the same bar as before,
   and finish anything you hadn't reviewed yet.
4. Check each finding in `{{OUT}}/review.json` at the new head. Lines may have
   moved, and a finding may be fixed. Rerun your probes.
5. Write `{{OUT}}/review.json` and `{{OUT}}/report.md` for {{HEAD_SHORT}}, with
   line numbers on the new head.
6. Write `READY_TO_POST {{HEAD_SHORT}}` to `.tmp/status.txt`, with the head
   (Wheelhouse waits for that line), then stop.
