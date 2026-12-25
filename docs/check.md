# Checks of finished work

With a check on, a worker's `done` reaches you only after a fresh agent has compared the result with the task and your project's checklist. It has not seen how the worker got there. What it finds goes back to the worker, and you get one message at the end. Off by default.

## Turning it on

For one run: `reeve run --name NAME --check FILE -- "PROMPT"`. FILE is any Markdown file and is given to the checker as it is; reeve has no opinions of its own about your code.

For a project, in `~/.config/reeve/config.json`, with the main checkout's path (its worktrees count too) and a checklist, relative to the project or not:

```json
{ "check": { "projects": { "~/work/app": "docs/check.md" }, "rounds": 1, "minutes": 10 } }
```

`rounds` is how often findings go back to the worker, `minutes` how long one check may take; both are optional. `--check off` leaves a single run out. A config file or checklist that can't be read refuses the start.

## What happens

1. The worker is told to write its report to `NAME.draft.md`, so nothing in reeve takes it for done: `reeve ls` says `running` and its tab stays open.
2. When it stops, Claude Code's own Stop hook, in a settings file reeve gives that session only, runs `reeve hook check`. A `partial` or `failed` report goes straight to you.
3. The hook runs `claude -p` in the worker's directory with the task, the checklist and the report. It loads none of your settings, so none of your allow rules, and denies whatever would ask: it can read files and run read-only `git` commands and `gh pr view`, `diff`, `checks` and `list`. It can't edit, post, push, merge or run tests. It uses your account's default model, or `ANTHROPIC_MODEL`.
4. Findings go back as the hook's reason to carry on. The worker fixes each, or says why not under "Answers to the check", and writes its report again. A second check looks at the earlier findings and at what the changes broke.
5. After the last round the report is published whatever is still open, with both sides in it. If the worker writes its report again later, for a follow-up of yours, that one says `not checked` or `the fixes not checked` and keeps the earlier findings.

The line under the report's `done` is what you see first:

| Line | Meaning |
| --- | --- |
| `Check: nothing found` | It ran and had nothing to say |
| `Check: 2 found, none still open` | Fixed, or the worker's answer held |
| `Check: 2 found, 1 still open: …` | The two disagree; `reeve waiting` lists it |
| `Check: not checked (…)` | The checker crashed, timed out, hit a usage limit or never ran; `reeve waiting` lists it |
| `Check: 2 found, the fixes not checked (…)` | The same, after a first check that did run |

## Limits

- Claude workers only: `--check FILE` with another agent is refused, and in a project with checks on such a worker starts with a warning and is not checked.
- A `reeve handoff` successor takes over the check and the task of the worker it follows; one that isn't Claude goes unchecked, with a warning.
- For a one-off, `/code-review` or a line in the prompt ("review your branch against docs/check.md first") needs nothing from reeve. [bench/FINDINGS.md](../bench/FINDINGS.md) compares them.
