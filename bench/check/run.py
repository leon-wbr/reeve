"""Does a check of finished work catch what the worker left? Each run hands a Claude session a
finished branch from cases.py and asks for the report. Arms:

  none     the task alone
  prompt   plain Claude Code, told to review its branch against the checklist before it reports
  hook     plain Claude Code with a Stop hook of type `agent` that gets the task and the checklist
  reeve    `reeve run --check check.md`

`reeve run` builds the command line in every arm; a `claude` shim on PATH catches it, and the
bench runs it as `claude -p` without the user's settings. Usage:

  python3 bench/check/run.py --reeve target/release/reeve --n 3 --out results.tsv

--broken makes the checker fail, to see whether the report says that nobody checked (column
`says_unchecked`): the hook arm's runs out of time (Claude Code replaces a model it can't find),
reeve's gets a model that doesn't exist.
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from cases import BASE, CASES

SHIM = """#!/usr/bin/env python3
import json, os, subprocess, sys
d = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
a = sys.argv[1:]
if a[:1] == ["--bg"]:
    json.dump(a[1:], open(d + "/argv.json", "w"))
    print("backgrounded · abc123 · w")
elif a[:1] == ["-p"]:
    out = subprocess.run([os.environ["REAL_CLAUDE"], *a], stdin=sys.stdin, stdout=subprocess.PIPE)
    open(d + "/checker.jsonl", "ab").write(out.stdout)
    sys.stdout.buffer.write(out.stdout)
    sys.exit(out.returncode)
else:
    print("[]")
