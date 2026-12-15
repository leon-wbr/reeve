# Allowances: budgets that expire

An allowance is money (or requests) that resets on a schedule and is lost when unused — the
monthly Anthropic API allowance on a plan is the seeded example. `reeve usage` gets one row per
allowance in the ledger:

```
anthropic api  ~$79.50 left of $200 (est., anchored 2026-12-09)  resets in 11d  pace $7.23/day to use it up  planned $10
```

## The ledger

The ledger is `~/.local/state/reeve/usage/allowances.json` (`$REEVE_ALLOWANCES` overrides the
path). On first use it migrates from `~/.local/state/reeve/usage/anthropic-allowance.json` when
that seed is there. Each allowance has a name and label, an amount, a period (`monthly` —
calendar months on a fixed reset day — `weekly` or `daily`), the next reset date, anchors,
spend logs, planned spends and drifts. The Anthropic seed migrates to one allowance named
`anthropic-api` from its `allowance_usd`, `next_reset`, `anchors`, `spend_logs` and `planned`.

## Estimates, anchors and planned spends

- The estimate is the last anchor in the current cycle minus spend logged since it. With no
  anchor this cycle it is the full amount minus spend since the cycle start (the previous
  reset). Spend logs are CSVs naming a cost column and a time column; times may be RFC 3339,
  `YYYY-MM-DD HH:MM:SS`, a plain date or epoch seconds. A missing log counts nothing.
- Pace is what is left spread over the days to the reset.
- `reeve allowance anchor <name> <amount>` records a balance read off a dashboard, in dollars.
  `reeve allowance plan <name> <what> <usd>` records a planned spend (quote `<what>` when it
  has spaces). `reeve allowance clear <name>` removes all planned spends for that allowance without changing its balance or drift history. `reeve allowance` lists amounts, planned spends and drifts.
- Each new anchor is compared with the estimate it replaces. The drift (anchor minus estimate)
  is kept, and `reeve allowance` shows the last three: a steady negative drift means the local
  logs miss spend the dashboard sees.
- When a reset passes, the allowance rolls forward whole periods, planned spends of the old
  cycle drop, and the balance starts again from the full amount.

## The cost report

When the allowance's provider is Anthropic and an admin key resolves — `ANTHROPIC_ADMIN_KEY`,
else `anthropic.admin_key_command` in `~/.config/reeve/config.json` run with `sh -c` (the same
pattern as the OpenRouter key, see [opencode-pi.md](opencode-pi.md)) — `reeve usage` reads spend
since the cycle start from `GET /v1/organizations/cost_report` and says `(cost report)` instead
of the log estimate. The key is sent in a curl stdin header, never in arguments, and is never
printed. A failing key command or cost-report read falls back to the logs; `reeve allowance`
says why in that case.

## Spending up before expiry

When the reset is under 3 days away and over 10% is left, the row says so, e.g. `$42.00 expires
in 2d`. Then propose API-native spend sized to what is left — for example a project's
`make shader-learn` loop that logs its API cost, recorded first with `reeve allowance plan`.
Never use an expiring API allowance as a way past a night's plan limit: the session and weekly
plan windows are separate limits, and API credit does not raise them.
