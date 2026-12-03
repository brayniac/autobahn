---
status: no-go
opened: 2026-12-02
updated: 2026-12-02
task: AB-53
branch: task/ab-53
prs: [22]
---
# Review-panel experiment: planted defects, single reviewers, control and panel

## Goal

Decide whether the review panel of `docs/review-panel.md` is worth building,
by the scripted experiment in that doc's "Success criterion and non-goals":
Opus and Sonnet single reviewers, the control (both round 1 reviews combined
without an exchange) and the panel (round 1 plus one exchange, no tiebreaker),
three runs each, on about 30 originals and at least 40 planted-defect copies.
GO needs all of bars a-d.

Outcome: NO-GO after seven batches; see "Result: NO-GO".

## Inventory

From a read-only export of the server database
(`experiments/review-panel/export.sql`), 2026-12-02. Both customers have
`training_opt_in` set and there is no per-project setting yet (AB-49), so
every project's effective setting is in. AB-49 (merged as ee5b0f3) made the
effective setting `COALESCE(projects.training, customers.training_opt_in)`.
The export still reads the customer value only, because the deployed server
(0.1.7) predates AB-49's migration 0010 and has no `projects.training`
column. No project had an override when the corpus was exported, so the
corpus is the same under either rule. Switch `export.sql` to the COALESCE
once the server runs 0.1.8 or later.

- 79 accepted attempts with a review. 66 are eligible originals, one per task:
  the newest accepted attempt whose stored diff applies at its base commit
  with `git apply --recount`. Dropped: 8 with no diff (one of them an older
  attempt on a task whose newer accepted attempt is eligible), 3 whose
  repository is not recorded, one whose diff holds binary golden files, one
  whose stored diff is truncated at 2 MB.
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
  `corpus.py mirror` also fetches the remotes listed in `AB53_EXTRA_REMOTES`
  (JSON) for attempts whose commits exist only in another copy of a
  repository.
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
was not found; reads of the Claude Code profile's `.claude.json` and of the
directory holding the user's checkouts were refused; the Read tool refused a path outside the
working directories; the tool list had no MCP tools; `git remote -v` was empty
and the log had one commit; `cargo` and `rustc` ran.

Known limitation: `run_batch.py` reuses any `result.json` it finds, without
checking the `change.diff`, prompt or round 1 results it was produced from.
This run kept them consistent by moving superseded results out whole, and
every job's `change.diff` matched its change's (774 checked); a new run should
record those hashes in each result and treat a mismatch as not done.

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
- The reviewed diff runs from the task's base, not the accepted attempt's
  base. This fixes a bug found after batch 1. 19 of the 38 tasks with a
  built change have an accepted attempt that starts at the commit of an
  earlier attempt of the same task (a fix-up of a rejected attempt).
  `corpus.py build` diffed from the attempt's own base, so `change.diff` held
  only the fix-up, and a real defect re-inserted from the rejected attempt
  sat in the base, where the reviewer was not shown it: 10 of the 25 copies
  built at that point had their planted range outside the diff for this
  reason (one batch-1 copy among them). `build` now follows the chain back to
  the first attempt's base (`task_base_of`) and records it in `meta.json`
  (`task_base`, `chained_via`). Every batch uses this one diff definition.
  Seven of batch 1's ten changes had a chained original, so their diffs
  changed. Their batch-1 reviews (72 reviews, $17.56) were set aside in
  `$AB53_DATA/runs/batch1-superseded/` and the seven were reviewed again;
  the other three changes' reviews ($7.10) were kept. The $17.56 counts
  against the ceiling. The figures under "Batch 1 as first run" are from the
  old diffs and are kept for reference; the scored batch 1 is the re-run.
  Reopen if the fix-up delta, not the whole change, is what a reviewer should
  judge.
