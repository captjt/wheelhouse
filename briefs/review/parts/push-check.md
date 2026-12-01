The PR's head moved after these drafts, to {{HEAD_SHORT}}, and the new commits
came to you rather than back to {{THE_REVIEWERS}}:

{{PUSH_HEADS}}

So you review them too, before you check the findings:

- Read what's new as {{THE_REVIEWERS}} would have, at the bar the review guide
  sets. If the author merged `{{BASE}}` along the way, the diff has its changes
  too: review only what touches this PR.
- Check every drafted finding at {{HEAD_SHORT}}, not at the head it was drafted
  on. Lines may have moved, and a new commit may fix a finding (drop it) or
  break something else (add it, with `found_by` `["checker"]`).

{{PRIOR_CHECK}}
