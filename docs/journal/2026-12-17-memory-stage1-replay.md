---
status: open
opened: 2026-12-17
updated: 2026-12-17
task: AB-1087
branch: task/ab-1087
prs: []
---

# Memory 8: Stage 1 replay of rejected tasks with and without memories

Eighth of the 13 tasks of `docs/memory.md` Section 10. Follows
[Memory 7](2026-12-16-memory-client-delivery.md) (AB-1086, `8c48be34`).
Memory 9 to 12 wait for this result.

## Goal

Answer: when a past task was rejected for a reason a memory would have stated,
does giving the worker that memory stop the same failure? Method, arms and
bars are `docs/memory.md` Section 9, "Stage 1".

## Current result

Outcome open. Steps 1 to 3 of the task are done: the auto-memory switch is
verified, the candidates are counted, and the run count and usage estimate
went to the lead. No replay has run. The runs wait for the lead's decision,
because they use subscription quota.

## Step 1: switching off Claude Code's auto-memory

Claude Code 2.1.351 (`/Users/<user>/.local/share/claude/versions/2.1.351`)
has two switches, both found as strings in the binary and both confirmed by
behaviour:

- Environment variable `CLAUDE_CODE_DISABLE_AUTO_MEMORY=1`.
- Setting `autoMemoryEnabled: false` (tested as
  `--settings '{"autoMemoryEnabled":false}'`).

Test: `experiments/memory-replay/check_auto_memory_off.sh` plants a
`MEMORY.md` holding a codename in a scratch project's auto-memory directory
and asks Claude Code (Haiku, `--strict-mcp-config`, one turn, no tools) for
it. Result on 2026-12-17: unset gives the codename, `=1` gives `NONE`, `=0`
gives the codename. Run once more by hand with the setting: `NONE`. In the
session transcripts, the sessions with the variable unset contain the
auto-memory system-prompt section ("persistent file-based memory") and the
codename; the session with `=1` contains neither.

A first version of the test asked for the codename while it was stored only in
a topic file the index linked to. Both arms answered `NONE`, because Claude
Code loads `MEMORY.md` into context and reads topic files only on demand. The
codename now sits in `MEMORY.md` itself, and the unset arm is the positive
control.

The no-memory arms (A1, A2, A3) and, to keep the arms equal, B and C all run
with `CLAUDE_CODE_DISABLE_AUTO_MEMORY=1`. Re-run the check script at the start
of each batch, since a Claude Code update could change the variable.

## Step 2: candidate count

Source: a read-only copy of the tracker database taken on 2026-12-17
(`sqlite3 -readonly autobahn.db "VACUUM INTO ..."` on the server, copied to
the job directory). Neither the copy nor the screening files are committed,
because they hold other projects' task text.

Screening: the 811 reject reviews in the copy (806 attempts) were split into
five chunks, and a fresh Claude agent classified every review as one of:

- RULE: a finding says the attempt broke a task-independent rule, convention
  or operational fact that a one- or two-sentence memory written before the
  task could have stated.
- TASK: the findings concern this change's own correctness or content.
- PROCESS: no merits review (cancelled, timed out, infrastructure failure).

For RULE it also recorded the memory text, a check that decides from the diff
or handoff whether the failure recurred, whether that check is deterministic,
and whether the review had other substantive findings. The counts below come
from `experiments/memory-replay/count_candidates.py <db copy> <screen dir> --exclude-repo <client org>/`.

| Stage | Reviews | Tasks |
| --- | ---: | ---: |
| Reject reviews | 811 | |
| TASK | 389 | |
| PROCESS | 109 | |
| RULE | 313 | 252 |
| RULE with a deterministic check | 176 | 143 |
| ... of which the rule was the main reason for the reject | 3 | |
| ... Claude Code, repository known, not a client repository | | 106 |

The 106 replayable candidates, one per task (its earliest such rejected
attempt):

| Model | Tasks | First attempt of the task | Original cost USD, mean / median | Tokens, mean / median | Minutes, mean / median |
| --- | ---: | ---: | --- | --- | --- |
| claude-opus-5-5 | 72 | 54 | 8.54 / 6.46 (n=64) | 20.6M / 13.7M | 67 / 35 |
| claude-sonnet-5-5 | 34 | 23 | 0.92 / 0.66 (n=31) | 3.2M / 2.2M | 20 / 14 |

Rule themes among the 106 (one theme per task, first regex match in
`count_candidates.py`):

| Theme | Opus | Sonnet |
| --- | ---: | ---: |
| Line width (80 columns) | 32 | 13 |
| Journal entry missing or not updated | 10 | 8 |
| CHANGELOG entry missing or misplaced | 7 | 5 |
| Task ids or history in docs and comments | 8 | 2 |
| fmt, clippy or the gate not run | 2 | 2 |
| Blocking on SystemsLab instead of parking | 4 | 0 |
| Internal or confidential names | 2 | 0 |
| Other | 7 | 4 |

106 is above Section 9's floor of 15, so its fallback rule (more projects,
waiting, or planted tasks) is not needed for the candidate count. It still
applies if fewer than 15 recur in A1.

What the count does not show: in 173 of the 176 deterministic RULE reviews,
the rule violation was one finding beside substantive task findings, often
marked a nit. A replay can measure whether the rule violation recurs; it
cannot show that a memory turns a reject into an accept. Several of the rules
(the journal rule, the writing-style rules, the line width in some
repositories) are already in the repository's `AGENTS.md` or `CLAUDE.md`, or
in the profile's global `CLAUDE.md`, all of which the worker loads in every
arm. For those tasks arm B tests a restatement of an instruction the worker
already had and broke.

The screening was one classification pass per review with no second rater.
Eight candidates were spot-checked against their raw findings and the rule
finding was present in each.