- `corpus.py check`, and `build` for each planted copy, refuse a defect that
  is not in the reviewed diff (`planted_problems`, tested in
  `test_panel.py`, mutation-checked by `mutate_resolver.py`). Every line the
  defect patch adds must be a line the diff adds, or base text (the defect
  undoing part of the change). The planted range must touch a line the diff
  adds or deletes, or the line next to one, unless the copy is an omission:
  the defect is a line the change needed and left out (a guard added to two
  of three tools, a check the rejected attempt lacked), so the planted line
  is one the diff does not touch. Three copies are omissions; their specs
  carry `"omission": true`; their patches were read by hand to confirm the
  diff shows the change around the missing line. Because `change.diff` is
  computed from the built tree, a line the defect adds that the diff does not
  add is base text, so the first rule only catches a stale `change.diff`; the
  range rule is the check that rejected the misplaced copies, and the three
  omission copies are exempt from it. On the batch-1 copy whose defect was in the base,
  rebuilt with the old diff (635 lines from the attempt's base), the check
  reports "planted range touches no line of the diff"; on the current diff
  (992 lines from the task's base) it passes.
- One real copy was dropped: its planted range was 262 lines, too wide for
  the overlap test to mean the reviewer found the defect.

## Ruled out

- Requiring a repository-root `path:line` in the exchange prompt, after batch
  1 showed 34 of 77 `agree` stances failing the evidence test (see "Batch 1 as
  first run"). Not applied because it changes the measured prompt
  mid-experiment; the checker was changed instead (Decisions). Reopen in a new
  run, as a new prompt version pre-registered before the first batch.
- Diffing each change from the accepted attempt's own base. It hid re-inserted
  defects in the base of fix-up attempts (Decisions). Reopen if the fix-up
  delta, not the whole change, is what a reviewer should judge.

## Batch 1 as first run (old diffs, kept for reference)

These figures are from batch 1 as first run, before the diff-base fix (see
Decisions). Seven of its ten changes were reviewed again on the task-base
diffs; the scored batch 1 is in "Result".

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
  found the planted defect, but the panel was disputed. Requiring a
  repository-root `path:line` in the exchange prompt was considered and ruled
  out (see "Ruled out").
- Evidence checker changed after batch 1 (tech lead's decision, 2026-12-02).
  The exchange prompt is unchanged, so every batch measures one prompt.
  `panel.cites_evidence` now accepts a cited path that resolves to exactly one
  file in the tree, either as a repository-root path or as a path suffix that
  matches one file (`panel.resolve_path`). A suffix that matches two or more
  files, or one that matches none, still fails, and the line must exist in the
  file. `test_panel.py` covers the root path, a unique suffix, an ambiguous
  suffix and a missing file. `mutate_resolver.py` applied five mutations to
  the resolver and the tests failed under every one (it now applies 12,
  including mutations of the planted-defect check). `score.py
  --evidence-rule root` reproduces the check batch 1 ran with. Batch 1 under
  both checkers:

  | Checker | `agree` stances failing | Panels agreed | Panel caught (mean) | Panel false rejects (mean) |
  | --- | --- | --- | --- | --- |
  | root path only | 34 of 77 | 21 of 30 | 1.00 | 1.67 |
  | root or unique suffix | 14 of 77 | 23 of 30 | 1.00 | 1.67 |

  The remaining 14 cite no `path:line` at all (for example "mcp.rs ... at 165
  and 247"). Two more panels agree under the new checker, but neither changes
  a caught or false-reject count. The single and control arms do not use the
  checker.
- The smoke unit (`p-ab25` run 1) ran before `RUSTC_WRAPPER` was cleared in
  the reviewer environment; its Sonnet reviewer cleared it by hand. Every
  other review had it cleared.

## Result: NO-GO

Seven batches, 30 originals and 40 planted copies (22 real, 18 written), two
reviewers, three runs: 420 round 1 reviews and 354 exchange reviews (177 of
210 change-runs needed an exchange). Every review was valid; 5 were re-asked
once. Every job's `change.diff` matched its change's task-base diff (774
checked). Every round 1 review used `prompts/review/adversarial.md` at sha256
`339bc79a...` and every exchange used `prompts/review/exchange.md` at
`731ad78c...`. The single, control and panel arms share the same round 1
reviews (`score.py` `score_unit` reads `r1-a` and `r1-b` for all three), so
the arms differ only after round 1.

Scored with `score.py batch1 ... batch7` (evidence rule: root path or unique
suffix). Means over the three runs; caught is of 40 copies, false rejects of
30 originals, cost in USD for all 70 changes:

| Arm | Caught | False rejects | Cost |
| --- | --- | --- | --- |
| single Opus (S) | 25.00 | 12.67 | 41.06 |
| single Sonnet | 20.33 | 7.33 | 9.45 |
| control (K) | 26.67 | 13.33 | 50.50 |
| panel (P) | 8.33 | 12.00 | 62.88 |

Per run (caught, false rejects): Opus (26, 13), (23, 12), (26, 13); Sonnet
(20, 8), (19, 7), (22, 7); control (28, 14), (24, 12), (28, 14); panel
(9, 12), (9, 11), (7, 13). Noise: caught 4, false rejects 2, cost 1.92.

| Bar | Test | Values | Result |
| --- | --- | --- | --- |
| a | P >= 1.2 S caught and P - S > 4 | 8.33 against 30.00 | fail |
| b | FR(P) <= FR(S) + 2 | 12.00 <= 14.67 | pass |
| c | FR(K) - FR(P) > 2 and P >= K - 4 caught | 1.33; 8.33 against 22.67 | fail |
| d | cost(P) <= 3 cost(S) + 1.92 | 62.88 <= 125.09 | pass |

Bars a and c fail, so the result is NO-GO. Under the root-path-only evidence
rule batch 1 first ran with, panel caught is 7.67 and the bars are the same.

Spend: $206.21 list-price equivalent against the $300 ceiling. That is
$188.65 for the scored reviews (Opus round 1 $123.17, Opus exchange $27.15,
Sonnet round 1 $28.35, Sonnet exchange $10.00) and $17.56 for the 72 batch-1
reviews set aside after the diff-base fix. Per batch: $29.90 (batch 1, of
which $7.10 is the three changes kept from the first run), $26.27, $29.59,
$27.48, $25.38, $23.58, $26.44. Tokens for the scored reviews: output
3,989,902; cache read 212,526,274; cache write 20,928,050; input 13,840.
Running time about 5.6 hours at concurrency 3. No rate limit was hit.

### Why the panel catches fewer (exploratory, not pre-registered)

`explain.py` reads the recorded reviews only. None of this changes the
verdict, which the pre-registered bars give.

The panel's rule, as implemented: a change-run is agreed without an exchange
only if the verdicts match and every blocking finding is in an exact-range
code match rated blocking by both (`panel.py` `agreed_after_round1`, lines
240-260). After the exchange (`panel_result`, lines 263-354) a finding is
confirmed by an exact-range match of kept defect findings or by the other
member's `agree` stance whose evidence passes the mechanical test (line 337).
Any one of these disputes the whole change-run: different verdicts (306), a
split severity (325, 343), a finding kept against a `disagree` stance (339), a
blocking finding not confirmed (341), or two rejects with no confirmed blocking
finding (349). A disputed panel catches nothing and counts as a false reject
on an original (`score.py` lines 89-91). The rule requires both members to
confirm every blocking finding, through the evidence gate; there is no
majority vote and no judge.

Of 120 planted change-runs the panel caught 25. Of its 95 misses:

- 40: no member's round 1 or final findings overlapped the planted range.
- 55: a member's round 1 review caught it (54 still held it after the
  exchange), and the panel result dropped it.
  - 34: disputed, although one member's finding on the planted defect was
    confirmed. 21 of these were disputed only over findings outside the
    planted range. 13 were also disputed over another finding at the planted
    range: in 7 the other member's blocking finding there was not confirmed
    (one of them also had a split severity there), in 3 the member whose
    finding was confirmed had a second blocking finding there that was not
    confirmed, and in 3 the members split on the severity of a finding there.
    Example of the first kind, `w-ab2` run 2: Sonnet's finding (`mcp.rs`
    195-204) was confirmed by Opus's `agree` stance; Opus's finding on the
    same defect (195-203) was not, because Sonnet's `agree` stance on it cited
    no `path:line`.
  - 12: disputed, and the planted finding was not confirmed.
  - 5: agreed, but only one member flagged it and the other did not confirm it.
  - 4: agreed, both members flagged it, but the ranges differ (for example
    344-351 and 344-350) so there is no exact-range match. In that example
    both findings were minor, so the change-run agreed after round 1 and no
    exchange ran.

The 46 disputes include: a blocking defect finding not confirmed (21), a split
severity (20), a blocking claim finding not confirmed (12), two rejects with
no confirmed blocking finding (8), a finding kept against a `disagree` stance
(3), verdicts that differ (2). A change-run can have several. Every one of the
40 unconfirmed blocking findings had an `agree` stance from the other member
whose evidence failed the test. Over all exchanges, 279 of 786 `agree` stances
fail it: 148 cite no `path:line`, 128 cite only a bare file name that matches
two or more files (for example `dispatch.rs:947`), 3 cite a file that is not
in the tree.

Other aggregations of the same runs (means over three runs; members' final
findings and verdicts after the exchange):

| Aggregation | Caught | False rejects |
| --- | --- | --- |
| panel, as pre-registered | 8.33 | 12.00 |
| panel's confirmed findings, ignoring the agreed gate | 19.67 | 12.00 |
| any member (union; reject if either rejects) | 26.33 | 11.00 |
| both members (reject only if both reject; caught if both flag it or one flags it and the other agrees, with no evidence test) | 25.00 | 9.00 |
| single Opus, round 1 | 25.00 | 12.67 |
| control (round 1 union) | 26.67 | 13.33 |

With two members, "majority" and "both" are the same rule. No aggregation of
these two reviewers reaches bar a's 30.00: the round 1 union (the control)
catches 26.67, and the exchange adds no catch that round 1 missed (40
change-runs were missed by both members before and after it). Panel caught
under other evidence rules: 7.67 (root path only), 8.33 (unique suffix, as
scored), 9.67 (any suffix match), 13.33 (every `agree` stance counts).

Gauge check. Five panel misses and five Opus catches were read by hand from
the raw reviews. Misses: `p-ab33-1` run 2, `p-ab33-2` run 3, and three
change-runs of copies from private repositories. Opus catches: `w-ab17` run
2, `w-ab21` run 1, and three change-runs of copies from private repositories. In each, the
overlapping finding describes the planted defect, and each panel miss is
dropped by the rule the script reports. One limitation applies to every arm:
in `p-ab33-1` run 2 Opus described the planted defect's effect at the query
that fails (lines 239-262), outside the planted range (131-145), so it is
scored as a miss. No finding in any review names a path that is not in the
tree.

### Reopen condition

The doc requires the panel shape to be rethought before any later panel task
starts.
Reopen this design (two members, exact-range matching, unanimity on blocking
findings, mechanical evidence) only with a change that can lift caught above
1.2x the best single reviewer: a third member or a different second reviewer
whose round 1 catches what Opus misses (the union of these two is 26.67, short
of 30), together with an aggregation that does not dispute a whole change-run
over one unconfirmed finding. The `both members` aggregation above (false
rejects 9.00 against the control's 13.33, caught 25.00) is the lead to test
first, as a pre-registered arm in a new run. It differs from the panel in two
ways at once (no unanimity on every blocking finding, and no evidence test on
`agree`), so the new run should pre-register which of the two it keeps.

## Left to do

- Nothing for AB-53. The NO-GO is recorded in `docs/review-panel.md`.
