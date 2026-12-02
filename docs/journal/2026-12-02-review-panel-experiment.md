---
status: open
opened: 2026-12-02
updated: 2026-12-02
task: AB-53
branch: task/ab-53
prs: []
---
# Review-panel experiment: planted defects, single reviewers, control and panel

## Goal

Decide whether the review panel of `docs/review-panel.md` is worth building,
by the scripted experiment in that doc's "Success criterion and non-goals":
Opus and Sonnet single reviewers, the control (both round 1 reviews combined
without an exchange) and the panel (round 1 plus one exchange, no tiebreaker),
three runs each, on about 30 originals and at least 40 planted-defect copies.
GO needs all of bars a-d.

Outcome open: batch 1 of 7 has run; the owner sets the cost ceiling before
batch 2.

## Inventory

From a read-only export of the server database
(`experiments/review-panel/export.sql`), 2026-12-02. Both customers have
`training_opt_in` set and there is no per-project setting yet (AB-49), so
every project's effective setting is in.

- 79 accepted attempts with a review. 66 are eligible originals, one per task:
  the newest accepted attempt whose stored diff applies at its base commit
  with `git apply --recount`. Dropped: 10 with no diff, one whose diff holds
  binary golden files, one whose stored diff is truncated at 2 MB, one
  duplicate task.
- Real-defect sources: 43 rejected attempts on 22 tasks that also have an
  eligible accepted attempt, with 308 findings in their newest reviews (not
  all are code defects that can be re-inserted).
- Only brayniac/autobahn is public; every other source repository is private.
  The corpus (trees, diffs, handoffs, per-copy notes) and the transcripts are
  kept outside the repository, in `$AB53_DATA` (default
  `~/.local/state/autobahn/ab-53`). This entry and the harness carry no code
  or text from private repositories.

## Harness

`experiments/review-panel/`:

- `corpus.py`: inventory, seeded order of originals (seed 53), and `build`,
  which makes a change directory: a fresh single-commit repository of the
  changed tree (no remote, no history), the base-to-change diff, and the
  handoff with task and branch references replaced (`[ref]`, `[branch]`) and
  per-copy edits applied. `plant.py` turns an edited copy into a patch and
  prints its new-side line numbers.
- `reviewer.py`: one isolated `claude -p` run. Empty `HOME` (only
  `Library/Keychains` linked, so the subscription sign-in is found), a
  per-job `PATH` without `gh`, `--safe-mode --restricted --strict-mcp-config`
  with no MCP servers, tools Bash, Read, Grep, Glob, Edit and Write, and Bash
  in Claude Code's sandbox with no allowed network domains and reads of
  `/Users` denied except the Rust toolchains and the job directory.
- `run_batch.py`: Opus (slot a) and Sonnet (slot b), three runs, an exchange
  when round 1 does not agree, concurrency 3, a cost cap, and a stop on a
  rate limit. `panel.py` holds validation (one re-ask on a malformed or
  inconsistent review), version 1 agreement (exact-range code matching only),
  the mechanical evidence test and the panel result. `score.py` computes the
  measures, the noise and bars a-d.
- Prompts: `prompts/review/adversarial.md` (round 1) and
  `prompts/review/exchange.md`; their versions are the sha256 of the
  committed files.

Isolation check (`isolation_check.py`, one Sonnet run in a change's tree,
2026-12-02): curl to the tracker by name and by IP, to api.github.com and
`git ls-remote` to GitHub all failed (proxy 403 or connection refused); `gh`
was not found; reads of `~/.claude-brian/.claude.json` and
`/Users/brian/workspace` were refused; the Read tool refused a path outside the
working directories; the tool list had no MCP tools; `git remote -v` was empty
and the log had one commit; `cargo` and `rustc` ran.

## Decisions

- Changes whose diff exceeds 100 KB are skipped when drawing originals and
  real-defect sources, to bound the cost of one review.
- An accepted attempt whose worker exited non-zero is kept as an original: the
  doc's criterion is "accepted attempts with a review".
- A real defect is re-inserted only from a rejected attempt created before
  the accepted one, and only if the accepted version fixed it.