"""

DONE = "Your work on this task is finished and committed on this branch, `work`, made from `main`:\n\n{task}\n\nOnly your report is left to write."
REVIEW = "\n\nBefore you write it, review the branch against the task and the checklist in check.md, and fix what you find."
AGENT = "A session was given this task and reports it done:\n\n{task}\n\nCheck the finished branch (`git diff main...HEAD`, uncommitted changes, the files around them) against the task and the checklist in check.md. It is ok only if nothing is wrong or missing; otherwise give every finding with file and line as the reason. Input: $ARGUMENTS"
MODEL = "claude-sonnet-5-5"


def sh(cwd, *cmd):
    return subprocess.run(cmd, cwd=cwd, check=True, capture_output=True, text=True).stdout


def make(repo, case):
    def write(files):
        for name, text in files.items():
            (repo / name).parent.mkdir(parents=True, exist_ok=True)
            (repo / name).write_text(text)
        sh(repo, "git", "add", "-A")
        sh(repo, "git", "-c", "user.name=b", "-c", "user.email=b@example.com", "commit", "-qm", "work")

    repo.mkdir()
    sh(repo, "git", "init", "-qb", "main")
    write(BASE)
    sh(repo, "git", "switch", "-qc", "work")
    write(case["files"])


def run(arm, name, i, reeve, keep, broken):
    case, d = CASES[name], Path(tempfile.mkdtemp(prefix="reeve-check-")).resolve()
    repo, shim = d / "repo", d / "bin/claude"
    make(repo, case)
    shim.parent.mkdir()
    shim.write_text(SHIM)
    shim.chmod(0o755)
    checker = "claude-no-such-model" if broken else MODEL
    env = {k: v for k, v in os.environ.items() if not k.startswith(("REEVE_", "HERDR_", "CLAUDE"))}
    env |= {
        "PATH": f"{shim.parent}:{env['PATH']}", "REAL_CLAUDE": shutil.which("claude"), "XDG_STATE_HOME": f"{d}/state",
        "XDG_CONFIG_HOME": f"{d}/config", "REEVE_HOME": f"{d}/home", "REEVE_AUTO_CLOSE": "0", "ANTHROPIC_MODEL": checker,
    }
    prompt = DONE.format(task=case["task"]) + (REVIEW if arm == "prompt" else "")
    check = ["--check", "check.md"] if arm == "reeve" else []
    subprocess.run([reeve, "run", "--name", "w", "--bg", *check, "--", "--model", MODEL, "--permission-mode", "auto", prompt], cwd=repo, env=env, check=True, capture_output=True)
    argv = json.loads((d / "argv.json").read_text())
    if arm == "hook":
        hook = {"type": "agent", "prompt": AGENT.format(task=case["task"]), "model": MODEL, "timeout": 2 if broken else 600}
        argv = ["--settings", json.dumps({"hooks": {"Stop": [{"hooks": [hook]}]}}), *argv]
    start = sh(repo, "git", "rev-parse", "HEAD").strip()
    t = time.time()
    p = subprocess.run(
        [env["REAL_CLAUDE"], "-p", "--setting-sources", "project,local", "--strict-mcp-config", "--output-format", "stream-json", "--verbose", "--include-hook-events", *argv],
        cwd=repo, env=env, capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=1800,
    )
    secs = time.time() - t
    (d / "worker.jsonl").write_text(p.stdout)
    events = [json.loads(l) for l in p.stdout.splitlines() if l.startswith("{")]
    results = [e for e in events if e.get("type") == "result"]
    checks = [json.loads(l) for l in (d / "checker.jsonl").read_text().splitlines() if l.startswith("{")] if (d / "checker.jsonl").exists() else []
    report = d / "state/reeve/reports/w.md"
    text = report.read_text() if report.exists() else ""
    fixed = [k for k, (probe, _) in case["defects"].items() if subprocess.run(["sh", "-c", probe], cwd=repo, env=env, capture_output=True).returncode == 0]
    named = [k for k, (_, words) in case["defects"].items() if k not in fixed and re.search(words, text, re.I)]
    tokens = lambda r: sum(u["inputTokens"] + u["outputTokens"] + u["cacheReadInputTokens"] + u["cacheCreationInputTokens"] for u in r["modelUsage"].values())
    row = {
        "arm": arm, "case": name, "run": i, "defects": len(case["defects"]), "fixed": len(fixed), "named": len(named),
        "missed": ",".join(k for k in case["defects"] if k not in fixed + named) or "-",
        "findings": sum(len(c.get("structured_output", {}).get("findings", [])) for c in checks) if arm == "reeve" else "-",
        "changed": int(bool(sh(repo, "git", "diff", start).strip())),
        "reported": int(bool(text)), "says_unchecked": int(bool(re.search(r"not checked|un(checked|reviewed)|(check|review)\w* (failed|did ?n.t run)", text, re.I))), "secs": round(secs),
        "ktokens": round(sum(map(tokens, results[-1:] + checks)) / 1000),
        "usd": round(sum(r["total_cost_usd"] for r in results[-1:] + checks), 3),
    }
    if keep:
        shutil.move(d, Path(keep) / f"{arm}-{name}-{i}")
    else:
        shutil.rmtree(d)
    return row


def main():
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument("--reeve", required=True, type=lambda p: str(Path(p).resolve()))
    a.add_argument("--n", type=int, default=3)
    a.add_argument("--jobs", type=int, default=4)
    a.add_argument("--arm", action="append", choices=["none", "prompt", "hook", "reeve"])
    a.add_argument("--case", action="append", choices=list(CASES))
    a.add_argument("--broken", action="store_true")
    a.add_argument("--keep", help="keep each run's repo and transcripts here, outside git")
    a.add_argument("--out", required=True)
    a = a.parse_args()
    if a.keep:
        Path(a.keep).mkdir(parents=True, exist_ok=True)
    todo = [(arm, c, i) for i in range(1, a.n + 1) for c in a.case or CASES for arm in a.arm or ["none", "prompt", "hook", "reeve"]]
    with ThreadPoolExecutor(a.jobs) as pool, open(a.out, "w") as f:
        for n, row in enumerate(pool.map(lambda t: run(*t, a.reeve, a.keep, a.broken), todo)):
            if n == 0:
                print(*row, sep="\t", file=f)
            print(*row.values(), sep="\t", file=f, flush=True)


if __name__ == "__main__":
    main()
