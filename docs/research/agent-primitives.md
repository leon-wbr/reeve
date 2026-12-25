# What agents use of reeve, and what could go

The question: is part of reeve's complexity in things we think help agents, and could agents work with simpler primitives? This measures what agents called on one machine, what each part costs in code and in text agents read, and ranks what could be dropped or folded.

## Method

- **Window:** 3 Dec 2026 00:00 to 9 Dec 2026 18:59 local time, 6.8 days, one machine, reeve 0.1.0.
- **Typed calls:** every `reeve …` in a Bash or Monitor tool call in the Claude Code transcripts of the window (818 transcripts, subagents included; 644 called reeve at least once). `bench/field/primitives.py` parses the command line, so a subcommand named inside a quoted prompt doesn't count. It prints counts only. The first version missed calls after `until`, `if`, `do`, `!` and other shell words. Counted again on 22 December for the same window, over the transcripts that still existed (530 of the 644 that called reeve), the corrected script finds 12,215 typed calls where the first finds 11,992, 1.9% more: `heavy ls` 6%, `send` 4.6%, `ls` 2.5%, `run` and `heavy stop` 1.9%, `inbox show` 1.8%, `close` 1.3%, and all others within ten calls. The tables keep the first counts, so read them as lower bounds; no rank and no "never typed" entry changes by it.
- **Events:** the event log ([events.md](../events.md)) for the same window. One event per reeve process that ended, so a loop counts every pass, and a `watch` or `inbox --follow` that a Monitor timeout kills logs nothing. Hooks and `usage record` are not logged.
- **Confusion:** `--help` lookups and invented names in typed calls; `usage` errors (a command line that didn't parse) and non-zero exits in events; a retry is the same subcommand typed again right after it failed.
- **Tokens:** the input tokens `claude -p` reports for each text on Claude Fable 5.2, less those of a one-token prompt, with no tools, hooks or CLAUDE.md loaded. The sections of the manual add up to 1,975 against 1,981 for the whole.
- **Lines:** `src/*.rs` split at `#[cfg(test)]` into code and inline tests, plus `tests/*.rs`.

Not covered: Codex sessions (their transcripts weren't read; the events hold them), and what a person or launchd runs outside an agent, which the events show to be small (149 `send`, 4 `ls`, out of 55,060 events).

## What agents call

| Command | Typed calls | Transcripts | Events | `--help` | Didn't parse | Exit not 0 | Retries | Flags typed |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `heavy -- CMD` | 3,580 | 438 | 3,898 | 185 | 44 | 1,267 (the command's own) | 20 | `--label` 3,087, `--timeout` 1,499, `--priority` 961, `--lock` 685, `--exclusive` 161 |
| `inbox --follow` | 1,790 | | | | | | | all in a Monitor |
| `inbox` | 425 | 633 with the row above | 7,125 | 114 | 9 | 9 | 3 | `--from` 21, `--to` 14, `--all` 13, `--unanswered` 10 |
| `send` | 2,127 | 312 | 2,722 | 22 | | 71 (`no_worker`) | 9 | `--from` 28, `--reply-to` 8 |
| `heavy ls` | 1,661 | 302 | 28,886 | 9 | | | 5 | |
| `watch` | 558 | 40 | 149 | 1 | 1 | 2 | | `--stall` 60; 556 in a Monitor |
| `report` | 548 | 185 | 613 | 1 | | 49 (`no_report` 33) | 13 | |
| `close` | 540 | 39 | 626 | 3 | 2 | 12 | 3 | `--preserve` 34 |
| `inbox show` | 524 | 154 | 1,032 | 1 | | 8 | 4 | |
| `run` | 502 | 42 | 564 | 11 | 1 | 9 | 1 | `--name` 491, `--cwd` 491, `--prompt-file` 328, `--agent` 3, `--keep-open` 2; after `--`: `--permission-mode` 168, `-w` 144, `--model` 115 |
| `ls` | 457 | 205 | 2,159 | 5 | 12 | 12 | 2 | `--all` 50 |
| `--skill` | 259 | 250 | 261 | | | | | |
| `heavy stop` | 223 | 82 | 389 | 5 | | 9 | 5 | |
| `heavy follow` | 89 | 65 | 64 | 14 | | 43 (the job's own; 25 reeve errors) | | |
| `usage` | 87 | 22 | 323 | | | | | none; 46 in a Monitor loop |
| `handoff` | 78 | 71 | 75 | 7 | 1 | 1 | 1 | `--name` 71, `--notes` 71, `--pane` 1 |
| `heavy slots` | 54 | 12 | 48 | 2 | | | | |
| `rm` | 33 | 11 | 43 | 1 | 3 | 8 | 3 | |
| `remote sync` | 17 | 4 | 27 | | | | | |
| `waiting` | 12 | 11 | 12 | | 1 | 1 | | |
| `wait` | 8 | 5 | 5 | 3 | 1 | 5 | | `--timeout` 1 |
| `inbox done` | 7 | 6 | 7 | | | 5 | | |
| `remote ls`, `remote check` | 6 | 4 | 5 | 1 | | | | |
| `update`, `stats`, `doctor`, `feedback`, `setup codex` | 8 | 7 | 6 | 1 | | | | `setup codex --check` 1 |
| `ls --brief` (the session-start hook) | | | 736 | | | | | |

Reeve's own background commands in the events: `start` 648, `autoclose` 528, `tidy` 71, and 4,028 `registry_mismatch` records.

**Never typed in the window:** `pr`, every `sandbox` command and `run --sandbox` (no `sandbox` event since the log began on 26 Oct), `remote add`, `remote init`, `remote rm`, `usage --max`, `--json`, `--agent` and `--window`, `waiting --json` and `--html`, `watch --verbose`, `send --ttl`, `run --worktree`, `--bg`, `--pane` and `--force`, `handoff --bg`, `--force` and `--agent`, and `heavy --slots`, `--min-free`, `--min-disk` and `--express`.

**Invented:** `peek` 5, `wait-any` 1, `wait-heavy` 1, `brief` 1; `ls --json` 9, `heavy ls --all` 8, `heavy --cwd` 6, `inbox --show` 3, and one each of `heavy ls --json`, `heavy ls --running`, `inbox --unread`, `watch --once`, `waiting --all`.

What stands out:

- **Thirteen commands carry the work.** `heavy`, `inbox --follow`, `inbox`, `send`, `heavy ls`, `watch`, `report`, `close`, `inbox show`, `run`, `ls`, `--skill` and `heavy stop` are 97% of the 13,593 typed calls.
- **Agents read `--help` more than the manual.** 412 `--help` lookups against 259 reads of `reeve --skill`. `heavy --help` alone was read 185 times (about 900 tokens each) and `inbox --help` 114 times, a quarter of all plain `inbox` calls.
- **`heavy ls` is polled.** 1,661 typed calls became 28,886 runs: agents wait for a job with `until ! reeve heavy ls | grep LABEL` loops, though `reeve heavy` already ends with the job and `heavy follow` exists (89 calls, 14 of them `--help`, 25 errors). Three of the four invented names are "wait for" or "look at".
- **`wait` doesn't work for anyone.** 8 typed calls, 5 events, all 5 failed; `watch NAME` does the same job and is used 558 times.
- **The manual is loaded in two steps.** 245 calls of the `reeve` skill returned a stub that says to run `reeve --skill`, which then ran 259 times.
- **Briefs restate the manual.** Of 701 worker briefs in the window, 459 name `reeve heavy`, 205 `reeve send` and 152 `reeve report`.

## What it costs

### Text agents read

| Text | Tokens | Read |
| --- | ---: | --- |
| The manual, `reeve --skill` | 1,981 | 259 times, by 250 of 818 transcripts |
| … its "Named workers" section | 1,043 | 42 transcripts started a worker |
| … "Heavy commands" | 342 | 438 transcripts ran `heavy` |
| … "Messages" | 161 | |
| … "Handoffs" | 158 | 71 transcripts handed off |
| … the opening | 113 | |
| … "Sandbox" | 89 | never used |
| … "When reeve gets in the way" | 69 | `feedback` 1, `doctor` 1 |
| Skill description | 78 | every session |
| CLAUDE.md block | 41 | every session |
| Session-start brief (53 workers; capped at 1,000 characters) | 224 | 736 session starts |
| Worker start hint | 110 | every worker session |
| Report suffix on a worker's prompt | 120 | every worker |
| Skill stub | 125 | 245 times |
| "Context check" line | 108 | past the threshold only |

A worker session reads about 570 tokens of reeve's text before it does anything, and 2,100 more once it loads the skill. The manual's test (`the_manual_for_agents_stays_under_1200_tokens`) counts four characters to a token; the manual is 5,192 characters and measures 1,981 tokens, 2.6 characters to a token, so it is 65% over the budget its test names.

### Code

| Part | Code | Inline tests | `tests/` | Typed calls |
| --- | ---: | ---: | ---: | ---: |
| Workers: `run`, `ls`, `report`, `rm` and the state probes (`workers.rs` less the two below, `run.rs`) | 2,060 | 2,048 | 1,852 | 1,540 |
| … `watch` | 290 | | | 558 |
| … `close` and worktree removal, `autoclose.rs` | 640 | 175 | | 540 |
| `heavy` (`heavy.rs`, `sched.rs`, `slots.rs`, `mem.rs`, `background.rs`) | 2,578 | 1,209 | 1,239 | 5,607 |
| Messages here: `send`, `inbox` (`inbox.rs`, `msg.rs`, `push.rs`) | 965 | 541 | | 4,873 |
| Remotes (`remote.rs`, `ssh.rs`, `watch.rs`) | 1,128 | 227 | 934 | 23 |
| The CLI (`lib.rs`) | 1,133 | 179 | | |
| `setup` | 776 | 664 | | 1 |
| Handoff: `handoff.rs` and the context hook | 860 | 668 | | 78 |
| `usage` | 561 | 253 | 159 | 87 |
| `doctor` | 461 | 184 | | 1 |
| `update` | 415 | 279 | | 3 |
| Sandbox (`sandbox.rs`; `sandbox/` and about 120 lines of `lib.rs` and `run.rs` besides) | 354 | 181 | | 0 |
| `waiting` | 325 | 234 | | 12 |
| `feedback` | 264 | 78 | | 1 |
| Events and `stats` | 426 | 268 | 439 | 2 |
| `pr` | 136 | 67 | | 0 |
| All of `src/` and `tests/` | 13,395 | 7,255 | 4,869 | |

The workers row's inline tests cover `watch` and `close` too.

## A smaller set

What an agent needs, going by use, is five verbs and their follow-ups:

| Verb | Commands | Why it stays |
| --- | --- | --- |
| Start | `run --name --cwd [--prompt-file]` | 502 calls; only these three flags are used, with `--agent` 3 and `--keep-open` 2 |
| Queue | `heavy [--label --timeout --priority --lock --exclusive]`, `heavy ls`, `heavy stop` | 5,464 calls; every flag listed has over 150 uses |
| Talk | `send`, `inbox --follow` | 3,917 calls |
| Follow | `watch NAME`, `report NAME`, `ls` | 1,563 calls |
| End | `close`, `handoff --name --notes` | 618 calls |

Everything else is either reeve's own plumbing (`start`, `autoclose`, `tidy`, the hooks), a tool for the person (`waiting`, `usage`, `stats`, `doctor`, `update`, `setup`, `feedback`), or one of the candidates below.

## Recommendations

Ranked by what they save against what they risk. Parts with real use stay. The status is that of 22 December.

| # | Change | Saves | Risk | Status |
| --- | --- | --- | --- | --- |
| 1 | Split the manual: `reeve --skill` keeps the opening, heavy, messages, the report and handoffs; the "Named workers" section moves to `reeve --skill workers`, named in one line. Drop "Sandbox", the `NAME@REMOTE` sentence and the flags nobody passes (`--force`, `--bg`, `--worktree`, `usage --max`) | About 1,200 of 1,981 tokens for the at least 208 of 250 reading transcripts that start no worker; about 150 for the rest | Low. A session that starts its first worker reads one more text | Done, #113 |
| 2 | Write the manual into the skill file itself, as `setup` already rewrites the stub per version | A tool call and 125 tokens per reading session (245 in the window) | Low. A stale file after an upgrade, which `setup --check` already reports | Open |
| 3 | Take the sandbox out of the binary: `run --sandbox`, `sandbox build`, `ls`, `exec`, `down` and seven options | About 650 lines with tests, 89 manual tokens, seven options in `run --help` | Low to medium. No use in six weeks of events, but it is the only isolation reeve offers; it could live on as a script in `sandbox/` | Decided against: the sandbox stays (#114) |
| 4 | Drop the session-start worker list for workers with their own task; keep it for the user's sessions, as the waiting list already is | Up to 224 tokens per worker start, 564 in the window | Low | Open |
| 5 | Remove `heavy --slots`, `--min-free`, `--min-disk` and `--express` as flags and keep their env vars and `heavy slots` | About a quarter of the `heavy --help` text, read 185 times; about 30 lines | Low. Never passed by an agent | Open |
| 6 | Remove `wait`, and point the manual's "gone" line at `watch` | About 40 lines, one command | Low. 5 of 5 runs failed | Done, #115 |
| 7 | Remove `pr` and its sentence in the manual | 203 lines, about 40 tokens | Low to medium. 0 uses in the window, 11 since 26 Oct; it exists for a denial that may come back | Done, #115 |
| 8 | Say in the manual and in `heavy --help` that a backgrounded `reeve heavy` ends with its job, so nothing needs polling; let `heavy follow` take a label | Most of 27,000 `heavy ls` runs a week; no lines | Low. Adds a sentence | Open |
| 9 | Fix the manual's token test to count 2.6 characters to a token | Nothing; it makes the budget true | None | Done, #113 |
| 10 | Decide on remotes: 2,289 lines with tests for 23 typed calls, the most code per call in the repo | Up to 2,289 lines if they move out of the core | High. In use, if rarely; not a cut to make from counts alone | Open |
| 11 | End the `registry_mismatch` experiment: 4,028 records in the window answer whether `workers.json` and `claude agents` agree | About 100 lines and 7% of the event log | Low. Needs the answer read first | Open |

Not recommended: touching `inbox show` (524 calls), `heavy stop` (223), `close --preserve` (34), `ls --all` (50), `heavy follow` or `heavy slots`. They are used.

## Open questions

- Why `inbox show` runs 524 times when the follow line already carries 4,000 characters of a message. The counts don't say; a sample of transcripts would.
- Whether the `--help` lookups are a fault of the manual or simply how agents prefer to learn a flag. If the second, the manual can shrink further and `--help` texts are the place to spend words.
