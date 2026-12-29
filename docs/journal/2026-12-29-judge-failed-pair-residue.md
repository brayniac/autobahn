---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-4027
branch: task/ab-4027
prs: []
commits: [e07b0e7]
---
# One failed judge request out of thousands must not fail the daily run

## Goal

The 2026-12-28 daily run (its log is the deployment's
`/var/lib/researcher/logs/daily/2026-12-28.log`; the owner asked why the
unit showed failed) judged 18,404 of 18,405 pairs over 6h53m. One request —
paper 2612.35917 against the ringkern profile — ended at 15:11:36 with "the
reply was cut off at max_tokens". `match judge` exited 1 because at least
one request had failed (`JudgeReport::error`, which pushed an error for any
`failed > 0`), and `scripts/daily.sh` propagated the exit after the digest,
feedback and post phases had already run. A 99.995% successful run showed
failed, and the one unjudged pair would have been retried by the next day's
window anyway — a judged pair is skipped, an unjudged one is tried again
(`crates/researcher/src/judge.rs`, `pending`).

Make the failure handling in `crates/researcher` proportionate: retry a
failed pair within the run, tolerate a small residue of failures, and put
attempted/judged/failed counts on the run's last line so the next incident
is diagnosable from the log's tail (the 12-28 log needed scrolling to find
the one failure, logged hours before the end).

## Decisions (and why)

- **One in-run retry per failed pair** (`Server::judge_pair`): a reply cut
  off at `max_tokens` (512, `MAX_TOKENS`) is sent again once with a larger
  budget (2048, `RETRY_MAX_TOKENS`); a request that failed in transit, or
  kept answering 5xx/429 past `Server::judge`'s own four attempts, is sent
  again once unchanged. A 4xx and a reply that does not parse for another
  reason are not retried: they would fail identically.
- **The retry keeps the prompt hash.** `max_tokens` is part of the hashed
  request template, but the retry's larger budget bounds the reply's
  length, not its content (temperature 0, schema-constrained), so the
  retry's verdict is stored under the unchanged hash and the default
  request body is byte-identical (the golden-hash test in judge.rs still
  passes). Raising the default budget instead would have re-judged every
  pair of every profile.
- **A per-run retry cap** (`RUN_RETRY_CAP = 20`, shared by the workers via
  an `Arc<RetryBudget>` in `Run`): a systemic failure — gateway down,
  every reply truncated — must not double every request. The existing stop
  after 10 consecutive failures (`MAX_CONSECUTIVE_FAILURES`) still ends
  such a run; the cap only bounds the extra requests before it does.
- **Tolerated residue: `failed <= 5` and `failed <= 0.1%` of pairs
  attempted** (`FAILED_PAIRS_MAX`, `FAILED_SHARE_MAX`,
  `JudgeReport::failures_tolerated`). Both bounds, so a large run cannot
  shed hundreds of pairs (the 5 cap) and a small run cannot shrug off a
  high failure rate (the share; it also makes a run where every pair
  failed exit 1 on its own). Within the residue `match judge` exits 0 and
  prints each failed pair id, profile and reason; the `runs` row status is
  `ok`. A stopped run and held pairs still exit 1 as before.
- **The run's last line is a summary with attempted, judged and failed
  counts** (`JudgeReport::summary`, printed by `match judge` in
  `crates/researcher/src/main.rs`), replacing the old "judged N: ..."
  line, which had no attempted count.
- Judged-pair skipping and claim sharing are unchanged, per the task.

## Ruled out

- Raising the default `max_tokens` instead of retrying: changes the hashed
  request template (`Prompt::hash`), re-judging every pair — about 10 days
  of GPU time over a 60-day window (crates/researcher/README.md, "At about
  1.66 s per pair"). Reopen if the cutoff becomes common rather than one
  pair in 18,405.
- Making daily.sh ignore the judge's exit: the residue policy belongs in
  `match judge`, which knows the counts; the script cannot tell one failed
  pair from a dead gateway, and other callers (hand runs, timers) would
  keep the old behavior.
- Matching the cutoff by error-message string to decide the retry: a typed
  marker (`Truncated`) in `parse_reply`'s error survives rewording.

## Result

Shipped in commit e07b0e7 (an integration test's summary-format assertion
updated in a follow-up commit on the same branch).
`cargo test --locked -p researcher` and
`cargo clippy --locked --workspace --all-targets -- -D warnings` pass
(2026-12-29; three timing-sensitive write.rs tests flaked once under
parallel load on a shared builder and pass alone and on rerun).

`match judge` retries a cut-off or transient failure once within the run,
exits 0 when at most 5 pairs and at most 0.1% of attempted pairs still
failed (each listed), and ends its output with
`judge summary: <n> attempted, <n> judged (<s> strong, <w> weak, <n> none),
<f> failed, <m> not in the database`. Verified by
`cargo test --locked -p researcher` (tests
`a_max_tokens_cutoff_is_retried_once_with_a_larger_budget`,
`a_transient_failure_is_resent_once`,
`a_tolerated_residue_lists_the_failed_pairs_and_exits_zero`,
`failures_above_the_residue_threshold_exit_one`,
`the_retry_budget_caps_in_run_retries`,
`the_summary_line_counts_attempted_judged_and_failed` in
`crates/researcher/src/judge.rs`).
