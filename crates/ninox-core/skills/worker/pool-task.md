---
name: pool-task
description: how to finish, split, block or release the pull-pool task you were spawned for with `ninox task`.
---

# Working a Pool Task

You were spawned for exactly one pool task on its own branch
(`pool/<task id>`), in its own worktree. There is no pull request: the
landing controller merges your branch into the local integration branch
after an Evaluator passes it.

Your task and its acceptance criteria are in your prompt. Commit your work
on the branch, then end with exactly one of:

| Situation | Command |
|---|---|
| Work is committed and the tree is clean | `ninox task done` (or `ninox complete`, which maps to it) |
| The task is too big for one session | `ninox task split --child "title \| context \| crit; crit \| 0,1"` (repeat `--child`; the last field is the sibling indices it depends on) |
| You cannot proceed without a human or another task | `ninox task block --reason "<why>"` |
| You should not own this task | `ninox task release --note "<why>"` |

While you work, the lease renews only if your session shows activity, so a
long silent stretch marks the task stalled. A split parent waits for its
children and then re-runs as a glue task that lands last.

If you are the Evaluator for a task, you do not use `done`: read the diff
against the acceptance criteria and finish with
`ninox task verdict --pass` or `ninox task verdict --fail --note "<what is wrong>"`.

Run `ninox task show` to re-read your task at any time.
