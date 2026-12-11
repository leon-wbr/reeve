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

If `OPENROUTER_API_KEY` isn't set, the worker's own shell runs `security find-generic-password -s openrouter-api-key -w` into it just before the agent starts, so reeve never handles the key. A key the agent stored itself (`opencode auth login`, `pi auth login openrouter --api-key`) works too. With none of these, `reeve run` stops before opening a tab and says so. reeve checks without reading the key: whether the variable is set, whether the Keychain item exists, and the agent's own check (`opencode models openrouter`, `pi auth check --provider openrouter`).

`reeve usage` shows that key's OpenRouter usage too, when a key is available: an `openrouter` row with its tier (`free tier` or `credits`), free-model requests today and credit spend this month against the key limit, or `unknown` and why when the read fails.

## How they run

- **Herdr only.** Both run in their own Herdr tab, started with `herdr agent start --kind opencode` or `--kind pi`. Herdr recognises both and reports `agent_status`, which reeve maps to running, idle and blocked as for Claude, so `reeve ls`, `watch`, `waiting` and `report` work unchanged. Outside Herdr, `reeve run --name` refuses them. Neither has a background session reeve could follow, and `opencode run` or `pi -p` would run a worker nobody can see or answer.
- **Prompt.** OpenCode's TUI takes its first message as `--prompt` (a positional is a project directory), so reeve puts the prompt there. Pi takes it as its last argument and gets `--name NAME` for its session list.
- **Messages.** Neither has hooks reeve installs, so a message to one waiting at its prompt is typed into its pane as one line and marked read; one sent while it works is typed in once it is back at its prompt. Both load the reeve skill `reeve setup codex` writes to `~/.agents/skills`; OpenCode also the one `reeve setup claude` writes to `~/.claude/skills`.
- **Permissions.** Pi has no permission prompts, so it acts without asking, as Claude would with `--dangerously-skip-permissions`; give it only work you would let run unattended, or add a permission extension. OpenCode allows edits and shell commands in its folder by default but asks before it touches a file outside it, which would block the report. So the worker's shell also exports `OPENCODE_PERMISSION`, which OpenCode merges into its config, allowing reeve's state dir and inbox. reeve refuses OpenCode's `--auto` on the host, since it would override a config that asks.
- **Helper calls cost nothing extra.** OpenCode's title, summary and compaction helpers fall back to a paid small model by default, so a free-model worker could still spend. reeve's shell therefore also exports `OPENCODE_CONFIG_CONTENT` with the title helper disabled and the summary, compaction and small-model settings pinned to the worker's model. Pi makes no helper calls on another model: its compaction and branch summaries run on the session model, and it generates no session titles.
- **Worktree.** reeve's `--worktree` works for both.
