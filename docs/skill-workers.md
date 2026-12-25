# reeve named workers: work that outlives this session

`reeve run --name NAME --cwd DIR -- "PROMPT"` starts a worker reporting to `~/.local/state/reeve/reports/NAME.md`. Pass the project root as `--cwd`.

Inside Herdr each worker gets its own tab, where the user sees and answers it; use `reeve run`, not Herdr's agent commands. Elsewhere: a Claude Code background session.

```sh
reeve run --name fix-flaky --cwd ~/app -- "Fix the flaky test in tests/api."
reeve run --name review --cwd ~/app -- --model sonnet "Review it."
reeve ls                 # live/recent; --all
reeve waiting            # what waits on you
reeve usage              # limits
reeve allowance          # expiring budgets
reeve watch fix-flaky    # a line + next step, when needed
reeve report fix-flaky   # the report
reeve close fix-flaky    # close now, clean pushed worktree
```

The last argument after `--` is the prompt, after agent flags; one with backticks, `$` or quotes goes in a `--prompt-file` (`-`: stdin). `--worktree` gives it its own git worktree. `--agent codex` runs Codex; `opencode` or `pi` a free, weaker, rate-limited OpenRouter model, in Herdr only: small, well-specified tasks with a check.
For unattended work with a clear end, start with `/goal`, pass `--permission-mode auto` after `--`, and name the check; a model runs it each turn.

`--check FILE`: a fresh agent checks the work first.

Reports arrive as `NAME done: …`; follow each with `reeve watch NAME...` (Claude Code: the Monitor tool, `timeout_ms` 1800000, re-armed; elsewhere a background shell). It prints only what needs you, exits when each is done or gone; don't poll. Act on each line:

- **done**: read it if needed; reeve closes it in 2 minutes, or says why not.
- **idle** without a report or `reeve heavy` job for 10 minutes: read it where the line says (one stuck on a prompt can show as idle). If it waits on its own background job, do nothing; else nudge it with `reeve send NAME "TEXT"`, let it carry on if it can decide, or ask the user.
- **idle on** a usage limit or API error: nudge it once clear, or restart it.
- **blocked** (a permission prompt, a question): answer it yourself, as the line says. Approve reads and work within its task; bring the user only deploys, production data changes, force-pushes and anything published.

A **gone** worker stopped with no report: see what its watch line says it left, restart it under its name with where to pick up, or report it lost. `reeve rm NAME` drops it.

When usage says an allowance expires soon, propose API-native spend (e.g. `make shader-learn`) within what is left, planned first — never past a night's plan limit.

Long/parallel work: workers; short: a subagent.

A worker opens its PR as a draft (`gh pr create --draft`), done once checks pass; marking ready waits for the user's OK. Denied, it pushes its branch and puts PR text and other unpublished text in its report.
