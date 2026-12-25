# reeve

A small local CLI for running several coding agents (Claude Code or Codex) side by side on one machine. Three things work today:

- **A queue for heavy commands.** `reeve heavy -- cargo test` waits for a free slot and enough free memory, so parallel agents take turns on test suites, builds and installs instead of running them all at once, and the job survives its caller's shell being killed (`reeve heavy slots 3` or `auto` changes the count for the whole queue at once, `--priority low` lets benchmarks yield to everything else, `--lock KEY` serves the rare resource that can't be shared, and `--exclusive` pauses every other run for one that needs the machine to itself) ([docs/heavy.md](docs/heavy.md)).
- **Named workers with reports.** `reeve run --name NAME -- "PROMPT"` starts an agent that outlives your session and writes its report to a known file. `reeve ls`, `reeve watch` and `reeve report` follow it from any session, later ones included.
- **Handoff before the context runs out.** A hook tells a session when it passes its context threshold, and `reeve handoff` starts a named successor with its notes and the list of running workers.

Around those: messages to workers, Docker sandboxes for unattended work, a message box for other machines, and a setup that teaches Claude Code and Codex when to use reeve.

> Status: early. Tracking each request as an item until it meets the project's definition of done is where reeve is going ([below](#where-its-going)); none of that exists yet.

```console
$ git clone https://github.com/leon-wbr/reeve && cd reeve && cargo install --path .
…
   Installed package `reeve v0.1.0 (/home/you/reeve)` (executable `reeve`)

$ reeve run --name summary -- "Summarise ./README.md in two sentences. The report is just those two sentences."
reeve: worker summary is starting; its report goes to ~/.local/state/reeve/reports/summary.md
reeve: follow it with `reeve watch summary` (Claude Code: the Monitor tool, timeout_ms 1800000, re-armed when it expires; elsewhere a background shell). It prints a line only when something needs you, saying what to do: done, read the report (its tab closes by itself); idle for a while, read `claude logs summary`: nothing if it waits on its own job, else nudge it with `reeve send summary "TEXT"`, let it carry on, or ask the user; blocked, answer it with `claude attach d38de0ff` if you can, else ask the user.

$ reeve ls
NAME     STATE     AGENT   BACKEND  AGE  CWD
summary  done      claude  bg        7s  ~/reeve

$ reeve report summary
reeve is a small local CLI for running several coding agents side by side on one machine. It queues heavy commands so agents take turns, runs named workers that leave reports, and hands a session off to a successor before its context runs out.

$ reeve setup claude
backed up ~/.claude/settings.json to ~/.claude/settings.json.reeve-1793022575.bak
wrote ~/.claude/settings.json: hooks `reeve ls --brief` (session start), `reeve hook context` (prompts, tool calls and auto mode denials) and `reeve hook background` (Bash calls)
wrote ~/.claude/settings.json: allows reeve's own subcommands, which auto mode's classifier then skips
wrote ~/.claude/skills/reeve/SKILL.md
`reeve setup claude --remove` takes it all out again
```

Claude Code starts a background session only in a folder it trusts. In a fresh clone, run `claude` there once and accept the trust prompt first; otherwise `reeve run` fails with Claude Code's reason. A worker in a Herdr tab shows that prompt there and is blocked until it is answered; with `-w`, which Claude refuses in such a folder, reeve opens the prompt with a plain `claude` first and starts the worker once it's answered. Claude never remembers trust for your home folder, so for a worker there reeve answers the prompt itself. `reeve doctor` checks the install.

