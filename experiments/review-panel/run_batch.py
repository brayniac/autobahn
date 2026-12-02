#!/usr/bin/env python3
"""Run one batch of the review-panel experiment (AB-53).

  run_batch.py BATCH_FILE [--runs 3] [--concurrency 3] [--cap-usd 300] [--prior-usd X]

--prior-usd is what earlier batches spent; the cap applies to prior + this batch.

BATCH_FILE is a JSON list of change ids built by corpus.py. For each run and
change, Opus (slot a) and Sonnet (slot b) review independently with the
adversarial prompt; when round 1 does not agree (docs/review-panel.md,
"Agreement"), each gets one exchange with the other's structured review. No
tiebreaker.

Each job writes result.json in its directory under $AB53_DATA/runs/<batch>/,
so a re-run skips finished jobs. The batch stops launching jobs when the
running cost (plus the in-flight estimate) reaches the cap, or when a job
reports a rate limit; it does not retry rate-limited jobs.
"""

import argparse
import heapq
import json
import shutil
import sys
import threading
import time
from pathlib import Path

import panel
import reviewer
from common import CHANGES, PROMPTS, RUNS, git, sha256_file

MODELS = {"a": "claude-opus-5-5", "b": "claude-sonnet-5-5"}
TIMEOUT_S = 2400


def template(name):
    text = (PROMPTS / f"{name}.md").read_text()
    if text.startswith("---\n"):
        text = text.split("\n---\n", 1)[1]
    return text.lstrip("\n")


def render(name, **kw):
    t = template(name)
    for k, v in kw.items():
        t = t.replace("{{" + k + "}}", str(v))
    return t


