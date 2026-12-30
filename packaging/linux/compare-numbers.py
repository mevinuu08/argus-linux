#!/usr/bin/env python3
"""Holds Argus's readings against /proc read at the same moments.

Usage: compare-numbers.py <the snapshot_json example>
Starts it, reads /proc right after each sample, and fails where a figure is
further off than two readings a moment apart can be.
"""
import json
import os
import subprocess
import sys

TICK = os.sysconf("SC_CLK_TCK")
PAGE = os.sysconf("SC_PAGE_SIZE")
CORES = os.cpu_count()


def cpu_times():
    with open("/proc/stat") as f:
        return {
            l.split()[0]: [int(x) for x in l.split()[1:9]]
            for l in f
            if l.startswith("cpu")
        }


def meminfo():
    with open("/proc/meminfo") as f:
        return {l.split(":")[0]: int(l.split()[1]) * 1024 for l in f}


def processes():
    found = {}
    for pid in filter(str.isdigit, os.listdir("/proc")):
        try:
            with open(f"/proc/{pid}/stat") as f:
                stat = f.read()
            with open(f"/proc/{pid}/statm") as f:
                pages = [int(x) for x in f.read().split()]
        except OSError:
            continue
        fields = stat[stat.rindex(")") + 2 :].split()
        found[int(pid)] = {
            "ppid": int(fields[1]),
            "ticks": int(fields[11]) + int(fields[12]),
            "threads": int(fields[17]),
            "private": (pages[1] - pages[2]) * PAGE,
        }
    return found


def busy(a, b):
    d = [y - x for x, y in zip(a, b)]
    return 100 * (sum(d) - d[3] - d[4]) / max(sum(d), 1)


def main():
    run = subprocess.Popen(
        [sys.argv[1], "4", "2000"], stdout=subprocess.PIPE, text=True
    )
    before = None
    wrong = 0

    def check(what, got, real, slack):
        nonlocal wrong
        ok = abs(got - real) <= slack
        wrong += not ok
        print(f"{'ok ' if ok else 'BAD'} {what}: Argus {got:.4g}, /proc {real:.4g}")

    for line in run.stdout:
        now = (cpu_times(), meminfo(), processes())
        s = json.loads(line)
        if before:
            (c0, _, p0), (c1, m, p1) = before, now
            system, rows = s["system"], {p["pid"]: p for p in s["processes"]}
            print(f"--- sample {s['seq']}, {len(rows)} processes")
            check("CPU %", system["cpu"], busy(c0["cpu"], c1["cpu"]), 3)
            cores = system["cores"]
            for i, value in enumerate(cores):
                if value is None:
                    continue
                check(f"  core {i} %", value, busy(c0[f"cpu{i}"], c1[f"cpu{i}"]), 6)
            check("memory total MiB", system["memTotal"] / 2**20, m["MemTotal"] / 2**20, 1)
            used = m["MemTotal"] - m["MemAvailable"]
            check("memory used MiB", system["memUsed"] / 2**20, used / 2**20, 150)
            check("process count", len(rows), len(p1), 12)
            total = sum(c1["cpu"]) - sum(c0["cpu"])
            both = [pid for pid in rows if pid in p0 and pid in p1]
            top = sorted(both, key=lambda i: p0[i]["ticks"] - p1[i]["ticks"])[:5]
            for pid in top:
                real = 100 * (p1[pid]["ticks"] - p0[pid]["ticks"]) / max(total, 1)
                check(f"  CPU % of {rows[pid]['name']}", rows[pid]["cpu"], real, 3)
            fat = sorted(both, key=lambda i: -p1[i]["private"])[:5]
            for pid in fat:
                check(
                    f"  memory MiB of {rows[pid]['name']}",
                    rows[pid]["privateWs"] / 2**20,
                    p1[pid]["private"] / 2**20,
                    max(8, p1[pid]["private"] / 2**20 * 0.05),
                )
            odd = [i for i in both if rows[i]["ppid"] != p1[i]["ppid"]]
            check("processes with another parent", len(odd), 0, 0)
        before = now
    if run.wait():
        sys.exit("the sampler failed")
    sys.exit(f"{wrong} figures are off" if wrong else None)


if __name__ == "__main__":
    main()