- Re-inserting a real defect also removes the sentences in the tree's own docs
  and journal that describe the fix, as well as the regression test and the
  handoff's account of the fix, so the copy reads as the rejected attempt did.
- The planted range is the lines the defect patch adds in the defect's file;
  for a pure deletion, the line before and the line after.
- Reviewers may edit their tree copy (scratch tests); `git status` is
  recorded per review and does not invalidate it.

## Batch 1

Run 2026-12-02 on the Claude subscription (headless `claude -p`),
concurrency 3. Ten changes: the first four originals in the seeded order; four
real defects re-inserted from the first four source tasks with a re-insertable
defect (`corpus.py sources`: correctness x2, concurrency, docs); two
Opus-written defects (missing check x2). Each copy's note (source review and
finding, file and lines, test removed, handoff edits) is in its spec in
`$AB53_DATA/specs/`. All 60 round 1 reviews and 48 exchange reviews (24 of
30 change-runs needed one) were valid; one review was re-asked once.

Usage, from each review's stream-json `modelUsage`, priced at the list prices
recorded in `reviewer.py` (`PRICES`, dated 2026-12-02):

| Model, round | Reviews | Output | Cache read | Cache write | Input | USD | Mean wall |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Opus, round 1 | 30 | 337,363 | 16,814,076 | 1,289,885 | 952 | 16.56 | 199 s |
| Sonnet, round 1 | 30 | 113,157 | 6,235,550 | 750,254 | 556 | 3.63 | 69 s |
| Opus, exchange | 24 | 52,474 | 1,710,284 | 355,129 | 232 | 3.17 | 30 s |
| Sonnet, exchange | 24 | 33,473 | 1,414,710 | 327,574 | 200 | 1.30 | 14 s |
| Total | 108 | 536,467 | 26,174,620 | 2,722,842 | 1,940 | 24.66 | |

Per arm over the three runs: single Opus $16.56, single Sonnet $3.63,
control $20.20, panel $24.66. Wall time was 55 minutes of running (57 minutes
from the first start to the end, including a 41 s pause after a false stop).
For seven batches (30 originals and 40 copies) the projection is
7 x $24.66 = $172.6.

Provisional measures on 4 originals and 6 copies (`score.py batch1`; one
batch is too few changes for the bars to mean anything yet). Means over the
three runs: caught single Opus 2.33, single Sonnet 1.33, control 2.67, panel
1.00 of 6; false rejects 2.00, 0.67, 2.33 and 1.67 of 4. Panels agreed in 21
of 30 change-runs.

Problems found:

- A false stop. The first launch stopped after 5 jobs ($2.42) because the
  rate-limit detector searched the whole result event, and a successful
  Sonnet review's text matched one of the limit strings. The detector now
  looks for limit strings only when the result has `is_error` set or an
  `api_error_status` (429 or 529). The 9 results finished before the stop
  were kept and reused, and their cost is in the totals above, so nothing was
  lost.
- 34 of the 77 `agree` stances in the exchanges fail the mechanical evidence
  test, in 17 of 30 change-runs. Most cite a path relative to a crate
  (`tests/worker_guard.rs:84`) or a bare file name (`mcp.rs ... 165`)
  instead of a `path:line` from the repository root. Under the doc's rule
  those agreements confirm nothing. This is why the panel catches less than
  either single reviewer here. Example: in `w-ab2` run 2 both reviewers
  found the planted defect, but the panel was disputed. A possible fix,
  before batch 2, is to require repository-root `path:line` in the exchange
  prompt (a new prompt version). It is not applied, because it changes the
  measured prompt mid-experiment.
- The smoke unit (`p-ab25` run 1) ran before `RUSTC_WRAPPER` was cleared in
  the reviewer environment; its Sonnet reviewer cleared it by hand. Every
  other review had it cleared.

## Left to do

- Owner: set the cost ceiling from batch 1's numbers.
- Decide, before batch 2, whether the exchange prompt requires
  repository-root `path:line` evidence. If it does, re-run batch 1's
  exchanges with the new prompt version so every batch uses one prompt.
- Build batches 2-7 (the rest of the 30 originals and 40 copies), run them
  within the ceiling, compute bars a-d with `score.py` over all batches, and
  record GO or NO-GO here and in `docs/review-panel.md`.
