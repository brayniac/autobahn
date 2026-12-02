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

(filled after the run)

## Left to do

- Owner: set the cost ceiling from batch 1's numbers.
- Build batches 2-7 (the rest of the 30 originals and 40 copies), run them
  within the ceiling, compute bars a-d with `score.py` over all batches, and
  record GO or NO-GO here and in `docs/review-panel.md`.