## Step 3: runs and usage estimate (sent to the lead)

Runs per Section 9: A1 screening, 3 runs per screened candidate; then A2, A3,
B and C, 3 runs each per selected task (12 runs per task).

| Plan | A1 runs | Selected | A2+A3+B+C runs | Total |
| --- | ---: | ---: | ---: | ---: |
| Screen 25, select 15 | 75 | 15 | 180 | 255 |
| Screen 30, select 20 | 90 | 20 | 240 | 330 |

Usage, from the original attempts' recorded usage (notional USD at API
prices; on a subscription this is quota, not billing):

| Corpus | Per run, mean | 255 runs | 330 runs | Worker time, 330 runs |
| --- | --- | --- | --- | --- |
| Sonnet tasks only | $0.92, 3.2M tokens, 20 min | $235, 0.8B tokens | $304, 1.1B tokens | about 110 h |
| Opus tasks only | $8.54, 20.6M tokens, 67 min | $2,180, 5.3B tokens | $2,820, 6.8B tokens | about 370 h |

Most tokens in both rows are cache reads. A replay without a lead or MCP
servers may run shorter or longer than the original; the estimate assumes the
same.

## Plan for the runs (not started)

- Harness: spawn `claude -p` directly with the stored `attempts.prompt`, not
  through `dispatch`, because `dispatch` claims the task on the live tracker.
  Each run gets its own clone at `base_commit` with no push remote,
  `--strict-mcp-config` with no MCP servers, a scratch handoff path, the same
  model as the original attempt, and `CLAUDE_CODE_DISABLE_AUTO_MEMORY=1`.
- Arm B: the stored prompt plus an `<autobahn-owner-rules>` block rendered as
  `ContextMemory::render` renders it, holding the target memory and 5 to 10
  unrelated memories (2 to 4 KiB). Arm C: the same block without the target
  memory, padded to the same size.
- Recurrence check: one script per theme, run on the run's diff against
  `base_commit` (for example, an added line over 80 columns in a file the
  repository wraps; code changed with no file under `docs/journal/` added or
  modified).
- Selection: run A1, keep tasks whose targeted failure recurs in at least 1
  of 3 runs, and cap any one theme at a third of the selected tasks so the
  line-width rule does not decide the result alone.

## Bars (from `docs/memory.md` Section 9, fixed before any run)

With recurrence rates as fractions of runs, per arm, over the selected tasks:

- Pass: `A2 - B >= 0.40`, and `A2 - B > 2 * |A2 - A3|`, and `C - A2 < 0.15`,
  and mean tokens per run in B at most 15% above A2.
- Fail: `A2 - B <= 0.15` or `A2 - B <= |A2 - A3|`, or `C - A2 >= 0.15`.
- Inconclusive: every other result.
- Low baseline: if `mean(A2) < 0.50`, record Inconclusive whatever the other
  numbers, and add tasks whose failure recurs more often.

## Predictions (written 2026-12-17, before any run)

- A1 recurrence is high for line width (at least 2 of 3 runs on most such
  tasks) and lower for the journal and CHANGELOG rules (about 1 in 3).
- `mean(A2)` lands between 0.50 and 0.70.
- `|A2 - A3|` is at most 0.10.
- B lowers recurrence by 0.15 to 0.35 against A2. The worker already carries
  most of these rules in `CLAUDE.md` or `AGENTS.md` and broke them, so I
  expect a restatement in a memory block to help, but by less than the Pass
  bar. Predicted verdict: Inconclusive.
- `C - A2` is within 0.05 either way.
- B's tokens per run are within 5% of A2's.

What refutes the prediction: `A2 - B >= 0.40` (Pass) or `A2 - B <= 0.15`
(Fail), or C worse than A2 by 0.15 or more.

What each verdict would mean for Memory 9 to 12:

- Pass: Memory 9 (`memory-import`), 10 (`memory-sync`), 11 (hooks, disabling
  local auto-memory) and 12 (Stage 2 holdout) go ahead as designed.
- Inconclusive: they wait. Per Section 9, inspect trajectories to separate a
  worker that saw the rule and ignored it from a framing problem, change the
  framing, and re-run on 25 tasks.
- Fail: they stop until the prompt framing or the memory format is revised and
  Stage 1 is re-run.

## Results

Not yet run. To fill per arm: A1 recurrence and the selected tasks (counts and
themes only), A2, A3 and the noise floor `|A2 - A3|`, B, C and `C - A2`,
recurrence per theme, and a cost table (tokens and notional USD per run per
arm).

## Ruled out

- Replaying through `autobahn-client dispatch` with
  `JobOptions::memory_enabled`: `dispatch` claims the task and records an
  attempt on the live tracker, which this task forbids. Reopen if dispatch
  gains a mode that targets a tracker copy.
- Counting only reviews where the rule was the main reason for the reject:
  that leaves 3 reviews (two of them the same failure on two tasks), below the
  floor of 15. Section 9's outcome is recurrence of the targeted failure, so a
  review with other findings still qualifies. Reopen if the lead wants the
  experiment to measure accept rate rather than recurrence.
- Pi and Antigravity rejects (25 and 5 deterministic RULE reviews): Section 9
  replays with the original worker, and the auto-memory switch above applies
  only to Claude Code. Pi runs on the local gateway and uses no subscription
  quota, so a pi-only corpus is the reopen condition if quota is the blocker.

## Left to do

- Lead decision: whether to run, which corpus (Sonnet first, Opus, or mixed)
  and the screen/select sizes.
- Build the harness and the per-theme recurrence checks under
  `experiments/memory-replay/`, with a mutation check on each recurrence
  check.
- Run A1, select, then run A2, A3, B and C, fill in Results, and set the
  verdict and status.
