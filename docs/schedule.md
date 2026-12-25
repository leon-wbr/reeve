# Scheduled workers

`reeve schedule` starts a named worker at a set time (macOS only; [Linux](#linux) has a crontab line). launchd keeps the time, so reeve runs no daemon, and each schedule's LaunchAgent is its only record.

```sh
reeve schedule add intake --at 08:30 --days mon-fri --cwd ~/work --prompt-file ~/.config/reeve/briefs/intake.md -- --permission-mode auto
reeve schedule ls           # next start, and how the last run ended
reeve schedule run intake   # start one now, through launchd
reeve schedule rm intake    # unload it and delete its LaunchAgent
```

Each start is an ordinary worker named after the day, such as `intake-1228`, so `reeve ls`, `watch`, `report` and `waiting` work as usual. What follows `--` goes to the agent (Claude Code, or `--agent codex`), and the prompt file is read at each start. To change a schedule, remove it and add it again.

Claude Code's own `/loop` and cron tools live inside an open session, `/schedule` runs in the cloud without your files, and the desktop app's local tasks run only while that app is open.

## When it starts

- **Once a day.** A day gets one automatic start, and none while the schedule's last worker is still working or blocked. `reeve schedule ls` shows a skipped start. `reeve schedule run` doesn't use up the day's start; its worker is named `intake-1228-1015`.
- **Asleep at the set time:** it starts when the Mac wakes. If that is on a later day whose own start is still to come, only that one runs.
- **Switched off or logged out at the set time:** launchd skips it, and reeve doesn't make up for it at login; `reeve schedule run` does it by hand.

## When something is wrong

- **A start that fails** (CLI not found or signed out, prompt file missing, folder not trusted) shows in `reeve waiting` as failed, with the reason. Only if reeve itself was moved or deleted can it not say so; `reeve schedule ls` then shows no new run.
- **A permission prompt** stops the worker until you answer it. It shows as blocked in `reeve watch` and `reeve waiting`; `claude agents` opens it. reeve refuses flags that skip permission checks here too.
- **The folder** (`--cwd`) must be one Claude Code trusts: run `claude` there once first.
- **PATH** and variables such as `CLAUDE_CONFIG_DIR` are those of the shell that ran `add`, so add it where `reeve`, the agent CLI, `gh` and `git` all work. Other variables, API keys among them, aren't passed on. While another Claude background session runs, Claude's daemon gives new ones that session's PATH instead.
- **Don't pass `--bare`:** it skips the OAuth sign-in a subscription needs.

## A report-only worker

A worker nobody watches shouldn't push, comment, merge or post. It writes what it would do into its report as numbered proposals with the exact commands, and you say yes or no to each in any session.

For Claude Code, pass deny rules as one argument, `"--disallowedTools=RULE,RULE"`. Deny rules keep permission checks on, so `reeve run` accepts them (it refuses `--settings`, since a settings file can turn the checks off). Keep the `=`: written as two arguments, `--disallowedTools` takes every argument after it as a tool name, the prompt included. Keep the rules in `~/.config/reeve/report-only.txt`, one per line, and pass them as `"--disallowedTools=$(paste -sd, ~/.config/reeve/report-only.txt)"`. A schedule keeps the rules as they were when you added it:

```text
Bash(git push:*)
Bash(gh pr create:*)
Bash(gh pr merge:*)
Bash(gh pr comment:*)
Bash(gh pr review:*)
Bash(gh pr close:*)
Bash(gh issue comment:*)
Bash(gh release create:*)
```

Add the write tools of your MCP servers (Slack sends, Jira transitions), e.g. `mcp__slack__send_message`. `gh api` can write too; deny it unless the brief needs it to read.

Codex has no per-run deny list (its rules in `~/.codex/rules/` apply to every session). A Codex worker started outside Herdr runs `codex exec` in reeve's default `workspace-write` sandbox, where the network is off, so it can't push or post, but it can't read GitHub either. Use Codex for scheduled briefs that need only local files.

## Linux

`reeve schedule` doesn't cover cron or systemd. The crontab line is `30 8 * * 1-5 PATH=… REEVE_ACTOR=schedule reeve run --name intake-$(date +\%m\%d) --cwd … --prompt-file … -- …`. `REEVE_ACTOR=schedule` marks the start in the [event log](events.md) as `schedule`, not `person`, so it doesn't count as your intervention in [metrics.md](metrics.md); `reeve schedule` sets it itself. A start that fails is only in cron's mail.

## Measuring it

A scheduled worker pays off if you act on its report instead of doing the work yourself. For each report, note which proposals you said yes to. Keep it if half or more are accepted and you skip your own manual pass on most days. `reeve stats` counts the scheduled starts on its actors line.
