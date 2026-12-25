"""What a Claude worker costs while it waits for a heavy job, and how soon it goes on once the job
ends (macOS, inside Herdr; starts real sessions, on a small model):

    python3 bench/field/park.py --reeve target/release/reeve --cwd DIR [--rounds 3]

- stay: the session waits at its prompt, as Claude Code does by itself;
- freeze: its process gets SIGSTOP while it waits, and SIGCONT when the job ends;
- park: it runs `reeve park`.

DIR is a folder Claude trusts. Jobs run in a queue of their own. Prints totals only."""

import argparse
import json
import os
import shutil
import signal
import subprocess
import tempfile
import time
from pathlib import Path

from procs import table, tree, usage

GIVE_UP = 90


def herdr(*args):
    o = subprocess.run(["herdr", *args], capture_output=True, text=True)
    return json.loads(o.stdout)["result"] if o.returncode == 0 else {}


def claude_in(pane):
    ps = herdr("pane", "process-info", "--pane", pane).get("process_info", {}).get("foreground_processes", [])
    return next((p["pid"] for p in ps if os.path.basename((p.get("argv") or [""])[0]) == "claude"), None)


def until(what, ok, secs):
    end = time.time() + secs
    while time.time() < end:
        got = ok()
        if got:
            return got
        time.sleep(0.05)
    raise SystemExit(f"timed out waiting for {what}")


def replied(transcript, word):
    """Whether the assistant has said `word`."""
    for line in open(transcript, errors="replace"):
        if word in line and json.loads(line).get("type") == "assistant":
            return True
    return False


def round_(arm, i, a):
    # Only the number counts: how the model writes the word around it varies.
    name, word = f"bench-{arm}-{i}", str(int(time.time()))
    state = tempfile.mkdtemp(prefix="rp")
    reeve = f"env REEVE_HEAVY_DIR={state} {os.path.abspath(a.reeve)}"
    wait = f"sh -c 'until [ -e {state}/go ]; do sleep 0.05; done'"
    steps = [
        f"run this with the Bash tool and run_in_background true: {reeve} heavy --timeout 20m --label bench -- {wait}",
        f"start the Monitor tool on: {reeve} inbox --follow",
    ]
    if arm == "park":
        steps.append(f"run this in the foreground: {reeve} park")
    todo = "; ".join(f"({n}) {s}" for n, s in enumerate(steps, 1))
    prompt = (
        f"This measures the tool that started you. Do exactly this and nothing else: {todo}. Then end your turn "
        f"with the word WAITING. Once you hear that the job has ended, reply BACK-{word}, "
        "use no tools, and stop. Never write a report."
    )
    run = [os.path.abspath(a.reeve), "run", "--name", name, "--pane", "--keep-open", "--cwd", a.cwd, "--"]
    subprocess.run([*run, "--model", a.model, "--permission-mode", "auto", prompt], check=True, capture_output=True)
    known = json.loads((Path(os.environ.get("XDG_STATE_HOME", Path.home() / ".local/state")) / "reeve/workers.json").read_text())
    pane = next(w["handle"] for w in known if w["name"] == name)
    try:
        pid = until("claude", lambda: claude_in(pane), 60)
        session = until("the session", lambda: herdr("pane", "get", pane).get("pane", {}).get("agent_session", {}).get("value"), 60)
        transcript = until("the transcript", lambda: next((Path.home() / ".claude/projects").glob(f"*/{session}.jsonl"), None), 60)
        until("the job", lambda: list(Path(state).glob("slots/*.json")), 180)
        idle = lambda: herdr("pane", "get", pane).get("pane", {}).get("agent_status") in ("idle", "done")
        if arm == "park":
            until("the session to leave", lambda: not tree(pid), 180)
        else:
            until("the turn to end", idle, 180)
        time.sleep(5)
        if arm == "freeze":
            os.kill(pid, signal.SIGSTOP)
            time.sleep(5)
        runner = int(next(Path(state).glob("jobs/*/runner.lock")).read_text())
        # The job's own command is the same for all, so only its runner counts.
        pids = tree(pid) + [runner]
        before, t0 = usage(pids), time.time()
        time.sleep(a.secs)
        after, took = usage(pids), time.time() - t0

        t0 = time.time()
        Path(state, "go").touch()
        if arm == "freeze":
            until("the job to end", lambda: list(Path(state).glob("jobs/*/result.json")), 30)
            os.kill(pid, signal.SIGCONT)
        latency = None
        while latency is None and time.time() - t0 < GIVE_UP:
            if replied(transcript, word):
                latency = time.time() - t0
            time.sleep(0.05)
    finally:
        Path(state, "go").touch()
        herdr("pane", "close", pane)
        subprocess.run([os.path.abspath(a.reeve), "rm", name], capture_output=True)
        time.sleep(2)
        shutil.rmtree(state, ignore_errors=True)
    return {
        "processes": len(pids),
        "RSS MB": after[2],
        "footprint MB": after[3],
        "CPU % of a core": (after[0] - before[0]) / took * 100,
        "job's end to first reply, s": latency,
    }


p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
p.add_argument("--reeve", required=True)
p.add_argument("--cwd", required=True)
p.add_argument("--model", default="haiku")
p.add_argument("--rounds", type=int, default=3)
p.add_argument("--secs", type=float, default=20)
p.add_argument("--arms", nargs="+", default=["stay", "freeze", "park"])
a = p.parse_args()
rows = {arm: [] for arm in a.arms}
for i in range(a.rounds):
    for arm in a.arms if i % 2 == 0 else reversed(a.arms):
        rows[arm].append(round_(arm, i, a))
        print(f"round {i + 1} {arm}:", rows[arm][-1], flush=True)
table(f"One worker waiting for a job, median (range) of {a.rounds}", rows)
