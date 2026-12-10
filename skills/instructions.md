## wt

wt manages Git worktrees: each task gets its own worktree, branch, pull request
and agent session, shown as a row on the wt board. The `wt` skill covers its
commands.

- A session wt starts in a worktree has `WT_ID` set (the worktree's ID, such as
  `B4`) and is given the wt worker protocol, its rules for status, testing,
  waiting and handoff. In a wt worktree without it (started by hand, or a
  subagent), run `wt protocol` and follow what it prints.
- Invoke tools by name through PATH, even in scripts, so wt's shims apply.
