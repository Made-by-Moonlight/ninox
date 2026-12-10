---
name: grants
description: pass the user's own approval to a worker with `ninox grant forward`, quoting their exact words.
---

# Forward the User's Approval to a Worker

When the user approves something in your session ("yes, push it to staging"),
a worker will not accept your relayed "the user approved X": that is another
agent talking. Forward their **own typed words** instead. Ninox checks the
quote against your Claude Code transcript (what the user actually typed to
you, as Claude Code recorded it), then shows it to the worker in a form only
ninox can write.

```bash
{{NINOX_BIN}} grant forward --to <worker>[,<worker>…] --quote "<their exact words>" \
  [--allow 'Bash(git push origin *)'] --note "<why, in your words>" --for 2h
```

- `--quote` must be one or more **whole sentences** of a prompt the user typed
  to you in the last 24h, at least 3 words (or their whole short prompt such
  as "yes go", in which case your question that it answered is stored with
  it). A fragment is refused, because it can reverse the sentence around it
  ("do not go ahead and push"). Copy the words; do not paraphrase. A near
  miss is rejected and the closest recent prompts are shown. Text another
  session or ninox sent into your pane never counts, only what the user typed.
- `--to` names every worker (or a sub-orchestrator's worker) that should get
  the grant, comma-separated. **One forward spends the prompt**: the same
  prompt cannot anchor a second forward, so name all the workers at once.
  If one is not yours, nothing is created.
- `--note` is your own explanation; the worker sees it labelled as yours.
- `--for` sets the lifetime: default 24h, or 2h when the grant carries
  `--allow`. A grant also ends when the worker finishes.
- `{{NINOX_BIN}} grant revoke <grant-id>…` ends your own grants at once (the id
  is printed by `grant forward`).

The worker is shown your quote and the user's whole message around it, and
the forward prints which prompt was spent and on whom.

A grant is a message: it lets the worker act on the user's approval without
asking again in chat. With `--allow` it also lets a matching tool call run
without a permission dialog:

- `--allow 'Tool(pattern)'`, repeatable, at most 5. `Bash(git push origin *)`:
  at least two literal words, one trailing `*` at most, one simple command (no
  `;`, `&&`, `|`, redirects, `$`, backticks or globs). Force, delete and
  `--no-verify` pushes never match, and interpreters, `-c`/`-e` forms and
  `env`/`xargs`-style wrappers are refused. `Edit|Write|Read(docs/**)`: paths
  inside the worker's workspace only, never hidden ones (`.git`, `.claude`).
- A pattern matches exactly or not at all; a near miss just asks the user as
  usual. Ninox never denies. A call a worker's other hooks or the user's deny
  rules block stays blocked.
- A dialog a worker already has open is never answered for it by the forward;
  if the same call is asked again after the grant is active, ninox answers it
  "allow" once. The forward tells you when a worker is waiting at a dialog now.
- Safe list: `git status|diff|log|fetch`, `git push <remote> <literal branch>` (no
  options, no `*`, never main, master, v1, release/*, HEAD, or a heads/tags/remotes/refs path: those always need
  the user's confirm), and `cargo test|build|clippy|fmt` with plain words
  and `--workspace --all-targets --release --lib --bins --tests --check --all
  --no-run -p/--package`. Any other pattern (every Edit/Write/Read, `git commit`,
  `git add`, `git push -u`, ...) forwards as **not active**: nothing reaches the
  worker. Run the confirm command the forward prints (copy it exactly: a quoted path, then `grant confirm <set>`), tell the
  user to approve the dialog it raises (you cannot approve it yourself), then run
  the same command once more to activate. It lapses after 30 minutes, and a
  command that ran without a dialog (auto mode, an allow rule) confirms nothing.
- Every auto-allowed call is recorded against the grant. `{{NINOX_BIN}} grants`
  lists your grants (state, quote, when typed, patterns, time left, use count);
  `{{NINOX_BIN}} grants show <id>` adds the user's full message and every call
  the grant auto-allowed. Ninox ends grants on its own once they expire, the
  confirm window lapses, or the worker or you finish.

You cannot create a grant from your own words, and text you send with
`ninox send` that imitates the approval header is escaped.
