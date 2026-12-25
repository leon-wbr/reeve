# Events, stats and feedback

reeve keeps a record of what it does, so the field metrics in [metrics.md](metrics.md) can be measured from the start. The record stays on your machine (principle 3); nothing is sent anywhere.

```sh
reeve stats [--days N] [--json]
reeve feedback "text" [--with-paths] [--open]
```

## The event log

Every reeve command appends one JSON line to `~/.local/state/reeve/events.jsonl` (or `$XDG_STATE_HOME/reeve/events.jsonl`, or the file named by `REEVE_EVENTS`; `REEVE_EVENTS=/dev/null` turns it off). Each line is one `write` to a file opened for appending, so concurrent commands never mix their lines. If the log can't be written, reeve warns and the command runs as usual. Past 32 MB the log moves to `events.jsonl.1`, replacing the one there, and a new one starts.

| Field | Meaning |
| --- | --- |
| `ts` | When the command started, in ms since the epoch |
| `version` | reeve's version |
| `command` | The subcommand, e.g. `ls`, `heavy`, `sandbox down`; never its arguments |
| `worker` | The named worker, for `run --name`, `report` and `heavy stop` (the one that stopped it) |
| `label` | A heavy command's `--label`, else only its program's name (for `heavy stop`, the stopped run's); or a sandbox name |
| `exit` | reeve's exit code; missing for a nested `reeve heavy`, which replaces itself with its command |
| `error` | A fixed kind such as `no_worker`, `worker_gone`, `timeout`, `usage`, `herdr`, `remote_unreachable`, `remote_timeout`, `box_invalid`; never the message |
| `ms` | How long the command took |
| `heavy_wait_ms`, `heavy_run_ms` | Time in the heavy queue, and the command's run time, without any pause for an exclusive run |
| `heavy_limit_ms`, `timed_out` | A heavy command's time limit, and `true` if it was stopped for reaching it |
| `heavy_unfollowed` | `true` if a heavy job ended with nobody following it (its caller was killed); the job's runner logs it, with the `worker` it told |
| `handoff_ms` | From `reeve run --name` until the new worker's agent is up |
| `mismatch` | For a `registry_mismatch` event, e.g. `registry=idle claude=blocked` |
| `actor`, `agent` | `agent` or `person`, from the variables agent CLIs set (`CLAUDECODE`, `CODEX_SANDBOX`, `AI_AGENT`); `agent` names a known one, or says `other`. `schedule` when no agent is set and `REEVE_ACTOR=schedule` is, as a launchd or cron job sets it ([schedule.md](schedule.md)) |

`reeve ls` also looks each Claude worker up by name in `claude agents --json`, and logs a `registry_mismatch` event when that starts to disagree with what its Herdr pane or registered session id says; `mismatches.json` beside the log keeps what was logged, so a lasting disagreement is logged once. No other command compares, since each look starts a Claude process; so counts from before December 2026, when the session-start brief and `reeve watch` did too, are higher. The count tells whether `workers.json` and the per-pane probes can give way to `claude agents`. Codex has no machine-readable session list, so Codex workers log none.

**The privacy rule:** the log never holds prompt text, file contents, report text, command arguments, error messages or environment values.

## `reeve stats`

Sums up the last 7 days (or `--days N`): commands; workers started, failed starts, and how many of the started ones are done, gone or still running now; heavy runs with wait and run time at p50 and p90; handoff latency; errors by kind; the split between people and agents; and `registry_mismatch` events by what differed. `--json` prints the same as JSON.

## `reeve feedback`

For when reeve itself gets in the way. It works in three steps:

1. **It saves the note** to `~/.local/state/reeve/feedback/<time>.md`, with reeve's version, the OS and the last 20 events. Paths in the events are replaced with `<path>` unless you pass `--with-paths`.
2. **It offers to post it**, and never posts without a yes:
   - in a terminal with `gh` signed in, it shows the exact issue (repo, title, body) and asks before running `gh issue create`;
   - run by an agent or a script (no terminal), it prints the ready issue and the `gh` command, so the agent can offer to post it through `gh` or a GitHub MCP, and does so only with your OK.
3. **Otherwise you post it yourself:** it prints the prefilled new-issue URL for `leon-wbr/reeve`; `--open` opens it in the browser (`$BROWSER`, else `open` or `xdg-open`). A long note is cut to fit the URL and points to the saved file.

## Later

- Export to your own collector over OpenTelemetry, opt-in, as Claude Code does. The fields map to OpenTelemetry events as they are.
- Record which worker ran a command, so sessions per item and restarts can be counted.
