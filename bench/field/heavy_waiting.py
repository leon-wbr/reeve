"""What N queued `reeve heavy` jobs cost while they wait (macOS): processes, memory and CPU of
their runners and of the callers following them, and how fast the queue moves once a slot frees.

    python3 bench/field/heavy_waiting.py --events ~/.local/state/reeve/events.jsonl \
        before=/path/to/old/reeve after=/path/to/new/reeve

The arms take turns, each round on a queue of its own in a temp dir. `--events` copies an event
log in, since every runner reads its label's history from it. Prints totals only."""

import argparse
import os
import shutil
import signal
import statistics
import subprocess
import tempfile
import time

from procs import listed, table, usage

def runners(state):
    return [pid for pid, _, cmd in listed() if f" heavy __run {state}/" in cmd]


def until(what, ok, secs=120):
    end = time.time() + secs
    while not ok():
        if time.time() > end:
            raise SystemExit(f"timed out waiting for {what}")
        time.sleep(0.005)


def round_(binary, n, secs, events, parked):
    state = tempfile.mkdtemp(prefix="rw")
    env = {k: v for k, v in os.environ.items() if not k.startswith(("REEVE", "HERDR", "CLAUDE", "CODEX"))}
    env |= {
        "REEVE_HEAVY_DIR": state,
        "REEVE_EVENTS": f"{state}/events.jsonl",
        "REEVE_HEAVY_MIN_DISK": "0",
        "REEVE_HEAVY_MIN_FREE": "0",
        "XDG_STATE_HOME": f"{state}/xdg",
        "REEVE_HOME": f"{state}/home",
    }
    if events:
        shutil.copy(events, env["REEVE_EVENTS"])
    os.makedirs(f"{state}/ran")

    def heavy(label, script):
        args = [binary, "heavy", "--slots", "1", "--express", "0", "--label", label, "--", "sh", "-c", script]
        null = subprocess.DEVNULL
        return subprocess.Popen(args, env=env, cwd=state, stdin=null, stdout=null, stderr=null)

    stamp = "perl -MTime::HiRes=time -e 'printf qq(%.3f), time'"
    until_go = f"touch {state}/held; while [ ! -e {state}/go ]; do sleep 0.01; done; {stamp} > {state}/freed"
    holder = heavy("holder", until_go)
    until("the holder", lambda: os.path.exists(f"{state}/held"))
    waiting = [heavy(f"w{i}", f"{stamp} > {state}/ran/{i}") for i in range(n)]
    until("the queue", lambda: len([f for f in os.listdir(f"{state}/queue") if f.endswith(".json")]) == n)
    if parked:
        # What is left of a job whose worker suspended itself: its runner, with nobody following.
        for c in waiting:
            c.send_signal(signal.SIGTERM)
            c.wait()
    time.sleep(3)
    held = {int(open(f"{state}/jobs/{j}/runner.lock").read()) for j in os.listdir(f"{state}/jobs")
            if f'"label":"holder"' in open(f"{state}/jobs/{j}/job.json").read()}
    pids = [p for p in runners(state) if p not in held] + ([] if parked else [c.pid for c in waiting])
    before, t0 = usage(pids), time.time()
    time.sleep(secs)
    after, took = usage(pids), time.time() - t0

    open(f"{state}/go", "w").close()
    until("the queue to drain", lambda: len(os.listdir(f"{state}/ran")) == n, 600)
    for c in [holder] + waiting:
        c.wait()
    until("the runners to end", lambda: not runners(state))
    freed = float(open(f"{state}/freed").read())
    ran = sorted(float(open(f"{state}/ran/{i}").read()) for i in range(n))
    gaps = [b - a for a, b in zip([freed] + ran, ran)]
    shutil.rmtree(state)
    return {
        "processes": len(pids),
        "RSS MB": after[2],
        "footprint MB": after[3],
        "CPU % of a core": (after[0] - before[0]) / took * 100,
        "wakeups/s": (after[1] - before[1]) / took,
        "next start ms": statistics.median(gaps) * 1000,
        "worst start ms": max(gaps) * 1000,
    }


p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
p.add_argument("arms", nargs="+", metavar="NAME=BINARY")
p.add_argument("-n", type=int, default=50)
p.add_argument("--rounds", type=int, default=3)
p.add_argument("--secs", type=float, default=20)
p.add_argument("--events")
p.add_argument("--parked", action="store_true", help="count the jobs of suspended workers: no callers")
a = p.parse_args()
arms = dict(x.split("=", 1) for x in a.arms)
rows = {name: [] for name in arms}
for i in range(a.rounds):
    for name in list(arms) if i % 2 == 0 else reversed(list(arms)):
        r = round_(os.path.abspath(arms[name]), a.n, a.secs, a.events, a.parked)
        rows[name].append(r)
        print(f"round {i + 1} {name} (load {os.getloadavg()[0]:.0f}):", {k: round(v, 2) for k, v in r.items()}, flush=True)
table(f"{a.n} waiting, median (range) of {a.rounds}", rows)
