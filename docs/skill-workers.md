# reeve named workers: work that outlives this session

`reeve run --name NAME --cwd DIR -- "PROMPT"` starts a named worker. It reports to `~/.local/state/reeve/reports/NAME.md`. Pass the project root as `--cwd` for its `.claude/` setup.

Inside Herdr each worker gets its own tab, where the user sees and answers it; use `reeve run`, not Herdr's agent commands. Outside Herdr it is a Claude Code background session.

```sh
reeve run --name fix-flaky --cwd ~/app -- "Fix the flaky test in tests/api."
reeve run --name review --cwd ~/app -- --model sonnet "Review it."
reeve ls                 # live and recent workers; --all
reeve waiting            # what waits on you
reeve usage              # limits
reeve watch fix-flaky    # a line, with the next step, when it needs you
reeve report fix-flaky   # the report
reeve close fix-flaky    # closes it now, with its clean pushed worktree
```

The last argument after `--` is the prompt, after agent flags; put one with backticks, `$` or quotes in a `--prompt-file` (`-`: stdin). `--worktree` gives it its own git worktree; `--agent codex` runs Codex.
`reeve run --sandbox [NAME] -- ARGS` runs Claude Code in Docker with `--dangerously-skip-permissions`. `reeve send NAME@REMOTE "TEXT"` reaches another machine.
For unattended work with a clear end, start the prompt with `/goal` and pass `--permission-mode auto` after `--`; name the check; a model runs it each turn.

Reports reach your inbox as `NAME done: …`; also follow each with `reeve watch NAME...`: in Claude Code the Monitor tool with `timeout_ms` 1800000, re-armed; elsewhere a background shell. It prints only what needs you and exits once each is done or gone; don't poll. Act on each line:

- **done**: read it if needed; reeve closes it in 2 minutes, or says why not.
- **idle** without a report or `reeve heavy` job for 10 minutes: read it where the line says; one stuck on a prompt can show as idle. If it waits on its own background job, do nothing; else nudge it with `reeve send NAME "TEXT"`, let it carry on if it can decide, or ask the user.
- **idle on** a usage limit or API error: nudge it once clear, or restart it.
- **blocked** (a permission prompt, a question): answer it yourself, as the line says. Approve reads and work within its task; bring the user only deploys, production data changes, force-pushes and anything published.

A **gone** worker stopped without a report. See what it left (its watch line says where), then restart it under its name with where to pick up, or report it lost. `reeve rm NAME` drops it.

Workers suit long or parallel work; use a subagent for short work.

A worker opens its PR as a draft (`gh pr create --draft`), done once checks pass; marking it ready waits for the user's OK. Denied, it pushes its branch and puts the PR text and any other unpublished text in its report.
