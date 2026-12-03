#!/usr/bin/env python3
"""Run batches in order under one ceiling (AB-53).

  python3 run_all.py --from 2 --to 7 --ceiling 300 --set-aside 17.56

Before each batch: the running total is the set-aside spend plus every
finished batch's spend (usage.py). After each batch it prints the running
total and the projection: set-aside + mean spend per finished batch x the
number of batches (`--batches`, 7). It stops when run_batch.py exits
non-zero (a real rate limit or the cap) or the projection passes the
ceiling, so the owner can decide.
"""

import argparse
import json
import subprocess
import sys
from pathlib import Path

from common import DATA, RUNS
from usage import batch_usd

HERE = Path(__file__).resolve().parent


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--from", dest="first", type=int, required=True)
    ap.add_argument("--to", dest="last", type=int, required=True)
    ap.add_argument("--batches", type=int, default=7)
    ap.add_argument("--ceiling", type=float, default=300.0)
    ap.add_argument("--set-aside", type=float, default=0.0)
    ap.add_argument("--concurrency", type=int, default=3)
    args = ap.parse_args()

    def spent(upto):
        return {n: batch_usd(f"batch{n}") for n in range(1, upto + 1)
                if (RUNS / f"batch{n}").exists()}

    for n in range(args.first, args.last + 1):
        done = spent(n - 1)
        prior = args.set_aside + sum(done.values())
        print(f"batch{n}: start, running total ${prior:.2f}", flush=True)
        p = subprocess.run([sys.executable, str(HERE / "run_batch.py"),
                            str(DATA / "specs" / f"batch{n}.json"), "--runs", "3",
                            "--concurrency", str(args.concurrency),
                            "--cap-usd", str(args.ceiling), "--prior-usd", f"{prior:.2f}"],
                           stdout=open(RUNS / f"batch{n}.log", "a"), stderr=subprocess.STDOUT)
        done = spent(n)
        total = args.set_aside + sum(done.values())
        mean = sum(done.values()) / len(done)
        projection = args.set_aside + mean * args.batches
        print(f"batch{n}: exit {p.returncode}, batch ${done.get(n, 0):.2f}, "
              f"running total ${total:.2f}, projection ${projection:.2f}", flush=True)
        (RUNS / "running-total.json").write_text(json.dumps(
            {"set_aside": args.set_aside, "batches": done, "total": round(total, 2),
             "projection": round(projection, 2)}, indent=2))
        if p.returncode != 0:
            print(f"STOP: run_batch exited {p.returncode}; see {RUNS / f'batch{n}.log'}")
            return p.returncode
        if projection > args.ceiling:
            print(f"STOP: projection ${projection:.2f} passes the ceiling ${args.ceiling:.2f}")
            return 3
    print("DONE")
    return 0


if __name__ == "__main__":
    sys.exit(main())
