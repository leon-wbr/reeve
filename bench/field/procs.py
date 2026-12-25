"""CPU and memory of processes, as macOS's `proc_pid_rusage` counts them."""

import ctypes
import subprocess

libc = ctypes.CDLL("/usr/lib/libSystem.dylib")


class Usage(ctypes.Structure):
    """rusage_info_v0 from <sys/resource.h>."""

    _fields_ = [("uuid", ctypes.c_uint8 * 16)] + [
        (f, ctypes.c_uint64)
        for f in "user system idle_wakeups wakeups pageins wired resident footprint start exit".split()
    ]


class Timebase(ctypes.Structure):
    _fields_ = [("numer", ctypes.c_uint32), ("denom", ctypes.c_uint32)]


tb = Timebase()
libc.mach_timebase_info(ctypes.byref(tb))


def usage(pids):
    """CPU seconds, wakeups, resident and footprint MB over `pids`. The footprint, which Activity
    Monitor shows, also counts what was compressed or swapped out."""
    cpu = wake = rss = foot = 0
    for pid in pids:
        u = Usage()
        if libc.proc_pid_rusage(pid, 0, ctypes.byref(u)) == 0:
            cpu += (u.user + u.system) * tb.numer / tb.denom / 1e9
            wake += u.wakeups + u.idle_wakeups
            rss += u.resident / 2**20
            foot += u.footprint / 2**20
    return cpu, wake, rss, foot


def listed():
    """(pid, parent, command line) of every process."""
    out = subprocess.run(["ps", "-axo", "pid=,ppid=,command="], capture_output=True, text=True).stdout
    rows = (l.split(None, 2) for l in out.splitlines())
    return [(int(r[0]), int(r[1]), r[2]) for r in rows if len(r) == 3 and r[0].isdigit() and r[1].isdigit()]


def tree(root):
    """`root` and its descendants that live."""
    rows = listed()
    found = [p for p, _, _ in rows if p == root]
    for pid in found:
        found += [p for p, parent, _ in rows if parent == pid]
    return found


def table(title, rows):
    """A Markdown table of `rows`, {arm: [{metric: value}]}, as median (range)."""
    import statistics

    print(f"\n{title}\n\n| | " + " | ".join(rows) + " |\n|" + " --- |" * (len(rows) + 1))
    for k in next(iter(rows.values()))[0]:
        cells = []
        for rounds in rows.values():
            v = sorted(r[k] for r in rounds if r[k] is not None)
            never = "" if len(v) == len(rounds) else f"; {len(rounds) - len(v)} of {len(rounds)} never"
            cells.append(f"{statistics.median(v):.2f} ({v[0]:.2f}–{v[-1]:.2f}){never}" if v else "never")
        print(f"| {k} | " + " | ".join(cells) + " |")