class Batch:
    def __init__(self, name, changes, runs, concurrency, cap, prior=0.0):
        self.name = name
        self.root = RUNS / name
        self.changes = changes
        self.runs = runs
        self.cap = cap
        self.prior = prior
        self.concurrency = concurrency
        self.lock = threading.Lock()
        self.cv = threading.Condition(self.lock)
        self.queue = []  # (priority, seq, kind, args)
        self.seq = 0
        self.inflight = 0
        self.spent = 0.0
        self.jobs_done = 0
        self.stop_reason = None
        self.r1 = {}  # (change, run, slot) -> result dict
        self.log = open(self.root / "batch.log", "a")

    def say(self, msg):
        line = f"{time.strftime('%H:%M:%S')} {msg}"
        print(line, flush=True)
        self.log.write(line + "\n")
        self.log.flush()

    def push(self, prio, kind, args):
        with self.cv:
            heapq.heappush(self.queue, (prio, self.seq, kind, args))
            self.seq += 1
            self.cv.notify()

    # Jobs -----------------------------------------------------------------

    def job_dir(self, change, run, tag):
        return self.root / change / f"run{run}" / tag

    def prepare(self, job, change, extra):
        if (job / "tree").exists():
            shutil.rmtree(job / "tree")
        for d in ("io", "target", "tmp"):
            if (job / d).exists():
                shutil.rmtree(job / d)
        (job / "io").mkdir(parents=True)
        shutil.copytree(CHANGES / change / "tree", job / "tree", symlinks=True)
        shutil.copy(CHANGES / change / "change.diff", job / "io" / "change.diff")
        shutil.copy(CHANGES / change / "handoff.md", job / "io" / "handoff.md")
        for name, obj in extra.items():
            (job / "io" / name).write_text(json.dumps(obj, indent=2))

    def finish_job(self, job, res):
        st = git(["status", "--porcelain"], cwd=job / "tree", check=False).stdout
        res["tree_modified"] = bool(st.strip())
        res["tree_status"] = st[:2000]
        for d in ("tree", "target", "tmp"):
            if (job / d).exists():
                shutil.rmtree(job / d, ignore_errors=True)
        (job / "result.json").write_text(json.dumps(res, indent=2))

    def run_reviewer(self, job, prompt, model, validate):
        """Run, validate, re-ask once if invalid. Returns the result dict."""
        out = job / "io" / "review.json"
        r = reviewer.run(job, job / "tree", prompt, model, timeout_s=TIMEOUT_S,
                         add_dirs=[job / "io"])
        calls = [r]
        review = panel.load_json(out)
        errs = validate(review) if review is not None else ["no JSON object in the review file"]
        if errs and not r["rate_limited"] and r["session"] and r["exit"] != "timeout":
            fix = (f"The review file {out} is not valid: " + "; ".join(errs[:10]) +
                   ". Rewrite that file so it follows the output rules in the first message. "
                   "Change only what is needed to fix these errors.")
            r2 = reviewer.run(job, job / "tree", fix, model, timeout_s=900,
                              resume=r["session"], add_dirs=[job / "io"])
            calls.append(r2)
            review = panel.load_json(out)
            errs = validate(review) if review is not None else ["no JSON object in the review file"]
        usage = {}
        for c in calls:
            for m, u in c["usage"].items():
                acc = usage.setdefault(m, {"input": 0, "output": 0, "cache_read": 0, "cache_write": 0})
                for k in acc:
                    acc[k] += u[k]
        return {
            "model": model, "valid": not errs, "errors": errs, "review": review if not errs else None,
            "raw_review": review if errs else None,
            "usd": round(sum(c["usd"] for c in calls), 4), "usage": usage,
            "wall_s": round(sum(c["wall_s"] for c in calls), 1),
            "calls": [{k: c[k] for k in ("exit", "wall_s", "session", "usd", "is_error",
                                         "rate_limited", "unpriced_models", "result_text")}
                      for c in calls],
            "rate_limited": any(c["rate_limited"] for c in calls),
            "reasked": len(calls) > 1,
        }

    def round1(self, change, run, slot):
        job = self.job_dir(change, run, f"r1-{slot}")
        done = panel.load_json(job / "result.json")
        if done is None:
            meta = json.loads((CHANGES / change / "meta.json").read_text())
            self.prepare(job, change, {})
            prompt = render("adversarial", DIFF_PATH=job / "io" / "change.diff",
                            HANDOFF_PATH=job / "io" / "handoff.md",
                            DESCRIPTION=meta["description"],
                            OUTPUT_PATH=job / "io" / "review.json")
            res = self.run_reviewer(job, prompt, MODELS[slot], panel.validate_round1)
            res.update({"change": change, "run": run, "slot": slot, "round": 1,
                        "prompt": "review/adversarial",
                        "prompt_version": sha256_file(PROMPTS / "adversarial.md")})
            self.finish_job(job, res)
            done = res
        return done

    def exchange(self, change, run, slot, own, other):
        tag = f"x-{slot}"
        job = self.job_dir(change, run, tag)
        done = panel.load_json(job / "result.json")
        if done is None:
            meta = json.loads((CHANGES / change / "meta.json").read_text())
            view, _ = panel.other_view(other)
            self.prepare(job, change, {"own.json": own, "other.json": view})
            prompt = render("exchange", DIFF_PATH=job / "io" / "change.diff",
                            HANDOFF_PATH=job / "io" / "handoff.md",
                            DESCRIPTION=meta["description"],
                            OWN_REVIEW_PATH=job / "io" / "own.json",
                            OTHER_REVIEW_PATH=job / "io" / "other.json",
                            OUTPUT_PATH=job / "io" / "review.json")
            res = self.run_reviewer(job, prompt, MODELS[slot],
                                    lambda x: panel.validate_exchange(x, own, other))
            res.update({"change": change, "run": run, "slot": slot, "round": 2,
                        "prompt": "review/exchange",
                        "prompt_version": sha256_file(PROMPTS / "exchange.md")})
            self.finish_job(job, res)
            done = res
        return done

    # Scheduling -------------------------------------------------------------

    def account(self, res, label):
        with self.cv:
            self.spent += res.get("usd", 0.0)
            self.jobs_done += 1
            if res.get("rate_limited") and not self.stop_reason:
                self.stop_reason = f"rate limit reported by {label}"
            self.say(f"done {label}: valid={res.get('valid')} usd={res.get('usd'):.2f} "
                     f"wall={res.get('wall_s')}s total=${self.spent:.2f}")

    def worker(self):
        while True:
            with self.cv:
                while True:
                    if not self.queue and self.inflight == 0:
                        self.cv.notify_all()
                        return
                    if self.queue and not self.stop_reason:
                        mean = self.spent / self.jobs_done if self.jobs_done else 0.0
                        if self.prior + self.spent + mean * self.inflight >= self.cap:
                            self.stop_reason = (f"cost cap: ${self.spent:.2f} spent, "
                                                f"{self.inflight} in flight at ~${mean:.2f}")
                            self.say("stopping: " + self.stop_reason)
                    if self.stop_reason and self.queue:
                        self.queue.clear()
                        continue
                    if self.queue:
                        _, _, kind, args = heapq.heappop(self.queue)
                        self.inflight += 1
                        break
                    self.cv.wait()
            try:
                self.run_one(kind, args)
            except Exception as e:  # recorded, not retried
                self.say(f"error in {kind} {args}: {e!r}")
            finally:
                with self.cv:
                    self.inflight -= 1
                    self.cv.notify_all()

    def run_one(self, kind, args):
        if kind == "r1":
            change, run, slot = args
            self.say(f"start r1 {change} run{run} {slot}")
            res = self.round1(change, run, slot)
            self.account(res, f"r1 {change} run{run} {slot}")
            with self.cv:
                self.r1[(change, run, slot)] = res
                pair = [self.r1.get((change, run, s)) for s in "ab"]
            if all(pair):
                a, b = pair
                if a["valid"] and b["valid"] and not panel.agreed_after_round1(a["review"], b["review"]):
                    self.push(0, "x", (change, run, "a", a["review"], b["review"]))
                    self.push(0, "x", (change, run, "b", b["review"], a["review"]))
        else:
            change, run, slot, own, other = args
            self.say(f"start x {change} run{run} {slot}")
            res = self.exchange(change, run, slot, own, other)
            self.account(res, f"x {change} run{run} {slot}")

    def go(self):
        t0 = time.time()
        for run in range(1, self.runs + 1):
            for change in self.changes:
                for slot in "ab":
                    self.push(1, "r1", (change, run, slot))
        threads = [threading.Thread(target=self.worker) for _ in range(self.concurrency)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        wall = time.time() - t0
        summary = {"batch": self.name, "changes": self.changes, "runs": self.runs,
                   "spent_usd": round(self.spent, 2), "jobs": self.jobs_done,
                   "wall_s": round(wall), "stop_reason": self.stop_reason,
                   "prices": reviewer.PRICES, "prices_date": reviewer.PRICES_DATE}
        with open(self.root / "summary.json", "w") as f:
            json.dump(summary, f, indent=2)
        self.say(json.dumps(summary))
        return self.stop_reason


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("batch_file")
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--concurrency", type=int, default=3)
    ap.add_argument("--cap-usd", type=float, default=300.0)
    ap.add_argument("--prior-usd", type=float, default=0.0)
    a = ap.parse_args()
    changes = json.loads(Path(a.batch_file).read_text())
    name = Path(a.batch_file).stem
    (RUNS / name).mkdir(parents=True, exist_ok=True)
    # Non-zero when the batch stopped early (a rate limit or the cost cap).
    return 1 if Batch(name, changes, a.runs, a.concurrency, a.cap_usd, a.prior_usd).go() else 0


if __name__ == "__main__":
    sys.exit(main())
