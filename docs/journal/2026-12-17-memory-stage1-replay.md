---
status: no-go
opened: 2026-12-17
updated: 2026-12-17
task: AB-1087
branch: task/ab-1087
prs: []
---

# Memory 8: Stage 1 replay of rejected tasks with and without memories

Eighth of the 13 tasks of `docs/memory.md` Section 10. Follows
[Memory 7](2026-12-16-memory-client-delivery.md) (AB-1086, `8c48be34`).

## Goal

Answer: when a past task was rejected for a reason a memory would have stated,
does giving the worker that memory stop the same failure? Method, arms and
bars are `docs/memory.md` Section 9, "Stage 1".

## Result

No-go. The candidates were counted and the cost was estimated. No replay ran,
so whether a memory stops a repeated failure is not known. On 2026-12-17 the
owner decided not to run the replay, and canceled Memory 9 to 12 (AB-1088 to
AB-1091), which waited for it, and Memory 13 (AB-1092), which has little use
while delivery is off.

Why the replay was not worth its cost:

- It could not show that more attempts would be accepted. Of 176 rejections with
  a rule that a script can check, the rule was the main reason for the reject
  in 3. In the other 173 it was one finding beside substantive ones. A pass
  would have shown that memories reduce such violations.
- The common rules can be checked by a command. Of the 106 candidates, 45 are
  about line width, 13 about the journal, 12 about the CHANGELOG and 3 about
  fmt or clippy. AB-1242 adds a check for these.
- The largest theme is a rule that reviews seem to apply unevenly. A search for
  added prose or comment lines over 80 characters, skipping tables and lines
  with a URL, also matches 74% of 406 accepted Opus diffs and 58% of 209
  accepted Sonnet diffs in the same repositories. The review of this entry ran
  it on a database copy; neither the search nor its data is in the tree. Some
  matches may be lines the rule allows, such as code blocks.
- The journal rule was already in the instruction files for most of its tasks,
  so for those the replay would have tested a restatement of an instruction the
  worker had broken.
- The smaller plan was 255 runs: about 85 worker-hours on Sonnet tasks, or 285
  on Opus tasks.

What argued for running it: the root instruction files that could be read at
the line-width candidates' base commits state no width, so for the largest
theme a memory would have told the worker something new. The screening batch
alone, on 25 Sonnet tasks, was 75 runs, about $69 and 25 worker-hours, and
could have stopped the experiment early.

Reopen when at least 15 past rejections have as their main reason a fact that
the worker could not read in the repository or its instruction files, and that
a command cannot check. Memory 13 does not depend on the replay: reopen it when
delivery is turned on, or when someone needs memories in the export.

What is already built stays: the memory tables, the MCP tools, memories in
`search_knowledge`, `project_brief` and `attention`, the context endpoint, the
owner's approval commands, and the client's delivery code, which stays off
(`[memory] enabled = false`).

## Candidate count

Source: a read-only copy of the tracker database taken on 2026-12-17. Fresh
Claude agents classified the 811 reject reviews, one pass each with no second
rater:

- RULE: a finding says the attempt broke a task-independent rule, convention
  or operational fact that a one- or two-sentence memory written before the
  task could have stated.
- TASK: the findings concern this change's own correctness or content.
- PROCESS: no merits review (cancelled, timed out, infrastructure failure).

| Stage | Reviews | Tasks |
| --- | ---: | ---: |
| Reject reviews | 811 | |
| TASK | 389 | |
| PROCESS | 109 | |
| RULE | 313 | 252 |
| RULE with a deterministic check | 176 | 143 |
| ... of which the rule was the main reason for the reject | 3 | |
| ... Claude Code, repository known, not a client repository | | 106 |

"Deterministic check" is the classifier's label. No check was written or run.

Rule themes among the 106, one per task:

| Theme | Opus | Sonnet |
| --- | ---: | ---: |
| Line width | 32 | 13 |
| Journal entry missing, incomplete or out of order | 5 | 8 |
| CHANGELOG entry missing or misplaced | 7 | 5 |
| Task ids or history in docs and comments | 8 | 2 |
| fmt or clippy not run | 2 | 1 |
| Blocking on SystemsLab instead of parking | 4 | 0 |
| Internal or confidential names | 2 | 0 |
| Other | 12 | 5 |

The themes come from a text match on each review's rule. The review of this
entry moved six tasks that the match had put under the journal or fmt themes to
"Other".

The database copy and the per-review classifications are not committed, because
they hold other projects' task text. Repeating the count means classifying the
reviews again.

## Cost estimate

From the original attempts' recorded usage, per run (notional USD at API
prices; on a subscription this is quota):

| Corpus | Per run, mean | 255 runs | 330 runs |
| --- | --- | --- | --- |
| Sonnet tasks only | $0.92, 3.2M tokens, 20 min | $235 | $304 |
| Opus tasks only | $8.54, 20.6M tokens, 67 min | $2,180 | $2,820 |

255 runs screen 25 tasks and select 15; 330 screen 30 and select 20. Each
screened task takes 3 runs and each selected task 12 more. Cost was recorded
for 31 of the 34 Sonnet attempts and 64 of the 72 Opus attempts.

## Switching off Claude Code's auto-memory

On Claude Code 2.1.351 both of these keep auto-memory out of a session:

- the environment variable `CLAUDE_CODE_DISABLE_AUTO_MEMORY=1` (`=0` leaves it
  on);
- the setting `autoMemoryEnabled: false`, tested once, through `--settings`.

Checked by planting a codename in a scratch project's `MEMORY.md` and asking
Claude Code for it: it answered with the codename when the variable was unset
or `0`, and `NONE` with either switch.

## Ruled out

- Counting only reviews where the rule was the main reason for the reject.
  That leaves 3 of the 176, below Section 9's floor of 15. Among all 313 RULE
  reviews it is 6, and the 3 that are not in the 176 are the only ones that
  could meet the reopen condition above. Reopen on that condition. A replay
  would then need Section 9's pass/fail checklist for each task, because no
  command can decide recurrence.
- Pi and Antigravity rejects (25 and 5 reviews with a deterministic rule
  check). Section 9 replays with the original worker, and the switches above
  apply only to Claude Code. Reopen for pi if quota is what blocks a replay,
  since pi runs on the local gateway.

## Left to do

- AB-1242: the pre-handoff check for line width, journal, CHANGELOG, fmt and
  clippy.
