---
name: pool-task
description: feed and supervise the pull-based work pool with `ninox task` and `ninox pool attach --repo <path>`.
---

# Pull Pool

The pool turns a list of tasks into landed commits without you spawning
each worker. Tasks are claimed from a registry; the server spawns one fresh
worker and worktree per claimed task, runs an Evaluator, and lands passing
branches into the local integration branch in dependency order.

| Goal | Command |
|---|---|
| Add a task | `{{NINOX_BIN}} task add "<title>" --repo <path> --context "<text>" --accept "<criterion>"` (add `--ref local:<plan>/<slug>` or `--ref github:org/repo#n` to dedupe) |
| Import a plan file | `{{NINOX_BIN}} task import <plan.md> --repo <path>` (each `## ` section becomes a task) |
| See the queue | `{{NINOX_BIN}} task list` |
| One task's state and history | `{{NINOX_BIN}} task show <id>` |
| Start claiming top-level tasks as this orchestrator | `{{NINOX_BIN}} pool attach --repo <path>` |
| Release a blocked task back to the queue | `{{NINOX_BIN}} task unblock <id>` |

Tasks may be `local:<plan>/<slug>` refs or GitHub issues (`github:org/repo#n`);
re-adding a ref is a no-op. Workers may split a task into children (depth,
fan-out and tree size are capped by `[pool]` config); you do not create
glue tasks.

A task whose worker is alive but silent past the stall window is marked
stalled and keeps its lease. Nothing is released automatically: look at the
worker, then decide whether to nudge it, `task release` it, or leave it.
Conflicts at landing re-queue the same branch to a fresh worker, and a task
that fails `max_attempts` times becomes blocked and waits for you.
