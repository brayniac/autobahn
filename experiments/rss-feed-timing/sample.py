#!/usr/bin/env python3
"""Sample arXiv's RSS feed around New York midnight (AB-572).

Usage:
  sample.py run --out FILE --evening YYYY-MM-DD [--evening ...]
  sample.py once --out FILE
  sample.py table FILE

`run` samples every 15 minutes from 23:45 New York on each evening to 04:00
the next morning, sleeps between evenings and exits after the last slot. The
host must stay awake. A slot more than 5 minutes past is skipped, so a
restarted run continues with the next slot and appends to the same file.

Each slot makes two requests, 5 s apart:
  cached  rss/cs, what `researcher fetch` gets, possibly from the CDN's cache
  origin  rss/cs?probe=<time>, which the CDN has not cached, so arXiv renders it
The cached copy cannot change until it expires, so only the origin rows show
whether the announcement itself changes after midnight.

One JSON object per request is appended to FILE: times, headers, item count
and a hash of the sorted item guids. Bodies are not stored. A failed request
is stored as a row with "error". `table` prints FILE as a Markdown table.
"""

import argparse
import hashlib
import json
import re
import time
import urllib.request
from datetime import date, datetime, timedelta, timezone
from zoneinfo import ZoneInfo

NY = ZoneInfo("America/New_York")
URL = "https://rss.arxiv.org/rss/cs"
HEADERS = ("age", "cache-control", "date", "etag", "x-cache")
STEP = timedelta(minutes=15)
LATE = timedelta(minutes=5)


def slots(evening):
    """The 18 sample times of one evening, in UTC."""
    start = datetime(evening.year, evening.month, evening.day, 23, 45, tzinfo=NY)
    start = start.astimezone(timezone.utc)
    return [start + i * STEP for i in range(18)]


def describe(body):
    def first(tag):
        m = re.search(rf"<{tag}>([^<]*)</{tag}>", body)
        return m.group(1) if m else None

    guids = sorted(re.findall(r"<guid[^>]*>([^<]*)</guid>", body))
    return {
        "lastBuildDate": first("lastBuildDate"),
        "pubDate": first("pubDate"),
        "items": len(re.findall(r"<item[ >]", body)),
        "guids_sha256": hashlib.sha256("\n".join(guids).encode()).hexdigest()[:16],
    }


def fetch(kind):
    now = datetime.now(timezone.utc)
    url = URL if kind == "cached" else f"{URL}?probe={int(now.timestamp())}"
    row = {"at": now.isoformat(timespec="seconds"), "kind": kind}
    req = urllib.request.Request(url, headers={"User-Agent": "researcher-rss-sampler"})
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            body = r.read().decode("utf-8")
            row["status"] = r.status
            row.update({h: r.headers.get(h) for h in HEADERS})
        if "</rss>" not in body:
            raise ValueError("body has no </rss>")
        row.update(describe(body))
    except Exception as e:  # keep sampling whatever one request does
        row["error"] = f"{type(e).__name__}: {e}"
    return row


def sample(out):
    for kind in ("cached", "origin"):
        if kind == "origin":
            time.sleep(5)
        line = json.dumps(fetch(kind))
        with open(out, "a") as f:
            f.write(line + "\n")
        print(line, flush=True)


def run(out, evenings):
    for slot in sorted(s for e in set(evenings) for s in slots(e)):
        # Short sleeps against the wall clock, so a suspended host does not
        # shift the later slots.
        while (left := (slot - datetime.now(timezone.utc)).total_seconds()) > 0:
            time.sleep(min(left, 30))
        if datetime.now(timezone.utc) - slot > LATE:
            print(f"skipped {slot.isoformat()}: more than 5 minutes past", flush=True)
            continue
        sample(out)


def table(path):
    print("| New York | Request | lastBuildDate | pubDate | Items | guids | x-cache, age |")
    print("| --- | --- | --- | --- | --- | --- | --- |")
    for line in open(path):
        r = json.loads(line)
        at = datetime.fromisoformat(r["at"]).astimezone(NY).strftime("%m-%d %H:%M:%S")
        if "error" in r:
            print(f"| {at} | {r['kind']} | {r['error']} | | | | |")
            continue
        print(
            f"| {at} | {r['kind']} | {r['lastBuildDate']} | {r['pubDate']} "
            f"| {r['items']} | {r['guids_sha256'][:8]} | {r['x-cache']}, {r['age']} |"
        )


def main():
    p = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    sub = p.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("--out", required=True)
    r.add_argument("--evening", type=date.fromisoformat, action="append", required=True)
    sub.add_parser("once").add_argument("--out", required=True)
    sub.add_parser("table").add_argument("file")
    a = p.parse_args()
    if a.cmd == "run":
        run(a.out, a.evening)
    elif a.cmd == "once":
        sample(a.out)
    else:
        table(a.file)


if __name__ == "__main__":
    main()