`reeve setup claude` touches only those two files. One hook prints a line about your workers at the start of each Claude Code session, and nothing when there are none; in a named worker it also says to follow its inbox. Another shows a worker the messages sent to it, and tells a session once it has used more context than its handoff threshold: 35% of the window the session ends at, or `REEVE_HANDOFF_PERCENT`, or else `handoff_percent` in `~/.config/reeve/config.json`. That window is the one a Codex rollout names; for Claude it is the auto-compact window, from `CLAUDE_CODE_AUTO_COMPACT_WINDOW`, else `autoCompactWindow` in Claude Code's user settings, else the default for the transcript's model in a table in `src/context.rs` (400K for current Opus, Sonnet and Fable; 200K for a model it doesn't know). `REEVE_HANDOFF_TOKENS`, or else `handoff_tokens`, sets a token count instead. Either way the threshold stays below 75% of the window and 50K before its end, so the handoff lands before Claude Code compacts, 33K before the end. `REEVE_HANDOFF=off`, or else `"handoff": false` in that config file, turns the context check off, so sessions auto-compact instead of handing off; `REEVE_HANDOFF=on` beats the config. A third sends any Bash call that starts with `reeve heavy` to the background, so a wait for a slot never blocks the session. When auto mode's classifier denies a worker an action, a fourth tells the worker's starter in its inbox, with the command and an allow rule that would let it through; `reeve doctor` suggests such rules for publishing but never writes them. The allow rules (`Bash(reeve ls:*)`, `Bash(reeve run:*)` and the like) let sessions run reeve's own bookkeeping without a prompt. They leave out `reeve heavy`, which runs any command. On the host, `reeve run` and `reeve handoff` refuse agent flags that skip permission checks, such as `--dangerously-skip-permissions`; `reeve run --sandbox` is the place for those. The skill stub says when to use reeve (heavy commands, long or parallel work as named workers, handoffs when a context check says so) and points agents at `reeve --skill`, the manual in [docs/skill.md](docs/skill.md); it carries no command syntax, so it can't go stale while the binary always prints the current manual. `--claude-md` also adds a two-line marked block to `~/.claude/CLAUDE.md` (under `CLAUDE_CONFIG_DIR` when set) that says reeve is installed and names the `reeve` skill, so every session knows reeve is there; setup never touches text outside its markers.

For Codex, `reeve setup codex` does the same with Codex's hooks, skills and rules, and `reeve run --agent codex` starts a Codex worker; [docs/codex.md](docs/codex.md) says what differs.

`reeve run --agent opencode` and `--agent pi` start OpenCode and Pi workers in Herdr, on a free OpenRouter model by default, for cheap, simple, well-specified tasks; [docs/opencode-pi.md](docs/opencode-pi.md) covers the key and the differences.

## Commands

- `reeve run`: start an agent, in the foreground or the background, on the host or in a sandbox; `--name` makes it a worker any session can find, and `--cwd DIR` starts it in its project, `--worktree` in its own git worktree, branched from the remote's default branch fetched first (the local HEAD instead when there is no remote or the fetch fails, with a warning) and `--agent codex`, `opencode` or `pi` as that agent. `--prompt-file FILE` (`-` for stdin) passes a prompt that no shell sees, so its backticks, `$` and quotes stay text. Inside Herdr a worker gets its own tab, where you can see and answer it, in the workspace named after its project (the main checkout of `--cwd`, or `--cwd` outside git), which reeve creates unfocused when it is missing and Herdr closes with its last tab. There `--bg` is refused unless you pass `--force`, which skips reeve's safety checks; elsewhere a worker is a background session.
- `reeve run --check FILE`, or a project in the config: a fresh agent that can only read checks a finished worker's result against your checklist, and its findings go back to the worker before the report reaches you ([docs/check.md](docs/check.md)).
- `reeve ls`, `reeve watch`, `reeve report`, `reeve close`, `reeve rm`: list named workers (a finished one whose agent is gone drops out 12 hours after it finished; `reeve ls --all` lists every one), print a line each time one is done, blocked or gone, or idle without a report or a `reeve heavy` job or background task of its own for 10 minutes (at once when its tab ends on a usage limit or an API error, which `reeve ls` shows too; a usage limit with its reset time, and even while a `reeve heavy` job of its own runs), with the next step (`--verbose` prints every change), print its report, close a finished one's tab (or stop its background process) and its clean, pushed worktree, drop a gone one from the list. A worktree that holds git-ignored data `git status` doesn't show (a PR body, datasets, a local database; not build output or caches such as `node_modules/`, `target/` or `.cache/`, nor copies of the main checkout's files) is kept and the data listed with its sizes, and so is one another live worker, such as a successor, works in. This holds for `close`, closing done workers by themselves and closing a predecessor after a handoff. `reeve close NAME --preserve` closes the tab and keeps the worktree, and without the flag it goes once that data is removed.
- Closing done workers: reeve closes a worker as `reeve close` would, 2 minutes after it wrote its report and went idle (`REEVE_CLOSE_GRACE` sets the seconds), once its report has reached the session that started it. A process `reeve run` leaves behind does it, so nobody has to watch; `reeve ls` and `reeve watch` do it too. Unread messages, a heavy job in its own worktree, working on after its report, or `reeve run --keep-open` keep it open (a `reeve handoff` successor is kept open too), and `REEVE_AUTO_CLOSE=0` turns it off.
- Nudging after a network error: the same process, while its worker has no report, sees it stop at its prompt on an API error (not a usage limit) and, once the agent's API host answers a TCP connect again (`api.anthropic.com`, `chatgpt.com` or `openrouter.ai`; `REEVE_NET_CHECK=HOST:PORT` overrides it), types a line into its tab that tells it to retry the call that failed (into the tab, since a Claude worker's inbox Monitor may have expired during the outage). It does so at most three times, five minutes apart, and counts from one again an hour after the last nudge. A worker started with `--keep-open`, or with `REEVE_AUTO_CLOSE=0`, has no such process.
- `reeve schedule add NAME --at HH:MM [--days mon-fri] --prompt-file FILE [-- ARGS]`, `ls`, `run`, `rm`: start a named worker at a set time, through launchd (macOS; [docs/schedule.md](docs/schedule.md)).
- `reeve hop --ssid NAME [--keychain ITEM] [--home SSID] [--delay 30] [--cap 180] -- CMD`: on a Mac with one Wi-Fi radio, join another network (a router being set up, a device's access point), run CMD there, and always rejoin home: after CMD, when CMD fails or runs past `--cap` seconds, on Ctrl-C, SIGTERM or SIGHUP, and, through a detached guard, when the hop itself is killed. It waits `--delay` seconds first, so the agent's turn that started it can end, and returns once the API answers again. Passwords come from Keychain items (`security add-generic-password -s ITEM -w`) and go only to `networksetup`; without `--keychain`, macOS must know the network. When the guard has to step in for a worker, it tells the worker in its inbox, which wakes it. Run it in the background (`run_in_background`), since the agent is offline while it runs.
- `reeve handoff`: hand off to a successor started as a named worker. Inside Herdr `--bg` is refused here too, unless you pass `--force`.
- `reeve waiting`: what waits on you (blocked workers, and partial, failed or lost work from the last two days), then what runs and what finished lately. A session that handed off drops out once its successor is listed, and so does a worker you closed with `reeve close`; its report stays. It is worked out from reeve's records each time, so nothing piles up, and its output is capped at 2,500 characters. Your own sessions, and successors they hand off to, see its first part at start; other workers don't. `--json` prints the three lists for a script, and `--html PATH` writes them as a page that reloads itself; with `--follow` reeve keeps rewriting it whenever something changes.
- `reeve usage [--json] [--agent claude|codex] [--max [AGENT=]PERCENT]... [--window weekly|session|all]`: one line per agent CLI with its plan and the share of the plan limits it has used (Claude: weekly; Codex: 5-hour and weekly), when each resets and when the CLI reported it, or `unknown` and why; a window a provider doesn't have is left out. `--max` exits 1 when a checked window is over PERCENT, so a coordinator can stop starting workers before a cap; it checks the weekly window unless `--window session` (the 5-hour one, skipped for providers without it) or `all`. Repeat it with a provider prefix for separate limits: `--max claude=65 --max codex=90`; a bare number applies to every provider. Codex is asked through its own `codex app-server` (`account/rateLimits/read`, what its `/status` shows). Claude Code shows `/usage` only inside a session, but hands its statusline command the same `rate_limits`: add `echo "$input" | reeve usage record` to your statusline script, and `reeve usage` reads what it kept (`REEVE_CLAUDE_USAGE` points it at another file in the same shape). The Claude numbers are as old as the last statusline refresh and are marked stale after 15 minutes. The statusline carries no plan, so Claude's comes from Claude Code's own account file (`~/.claude.json`, or under `CLAUDE_CONFIG_DIR`); Codex's from the same app-server answer. With an OpenRouter key (`OPENROUTER_API_KEY`, else a literal `key` or a `key_command` under `openrouter` in `~/.config/reeve/config.json`, else on macOS the Keychain item `openrouter-api-key`; see [docs/opencode-pi.md](docs/opencode-pi.md)), it adds one `openrouter` row for the key, naming its source (`via env`, `via config`, `via command` or `via keychain`): its tier as the plan (`free tier` or `credits`), free-model requests today (resetting at 00:00 UTC) and credit spend this month against the key limit, or `unknown` and why when the read fails; no key, no row, and `--max` with `--window all` checks that daily and monthly share too. `reeve run --name` refuses a worker whose harness is spent (see [docs/codex.md](docs/codex.md)).
- `reeve send NAME "TEXT"`, `reeve inbox --follow`: send a named worker here a message; the worker follows its inbox in a Monitor, or sees new messages at its next prompt or tool call ([docs/remotes.md](docs/remotes.md#workers-here)).
- `reeve remote`, `reeve send NAME@REMOTE`, `reeve inbox`: a plain message box on any machine you can ssh to, with a queue for when the connection drops ([docs/remotes.md](docs/remotes.md)).
- `reeve sandbox`: build, list, use and remove sandboxes.
- `reeve heavy`: queue builds and test suites so agents take turns ([docs/heavy.md](docs/heavy.md)).
- `reeve stats`: sum up reeve's local event log ([docs/events.md](docs/events.md)).
- `reeve usage`: the Claude Code and Codex plan windows, an OpenRouter row when a key is available, and one row per allowance in the ledger below. `reeve allowance` lists expiring budgets with the pace to use them up, planned spends and anchor drifts; `reeve allowance anchor NAME USD` records a dashboard balance and `reeve allowance plan NAME WHAT USD` a planned spend ([docs/allowances.md](docs/allowances.md)).
- `reeve feedback "text"`: save a note about reeve itself and offer to post it as an issue ([docs/events.md](docs/events.md)).
- `reeve setup claude [--claude-md] [--check] [--remove]`: add, check or remove the hooks, the allow rules, the skill stub and, with `--claude-md`, the CLAUDE.md block.
- `reeve setup codex [--agents-md] [--check] [--remove]`: the same for Codex ([docs/codex.md](docs/codex.md)).
- `reeve --skill`: print the manual for agents; `reeve --skill workers` prints its part on named workers ([docs/skill-workers.md](docs/skill-workers.md)).
- `reeve update [--dry-run]`: upgrade reeve itself and Claude Code, Codex, OpenCode and Pi. Each agent CLI is upgraded with whatever installed it (a Homebrew cask or formula, global npm, or `claude update` for Claude's own installer), through `reeve heavy`, and print the versions before and after. A CLI whose `--version` fails after the upgrade is reinstalled once (`brew reinstall`, npm again); if it still fails, `update` exits non-zero with the command that fixes it. It tells the install from where the executable on PATH really lives, leaves one it doesn't know alone, and skips an agent while a worker of it is still starting. reeve records the checkout it was built in: `update` fetches it and, if the installed commit lacks commits of `origin/<default branch>`, builds that commit from a detached worktree at `<checkout>/.claude/worktrees/install-main` (never touching the checkout's own working tree), installs it with `cargo install --path` through `reeve heavy`, and prints the version before and after; a build without a git checkout (crates.io, tarball) is skipped with a message. To run it on a schedule, use cron or launchd with a PATH that finds reeve, the CLIs and their installer, e.g. the crontab line `0 9 * * * PATH=$HOME/.local/bin:/opt/homebrew/bin:/usr/bin:/bin reeve update`.
- `reeve doctor`: check PATH, the setup's version, the state dir, the agent CLIs and gone workers, and warn when the installed build is behind `origin` (as last fetched).
- `reeve --version`: the package version with the build's commit and date, `-dirty` after the commit if the tree had changes, e.g. `reeve 0.1.0 (271c42c 2026-10-31)`; a build outside a git checkout prints just `reeve 0.1.0`.

## The benchmark

The benchmark is a separate binary, `reeve-bench`, in [crates/reeve-bench](crates/reeve-bench), so `cargo install --path .` installs only reeve. Build both with `cargo build --workspace`, or install it with `cargo install --path crates/reeve-bench`; it looks for `reeve` beside itself. `reeve-bench entry` runs fresh sessions on four cases and reports whether each chose well, which can mean not using reeve. `reeve-bench --help` lists the rest; the scenarios and results are in [bench/](bench/).

## Where it's going

None of this section exists yet.

### What it is for

A developer working across many repositories hands out many small jobs at once: rebase these PRs, merge that one when CI is green, fix the failing check over there, pick up this ticket, research that and write it up. reeve is meant to turn each request into an item, give it to an agent, and keep it open until it is done by the rules set for that project. The aim is that every question you get is a real decision, never one about the tool's own trouble.

It started as a rewrite of the author's own orchestrator built on Claude Code, which failed about one agent start in four and asked 100–150 questions a day. The numbers are in [docs/metrics.md](docs/metrics.md).

### Optional by design

Only the core is fixed: items, agents, and a check for done. Everything around it can be swapped or left out:

- **Where items live:** local by default. Jira or GitHub Issues are meant to plug in the same way.
- **How you see them:** a terminal command, a TUI, or something else entirely.
- **What done means:** set per project. It could be a merged PR, a pushed branch, a written page or your own sign-off.
- **The pipeline:** by default a request goes to an agent and the result comes back to you. You can add steps, for example something that sharpens the prompt first or a reviewer that checks the result.

Nothing is written to a shared tracker, chat or PR unless you set it up to be. Coworkers see what you choose to share.

### Why not just Claude Code?

Plain Claude Code is strong and is the main thing reeve has to beat. It runs sessions in the background and keeps them alive. Its agent view groups them into "needs input" and "ready for review", with PR status, and its worktrees keep them apart. Hooks can stop a session from finishing before a check passes, and `/loop` and scheduled tasks can watch a PR.

Today reeve adds the heavy queue that parallel workers share, reports in a known place, and handoff to a named successor, for Claude Code and Codex alike. What is still missing is everything that has to outlive a single session:

- an item that stays open across sessions, restarts and days, and reopens if its work regresses;
- one queue of decisions across repositories that persists, each with options and a recommendation;
- per-project rules for done and for automation, with a record of what each rule did;
- pipelines put together from the native pieces (subagents, skills, review commands), set per project.

reeve builds only those, and is meant to be measured against plain Claude Code and other setups before any feature ships.

### Words used here

- **Item:** one request, tracked until done.
- **Done:** whatever the project's rule says finishes an item.
- **Pipeline:** the steps an item passes through, from request to result.
- **Rule:** a standing automation, such as "merge once CI is green".

## Other tools (as of October 2026)

| Tool | Strong at | Gap for this use |
| --- | --- | --- |
| Claude Code agent view | Many local sessions, grouped by what needs you, with PR status | No item that lives beyond its session |
| Claude Projects | A coordinator with threads that close when their PR merges | Cloud-first; needs the GitHub App |
| Codex app and CLI | Local and cloud tasks, an inbox of results | No tracking across repositories with your own rules |
| Conductor | A checks → PR → merge lane per workspace; runs Claude Code and Codex | No decision list or rules across workspaces |
| Gas Town | A durable record of work across many agents | Heavyweight; many agents in tmux |
| Claude Squad, Superset, cmux | Managing many agent terminals | No tracking to done |

## Documents

- [PHILOSOPHY.md](PHILOSOPHY.md)
- [CONTRIBUTING.md](CONTRIBUTING.md)
- [docs/use-cases/](docs/use-cases/)
- [docs/metrics.md](docs/metrics.md)
- [docs/events.md](docs/events.md)
- [docs/allowances.md](docs/allowances.md)
- [docs/check.md](docs/check.md)
- [docs/codex.md](docs/codex.md)
- [docs/opencode-pi.md](docs/opencode-pi.md)
- [docs/remotes.md](docs/remotes.md)
- [docs/schedule.md](docs/schedule.md)

## License

MIT; see [LICENSE](LICENSE).
