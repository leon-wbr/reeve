# OpenCode and Pi workers

reeve can start [OpenCode](https://opencode.ai) and [Pi](https://pi.dev) as named workers, by default on one of OpenRouter's free models. Use them for cheap, simple, well-specified tasks with a check that settles them (a test to make pass, a doc to update). Free models are weaker than Claude or Codex and rate-limited, so keep the task small and the prompt explicit. Written against opencode 1.19 and pi 1.6.

```sh
reeve run --name NAME --cwd DIR --agent opencode -- "PROMPT"
reeve run --name NAME --cwd DIR --agent pi --worktree -- --model openrouter/google/gemma-4-31b-it:free "PROMPT"
```

Everything after `--` goes to the agent, the prompt last. Without a `--model` (or opencode's `-m`), reeve passes `--model openrouter/nvidia/nemotron-3-ultra-550b-a55b:free`. OpenRouter's free models change often. This lists the current ones from OpenRouter's public endpoint, which needs no key:

```sh
curl -s https://openrouter.ai/api/v1/models | jq -r '.data[] | select(.pricing.prompt=="0" and .pricing.completion=="0") | "openrouter/" + .id'
```

## The OpenRouter key

Both agents read `OPENROUTER_API_KEY`. Store the key in the macOS Keychain once (it prompts for the key, so it never lands in your shell history):

```sh
security add-generic-password -a "$USER" -s openrouter-api-key -w
```

If `OPENROUTER_API_KEY` isn't set, the worker's own shell fills it in from the same sources, in the same order, that `reeve usage` below resolves — a literal `key` or a `key_command` in reeve's config file, then the `security find-generic-password -s openrouter-api-key -w` Keychain read — just before the agent starts, so reeve never handles the key here either (a literal key is re-read by the shell from the config file, never typed into the pane). A key the agent stored itself (`opencode auth login`, `pi auth login openrouter --api-key`) works too. With none of these, `reeve run` stops before opening a tab and says so. reeve checks without reading the key: whether the variable is set, whether the config file names a key or a command, whether the Keychain item exists, and the agent's own check (`opencode models openrouter`, `pi auth check --provider openrouter`).

`reeve usage` finds its key in this order: `OPENROUTER_API_KEY`; a literal `key` in `~/.config/reeve/config.json` (`{"openrouter": {"key": "sk-or-…"}}`, as Pi accepts — keep that file `chmod 600`: `reeve usage` warns on stderr when it is group- or world-readable); a `key_command` there, run with `sh -c` and its trimmed stdout taken as the key (`{"openrouter": {"key_command": "op read op://Private/OpenRouter/credential"}}` covers 1Password, `pass`, `secret-tool` and the Keychain; a command that fails shows as `unknown`); last, on macOS only and when nothing else is configured, the Keychain item `openrouter-api-key` above.

`reeve usage` shows that key's OpenRouter usage too, when a key is available: an `openrouter` row with its tier (`free tier` or `credits`), free-model requests today (resetting at 00:00 UTC) and credit spend this month against the key limit, naming where the key came from (`via env`, `via config`, `via command` or `via keychain`), or `unknown` and why when the read fails. It is one row for the key, shared by OpenCode and Pi workers, not one per harness, because the free-request limit belongs to the OpenRouter account.

## How they run

- **Herdr only.** Both run in their own Herdr tab, started with `herdr agent start --kind opencode` or `--kind pi`. Herdr recognises both and reports `agent_status`, which reeve maps to running, idle and blocked as for Claude, so `reeve ls`, `watch`, `waiting` and `report` work unchanged. Outside Herdr, `reeve run --name` refuses them. Neither has a background session reeve could follow, and `opencode run` or `pi -p` would run a worker nobody can see or answer.
- **Prompt.** OpenCode's TUI takes its first message as `--prompt` (a positional is a project directory), so reeve puts the prompt there. Pi takes it as its last argument and gets `--name NAME` for its session list.
- **Messages.** Neither has hooks reeve installs, so a message to one waiting at its prompt is typed into its pane as one line and marked read; one sent while it works is typed in once it is back at its prompt. Both load the reeve skill `reeve setup codex` writes to `~/.agents/skills`; OpenCode also the one `reeve setup claude` writes to `~/.claude/skills`.
- **Permissions.** Pi has no permission prompts, so reeve loads its own guard into every Pi it starts, worker or foreground, as an extension (`-e`, written to reeve's state dir as `pi-guard.ts`; its rule table is [src/agents/pi-guard.ts](../src/agents/pi-guard.ts)). It is an auto mode without prompts: a call a rule matches is blocked and the model gets the reason, and everything else runs. The rules keep secrets out of reach (the Keychain, `~/.ssh`, `~/.aws`, Pi's auth, browser logins, API-key variables, `.env` files outside the worktree), writes inside the worktree, its reports dir and reeve's inbox, and stop destructive or outward commands (recursive `rm` outside the worktree, force pushes without a lease, pushes to `main`, `gh pr merge` and `ready`, `sudo`, `curl | sh`, `launchctl`, `crontab`, shell rc files, publishing). Blocks are logged next to the report as `NAME.guard.log`, and their counts end the report. MCP and extension tools pass unless they name a secret path. It is a guard against mistakes and plain prompt injection, not a sandbox: bash can still reach what no rule names, so give Pi only work you would let run unattended. reeve refuses to start Pi when it can't write the guard. The same extension retries a run that a rate limit or an overloaded provider stopped once Pi's own three retries are spent. It makes up to 8 more tries, waiting 5 s and doubling to 2 min, so a free model's busy spells don't leave a worker idle until someone types "continue". Pi reads its retry settings only from `~/.pi/agent/settings.json` and a project's trusted `.pi/settings.json`, so reeve sets none. OpenCode allows edits and shell commands in its folder by default but asks before it touches a file outside it, which would block the report. So the worker's shell also exports `OPENCODE_PERMISSION`, which OpenCode merges into its config, allowing reeve's state dir and inbox. reeve refuses OpenCode's `--auto` on the host, since it would override a config that asks.
- **Helper calls cost nothing extra.** OpenCode's title, summary and compaction helpers fall back to a paid small model by default, so a free-model worker could still spend. reeve's shell therefore also exports `OPENCODE_CONFIG_CONTENT` with the title helper disabled and the summary, compaction and small-model settings pinned to the worker's model. Pi makes no helper calls on another model: its compaction and branch summaries run on the session model, and it generates no session titles.
- **Worktree.** reeve's `--worktree` works for both.
